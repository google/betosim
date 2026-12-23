// Copyright 2026 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Lightweight packetdrill-style conformance test runner for `.pkt` scripts
//! across `tap-tun`, `c-slirp`, and `slirp` (b/598428798).

use std::{
    collections::HashMap,
    fmt::Display,
    future::Future,
    io::ErrorKind,
    mem::size_of,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
    str::FromStr,
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    DEFAULT_IP_HOP_LIMIT, EthernetFrame, IP_P_TCP, Ipv4Builder, Ipv4Header, Ipv6Builder,
    Ipv6Header, MacAddr, PacketBuilder, TCP_FLAG_ACK, TCP_FLAG_FIN, TCP_FLAG_PSH, TCP_FLAG_RST,
    TCP_FLAG_SYN, TcpBuilder, TcpHeader, TcpOptionMss, TcpOptionWindowScale, build_icmpv6_ns_frame,
    ether_type, option_kind,
};
use netsim_testing::ReservedClosedPort;
use slirp_actor::SlirpBackend;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpSocket, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use zerocopy::{FromBytes, IntoBytes};

use super::test_driver::{
    GATEWAY_IPV4, GATEWAY_IPV6, GUEST_IPV4, GUEST_IPV6, GUEST_MAC, IO_TIMEOUT, SlirpTestDriver,
};

const GUEST_ISN: u32 = 1000;
const DEFAULT_TCP_WINDOW: u16 = 65535;
const TCP_MIN_DATA_OFFSET: u8 = 5;
const TCP_OPTION_ALIGN: usize = 4;
const DEFAULT_MSS_V4: usize = 1460;
const DEFAULT_MSS_V6: usize = 1440;
const MAX_TCP_WSCALE: u8 = 14;
// Small listener SO_RCVBUF so the stalled loopback peer stops draining once
// the sender's OS socket buffer fills (about 2.7 MiB on Linux loopback).
const STALLED_SO_RCVBUF: u32 = 4096;
const STALLED_LISTEN_BACKLOG: u32 = 16;
// Send 16 MSS segments (8 delayed-ACK pairs) per batch and break once ACKed
// so a 6 MiB flood finishes promptly without stalling on per-batch timeouts.
const FLOOD_BATCH_SEGMENTS: usize = 16;
const FLOOD_ACK_POLL: Duration = Duration::from_millis(20);
const FLOOD_FINAL_DRAIN: Duration = Duration::from_millis(200);
const EXPECT_NONE_WINDOW: Duration = Duration::from_millis(80);
// Upper bound on request headers accepted by the in-process mock HTTP proxy.
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const TAP_IFACE_ENV: &str = "NETSIM_PKT_TAP_IFACE";
const TRACKED_TCP_FLAGS: u16 =
    TCP_FLAG_SYN | TCP_FLAG_ACK | TCP_FLAG_FIN | TCP_FLAG_RST | TCP_FLAG_PSH;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PktBackend {
    TapTun,
    CSlirp,
    Slirp,
}

impl FromStr for PktBackend {
    type Err = String;

    fn from_str(token: &str) -> Result<Self, Self::Err> {
        match token.trim() {
            "tap-tun" => Ok(Self::TapTun),
            "c-slirp" => Ok(Self::CSlirp),
            "slirp" => Ok(Self::Slirp),
            other => Err(format!("unknown backend '{other}'")),
        }
    }
}

impl PktBackend {
    fn parse_list(val: &str, line_no: usize, key: &str) -> Result<Vec<Self>, String> {
        let items: Vec<Self> = val
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(|tok| tok.parse().map_err(|err| format!("line {line_no}: {err}")))
            .collect::<Result<_, _>>()?;
        if items.is_empty() {
            return Err(format!("line {line_no}: empty '{key}:' header"));
        }
        Ok(items)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostOs {
    Linux,
    MacOs,
    Windows,
}

impl FromStr for HostOs {
    type Err = String;

    fn from_str(token: &str) -> Result<Self, Self::Err> {
        match token.trim() {
            "linux" => Ok(Self::Linux),
            "macos" => Ok(Self::MacOs),
            "windows" => Ok(Self::Windows),
            other => Err(format!("unsupported skip_os '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IpFamily {
    V4,
    V6,
}

impl FromStr for IpFamily {
    type Err = String;

    fn from_str(token: &str) -> Result<Self, Self::Err> {
        match token.trim() {
            "ipv4" => Ok(Self::V4),
            "ipv6" => Ok(Self::V6),
            other => Err(format!("invalid family '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WscaleCheck {
    Require,
    Forbid,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TcpExpectation {
    flags: u16,
    seq_start: u32,
    len: usize,
    ack: Option<u32>,
    window: Option<u16>,
    mss: Option<u16>,
    wscale: Option<u8>,
    wscale_check: Option<WscaleCheck>,
    auto_ack: bool,
    timeout: Option<Duration>,
    payload_text: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProxyAction {
    AllowConnect { target: SocketAddrV4, early_bytes: usize },
    AllowRaw,
    Accept,
    ExpectLine(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostAction {
    Accept,
    Refuse,
    Stall,
    Send(usize),
    SendAsync(usize),
    Expect(usize),
    Shutdown,
    ExpectEof,
    ExpectClose,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PktStep {
    SwitchFlow { id: Option<u32>, family: IpFamily, dst: Option<SocketAddrV4> },
    SelectFlow(u32),
    ReuseFlow(u32),
    GuestSend(TcpExpectation),
    GuestExpect(TcpExpectation),
    GuestExpectAny(Vec<TcpExpectation>),
    FloodUntilWinShrink { seq_start: u32, max_bytes: usize, ack: u32 },
    AdvanceTime(Duration),
    ExpectNone,
    Host(HostAction),
    Proxy(ProxyAction),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScriptStep<T> {
    line: usize,
    kind: T,
}

#[derive(Debug, Clone)]
struct PktScriptMeta {
    name: String,
    backends: Vec<PktBackend>,
    xfail: Vec<PktBackend>,
    xfail_reason: Option<String>,
    skip_os: Vec<(PktBackend, HostOs)>,
    skip_os_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct PktScript {
    meta: PktScriptMeta,
    guest_isn: u32,
    http_proxy: bool,
    steps: Vec<ScriptStep<PktStep>>,
}

fn non_empty(val: &str, line_no: usize, key: &str) -> Result<String, String> {
    if val.is_empty() {
        Err(format!("line {line_no}: empty '{key}:' header"))
    } else {
        Ok(val.to_string())
    }
}

fn strip_line_comment(raw: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return raw[..idx].trim(),
            _ => {}
        }
    }
    raw.trim()
}

fn set_once<T>(slot: &mut Option<T>, val: T, line_no: usize, key: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("line {line_no}: duplicate '{key}:' header"));
    }
    *slot = Some(val);
    Ok(())
}

impl PktScriptMeta {
    fn parse_script<S, FHeader, FStep>(
        src: &str,
        mut on_header: FHeader,
        mut parse_step: FStep,
    ) -> Result<(Self, Vec<ScriptStep<S>>), String>
    where
        FHeader: FnMut(&str, &str, usize) -> Result<bool, String>,
        FStep: FnMut(&str, usize) -> Result<S, String>,
    {
        let (mut name, mut backends, mut xfail, mut xfail_reason) = (None, None, None, None);
        let (mut skip_os, mut skip_os_reason) = (Vec::new(), None);
        let (mut steps, mut in_body) = (Vec::new(), false);

        for (line_idx, raw_line) in src.lines().enumerate() {
            let line_no = line_idx + 1;
            if !in_body && raw_line.trim().is_empty() {
                in_body = name.is_some() || backends.is_some();
                continue;
            }
            let line = strip_line_comment(raw_line);
            if line.is_empty() {
                continue;
            }
            if in_body {
                steps.push(ScriptStep { line: line_no, kind: parse_step(line, line_no)? });
                continue;
            }
            let (key, val) = line
                .split_once(':')
                .ok_or_else(|| format!("line {line_no}: expected 'key: value'"))?;
            let (key, val) = (key.trim(), val.trim());
            match key {
                "name" => set_once(&mut name, non_empty(val, line_no, "name")?, line_no, "name")?,
                "bug" => {}
                "backends" => set_once(
                    &mut backends,
                    PktBackend::parse_list(val, line_no, "backends")?,
                    line_no,
                    "backends",
                )?,
                "xfail" => set_once(
                    &mut xfail,
                    PktBackend::parse_list(val, line_no, "xfail")?,
                    line_no,
                    "xfail",
                )?,
                "xfail_reason" => set_once(
                    &mut xfail_reason,
                    non_empty(val, line_no, "xfail_reason")?,
                    line_no,
                    "xfail_reason",
                )?,
                "skip_os" => skip_os.extend(Self::parse_skip_os_list(val, line_no)?),
                "skip_os_reason" => set_once(
                    &mut skip_os_reason,
                    non_empty(val, line_no, "skip_os_reason")?,
                    line_no,
                    "skip_os_reason",
                )?,
                other if on_header(other, val, line_no)? => {}
                other @ ("hostfwd" | "guestfwd" | "ipv6") => {
                    return Err(format!("line {line_no}: header '{other}' is not implemented yet"));
                }
                other => return Err(format!("line {line_no}: unknown header '{other}'")),
            }
        }

        let name = name.ok_or_else(|| "missing 'name:' header".to_string())?;
        let backends = backends.ok_or_else(|| "missing 'backends:' header".to_string())?;
        let xfail = xfail.unwrap_or_default();
        if !xfail.is_empty() && xfail_reason.is_none() {
            return Err("missing 'xfail_reason:' header for xfail script".to_string());
        }
        if !skip_os.is_empty() && skip_os_reason.is_none() {
            return Err("missing 'skip_os_reason:' header for skip_os script".to_string());
        }
        if let Some((backend, _)) = skip_os.iter().find(|(b, _)| !backends.contains(b)) {
            return Err(format!("skip_os backend {backend:?} is not listed in 'backends:'"));
        }
        if steps.is_empty() {
            return Err("script has no steps".to_string());
        }
        Ok((Self { name, backends, xfail, xfail_reason, skip_os, skip_os_reason }, steps))
    }

    fn parse_skip_os_list(val: &str, line_no: usize) -> Result<Vec<(PktBackend, HostOs)>, String> {
        let entries: Vec<(PktBackend, HostOs)> = val
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|entry| {
                let (b, os) = entry.split_once(':').ok_or_else(|| {
                    format!("line {line_no}: skip_os entry '{entry}' must be 'backend:os'")
                })?;
                let backend: PktBackend =
                    b.parse().map_err(|err| format!("line {line_no}: {err}"))?;
                let os: HostOs = os.parse().map_err(|err| format!("line {line_no}: {err}"))?;
                Ok((backend, os))
            })
            .collect::<Result<_, String>>()?;
        if entries.is_empty() {
            return Err(format!("line {line_no}: empty 'skip_os:' header"));
        }
        Ok(entries)
    }
}

impl PktScript {
    fn parse(src: &str) -> Result<Self, String> {
        let mut guest_isn = None;
        let mut http_proxy = None;
        let (meta, steps) = PktScriptMeta::parse_script(
            src,
            |key, val, line_no| match key {
                "guest_isn" => {
                    set_once(
                        &mut guest_isn,
                        parse_num(val, line_no, "guest_isn")?,
                        line_no,
                        "guest_isn",
                    )?;
                    Ok(true)
                }
                "http_proxy" => {
                    let enabled = match val {
                        "true" => true,
                        "false" => false,
                        other => {
                            return Err(format!(
                                "line {line_no}: invalid http_proxy value '{other}'"
                            ));
                        }
                    };
                    set_once(&mut http_proxy, enabled, line_no, "http_proxy")?;
                    Ok(true)
                }
                _ => Ok(false),
            },
            Self::parse_step,
        )?;
        let http_proxy = http_proxy.unwrap_or(false);
        if !http_proxy
            && steps.iter().any(|s| {
                matches!(s.kind, PktStep::Proxy(_) | PktStep::SwitchFlow { dst: Some(_), .. })
            })
        {
            return Err(
                "proxy steps and custom flow destinations require 'http_proxy: true' header"
                    .to_string(),
            );
        }
        Ok(Self { meta, guest_isn: guest_isn.unwrap_or(GUEST_ISN), http_proxy, steps })
    }

    fn step_kinds(&self) -> Vec<PktStep> {
        self.steps.iter().map(|s| s.kind.clone()).collect()
    }

    fn parse_step(line: &str, line_no: usize) -> Result<PktStep, String> {
        if let Some(rest) = line.strip_prefix('<') {
            let exp = Self::parse_tcp_expr(rest.trim(), line_no)?;
            if exp.wscale_check.is_some() || exp.auto_ack || exp.timeout.is_some() {
                return Err(format!(
                    "line {line_no}: <wscale>/<no_wscale>/auto_ack/timeout are only valid on '>' expectations"
                ));
            }
            return Ok(PktStep::GuestSend(exp));
        }
        if let Some(rest) = line.strip_prefix('>') {
            if rest.contains('|') {
                let alts = rest
                    .split('|')
                    .map(|part| {
                        let exp = Self::parse_tcp_expr(part.trim(), line_no)?;
                        let has_opts = exp.mss.is_some()
                            || exp.wscale.is_some()
                            || exp.wscale_check.is_some()
                            || exp.auto_ack
                            || exp.timeout.is_some()
                            || exp.payload_text.is_some();
                        if has_opts || exp.len > 0 || (exp.flags & TCP_FLAG_SYN != 0) {
                            return Err(format!(
                                "line {line_no}: '|' alternatives only support zero-length non-SYN expectations"
                            ));
                        }
                        Ok(exp)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(PktStep::GuestExpectAny(alts));
            }
            let exp = Self::parse_tcp_expr(rest.trim(), line_no)?;
            if exp.mss.is_some() || exp.wscale.is_some() {
                return Err(format!(
                    "line {line_no}: <mss>/<wscale N> are not supported on '>' expectations"
                ));
            }
            if exp.payload_text.is_some() {
                return Err(format!(
                    "line {line_no}: text payload is only valid on '<' guest sends"
                ));
            }
            if exp.auto_ack && (exp.len == 0 || exp.ack.is_none() || exp.window.is_some()) {
                return Err(format!(
                    "line {line_no}: auto_ack requires non-zero payload, explicit ack, and no win"
                ));
            }
            return Ok(PktStep::GuestExpect(exp));
        }
        if let Some(rest) = line.strip_prefix('+') {
            return Ok(PktStep::AdvanceTime(Self::parse_duration(rest.trim(), line_no)?));
        }
        if line == "expect_none" {
            return Ok(PktStep::ExpectNone);
        }
        if let Some(rest) = line.strip_prefix("flood_until_win_shrink ") {
            return match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
                [seq_s, max_s, "ack", ack_s] => {
                    let max_bytes = parse_num(max_s, line_no, "max_bytes")?;
                    if max_bytes == 0 {
                        return Err(format!("line {line_no}: max_bytes must be non-zero"));
                    }
                    Ok(PktStep::FloodUntilWinShrink {
                        seq_start: parse_num(seq_s, line_no, "seq_start")?,
                        max_bytes,
                        ack: parse_num(ack_s, line_no, "ack")?,
                    })
                }
                _ => Err(format!(
                    "line {line_no}: expected 'flood_until_win_shrink <seq> <max_bytes> ack <ack>'"
                )),
            };
        }
        if let Some(rest) = line.strip_prefix("flow ") {
            let parse_family =
                |tok: &str| tok.parse::<IpFamily>().map_err(|err| format!("line {line_no}: {err}"));
            let parse_id = |s: &str| -> Result<u32, String> {
                let id = parse_num(s, line_no, "flow id")?;
                if id == 0 { Err(format!("line {line_no}: flow id must be >= 1")) } else { Ok(id) }
            };
            let parse_dst = |fam: IpFamily, s: &str| -> Result<SocketAddrV4, String> {
                if fam != IpFamily::V4 {
                    return Err(format!(
                        "line {line_no}: custom flow destination only supports ipv4"
                    ));
                }
                let addr: SocketAddrV4 = parse_num(s, line_no, "flow destination")?;
                if addr.port() == 0 {
                    return Err(format!("line {line_no}: flow destination port must be non-zero"));
                }
                Ok(addr)
            };
            return match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
                [fam @ ("ipv4" | "ipv6")] => {
                    Ok(PktStep::SwitchFlow { id: None, family: parse_family(fam)?, dst: None })
                }
                ["reuse", off_s] => {
                    let off = parse_num(off_s, line_no, "reuse offset")?;
                    if off == 0 {
                        return Err(format!("line {line_no}: reuse offset must be non-zero"));
                    }
                    Ok(PktStep::ReuseFlow(off))
                }
                [id_s, fam] => Ok(PktStep::SwitchFlow {
                    id: Some(parse_id(id_s)?),
                    family: parse_family(fam)?,
                    dst: None,
                }),
                [id_s, fam, dst_s] => {
                    let family = parse_family(fam)?;
                    Ok(PktStep::SwitchFlow {
                        id: Some(parse_id(id_s)?),
                        family,
                        dst: Some(parse_dst(family, dst_s)?),
                    })
                }
                [id_s] => Ok(PktStep::SelectFlow(parse_id(id_s)?)),
                _ => Err(format!("line {line_no}: invalid flow directive '{rest}'")),
            };
        }
        if let Some(rest) = line.strip_prefix("host ") {
            return match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["accept"] => Ok(PktStep::Host(HostAction::Accept)),
                ["refuse"] => Ok(PktStep::Host(HostAction::Refuse)),
                ["stall"] => Ok(PktStep::Host(HostAction::Stall)),
                ["shutdown"] => Ok(PktStep::Host(HostAction::Shutdown)),
                ["expect_eof"] => Ok(PktStep::Host(HostAction::ExpectEof)),
                ["expect_close"] => Ok(PktStep::Host(HostAction::ExpectClose)),
                ["send", s] => Ok(PktStep::Host(HostAction::Send(parse_num(s, line_no, "send")?))),
                ["send_async", s] => {
                    Ok(PktStep::Host(HostAction::SendAsync(parse_num(s, line_no, "send_async")?)))
                }
                ["expect", s] => {
                    Ok(PktStep::Host(HostAction::Expect(parse_num(s, line_no, "expect")?)))
                }
                _ => Err(format!("line {line_no}: unsupported host action '{rest}'")),
            };
        }
        if let Some(rest) = line.strip_prefix("proxy ") {
            if let Some(quoted) = rest.strip_prefix("expect_line ") {
                let bytes = parse_quoted_string(quoted, line_no)?;
                let expected = String::from_utf8(bytes)
                    .map_err(|e| format!("line {line_no}: non-UTF-8 expect_line: {e}"))?;
                if expected.is_empty() {
                    return Err(format!("line {line_no}: empty proxy expect_line"));
                }
                return Ok(PktStep::Proxy(ProxyAction::ExpectLine(expected)));
            }
            let parse_connect = |target_s: &str,
                                 early_s: Option<&str>|
             -> Result<PktStep, String> {
                let target: SocketAddrV4 = parse_num(target_s, line_no, "proxy target")?;
                if target.port() == 0 {
                    return Err(format!("line {line_no}: proxy target port must be non-zero"));
                }
                let early_bytes =
                    early_s.map(|s| parse_num(s, line_no, "early bytes")).transpose()?.unwrap_or(0);
                Ok(PktStep::Proxy(ProxyAction::AllowConnect { target, early_bytes }))
            };
            return match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["allow_connect", target_s] => parse_connect(target_s, None),
                ["allow_connect", target_s, "early", early_s] => {
                    parse_connect(target_s, Some(early_s))
                }
                ["allow_raw"] => Ok(PktStep::Proxy(ProxyAction::AllowRaw)),
                ["accept"] => Ok(PktStep::Proxy(ProxyAction::Accept)),
                _ => Err(format!("line {line_no}: unsupported proxy action '{rest}'")),
            };
        }
        Err(format!("line {line_no}: unrecognized step '{line}'"))
    }

    fn parse_duration(token: &str, line_no: usize) -> Result<Duration, String> {
        if let Some(ms) = token.strip_suffix("ms") {
            return Ok(Duration::from_millis(parse_num(ms.trim(), line_no, "ms")?));
        }
        if let Some(s) = token.strip_suffix('s') {
            return Ok(Duration::from_secs(parse_num(s.trim(), line_no, "s")?));
        }
        Err(format!("line {line_no}: invalid duration '{token}'"))
    }

    fn parse_tcp_expr(expr: &str, line_no: usize) -> Result<TcpExpectation, String> {
        let (expr_head, payload_text) = if let Some((before, after)) = expr.split_once(" text ") {
            (before, Some(parse_quoted_string(after, line_no)?))
        } else if expr.ends_with(" text") {
            return Err(format!("line {line_no}: missing text value"));
        } else {
            (expr, None)
        };
        let tokens: Vec<&str> = expr_head.split_whitespace().collect();
        let flags_tok = tokens.first().ok_or_else(|| format!("line {line_no}: missing flags"))?;
        let seq_tok =
            tokens.get(1).ok_or_else(|| format!("line {line_no}: missing seq:end(len)"))?;

        let flags = Self::parse_flags(flags_tok, line_no)?;
        let (seq_start, len) = Self::parse_seq_range(seq_tok, line_no)?;
        let mut exp = TcpExpectation { flags, seq_start, len, ..TcpExpectation::default() };
        let mut idx = 2;
        while let Some(tok) = tokens.get(idx) {
            match *tok {
                "ack" | "win" | "timeout" => {
                    let s = tokens
                        .get(idx + 1)
                        .ok_or_else(|| format!("line {line_no}: missing {tok} value"))?;
                    match *tok {
                        "ack" => exp.ack = Some(parse_num(s, line_no, "ack")?),
                        "win" => exp.window = Some(parse_num(s, line_no, "win")?),
                        _ => exp.timeout = Some(Self::parse_duration(s, line_no)?),
                    }
                    idx += 2;
                }
                "auto_ack" => {
                    exp.auto_ack = true;
                    idx += 1;
                }
                opt if opt.starts_with('<') => {
                    let Some(end_offset) =
                        tokens[idx..].iter().position(|part| part.ends_with('>'))
                    else {
                        return Err(format!("line {line_no}: missing closing '>' in '{opt}'"));
                    };
                    let joined = tokens[idx..=idx + end_offset].join(" ");
                    idx += end_offset + 1;
                    for raw_item in joined[1..joined.len() - 1].split(',') {
                        let item = raw_item.trim();
                        if let Some(check) = match item {
                            "wscale" => Some(WscaleCheck::Require),
                            "no_wscale" => Some(WscaleCheck::Forbid),
                            _ => None,
                        } {
                            if exp.wscale_check.is_some_and(|prev| prev != check) {
                                return Err(format!(
                                    "line {line_no}: cannot combine <wscale> and <no_wscale>"
                                ));
                            }
                            exp.wscale_check = Some(check);
                        } else if let Some(val) = item.strip_prefix("mss") {
                            exp.mss = Some(parse_num(val.trim(), line_no, "mss")?);
                        } else if let Some(val) = item.strip_prefix("wscale") {
                            let shift: u8 = parse_num(val.trim(), line_no, "wscale")?;
                            if shift > MAX_TCP_WSCALE {
                                return Err(format!(
                                    "line {line_no}: wscale {shift} exceeds RFC 7323 max {MAX_TCP_WSCALE}"
                                ));
                            }
                            exp.wscale = Some(shift);
                        } else {
                            return Err(format!("line {line_no}: unsupported tcp option '{item}'"));
                        }
                    }
                }
                other => return Err(format!("line {line_no}: unexpected token '{other}'")),
            }
        }

        if let Some(bytes) = payload_text {
            if bytes.len() != exp.len {
                return Err(format!(
                    "line {line_no}: text payload length {} does not match seq len {}",
                    bytes.len(),
                    exp.len
                ));
            }
            exp.payload_text = Some(bytes);
        }

        Ok(exp)
    }

    fn parse_flags(tok: &str, line_no: usize) -> Result<u16, String> {
        tok.chars().try_fold(0u16, |acc, ch| match ch {
            'S' => Ok(acc | TCP_FLAG_SYN),
            'F' => Ok(acc | TCP_FLAG_FIN),
            'P' => Ok(acc | TCP_FLAG_PSH),
            'R' => Ok(acc | TCP_FLAG_RST),
            '.' => Ok(acc | TCP_FLAG_ACK),
            _ => Err(format!("line {line_no}: unknown TCP flag '{ch}' in '{tok}'")),
        })
    }

    fn parse_seq_range(tok: &str, line_no: usize) -> Result<(u32, usize), String> {
        let (range_part, len_part) =
            tok.split_once('(').ok_or_else(|| format!("line {line_no}: bad seq range '{tok}'"))?;
        let len_str =
            len_part.strip_suffix(')').ok_or_else(|| format!("line {line_no}: missing ')'"))?;
        let len: usize = parse_num(len_str, line_no, "len")?;
        let (start_str, end_str) = range_part
            .split_once(':')
            .ok_or_else(|| format!("line {line_no}: missing ':' in '{tok}'"))?;
        let start: u32 = parse_num(start_str, line_no, "seq")?;
        let end: u32 = parse_num(end_str, line_no, "seq end")?;
        let len_u32 = u32::try_from(len)
            .map_err(|err| format!("line {line_no}: seq len overflow '{len}': {err}"))?;
        if end != start.wrapping_add(len_u32) {
            return Err(format!("line {line_no}: seq {start}:{end} does not match length {len}"));
        }
        Ok((start, len))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WscaleOption {
    Absent,
    Valid,
    Malformed,
}

struct TcpReply {
    seq: u32,
    ack: u32,
    flags: u16,
    window: u16,
    wscale_opt: WscaleOption,
    payload: Vec<u8>,
}

impl TcpReply {
    fn parse_wscale_option(ip_payload: &[u8], tcp: &TcpHeader) -> WscaleOption {
        let header_len = tcp.header_length();
        let Some(mut opts) = ip_payload.get(size_of::<TcpHeader>()..header_len) else {
            return WscaleOption::Malformed;
        };
        while let Some(&kind) = opts.first() {
            match kind {
                option_kind::EOL => break,
                option_kind::NOP => opts = &opts[1..],
                option_kind::WS => {
                    return match TcpOptionWindowScale::ref_from_prefix(opts) {
                        Ok((o, _))
                            if o.len == size_of::<TcpOptionWindowScale>() as u8
                                && o.shift <= MAX_TCP_WSCALE =>
                        {
                            WscaleOption::Valid
                        }
                        _ => WscaleOption::Malformed,
                    };
                }
                _ => match opts.get(1).copied().map(usize::from) {
                    Some(len) if len >= 2 && len <= opts.len() => opts = &opts[len..],
                    _ => return WscaleOption::Malformed,
                },
            }
        }
        WscaleOption::Absent
    }
}

#[derive(Default)]
struct TcpFrameArgs<'a> {
    flags: u16,
    window: u16,
    mss: Option<u16>,
    wscale: Option<u8>,
    seq: u32,
    ack: u32,
    payload: &'a [u8],
}

struct FlowState {
    family: IpFamily,
    dst_ipv4: Ipv4Addr,
    guest_port: u16,
    guest_isn: u32,
    host_port: u16,
    listener: Option<TcpListener>,
    reserved_port: Option<ReservedClosedPort>,
    reader: Option<OwnedReadHalf>,
    writer: Option<OwnedWriteHalf>,
    pending_write: Option<JoinHandle<Result<OwnedWriteHalf, String>>>,
    server_isn: Option<u32>,
    server_init_win: Option<u16>,
    guest_offered_wscale: bool,
    server_wscale_negotiated: bool,
    host_bytes_written: usize,
    host_bytes_read: usize,
    gw_mac: [u8; 6],
    sent_any_packet: bool,
    needs_uplink_barrier: bool,
}

impl Drop for FlowState {
    fn drop(&mut self) {
        if let Some(handle) = self.pending_write.take() {
            handle.abort();
        }
    }
}

impl FlowState {
    async fn new(
        family: IpFamily,
        dst: Option<SocketAddrV4>,
        guest_port: u16,
        guest_isn: u32,
        gw_mac: [u8; 6],
    ) -> Self {
        let (dst_ipv4, host_port, listener) = if let Some(v4) = dst {
            (*v4.ip(), v4.port(), None)
        } else {
            let bind_ip: IpAddr = match family {
                IpFamily::V4 => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpFamily::V6 => IpAddr::V6(Ipv6Addr::LOCALHOST),
            };
            let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
                .await
                .expect("Failed to bind loopback TcpListener");
            let host_port = listener.local_addr().expect("Failed to get local_addr").port();
            (GATEWAY_IPV4, host_port, Some(listener))
        };
        Self {
            family,
            dst_ipv4,
            guest_port,
            guest_isn,
            host_port,
            listener,
            reserved_port: None,
            reader: None,
            writer: None,
            pending_write: None,
            server_isn: None,
            server_init_win: None,
            guest_offered_wscale: false,
            server_wscale_negotiated: false,
            host_bytes_written: 0,
            host_bytes_read: 0,
            gw_mac,
            sent_any_packet: false,
            needs_uplink_barrier: false,
        }
    }

    fn mss(&self) -> usize {
        if self.family == IpFamily::V4 { DEFAULT_MSS_V4 } else { DEFAULT_MSS_V6 }
    }

    fn switch_to_refused(&mut self) -> Result<(), String> {
        if self.sent_any_packet {
            return Err("host refuse cannot run after packets were sent on the flow".to_string());
        }
        if self.listener.is_none() {
            return Err("host refuse requires a direct gateway flow".to_string());
        }
        if self.family != IpFamily::V4 {
            return Err("ReservedClosedPort::try_new() only supports IPv4".to_string());
        }
        self.reserved_port = Some(ReservedClosedPort::try_new().expect("reserve closed port"));
        self.host_port = self.reserved_port.as_ref().expect("reserved port").port();
        self.listener = None;
        Ok(())
    }

    fn switch_to_stalled(&mut self) -> Result<(), String> {
        if self.sent_any_packet {
            return Err("host stall cannot run after packets were sent on the flow".to_string());
        }
        if self.listener.is_none() {
            return Err("host stall requires a direct gateway flow".to_string());
        }
        let (socket, ip) = match self.family {
            IpFamily::V4 => (TcpSocket::new_v4(), IpAddr::V4(Ipv4Addr::LOCALHOST)),
            IpFamily::V6 => (TcpSocket::new_v6(), IpAddr::V6(Ipv6Addr::LOCALHOST)),
        };
        let socket = socket.map_err(|e| format!("TcpSocket failed: {e}"))?;
        socket.set_recv_buffer_size(STALLED_SO_RCVBUF).map_err(|e| format!("SO_RCVBUF: {e}"))?;
        socket.bind(SocketAddr::new(ip, 0)).map_err(|e| format!("stalled bind: {e}"))?;
        let listener = socket.listen(STALLED_LISTEN_BACKLOG).map_err(|e| format!("listen: {e}"))?;
        self.host_port = listener.local_addr().expect("Failed to get local_addr").port();
        self.listener = Some(listener);
        self.reserved_port = None;
        Ok(())
    }

    async fn reuse(&mut self, seq_offset: u32) -> Result<(), String> {
        if self.listener.is_none() {
            return Err("flow reuse requires an active host listener".to_string());
        }
        self.finish_pending_write().await?;
        self.reader = None;
        self.writer = None;
        self.server_isn = None;
        self.server_init_win = None;
        self.guest_offered_wscale = false;
        self.server_wscale_negotiated = false;
        self.host_bytes_written = 0;
        self.host_bytes_read = 0;
        self.sent_any_packet = false;
        self.needs_uplink_barrier = false;
        self.guest_isn = self.guest_isn.wrapping_add(seq_offset);
        Ok(())
    }

    async fn finish_pending_write(&mut self) -> Result<(), String> {
        if let Some(handle) = self.pending_write.take() {
            let writer = handle.await.map_err(|err| format!("host write task failed: {err}"))??;
            self.writer = Some(writer);
        }
        Ok(())
    }

    async fn ensure_accepted(&mut self) -> Result<(), String> {
        if self.reader.is_none() {
            let listener = self
                .listener
                .as_ref()
                .ok_or_else(|| "host stream requested on refused/missing listener".to_string())?;
            let (stream, _) = io_timeout(listener.accept(), "host accept").await?;
            let (reader, writer) = stream.into_split();
            self.reader = Some(reader);
            self.writer = Some(writer);
        }
        Ok(())
    }

    async fn ensure_reader(&mut self) -> Result<&mut OwnedReadHalf, String> {
        self.ensure_accepted().await?;
        self.reader.as_mut().ok_or_else(|| "missing accepted reader".to_string())
    }

    async fn ensure_writer(&mut self) -> Result<&mut OwnedWriteHalf, String> {
        self.ensure_accepted().await?;
        self.finish_pending_write().await?;
        self.writer.as_mut().ok_or_else(|| "missing accepted writer".to_string())
    }

    fn build_tcp_frame(&self, args: &TcpFrameArgs<'_>) -> Bytes {
        let TcpFrameArgs { flags, window, mss, wscale, seq, ack, payload } = *args;
        if mss.is_some() || wscale.is_some() {
            return self.build_tcp_with_options_frame(args);
        }
        match self.family {
            IpFamily::V4 => Bytes::from(
                PacketBuilder::new(self.gw_mac, GUEST_MAC, ether_type::IPV4)
                    .ipv4(GUEST_IPV4.octets(), self.dst_ipv4.octets(), IP_P_TCP)
                    .tcp(self.guest_port, self.host_port, seq, ack, flags, window)
                    .payload(payload),
            ),
            IpFamily::V6 => Bytes::from(
                PacketBuilder::new(self.gw_mac, GUEST_MAC, ether_type::IPV6)
                    .ipv6(GUEST_IPV6.octets(), GATEWAY_IPV6.octets(), IP_P_TCP)
                    .tcp(self.guest_port, self.host_port, seq, ack, flags, window)
                    .payload(payload),
            ),
        }
    }

    fn build_tcp_with_options_frame(&self, args: &TcpFrameArgs<'_>) -> Bytes {
        let TcpFrameArgs { flags, window, mss, wscale, seq, ack, payload } = *args;
        let mut opt_bytes = Vec::new();
        if let Some(mss_val) = mss {
            opt_bytes.extend_from_slice(
                TcpOptionMss {
                    kind: option_kind::MSS,
                    len: size_of::<TcpOptionMss>() as u8,
                    mss: mss_val.into(),
                }
                .as_bytes(),
            );
        }
        if let Some(shift) = wscale {
            opt_bytes.extend_from_slice(
                TcpOptionWindowScale {
                    kind: option_kind::WS,
                    len: size_of::<TcpOptionWindowScale>() as u8,
                    shift,
                }
                .as_bytes(),
            );
        }
        let padded_options_len = opt_bytes.len().div_ceil(TCP_OPTION_ALIGN) * TCP_OPTION_ALIGN;
        opt_bytes.resize(padded_options_len, option_kind::NOP);
        let tcp_header_len = size_of::<TcpHeader>() + padded_options_len;
        let data_offset = TCP_MIN_DATA_OFFSET + (padded_options_len / TCP_OPTION_ALIGN) as u8;
        let mut tcp_data = vec![0u8; tcp_header_len + payload.len()];

        let mut tcp_builder = match self.family {
            IpFamily::V4 => TcpBuilder::new(&mut tcp_data, GUEST_IPV4, self.dst_ipv4).unwrap(),
            IpFamily::V6 => TcpBuilder::new_v6(&mut tcp_data, GUEST_IPV6, GATEWAY_IPV6).unwrap(),
        };
        tcp_builder
            .source_port(self.guest_port)
            .dest_port(self.host_port)
            .sequence_num(seq)
            .ack_num(ack)
            .flags(flags)
            .window_size(window)
            .data_offset(data_offset);
        if let Some(opt_buf) = tcp_builder.options_mut() {
            opt_buf[..opt_bytes.len()].copy_from_slice(&opt_bytes);
        }
        tcp_builder.payload(payload).unwrap();
        tcp_builder.build().unwrap();

        let (ethertype, ip_data) = match self.family {
            IpFamily::V4 => {
                let mut buf = vec![0u8; size_of::<Ipv4Header>() + tcp_data.len()];
                let mut b =
                    Ipv4Builder::new(&mut buf, IP_P_TCP, GUEST_IPV4, self.dst_ipv4).unwrap();
                b.ttl(DEFAULT_IP_HOP_LIMIT);
                b.payload(&tcp_data).unwrap();
                b.build().unwrap();
                (ether_type::IPV4, buf)
            }
            IpFamily::V6 => {
                let mut buf = vec![0u8; size_of::<Ipv6Header>() + tcp_data.len()];
                let mut b = Ipv6Builder::new(&mut buf, IP_P_TCP, GUEST_IPV6, GATEWAY_IPV6).unwrap();
                b.hop_limit(DEFAULT_IP_HOP_LIMIT);
                b.payload(&tcp_data).unwrap();
                b.build().unwrap();
                (ether_type::IPV6, buf)
            }
        };

        let mut eth_data = vec![0u8; size_of::<EthernetFrame>() + ip_data.len()];
        let (eth_hdr_slice, eth_payload_slice) = eth_data.split_at_mut(size_of::<EthernetFrame>());
        let eth_frame = EthernetFrame::mut_from_bytes(eth_hdr_slice).unwrap();
        eth_frame.dst_addr = MacAddr { bytes: self.gw_mac };
        eth_frame.src_addr = MacAddr { bytes: GUEST_MAC };
        eth_frame.ethertype = ethertype.into();
        eth_payload_slice.copy_from_slice(&ip_data);
        Bytes::from(eth_data)
    }

    fn parse_tcp_frame(&self, frame: &[u8]) -> Option<TcpReply> {
        let (eth, eth_payload) = EthernetFrame::parse(frame)?;
        let ip_payload = match (self.family, eth.ethertype.get()) {
            (IpFamily::V4, ether_type::IPV4) => {
                let (ip, rest) = Ipv4Header::parse(eth_payload)?;
                if ip.protocol != IP_P_TCP
                    || ip.source_addr != self.dst_ipv4.octets()
                    || ip.dest_addr != GUEST_IPV4.octets()
                {
                    return None;
                }
                rest
            }
            (IpFamily::V6, ether_type::IPV6) => {
                let (ip, rest) = Ipv6Header::parse(eth_payload)?;
                if ip.next_header != IP_P_TCP
                    || ip.source_addr != GATEWAY_IPV6.octets()
                    || ip.dest_addr != GUEST_IPV6.octets()
                {
                    return None;
                }
                rest
            }
            _ => return None,
        };

        let (tcp, payload) = TcpHeader::parse(ip_payload)?;
        if tcp.source_port.get() != self.host_port || tcp.dest_port.get() != self.guest_port {
            return None;
        }
        let wscale_opt = TcpReply::parse_wscale_option(ip_payload, &tcp);
        Some(TcpReply {
            seq: tcp.sequence_num.get(),
            ack: tcp.ack_num.get(),
            flags: tcp.flags() & TRACKED_TCP_FLAGS,
            window: tcp.window_size.get(),
            wscale_opt,
            payload: payload.to_vec(),
        })
    }
}

fn parse_num<T: FromStr>(s: &str, line_no: usize, what: &str) -> Result<T, String>
where
    T::Err: Display,
{
    s.parse::<T>().map_err(|err| format!("line {line_no}: invalid {what} '{s}': {err}"))
}

fn parse_quoted_string(raw: &str, line_no: usize) -> Result<Vec<u8>, String> {
    let inner = raw
        .trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| format!("line {line_no}: expected quoted string '\"...\"'"))?;
    let mut out = Vec::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('r') => out.push(b'\r'),
                Some('n') => out.push(b'\n'),
                Some('t') => out.push(b'\t'),
                Some('\\') => out.push(b'\\'),
                Some('"') => out.push(b'"'),
                Some(other) => {
                    return Err(format!("line {line_no}: unsupported escape '\\{other}'"));
                }
                None => return Err(format!("line {line_no}: trailing backslash in quoted string")),
            },
            '"' => return Err(format!("line {line_no}: unescaped '\"' in quoted string")),
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    Ok(out)
}

async fn read_http_request_line<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    what: &str,
) -> Result<String, String> {
    let fut = async {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if buf.len() >= MAX_HTTP_HEADER_BYTES {
                return Err(format!("{what}: HTTP headers exceeded {MAX_HTTP_HEADER_BYTES} bytes"));
            }
            let n = reader.read(&mut byte).await.map_err(|e| format!("{what} failed: {e}"))?;
            if n == 0 {
                return Err(format!("{what}: unexpected EOF before end of HTTP headers"));
            }
            buf.push(byte[0]);
        }
        let text = String::from_utf8(buf).map_err(|e| format!("{what}: non-UTF-8 headers: {e}"))?;
        text.split_once("\r\n")
            .map(|(first, _)| first.to_string())
            .ok_or_else(|| format!("{what}: missing CRLF in HTTP headers"))
    };
    timeout(IO_TIMEOUT, fut).await.map_err(|err| format!("timeout in {what}: {err}"))?
}

struct ProxyAcceptOutput {
    listener: TcpListener,
    stream: TcpStream,
    early_bytes: usize,
}

struct MockHttpProxy {
    listener: Option<TcpListener>,
    addr: SocketAddr,
    pending_accept: Option<JoinHandle<Result<ProxyAcceptOutput, String>>>,
}

impl Drop for MockHttpProxy {
    fn drop(&mut self) {
        if let Some(handle) = self.pending_accept.take() {
            handle.abort();
        }
    }
}

impl MockHttpProxy {
    async fn bind() -> Result<Self, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| format!("bind mock http proxy: {e}"))?;
        let addr = listener.local_addr().map_err(|e| format!("mock http proxy addr: {e}"))?;
        Ok(Self { listener: Some(listener), addr, pending_accept: None })
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn spawn_accept(&mut self, connect: Option<(SocketAddrV4, usize)>) -> Result<(), String> {
        if self.pending_accept.is_some() {
            return Err("proxy already has an active pending accept".to_string());
        }
        let listener = self
            .listener
            .take()
            .ok_or_else(|| "mock http proxy listener unavailable".to_string())?;
        self.pending_accept = Some(tokio::spawn(async move {
            let (mut stream, _) = io_timeout(listener.accept(), "proxy accept").await?;
            let early_bytes = if let Some((target, early_bytes)) = connect {
                let first_line = read_http_request_line(&mut stream, "proxy CONNECT").await?;
                let want = format!("CONNECT {target} HTTP/1.1");
                if first_line != want {
                    return Err(format!("proxy expected '{want}', got '{first_line}'"));
                }
                let resp = [
                    b"HTTP/1.1 200 Connection Established\r\n\r\n".as_slice(),
                    &deterministic_payload(1, early_bytes),
                ]
                .concat();
                io_timeout(stream.write_all(&resp), "proxy CONNECT response").await?;
                early_bytes
            } else {
                0
            };
            Ok(ProxyAcceptOutput { listener, stream, early_bytes })
        }));
        Ok(())
    }

    async fn accept(&mut self) -> Result<(TcpStream, usize), String> {
        let joined = self
            .pending_accept
            .as_mut()
            .ok_or_else(|| "proxy accept requires a prior proxy allow_* step".to_string())?
            .await;
        self.pending_accept = None;
        let out = joined.map_err(|err| format!("proxy accept task failed: {err}"))??;
        self.listener = Some(out.listener);
        Ok((out.stream, out.early_bytes))
    }

    fn has_pending_accept(&self) -> bool {
        self.pending_accept.is_some()
    }
}

async fn io_timeout<F, T, E>(fut: F, what: &str) -> Result<T, String>
where
    F: Future<Output = Result<T, E>>,
    E: Display,
{
    timeout(IO_TIMEOUT, fut)
        .await
        .map_err(|err| format!("timeout in {what}: {err}"))?
        .map_err(|err| format!("{what} failed: {err}"))
}

fn deterministic_payload(offset: usize, len: usize) -> Vec<u8> {
    (0..len).map(|i| ((offset + i) % 251) as u8).collect()
}

async fn execute_script_on_backend(
    script: &PktScript,
    backend: SlirpBackend,
) -> Result<(), String> {
    let mut current_line = None;
    execute_script_steps(script, backend, &mut current_line).await.map_err(|err| match current_line
    {
        Some(line_no) => format!("line {line_no}: {err}"),
        None => err,
    })
}

async fn execute_script_steps(
    script: &PktScript,
    backend: SlirpBackend,
    current_line: &mut Option<usize>,
) -> Result<(), String> {
    let mut mock_proxy = if script.http_proxy { Some(MockHttpProxy::bind().await?) } else { None };
    let mut driver = match &mock_proxy {
        Some(proxy) => SlirpTestDriver::new_with_http_proxy(backend, proxy.url()).await,
        None => SlirpTestDriver::new(backend, None).await,
    };
    let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;

    let mut next_guest_port: u16 = 40000;
    let mut next_flow_id: u32 = 0;
    let mut active_flow: u32 = 1;
    let mut flows: HashMap<u32, FlowState> = HashMap::new();

    for ScriptStep { line, kind: step } in &script.steps {
        *current_line = Some(*line);
        if !matches!(step, PktStep::SwitchFlow { .. } | PktStep::SelectFlow(_))
            && !flows.contains_key(&active_flow)
        {
            next_flow_id = next_flow_id.max(active_flow);
            flows.insert(
                active_flow,
                FlowState::new(IpFamily::V4, None, next_guest_port, script.guest_isn, gw_mac).await,
            );
        }
        match step {
            PktStep::SwitchFlow { id, family, dst } => {
                let target_id = match *id {
                    Some(id) if flows.contains_key(&id) => {
                        return Err(format!("flow {id} already exists"));
                    }
                    Some(id) => id,
                    None => next_flow_id + 1,
                };
                next_flow_id = next_flow_id.max(target_id);
                next_guest_port += u16::from(!flows.is_empty());
                let mut flow =
                    FlowState::new(*family, *dst, next_guest_port, script.guest_isn, gw_mac).await;
                if *family == IpFamily::V6 {
                    // C libslirp only records guest IPv6 MACs in ndp_input.
                    let ns = build_icmpv6_ns_frame(
                        GUEST_MAC,
                        gw_mac,
                        GUEST_IPV6,
                        GATEWAY_IPV6,
                        GATEWAY_IPV6,
                    );
                    driver
                        .send_packet(ns)
                        .await
                        .map_err(|()| "NDP priming send_packet failed".to_string())?;
                    flow.needs_uplink_barrier = true;
                }
                flows.insert(target_id, flow);
                active_flow = target_id;
            }
            PktStep::SelectFlow(id) => {
                if !flows.contains_key(id) {
                    return Err(format!("flow {id} has not been created"));
                }
                active_flow = *id;
            }
            PktStep::ReuseFlow(seq_offset) => {
                flows.get_mut(&active_flow).expect("active flow").reuse(*seq_offset).await?;
            }
            PktStep::GuestSend(exp) => {
                let flow = flows.get_mut(&active_flow).expect("active flow");
                let ack_abs =
                    exp.ack.map_or(0, |rel| flow.server_isn.unwrap_or(0).wrapping_add(rel));
                let win = exp.window.unwrap_or(DEFAULT_TCP_WINDOW);
                let mss = flow.mss();
                let mut sent = 0usize;
                loop {
                    let chunk = (exp.len - sent).min(mss);
                    let is_first = sent == 0;
                    let is_last = sent + chunk == exp.len;
                    let mut flags = exp.flags & !(TCP_FLAG_SYN | TCP_FLAG_PSH | TCP_FLAG_FIN);
                    flags |= if is_first { exp.flags & TCP_FLAG_SYN } else { 0 };
                    flags |= if is_last { exp.flags & (TCP_FLAG_PSH | TCP_FLAG_FIN) } else { 0 };
                    let seq_abs =
                        flow.guest_isn.wrapping_add(exp.seq_start).wrapping_add(sent as u32);
                    let data = match exp.payload_text.as_deref() {
                        Some(text) => text[sent..sent + chunk].to_vec(),
                        None => deterministic_payload(exp.seq_start as usize + sent, chunk),
                    };
                    let pkt = flow.build_tcp_frame(&TcpFrameArgs {
                        flags,
                        window: win,
                        mss: is_first.then_some(exp.mss).flatten(),
                        wscale: is_first.then_some(exp.wscale).flatten(),
                        seq: seq_abs,
                        ack: ack_abs,
                        payload: &data,
                    });
                    driver.send_packet(pkt).await.map_err(|()| "send_packet failed".to_string())?;
                    sent += chunk;
                    if sent >= exp.len {
                        break;
                    }
                }
                if exp.flags & TCP_FLAG_SYN != 0 && exp.wscale.is_some() {
                    flow.guest_offered_wscale = true;
                }
                flow.sent_any_packet = true;
                flow.needs_uplink_barrier = true;
            }
            PktStep::GuestExpect(exp) => {
                let flow = flows.get_mut(&active_flow).expect("active flow");
                run_guest_expect(&mut driver, flow, exp).await?;
                flow.needs_uplink_barrier = exp.auto_ack;
                flow.sent_any_packet |= exp.auto_ack;
            }
            PktStep::GuestExpectAny(alts) => {
                let flow = flows.get_mut(&active_flow).expect("active flow");
                run_guest_expect_any(&mut driver, flow, alts).await?;
                flow.needs_uplink_barrier = false;
            }
            PktStep::FloodUntilWinShrink { seq_start, max_bytes, ack } => {
                let flow = flows.get_mut(&active_flow).expect("active flow");
                run_flood_until_win_shrink(&mut driver, flow, *seq_start, *max_bytes, *ack).await?;
                flow.needs_uplink_barrier = false;
            }
            PktStep::AdvanceTime(dur) => {
                tokio::time::sleep(*dur).await;
            }
            PktStep::ExpectNone => {
                let flow = flows.get(&active_flow).expect("active flow");
                let pred = |raw: &bytes::Bytes| flow.parse_tcp_frame(raw).is_some();
                match timeout(EXPECT_NONE_WINDOW, driver.recv_matching(pred)).await {
                    Ok(Some(raw)) => {
                        let r = flow.parse_tcp_frame(&raw).unwrap();
                        return Err(format!(
                            "expected no TCP frame, got flags={:#x} seq={} len={}",
                            r.flags,
                            r.seq,
                            r.payload.len()
                        ));
                    }
                    Ok(None) => return Err("downlink closed during expect_none".to_string()),
                    Err(_elapsed) => {}
                }
            }
            PktStep::Host(action) => {
                let flow = flows.get_mut(&active_flow).expect("active flow");
                if matches!(
                    action,
                    HostAction::Send(_)
                        | HostAction::SendAsync(_)
                        | HostAction::Expect(_)
                        | HostAction::Shutdown
                ) && flow.needs_uplink_barrier
                {
                    let _ = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;
                    flow.needs_uplink_barrier = false;
                }
                match action {
                    HostAction::Accept => flow.ensure_accepted().await?,
                    HostAction::Refuse => flow.switch_to_refused()?,
                    HostAction::Stall => flow.switch_to_stalled()?,
                    HostAction::Send(len) => {
                        let data = deterministic_payload(1 + flow.host_bytes_written, *len);
                        let writer = flow.ensure_writer().await?;
                        io_timeout(writer.write_all(&data), "host write_all").await?;
                        flow.host_bytes_written += *len;
                    }
                    HostAction::SendAsync(len) => {
                        let data = deterministic_payload(1 + flow.host_bytes_written, *len);
                        let _ = flow.ensure_writer().await?;
                        let mut writer = flow.writer.take().expect("writer ensured");
                        flow.host_bytes_written += *len;
                        flow.pending_write = Some(tokio::spawn(async move {
                            io_timeout(writer.write_all(&data), "host write_all").await?;
                            Ok(writer)
                        }));
                    }
                    HostAction::Expect(len) => {
                        let expected = deterministic_payload(1 + flow.host_bytes_read, *len);
                        let reader = flow.ensure_reader().await?;
                        let mut buf = vec![0u8; *len];
                        io_timeout(reader.read_exact(&mut buf), "host read_exact").await?;
                        if buf != expected {
                            return Err("host received corrupted payload".to_string());
                        }
                        flow.host_bytes_read += *len;
                    }
                    HostAction::Shutdown => {
                        let writer = flow.ensure_writer().await?;
                        io_timeout(writer.shutdown(), "host shutdown").await?;
                    }
                    HostAction::ExpectEof => {
                        let reader = flow.ensure_reader().await?;
                        let mut buf = [0u8; 64];
                        let n = io_timeout(reader.read(&mut buf), "host expect_eof").await?;
                        if n != 0 {
                            return Err(format!("expected host EOF, read {n} bytes"));
                        }
                    }
                    HostAction::ExpectClose => {
                        // Accept clean EOF or RST error (libslirp closes the socket on TCP RST).
                        let reader = flow.ensure_reader().await?;
                        let mut buf = [0u8; 64];
                        match timeout(IO_TIMEOUT, reader.read(&mut buf)).await {
                            Ok(Ok(0)) => {}
                            Ok(Ok(n)) => {
                                return Err(format!("expected host close, read {n} bytes"));
                            }
                            Ok(Err(err)) if err.kind() == ErrorKind::ConnectionReset => {}
                            Ok(Err(err)) => return Err(format!("host expect_close failed: {err}")),
                            Err(err) => {
                                return Err(format!("timeout waiting for host close: {err}"));
                            }
                        }
                    }
                }
            }
            PktStep::Proxy(action) => {
                let proxy = mock_proxy.as_mut().expect("http_proxy validated at parse");
                let flow = flows.get_mut(&active_flow).expect("active flow");
                match action {
                    ProxyAction::AllowConnect { target, early_bytes } => {
                        proxy.spawn_accept(Some((*target, *early_bytes)))?;
                    }
                    ProxyAction::AllowRaw => proxy.spawn_accept(None)?,
                    ProxyAction::Accept => {
                        if flow.reader.is_some() || flow.writer.is_some() {
                            return Err("proxy accept called on a flow that already has a stream"
                                .to_string());
                        }
                        let (stream, early_bytes) = proxy.accept().await?;
                        let (reader, writer) = stream.into_split();
                        flow.reader = Some(reader);
                        flow.writer = Some(writer);
                        flow.host_bytes_written += early_bytes;
                    }
                    ProxyAction::ExpectLine(expected) => {
                        let reader = flow.reader.as_mut().ok_or_else(|| {
                            "proxy expect_line requires a prior proxy accept".to_string()
                        })?;
                        let got = read_http_request_line(reader, "proxy expect_line").await?;
                        if got != *expected {
                            return Err(format!(
                                "proxy expected request line '{expected}', got '{got}'"
                            ));
                        }
                        flow.needs_uplink_barrier = false;
                    }
                }
            }
        }
    }

    *current_line = None;
    for flow in flows.values_mut() {
        flow.finish_pending_write().await?;
    }
    if mock_proxy.as_ref().is_some_and(MockHttpProxy::has_pending_accept) {
        return Err("script ended with unconsumed proxy allow_* (missing proxy accept)".to_string());
    }

    Ok(())
}

fn verify_reply_headers(
    reply: &TcpReply,
    exp: &TcpExpectation,
    server_isn: Option<u32>,
    guest_isn: u32,
    seq_offset: u32,
    check_psh: bool,
) -> Result<(), String> {
    let flag_mask = if check_psh { TRACKED_TCP_FLAGS } else { TRACKED_TCP_FLAGS & !TCP_FLAG_PSH };
    if (reply.flags & flag_mask) != (exp.flags & flag_mask) {
        return Err(format!(
            "expected flags {:#x}, got flags={:#x}",
            exp.flags & flag_mask,
            reply.flags & flag_mask
        ));
    }
    if server_isn.is_some() || (exp.flags & TCP_FLAG_SYN == 0) {
        let want_seq = server_isn.unwrap_or(0).wrapping_add(exp.seq_start).wrapping_add(seq_offset);
        if reply.seq != want_seq {
            return Err(format!("expected seq {want_seq}, got {}", reply.seq));
        }
    }
    if let Some(expected_ack) = exp.ack {
        let want_ack = guest_isn.wrapping_add(expected_ack);
        if reply.ack != want_ack {
            return Err(format!("expected ack {want_ack}, got {}", reply.ack));
        }
    }
    if let Some(want_win) = exp.window
        && reply.window != want_win
    {
        return Err(format!("expected window {want_win}, got {}", reply.window));
    }
    match exp.wscale_check {
        Some(WscaleCheck::Require) if reply.wscale_opt != WscaleOption::Valid => {
            return Err("expected valid TCP window scale option on wscale handshake".to_string());
        }
        Some(WscaleCheck::Forbid) if reply.wscale_opt != WscaleOption::Absent => {
            return Err("unexpected TCP window scale option on non-wscale handshake".to_string());
        }
        _ => {}
    }
    Ok(())
}

async fn poll_for_win_shrink(
    driver: &mut SlirpTestDriver,
    flow: &FlowState,
    deadline: Instant,
    target_win: u16,
    stop_ack: Option<u32>,
    last_win: &mut u16,
) -> Result<bool, String> {
    while let Ok(res) =
        timeout_at(deadline, driver.recv_matching(|f| flow.parse_tcp_frame(f).is_some())).await
    {
        let raw = res.ok_or_else(|| "downlink closed during flood".to_string())?;
        let reply = flow.parse_tcp_frame(&raw).unwrap();
        if (reply.flags & !TCP_FLAG_PSH) != TCP_FLAG_ACK || !reply.payload.is_empty() {
            return Err(format!(
                "unexpected flood frame: flags={:#x} len={}",
                reply.flags,
                reply.payload.len()
            ));
        }
        *last_win = reply.window;
        if reply.window < target_win {
            return Ok(true);
        }
        if stop_ack == Some(reply.ack) {
            break;
        }
    }
    Ok(false)
}

async fn run_flood_until_win_shrink(
    driver: &mut SlirpTestDriver,
    flow: &mut FlowState,
    seq_start: u32,
    max_bytes: usize,
    rel_ack: u32,
) -> Result<(), String> {
    if flow.server_wscale_negotiated {
        return Err("flood_until_win_shrink is not supported on window-scaled flows".to_string());
    }
    let server_isn = flow.server_isn.ok_or("flood requires established server_isn")?;
    let init_win = flow.server_init_win.ok_or("flood requires SYN-ACK window")?;
    // Require a >50% window drop so 1-MSS jitter cannot mask missing backpressure.
    let target_win = init_win / 2;
    let ack_abs = server_isn.wrapping_add(rel_ack);
    let mss = flow.mss();

    let mut sent = 0usize;
    let mut last_win = init_win;
    while sent < max_bytes {
        for _ in 0..FLOOD_BATCH_SEGMENTS {
            if sent >= max_bytes {
                break;
            }
            let chunk = (max_bytes - sent).min(mss);
            let seq_abs = flow.guest_isn.wrapping_add(seq_start).wrapping_add(sent as u32);
            let data = deterministic_payload(seq_start as usize + sent, chunk);
            let pkt = flow.build_tcp_frame(&TcpFrameArgs {
                flags: TCP_FLAG_ACK | TCP_FLAG_PSH,
                window: DEFAULT_TCP_WINDOW,
                seq: seq_abs,
                ack: ack_abs,
                payload: &data,
                ..TcpFrameArgs::default()
            });
            driver.send_packet(pkt).await.map_err(|()| "flood send_packet failed".to_string())?;
            sent += chunk;
        }
        flow.sent_any_packet = true;

        let batch_end_ack = flow.guest_isn.wrapping_add(seq_start).wrapping_add(sent as u32);
        let dl = Instant::now() + FLOOD_ACK_POLL;
        if poll_for_win_shrink(driver, flow, dl, target_win, Some(batch_end_ack), &mut last_win)
            .await?
        {
            return Ok(());
        }
    }

    let dl = Instant::now() + FLOOD_FINAL_DRAIN;
    if poll_for_win_shrink(driver, flow, dl, target_win, None, &mut last_win).await? {
        return Ok(());
    }

    Err(format!(
        "peer receive window never shrank below {target_win} after {sent} bytes (last={last_win})"
    ))
}

async fn run_guest_expect(
    driver: &mut SlirpTestDriver,
    flow: &mut FlowState,
    exp: &TcpExpectation,
) -> Result<(), String> {
    let deadline = Instant::now() + exp.timeout.unwrap_or(IO_TIMEOUT);

    if exp.len > 0 {
        let mut received = Vec::with_capacity(exp.len);
        while received.len() < exp.len {
            let raw =
                timeout_at(deadline, driver.recv_matching(|f| flow.parse_tcp_frame(f).is_some()))
                    .await
                    .map_err(|err| {
                        format!(
                            "timeout waiting for TCP data ({}/{} bytes): {err}",
                            received.len(),
                            exp.len
                        )
                    })?
                    .ok_or_else(|| "downlink closed".to_string())?;
            let reply = flow.parse_tcp_frame(&raw).unwrap();
            if reply.flags == TCP_FLAG_ACK && reply.payload.is_empty() {
                continue;
            }
            // PSH is advisory across backends (c-slirp sets TH_PUSH; native slirp omits it).
            verify_reply_headers(
                &reply,
                exp,
                flow.server_isn,
                flow.guest_isn,
                received.len() as u32,
                false,
            )?;
            let need = exp.len - received.len();
            if reply.payload.len() > need {
                return Err(format!(
                    "guest received {} excess bytes beyond expected {} bytes",
                    reply.payload.len() - need,
                    exp.len
                ));
            }
            received.extend_from_slice(&reply.payload);
            if exp.auto_ack {
                let ack_abs = flow
                    .server_isn
                    .unwrap_or(0)
                    .wrapping_add(exp.seq_start)
                    .wrapping_add(received.len() as u32);
                let seq_abs = flow.guest_isn.wrapping_add(exp.ack.expect("auto_ack validated"));
                let ack_pkt = flow.build_tcp_frame(&TcpFrameArgs {
                    flags: TCP_FLAG_ACK,
                    window: DEFAULT_TCP_WINDOW,
                    seq: seq_abs,
                    ack: ack_abs,
                    ..TcpFrameArgs::default()
                });
                driver
                    .send_packet(ack_pkt)
                    .await
                    .map_err(|()| "auto_ack send_packet failed".to_string())?;
            }
        }
        let expected = deterministic_payload(exp.seq_start as usize, exp.len);
        if received != expected {
            return Err(format!(
                "guest received {} bytes, payload mismatch vs expected {} bytes",
                received.len(),
                exp.len
            ));
        }
        return Ok(());
    }

    let want_syn = exp.flags & TCP_FLAG_SYN != 0;
    let want_fin = exp.flags & TCP_FLAG_FIN != 0;

    loop {
        let raw = timeout_at(deadline, driver.recv_matching(|f| flow.parse_tcp_frame(f).is_some()))
            .await
            .map_err(|err| format!("timeout waiting for TCP flags {:#x}: {err}", exp.flags))?
            .ok_or_else(|| "downlink closed".to_string())?;
        let reply = flow.parse_tcp_frame(&raw).unwrap();

        if want_fin && reply.flags == TCP_FLAG_ACK && reply.payload.is_empty() {
            // Allow an intermediate pure ACK before the peer's FIN.
            continue;
        }
        if !reply.payload.is_empty() {
            return Err(format!("expected 0 payload bytes, got {} bytes", reply.payload.len()));
        }

        let isn_before = flow.server_isn;
        verify_reply_headers(&reply, exp, isn_before, flow.guest_isn, 0, true)?;
        if want_syn && flow.server_isn.is_none() {
            flow.server_isn = Some(reply.seq);
            flow.server_init_win = Some(reply.window);
            flow.server_wscale_negotiated =
                flow.guest_offered_wscale && reply.wscale_opt == WscaleOption::Valid;
        }
        return Ok(());
    }
}

async fn run_guest_expect_any(
    driver: &mut SlirpTestDriver,
    flow: &FlowState,
    alts: &[TcpExpectation],
) -> Result<(), String> {
    let raw = timeout(IO_TIMEOUT, driver.recv_matching(|f| flow.parse_tcp_frame(f).is_some()))
        .await
        .map_err(|err| format!("timeout waiting for alternative TCP frame: {err}"))?
        .ok_or_else(|| "downlink closed".to_string())?;
    let reply = flow.parse_tcp_frame(&raw).unwrap();
    if !reply.payload.is_empty() {
        return Err(format!("expected 0 payload bytes, got {} bytes", reply.payload.len()));
    }
    if alts.iter().any(|exp| {
        verify_reply_headers(&reply, exp, flow.server_isn, flow.guest_isn, 0, true).is_ok()
    }) {
        return Ok(());
    }
    Err(format!(
        "frame flags={:#x} seq={} ack={} matched none of {} alternatives",
        reply.flags,
        reply.seq,
        reply.ack,
        alts.len()
    ))
}

impl PktScriptMeta {
    async fn run_backends<F, Fut>(&self, mut run_one: F)
    where
        F: FnMut(SlirpBackend) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let current_os = std::env::consts::OS.parse::<HostOs>().ok();
        for &backend in &self.backends {
            let slirp_backend = match backend {
                PktBackend::TapTun => {
                    assert!(
                        std::env::var_os(TAP_IFACE_ENV).is_none(),
                        "{TAP_IFACE_ENV} is set for '{}', but tap-tun wiring is deferred to a follow-up CL",
                        self.name
                    );
                    continue;
                }
                PktBackend::CSlirp => {
                    if cfg!(feature = "cuttlefish") {
                        continue;
                    }
                    SlirpBackend::CFfi
                }
                PktBackend::Slirp => SlirpBackend::Native,
            };

            if current_os.is_some_and(|os| self.skip_os.contains(&(backend, os))) {
                let reason = self.skip_os_reason.as_deref().expect("skip_os_reason validated");
                eprintln!(
                    "skipping '{}' on {backend:?} (skip_os matches {}: {reason})",
                    self.name,
                    std::env::consts::OS
                );
                continue;
            }

            let outcome = run_one(slirp_backend).await;
            match (outcome, self.xfail.contains(&backend)) {
                (Ok(()), false) => {}
                (Ok(()), true) => {
                    panic!("XPASS: '{}' passed on {backend:?}; remove xfail", self.name)
                }
                (Err(err), true) => {
                    let r = self.xfail_reason.as_deref().expect("xfail_reason validated");
                    assert!(err.contains(r), "'{}' on {backend:?}: '{err}' != '{r}'", self.name);
                }
                (Err(err), false) => panic!("'{}' failed on {backend:?}: {err}", self.name),
            }
        }
    }
}

async fn run_pkt(src: &str) {
    let script = PktScript::parse(src).expect("Failed to parse .pkt script");
    script
        .meta
        .run_backends(|slirp_backend| execute_script_on_backend(&script, slirp_backend))
        .await;
}

#[tokio::test]
async fn pkt_01_tcp_handshake_v4_v6() {
    run_pkt(include_str!("pkt/01_tcp_handshake_v4_v6.pkt")).await;
}

#[tokio::test]
async fn pkt_02_tcp_connect_refused_rst() {
    run_pkt(include_str!("pkt/02_tcp_connect_refused_rst.pkt")).await;
}

#[tokio::test]
async fn pkt_03a_tcp_early_data_post_synack() {
    run_pkt(include_str!("pkt/03a_tcp_early_data_post_synack.pkt")).await;
}

#[tokio::test]
async fn pkt_03b_tcp_early_data_with_fin() {
    run_pkt(include_str!("pkt/03b_tcp_early_data_with_fin.pkt")).await;
}

#[tokio::test]
async fn pkt_04_tcp_seq_ack_bounds_and_wrap() {
    run_pkt(include_str!("pkt/04_tcp_seq_ack_bounds_and_wrap.pkt")).await;
}

#[tokio::test]
async fn pkt_05_tcp_ooo_reassembly() {
    run_pkt(include_str!("pkt/05_tcp_ooo_reassembly.pkt")).await;
}

#[tokio::test]
async fn pkt_06_tcp_zero_window_reopen() {
    run_pkt(include_str!("pkt/06_tcp_zero_window_reopen.pkt")).await;
}

#[tokio::test]
async fn pkt_07_tcp_hol_backpressure() {
    run_pkt(include_str!("pkt/07_tcp_hol_backpressure.pkt")).await;
}

#[tokio::test]
async fn pkt_08_tcp_window_scaling_bulk() {
    run_pkt(include_str!("pkt/08_tcp_window_scaling_bulk.pkt")).await;
}

#[tokio::test]
async fn pkt_09_tcp_guest_half_close() {
    run_pkt(include_str!("pkt/09_tcp_guest_half_close.pkt")).await;
}

#[tokio::test]
async fn pkt_10_tcp_host_half_close() {
    run_pkt(include_str!("pkt/10_tcp_host_half_close.pkt")).await;
}

#[tokio::test]
async fn pkt_11_tcp_simultaneous_close() {
    run_pkt(include_str!("pkt/11_tcp_simultaneous_close.pkt")).await;
}

#[tokio::test]
async fn pkt_12_tcp_rst_seq_validation() {
    run_pkt(include_str!("pkt/12_tcp_rst_seq_validation.pkt")).await;
}

#[tokio::test]
async fn pkt_13a_tcp_time_wait_reuse() {
    run_pkt(include_str!("pkt/13a_tcp_time_wait_reuse.pkt")).await;
}

#[tokio::test]
async fn pkt_13b_tcp_rto_retransmit() {
    run_pkt(include_str!("pkt/13b_tcp_rto_retransmit.pkt")).await;
}

#[tokio::test]
async fn pkt_16_http_proxy_connect_and_port80() {
    run_pkt(include_str!("pkt/16_http_proxy_connect_and_port80.pkt")).await;
}

#[test]
fn pkt_parser_parses_headers_and_steps() {
    let src = "\
name: sample_test
# comment inside header block
bug: b/123
backends: tap-tun, c-slirp, slirp
xfail: slirp
xfail_reason: expected flags 0x14
guest_isn: 4294967200

< S 0:0(0) win 4096 <mss 1460>
> S. 0:0(0) ack 1
+50ms
expect_none
host send 64
host expect_close
> . 6:6(0) ack 2 | F. 5:5(0) ack 2
";
    let script = PktScript::parse(src).expect("valid script should parse");
    assert_eq!(script.meta.name, "sample_test");
    assert_eq!(
        script.meta.backends,
        vec![PktBackend::TapTun, PktBackend::CSlirp, PktBackend::Slirp]
    );
    assert_eq!(script.meta.xfail, vec![PktBackend::Slirp]);
    assert_eq!(script.meta.xfail_reason.as_deref(), Some("expected flags 0x14"));
    assert_eq!(script.guest_isn, 4_294_967_200);
    let tcp = |flags, ack, window, mss| TcpExpectation {
        flags,
        ack,
        window,
        mss,
        ..TcpExpectation::default()
    };
    let lines: Vec<usize> = script.steps.iter().map(|s| s.line).collect();
    assert_eq!(lines, vec![9, 10, 11, 12, 13, 14, 15]);
    assert_eq!(
        script.step_kinds(),
        vec![
            PktStep::GuestSend(tcp(TCP_FLAG_SYN, None, Some(4096), Some(1460))),
            PktStep::GuestExpect(tcp(TCP_FLAG_SYN | TCP_FLAG_ACK, Some(1), None, None)),
            PktStep::AdvanceTime(Duration::from_millis(50)),
            PktStep::ExpectNone,
            PktStep::Host(HostAction::Send(64)),
            PktStep::Host(HostAction::ExpectClose),
            PktStep::GuestExpectAny(vec![
                TcpExpectation {
                    flags: TCP_FLAG_ACK,
                    seq_start: 6,
                    ack: Some(2),
                    ..TcpExpectation::default()
                },
                TcpExpectation {
                    flags: TCP_FLAG_FIN | TCP_FLAG_ACK,
                    seq_start: 5,
                    ack: Some(2),
                    ..TcpExpectation::default()
                },
            ]),
        ]
    );
}

#[test]
fn pkt_parser_parses_flow_control_and_reuse_steps() {
    use PktStep::{
        FloodUntilWinShrink, GuestExpect, GuestSend, Host, ReuseFlow, SelectFlow, SwitchFlow,
    };
    let src = "name: flow_ctrl\nbackends: slirp\n\n\
flow 1 ipv4\nhost stall\n< S 0:0(0) win 4096 <mss 1460, wscale 4>\n\
> S. 0:0(0) ack 1 <wscale>\n> S. 0:0(0) ack 1 <no_wscale>\n\
flood_until_win_shrink 1 1048576 ack 5\nflow 2 ipv4\nflow 1\nflow reuse 10000\n\
host send_async 73728\n> P. 5:69(64) ack 1 auto_ack timeout 5s\n";
    let script = PktScript::parse(src).expect("valid script should parse");
    let syn_ack = |c| TcpExpectation {
        flags: TCP_FLAG_SYN | TCP_FLAG_ACK,
        ack: Some(1),
        wscale_check: Some(c),
        ..TcpExpectation::default()
    };
    assert_eq!(
        script.step_kinds(),
        vec![
            SwitchFlow { id: Some(1), family: IpFamily::V4, dst: None },
            Host(HostAction::Stall),
            GuestSend(TcpExpectation {
                flags: TCP_FLAG_SYN,
                window: Some(4096),
                mss: Some(1460),
                wscale: Some(4),
                ..TcpExpectation::default()
            }),
            GuestExpect(syn_ack(WscaleCheck::Require)),
            GuestExpect(syn_ack(WscaleCheck::Forbid)),
            FloodUntilWinShrink { seq_start: 1, max_bytes: 1_048_576, ack: 5 },
            SwitchFlow { id: Some(2), family: IpFamily::V4, dst: None },
            SelectFlow(1),
            ReuseFlow(10_000),
            Host(HostAction::SendAsync(73_728)),
            GuestExpect(TcpExpectation {
                flags: TCP_FLAG_PSH | TCP_FLAG_ACK,
                seq_start: 5,
                len: 64,
                ack: Some(1),
                auto_ack: true,
                timeout: Some(Duration::from_secs(5)),
                ..TcpExpectation::default()
            }),
        ]
    );
}

#[test]
fn pkt_parser_rejects_invalid_inputs() {
    let expect_err = |src: &str, needle: &str| {
        let err = PktScript::parse(src).unwrap_err();
        assert!(err.contains(needle), "expected '{needle}' in '{err}'");
    };
    let expect_step = |step: &str, needle: &str| {
        expect_err(&format!("name: x\nbackends: slirp\n\n{step}\n"), needle);
    };
    expect_err("backends: slirp\n\n< S 0:0(0)\n", "missing 'name:'");
    expect_err("name:\nbackends: slirp\n\n< S 0:0(0)\n", "empty 'name:'");
    expect_err("name: x\nname: y\nbackends: slirp\n\n< S 0:0(0)\n", "duplicate 'name:'");
    expect_err(
        "name: x\nbackends: slirp\nbackends: c-slirp\n\n< S 0:0(0)\n",
        "duplicate 'backends:'",
    );
    expect_err("name: x\nbackends: ,\n\n< S 0:0(0)\n", "empty 'backends:'");
    expect_err("name: x\nbackends: slirp\nxfail: ,\n\n< S 0:0(0)\n", "empty 'xfail:'");
    expect_err("name: x\nbackends: slirp\nskip_os: ,\n\n< S 0:0(0)\n", "empty 'skip_os:'");
    expect_err(
        "name: x\nbackends: slirp\nskip_os: slirp:bsd\n\n< S 0:0(0)\n",
        "unsupported skip_os",
    );
    expect_err("name: x\nbackends: slirp\nskip_os: slirp\n\n< S 0:0(0)\n", "must be 'backend:os'");
    expect_err("name: x\nbackends: slirp\nskip_os: slirp:linux\n\n< S 0:0(0)\n", "skip_os_reason");
    expect_err(
        "name: x\nbackends: slirp\nskip_os: c-slirp:linux\nskip_os_reason: unsupported\n\n< S 0:0(0)\n",
        "not listed in 'backends:'",
    );
    expect_err("name: x\nbackends: slirp\n\n# no executable steps\n", "no steps");
    expect_err("name: x\nbackends: slirp\nhostfwd: a\n\n< S 0:0(0)\n", "not implemented");
    expect_err("name: x\nbackends: slirp\nxfail: slirp\n\n< S 0:0(0)\n", "xfail_reason");
    expect_err("name: x\nbackends: slirp\nguest_isn: abc\n\n< S 0:0(0)\n", "invalid guest_isn");
    expect_err("name: x\nbackends: slirp\nhttp_proxy: maybe\n\n< S 0:0(0)\n", "invalid http_proxy");
    expect_err(
        "name: x\nbackends: slirp\nhttp_proxy: true\nhttp_proxy: false\n\n< S 0:0(0)\n",
        "duplicate 'http_proxy:'",
    );
    expect_err("name: x\nbackends: slirp\n\nproxy allow_raw\n", "require 'http_proxy: true'");
    expect_err(
        "name: x\nbackends: slirp\n\nflow 1 ipv4 198.51.100.1:443\n",
        "require 'http_proxy: true'",
    );
    expect_err(
        "name: x\nbackends: slirp\nguest_isn: 1\nguest_isn: 2\n\n< S 0:0(0)\n",
        "duplicate 'guest_isn:'",
    );
    for (step, needle) in [
        ("< P. 1:999(4096)", "does not match length"),
        ("< S 0:0(0) <mss 1460", "missing closing '>'"),
        ("> S. 0:0(0) <mss 1460>", "not supported on '>'"),
        ("< S 0:0(0) <wscale 15>", "exceeds RFC 7323 max"),
        ("< S 0:0(0) <wscale>", "only valid on '>'"),
        ("< S 0:0(0) <no_wscale>", "only valid on '>'"),
        ("< P. 1:5(4) ack 1 auto_ack", "only valid on '>'"),
        ("< S 0:0(0) timeout 1s", "only valid on '>'"),
        ("> S. 0:0(0) ack 1 <wscale, no_wscale>", "cannot combine"),
        ("> . 1:1(0) ack 1 auto_ack", "non-zero payload"),
        ("> P. 1:5(4) auto_ack", "explicit ack"),
        ("> P. 1:5(4) ack 1 win 4096 auto_ack", "no win"),
        ("flood_until_win_shrink 1 0 ack 5", "max_bytes must be non-zero"),
        ("flood_until_win_shrink 1 1024", "expected 'flood_until_win_shrink"),
        ("flow reuse 0", "reuse offset must be non-zero"),
        ("flow 0 ipv4", "flow id must be >= 1"),
        ("> . 1:5(4) ack 1 | F. 1:1(0) ack 1", "only support zero-length"),
    ] {
        expect_step(step, needle);
    }
    for (step, needle) in [
        ("flow 1 ipv6 [::1]:443", "only supports ipv4"),
        ("flow 1 ipv4 198.51.100.1:0", "flow destination port must be non-zero"),
        ("proxy allow_connect 198.51.100.1:0", "proxy target port must be non-zero"),
        ("< P. 1:5(4) ack 1 text \"abc\"", "does not match seq len"),
        ("> P. 1:4(3) ack 1 text \"abc\"", "only valid on '<'"),
        ("< P. 1:3(2) ack 1 text \"\\x\"", "unsupported escape"),
    ] {
        expect_err(&format!("name: x\nbackends: slirp\nhttp_proxy: true\n\n{step}\n"), needle);
    }
}

#[test]
fn pkt_parse_wscale_option_validates_framing_and_shift() {
    use option_kind::{EOL, MSS, NOP, WS};
    let check = |opts: &[u8]| {
        let padded = opts.len().div_ceil(TCP_OPTION_ALIGN) * TCP_OPTION_ALIGN;
        let mut buf = vec![0u8; size_of::<TcpHeader>() + padded];
        buf[12] = (TCP_MIN_DATA_OFFSET + (padded / TCP_OPTION_ALIGN) as u8) << 4;
        buf[size_of::<TcpHeader>()..size_of::<TcpHeader>() + opts.len()].copy_from_slice(opts);
        let (tcp, _) = TcpHeader::parse(&buf).unwrap();
        TcpReply::parse_wscale_option(&buf, &tcp)
    };
    let cases: &[(&[u8], WscaleOption)] = &[
        (&[NOP, MSS, 4, 0x05, 0xb4, WS, 3, 0], WscaleOption::Valid),
        (&[NOP, MSS, 4, 0x05, 0xb4, WS, 3, 14], WscaleOption::Valid),
        (&[MSS, 4, 0x05, 0xb4], WscaleOption::Absent),
        (&[EOL, WS, 3, 4], WscaleOption::Absent),
        (&[WS, 4, 4, 0], WscaleOption::Malformed),
        (&[NOP, NOP, WS, 3], WscaleOption::Malformed),
        (&[WS, 3, 15], WscaleOption::Malformed),
        (&[MSS, 1, 0, 0], WscaleOption::Malformed),
        (&[MSS, 20, 0, 0], WscaleOption::Malformed),
    ];
    for &(opts, want) in cases {
        assert_eq!(check(opts), want, "opts={opts:?}");
    }
}

#[test]
fn pkt_parser_parses_http_proxy_steps() {
    let dst: SocketAddrV4 = "198.51.100.1:443".parse().unwrap();
    let src = "name: proxy_test\nbackends: slirp\nhttp_proxy: true\n\n\
flow 1 ipv4 198.51.100.1:443\n\
proxy allow_connect 198.51.100.1:443\n\
proxy allow_connect 198.51.100.1:443 early 16\n\
proxy accept\nproxy allow_raw\n\
< P. 1:11(10) ack 1 text \"GET /#1\\r\\n\\n\" # trailing comment\n\
proxy expect_line \"GET http://example.test/#1 HTTP/1.1\"\n";
    let script = PktScript::parse(src).expect("valid proxy script should parse");
    assert!(script.http_proxy);
    assert_eq!(
        script.step_kinds(),
        vec![
            PktStep::SwitchFlow { id: Some(1), family: IpFamily::V4, dst: Some(dst) },
            PktStep::Proxy(ProxyAction::AllowConnect { target: dst, early_bytes: 0 }),
            PktStep::Proxy(ProxyAction::AllowConnect { target: dst, early_bytes: 16 }),
            PktStep::Proxy(ProxyAction::Accept),
            PktStep::Proxy(ProxyAction::AllowRaw),
            PktStep::GuestSend(TcpExpectation {
                flags: TCP_FLAG_PSH | TCP_FLAG_ACK,
                seq_start: 1,
                len: 10,
                ack: Some(1),
                payload_text: Some(b"GET /#1\r\n\n".to_vec()),
                ..TcpExpectation::default()
            }),
            PktStep::Proxy(ProxyAction::ExpectLine(
                "GET http://example.test/#1 HTTP/1.1".to_string()
            )),
        ]
    );
}

#[test]
fn pkt_parser_accumulates_skip_os_headers() {
    let src = "\
name: skip_demo
backends: c-slirp, slirp
skip_os: c-slirp:macos, slirp:windows
skip_os: c-slirp:linux
skip_os_reason: host lacks UDP ICMP error reporting

< S 0:0(0)
";
    let script = PktScript::parse(src).expect("valid script should parse");
    assert_eq!(
        script.meta.skip_os,
        vec![
            (PktBackend::CSlirp, HostOs::MacOs),
            (PktBackend::Slirp, HostOs::Windows),
            (PktBackend::CSlirp, HostOs::Linux),
        ]
    );
    assert_eq!(script.meta.skip_os_reason.as_deref(), Some("host lacks UDP ICMP error reporting"));
}

#[test]
fn pkt_strip_line_comment_preserves_quoted_hashes() {
    for (raw, want) in [
        ("< S 0:0(0) # trailing", "< S 0:0(0)"),
        (
            r#"< udp 40000 -> p1 "hi # not comment" # trailing"#,
            r#"< udp 40000 -> p1 "hi # not comment""#,
        ),
        (
            r#"< udp 40000 -> p1 "escaped \" # still quoted" # end"#,
            r#"< udp 40000 -> p1 "escaped \" # still quoted""#,
        ),
        (r#"< udp 40000 -> p1 "slash \\" # end"#, r#"< udp 40000 -> p1 "slash \\""#),
    ] {
        let src = format!("name: comment_demo\nbackends: slirp\n\n{raw}\n");
        let (_, steps) =
            PktScriptMeta::parse_script(&src, |_, _, _| Ok(false), |line, _| Ok(line.to_string()))
                .expect("valid script should parse");
        let [step] = steps.as_slice() else {
            panic!("raw={raw:?}: expected 1 step, got {steps:?}");
        };
        assert_eq!(step.kind, want, "raw={raw:?}");
    }
}

#[tokio::test]
async fn pkt_run_backends_respects_skip_os() {
    async fn ran_backends(backends: &str, skip_os: &str) -> Vec<SlirpBackend> {
        let src = format!(
            "name: skip_demo\nbackends: {backends}\nskip_os: {skip_os}\nskip_os_reason: test skip\n\n< S 0:0(0)\n"
        );
        let script = PktScript::parse(&src).expect("valid script");
        let mut ran = Vec::new();
        script
            .meta
            .run_backends(|backend| {
                ran.push(backend);
                async { Ok(()) }
            })
            .await;
        ran
    }

    let current = std::env::consts::OS;
    let other = if current == "linux" { "macos" } else { "linux" };
    assert!(
        ran_backends("slirp", &format!("slirp:{current}")).await.is_empty(),
        "matching OS should skip slirp"
    );
    assert_eq!(ran_backends("slirp", &format!("slirp:{other}")).await, vec![SlirpBackend::Native]);
    assert_eq!(
        ran_backends("c-slirp, slirp", &format!("c-slirp:{current}")).await,
        vec![SlirpBackend::Native]
    );
}
