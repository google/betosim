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
    io::ErrorKind,
    mem::size_of,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    EthernetFrame, IP_P_TCP, Ipv4Builder, Ipv4Header, Ipv6Builder, Ipv6Header, MacAddr,
    PacketBuilder, TCP_FLAG_ACK, TCP_FLAG_FIN, TCP_FLAG_PSH, TCP_FLAG_RST, TCP_FLAG_SYN,
    TcpBuilder, TcpHeader, TcpOptionMss, build_icmpv6_ns_frame, ether_type, option_kind,
};
use netsim_testing::ReservedClosedPort;
use slirp_actor::SlirpBackend;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout, timeout_at},
};
use zerocopy::{FromBytes, IntoBytes};

use super::test_driver::SlirpTestDriver;

const GUEST_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x00, 0x00];
const GUEST_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const GATEWAY_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const GUEST_IPV6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 1);
const GATEWAY_IPV6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2);
const GUEST_ISN: u32 = 1000;
const DEFAULT_TCP_WINDOW: u16 = 65535;
const DEFAULT_TTL: u8 = 64;
const TCP_MIN_DATA_OFFSET: u8 = 5;
const TCP_OPTION_ALIGN: usize = 4;
const DEFAULT_MSS_V4: usize = 1460;
const DEFAULT_MSS_V6: usize = 1440;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const EXPECT_NONE_WINDOW: Duration = Duration::from_millis(80);
const TAP_IFACE_ENV: &str = "NETSIM_PKT_TAP_IFACE";
const TRACKED_TCP_FLAGS: u16 =
    TCP_FLAG_SYN | TCP_FLAG_ACK | TCP_FLAG_FIN | TCP_FLAG_RST | TCP_FLAG_PSH;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PktBackend {
    TapTun,
    CSlirp,
    Slirp,
}

impl PktBackend {
    fn parse(token: &str) -> Result<Self, String> {
        match token.trim() {
            "tap-tun" => Ok(Self::TapTun),
            "c-slirp" => Ok(Self::CSlirp),
            "slirp" => Ok(Self::Slirp),
            other => Err(format!("unknown backend '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IpFamily {
    V4,
    V6,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TcpExpectation {
    flags: u16,
    seq_start: u32,
    len: usize,
    ack: Option<u32>,
    window: Option<u16>,
    mss: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostAction {
    Accept,
    Refuse,
    Send(usize),
    Expect(usize),
    Shutdown,
    ExpectEof,
    ExpectClose,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PktStep {
    SwitchFlow(IpFamily),
    GuestSend(TcpExpectation),
    GuestExpect(TcpExpectation),
    GuestExpectAny(Vec<TcpExpectation>),
    AdvanceTime(Duration),
    ExpectNone,
    Host(HostAction),
}

#[derive(Debug, Clone)]
struct PktScript {
    name: String,
    backends: Vec<PktBackend>,
    xfail: Vec<PktBackend>,
    xfail_reason: Option<String>,
    guest_isn: u32,
    steps: Vec<PktStep>,
}

fn parse_backend_list(val: &str) -> Result<Vec<PktBackend>, String> {
    val.split(',').filter(|s| !s.trim().is_empty()).map(PktBackend::parse).collect()
}

fn non_empty(val: &str, line_no: usize, key: &str) -> Result<String, String> {
    if val.is_empty() {
        Err(format!("line {line_no}: empty '{key}:' header"))
    } else {
        Ok(val.to_string())
    }
}

impl PktScript {
    fn parse(src: &str) -> Result<Self, String> {
        let (mut name, mut backends, mut xfail, mut xfail_reason) =
            (None, Vec::new(), Vec::new(), None);
        let mut guest_isn = GUEST_ISN;
        let mut steps = Vec::new();
        let mut in_body = false;

        for (line_idx, raw_line) in src.lines().enumerate() {
            let line_no = line_idx + 1;
            if !in_body && raw_line.trim().is_empty() {
                in_body = name.is_some() || !backends.is_empty();
                continue;
            }
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if in_body {
                steps.push(Self::parse_step(line, line_no)?);
            } else {
                let (key, val) = line
                    .split_once(':')
                    .ok_or_else(|| format!("line {line_no}: expected 'key: value'"))?;
                let (key, val) = (key.trim(), val.trim());
                match key {
                    "name" => name = Some(non_empty(val, line_no, "name")?),
                    "bug" => {}
                    "hostfwd" | "guestfwd" | "http_proxy" | "ipv6" => {
                        return Err(format!(
                            "line {line_no}: header '{key}' is not implemented yet"
                        ));
                    }
                    "backends" => backends = parse_backend_list(val)?,
                    "xfail" => xfail = parse_backend_list(val)?,
                    "xfail_reason" => xfail_reason = Some(non_empty(val, line_no, "xfail_reason")?),
                    "guest_isn" => guest_isn = parse_num(val, line_no, "guest_isn")?,
                    other => return Err(format!("line {line_no}: unknown header '{other}'")),
                }
            }
        }

        let name = name.ok_or_else(|| "missing 'name:' header".to_string())?;
        if backends.is_empty() {
            return Err("missing 'backends:' header".to_string());
        }
        if !xfail.is_empty() && xfail_reason.is_none() {
            return Err("missing 'xfail_reason:' header for xfail script".to_string());
        }
        Ok(Self { name, backends, xfail, xfail_reason, guest_isn, steps })
    }

    fn parse_step(line: &str, line_no: usize) -> Result<PktStep, String> {
        if let Some(rest) = line.strip_prefix('<') {
            return Ok(PktStep::GuestSend(Self::parse_tcp_expr(rest.trim(), line_no)?));
        }
        if let Some(rest) = line.strip_prefix('>') {
            if rest.contains('|') {
                let alts = rest
                    .split('|')
                    .map(|part| {
                        let exp = Self::parse_tcp_expr(part.trim(), line_no)?;
                        if exp.mss.is_some() || exp.len > 0 || (exp.flags & TCP_FLAG_SYN != 0) {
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
            if exp.mss.is_some() {
                return Err(format!("line {line_no}: <mss> is not supported on '>' expectations"));
            }
            return Ok(PktStep::GuestExpect(exp));
        }
        if let Some(rest) = line.strip_prefix('+') {
            return Ok(PktStep::AdvanceTime(Self::parse_duration(rest.trim(), line_no)?));
        }
        if line == "expect_none" {
            return Ok(PktStep::ExpectNone);
        }
        if let Some(rest) = line.strip_prefix("flow ") {
            return match rest.trim() {
                "ipv4" => Ok(PktStep::SwitchFlow(IpFamily::V4)),
                "ipv6" => Ok(PktStep::SwitchFlow(IpFamily::V6)),
                other => Err(format!("line {line_no}: unknown flow family '{other}'")),
            };
        }
        if let Some(rest) = line.strip_prefix("host ") {
            return match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["accept"] => Ok(PktStep::Host(HostAction::Accept)),
                ["refuse"] => Ok(PktStep::Host(HostAction::Refuse)),
                ["shutdown"] => Ok(PktStep::Host(HostAction::Shutdown)),
                ["expect_eof"] => Ok(PktStep::Host(HostAction::ExpectEof)),
                ["expect_close"] => Ok(PktStep::Host(HostAction::ExpectClose)),
                ["send", s] => Ok(PktStep::Host(HostAction::Send(parse_num(s, line_no, "send")?))),
                ["expect", s] => {
                    Ok(PktStep::Host(HostAction::Expect(parse_num(s, line_no, "expect")?)))
                }
                _ => Err(format!("line {line_no}: unsupported host action '{rest}'")),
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
        let tokens: Vec<&str> = expr.split_whitespace().collect();
        let flags_tok = tokens.first().ok_or_else(|| format!("line {line_no}: missing flags"))?;
        let seq_tok =
            tokens.get(1).ok_or_else(|| format!("line {line_no}: missing seq:end(len)"))?;

        let flags = Self::parse_flags(flags_tok, line_no)?;
        let (seq_start, len) = Self::parse_seq_range(seq_tok, line_no)?;

        let mut ack = None;
        let mut window = None;
        let mut mss = None;
        let mut idx = 2;
        while let Some(tok) = tokens.get(idx) {
            match *tok {
                "ack" | "win" => {
                    let s = tokens
                        .get(idx + 1)
                        .ok_or_else(|| format!("line {line_no}: missing {tok} value"))?;
                    if *tok == "ack" {
                        ack = Some(parse_num(s, line_no, "ack")?);
                    } else {
                        window = Some(parse_num(s, line_no, "win")?);
                    }
                    idx += 2;
                }
                opt if opt.starts_with('<') && opt.ends_with('>') => {
                    let inner = &opt[1..opt.len() - 1];
                    let Some(m) = inner.strip_prefix("mss") else {
                        return Err(format!("line {line_no}: unsupported tcp option '{opt}'"));
                    };
                    mss = Some(parse_num(m.trim(), line_no, "mss")?);
                    idx += 1;
                }
                "<mss" => {
                    let val_tok = tokens
                        .get(idx + 1)
                        .ok_or_else(|| format!("line {line_no}: missing mss value"))?;
                    let cleaned = val_tok.strip_suffix('>').ok_or_else(|| {
                        format!("line {line_no}: missing closing '>' in '{val_tok}'")
                    })?;
                    mss = Some(parse_num(cleaned, line_no, "mss")?);
                    idx += 2;
                }
                other => return Err(format!("line {line_no}: unexpected token '{other}'")),
            }
        }

        Ok(TcpExpectation { flags, seq_start, len, ack, window, mss })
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

struct TcpReply {
    seq: u32,
    ack: u32,
    flags: u16,
    window: u16,
    payload: Vec<u8>,
}

struct FlowState {
    family: IpFamily,
    guest_port: u16,
    host_port: u16,
    listener: Option<TcpListener>,
    reserved_port: Option<ReservedClosedPort>,
    stream: Option<TcpStream>,
    server_isn: Option<u32>,
    host_bytes_written: usize,
    host_bytes_read: usize,
    gw_mac: [u8; 6],
    sent_any_packet: bool,
}

impl FlowState {
    async fn new(family: IpFamily, guest_port: u16, gw_mac: [u8; 6]) -> Self {
        let bind_ip: IpAddr = match family {
            IpFamily::V4 => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpFamily::V6 => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
            .await
            .expect("Failed to bind loopback TcpListener");
        let host_port = listener.local_addr().expect("Failed to get local_addr").port();
        Self {
            family,
            guest_port,
            host_port,
            listener: Some(listener),
            reserved_port: None,
            stream: None,
            server_isn: None,
            host_bytes_written: 0,
            host_bytes_read: 0,
            gw_mac,
            sent_any_packet: false,
        }
    }

    fn switch_to_refused(&mut self) -> Result<(), String> {
        if self.sent_any_packet {
            return Err("host refuse cannot run after packets were sent on the flow".to_string());
        }
        if self.family != IpFamily::V4 {
            return Err("ReservedClosedPort::try_new() only supports IPv4".to_string());
        }
        self.reserved_port = Some(ReservedClosedPort::try_new().expect("reserve closed port"));
        self.host_port = self.reserved_port.as_ref().expect("reserved port").port();
        self.listener = None;
        Ok(())
    }

    async fn ensure_accepted(&mut self) -> Result<&mut TcpStream, String> {
        if self.stream.is_none() {
            let listener = self
                .listener
                .as_ref()
                .ok_or_else(|| "host stream requested on refused/missing listener".to_string())?;
            let (stream, _) = io_timeout(listener.accept(), "host accept").await?;
            self.stream = Some(stream);
        }
        self.stream.as_mut().ok_or_else(|| "missing accepted stream".to_string())
    }

    fn build_tcp_frame(
        &self,
        flags: u16,
        window: u16,
        mss: Option<u16>,
        seq: u32,
        ack: u32,
        payload: &[u8],
    ) -> Bytes {
        if let Some(mss_val) = mss {
            return self.build_tcp_with_mss_frame(flags, window, mss_val, seq, ack, payload);
        }
        match self.family {
            IpFamily::V4 => Bytes::from(
                PacketBuilder::new(self.gw_mac, GUEST_MAC, ether_type::IPV4)
                    .ipv4(GUEST_IPV4.octets(), GATEWAY_IPV4.octets(), IP_P_TCP)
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

    fn build_tcp_with_mss_frame(
        &self,
        flags: u16,
        window: u16,
        mss: u16,
        seq: u32,
        ack: u32,
        payload: &[u8],
    ) -> Bytes {
        let opt = TcpOptionMss {
            kind: option_kind::MSS,
            len: size_of::<TcpOptionMss>() as u8,
            mss: mss.into(),
        };
        let opt_bytes = opt.as_bytes();
        let padded_options_len = opt_bytes.len().div_ceil(TCP_OPTION_ALIGN) * TCP_OPTION_ALIGN;
        let tcp_header_len = size_of::<TcpHeader>() + padded_options_len;
        let data_offset = TCP_MIN_DATA_OFFSET + (padded_options_len / TCP_OPTION_ALIGN) as u8;
        let mut tcp_data = vec![0u8; tcp_header_len + payload.len()];

        let mut tcp_builder = match self.family {
            IpFamily::V4 => TcpBuilder::new(&mut tcp_data, GUEST_IPV4, GATEWAY_IPV4).unwrap(),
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
            opt_buf[..opt_bytes.len()].copy_from_slice(opt_bytes);
        }
        tcp_builder.payload(payload).unwrap();
        tcp_builder.build().unwrap();

        let (ethertype, ip_data) = match self.family {
            IpFamily::V4 => {
                let mut buf = vec![0u8; size_of::<Ipv4Header>() + tcp_data.len()];
                let mut b = Ipv4Builder::new(&mut buf, IP_P_TCP, GUEST_IPV4, GATEWAY_IPV4).unwrap();
                b.ttl(DEFAULT_TTL);
                b.payload(&tcp_data).unwrap();
                b.build().unwrap();
                (ether_type::IPV4, buf)
            }
            IpFamily::V6 => {
                let mut buf = vec![0u8; size_of::<Ipv6Header>() + tcp_data.len()];
                let mut b = Ipv6Builder::new(&mut buf, IP_P_TCP, GUEST_IPV6, GATEWAY_IPV6).unwrap();
                b.hop_limit(DEFAULT_TTL);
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
                    || ip.source_addr != GATEWAY_IPV4.octets()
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
        Some(TcpReply {
            seq: tcp.sequence_num.get(),
            ack: tcp.ack_num.get(),
            flags: tcp.flags() & TRACKED_TCP_FLAGS,
            window: tcp.window_size.get(),
            payload: payload.to_vec(),
        })
    }
}

fn parse_num<T: std::str::FromStr>(s: &str, line_no: usize, what: &str) -> Result<T, String>
where
    T::Err: std::fmt::Display,
{
    s.parse::<T>().map_err(|err| format!("line {line_no}: invalid {what} '{s}': {err}"))
}

async fn io_timeout<F, T, E>(fut: F, what: &str) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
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
    let mut driver = SlirpTestDriver::new(backend, None).await;
    let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;

    let mut next_guest_port: u16 = 40000;
    let mut flow = FlowState::new(IpFamily::V4, next_guest_port, gw_mac).await;
    let mut needs_uplink_barrier = false;

    for step in &script.steps {
        match step {
            PktStep::SwitchFlow(family) => {
                next_guest_port += 1;
                flow = FlowState::new(*family, next_guest_port, gw_mac).await;
                needs_uplink_barrier = false;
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
                    needs_uplink_barrier = true;
                }
            }
            PktStep::GuestSend(exp) => {
                let ack_abs =
                    exp.ack.map_or(0, |rel| flow.server_isn.unwrap_or(0).wrapping_add(rel));
                let win = exp.window.unwrap_or(DEFAULT_TCP_WINDOW);
                let mss = match flow.family {
                    IpFamily::V4 => DEFAULT_MSS_V4,
                    IpFamily::V6 => DEFAULT_MSS_V6,
                };
                let mut sent = 0usize;
                loop {
                    let chunk = (exp.len - sent).min(mss);
                    let is_first = sent == 0;
                    let is_last = sent + chunk == exp.len;
                    let mut flags = exp.flags & !(TCP_FLAG_SYN | TCP_FLAG_PSH | TCP_FLAG_FIN);
                    if is_first {
                        flags |= exp.flags & TCP_FLAG_SYN;
                    }
                    if is_last {
                        flags |= exp.flags & (TCP_FLAG_PSH | TCP_FLAG_FIN);
                    }
                    let seq_abs =
                        script.guest_isn.wrapping_add(exp.seq_start).wrapping_add(sent as u32);
                    let data = deterministic_payload(exp.seq_start as usize + sent, chunk);
                    let chunk_mss = if is_first { exp.mss } else { None };
                    let pkt = flow.build_tcp_frame(flags, win, chunk_mss, seq_abs, ack_abs, &data);
                    driver.send_packet(pkt).await.map_err(|()| "send_packet failed".to_string())?;
                    sent += chunk;
                    if sent >= exp.len {
                        break;
                    }
                }
                flow.sent_any_packet = true;
                needs_uplink_barrier = true;
            }
            PktStep::GuestExpect(exp) => {
                run_guest_expect(&mut driver, &mut flow, exp, script.guest_isn).await?;
                needs_uplink_barrier = false;
            }
            PktStep::GuestExpectAny(alts) => {
                run_guest_expect_any(&mut driver, &flow, alts, script.guest_isn).await?;
                needs_uplink_barrier = false;
            }
            PktStep::AdvanceTime(dur) => {
                tokio::time::sleep(*dur).await;
            }
            PktStep::ExpectNone => {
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
                if matches!(
                    action,
                    HostAction::Send(_) | HostAction::Expect(_) | HostAction::Shutdown
                ) && needs_uplink_barrier
                {
                    let _ = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;
                    needs_uplink_barrier = false;
                }
                match action {
                    HostAction::Accept => {
                        let _ = flow.ensure_accepted().await?;
                    }
                    HostAction::Refuse => flow.switch_to_refused()?,
                    HostAction::Send(len) => {
                        let data = deterministic_payload(1 + flow.host_bytes_written, *len);
                        let stream = flow.ensure_accepted().await?;
                        io_timeout(stream.write_all(&data), "host write_all").await?;
                        flow.host_bytes_written += *len;
                    }
                    HostAction::Expect(len) => {
                        let expected = deterministic_payload(1 + flow.host_bytes_read, *len);
                        let stream = flow.ensure_accepted().await?;
                        let mut buf = vec![0u8; *len];
                        io_timeout(stream.read_exact(&mut buf), "host read_exact").await?;
                        if buf != expected {
                            return Err("host received corrupted payload".to_string());
                        }
                        flow.host_bytes_read += *len;
                    }
                    HostAction::Shutdown => {
                        let stream = flow.ensure_accepted().await?;
                        io_timeout(stream.shutdown(), "host shutdown").await?;
                    }
                    HostAction::ExpectEof => {
                        let stream = flow.ensure_accepted().await?;
                        let mut buf = [0u8; 64];
                        let n = io_timeout(stream.read(&mut buf), "host expect_eof").await?;
                        if n != 0 {
                            return Err(format!("expected host EOF, read {n} bytes"));
                        }
                    }
                    HostAction::ExpectClose => {
                        // Accept clean EOF or RST error (libslirp closes the socket on TCP RST).
                        let stream = flow.ensure_accepted().await?;
                        let mut buf = [0u8; 64];
                        match timeout(IO_TIMEOUT, stream.read(&mut buf)).await {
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
        }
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
    Ok(())
}

async fn run_guest_expect(
    driver: &mut SlirpTestDriver,
    flow: &mut FlowState,
    exp: &TcpExpectation,
    guest_isn: u32,
) -> Result<(), String> {
    let deadline = Instant::now() + IO_TIMEOUT;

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
                guest_isn,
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
        verify_reply_headers(&reply, exp, isn_before, guest_isn, 0, true)?;
        if want_syn && flow.server_isn.is_none() {
            flow.server_isn = Some(reply.seq);
        }
        return Ok(());
    }
}

async fn run_guest_expect_any(
    driver: &mut SlirpTestDriver,
    flow: &FlowState,
    alts: &[TcpExpectation],
    guest_isn: u32,
) -> Result<(), String> {
    let raw = timeout(IO_TIMEOUT, driver.recv_matching(|f| flow.parse_tcp_frame(f).is_some()))
        .await
        .map_err(|err| format!("timeout waiting for alternative TCP frame: {err}"))?
        .ok_or_else(|| "downlink closed".to_string())?;
    let reply = flow.parse_tcp_frame(&raw).unwrap();
    if !reply.payload.is_empty() {
        return Err(format!("expected 0 payload bytes, got {} bytes", reply.payload.len()));
    }
    if alts
        .iter()
        .any(|exp| verify_reply_headers(&reply, exp, flow.server_isn, guest_isn, 0, true).is_ok())
    {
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

async fn run_pkt(src: &str) {
    let script = PktScript::parse(src).expect("Failed to parse .pkt script");
    for &backend in &script.backends {
        let slirp_backend = match backend {
            PktBackend::TapTun => {
                assert!(
                    std::env::var_os(TAP_IFACE_ENV).is_none(),
                    "{TAP_IFACE_ENV} is set, but tap-tun wiring is deferred to a follow-up CL"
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

        let outcome = execute_script_on_backend(&script, slirp_backend).await;
        match (outcome, script.xfail.contains(&backend)) {
            (Ok(()), false) => {}
            (Ok(()), true) => {
                panic!("XPASS: '{}' passed on {backend:?}; remove xfail", script.name)
            }
            (Err(err), true) => {
                let r = script.xfail_reason.as_deref().expect("xfail_reason validated");
                assert!(err.contains(r), "'{}' on {backend:?}: '{err}' != '{r}'", script.name);
            }
            (Err(err), false) => panic!("'{}' failed on {backend:?}: {err}", script.name),
        }
    }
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
    assert_eq!(script.name, "sample_test");
    assert_eq!(script.backends, vec![PktBackend::TapTun, PktBackend::CSlirp, PktBackend::Slirp]);
    assert_eq!(script.xfail, vec![PktBackend::Slirp]);
    assert_eq!(script.xfail_reason.as_deref(), Some("expected flags 0x14"));
    assert_eq!(script.guest_isn, 4_294_967_200);
    let tcp =
        |flags, ack, window, mss| TcpExpectation { flags, seq_start: 0, len: 0, ack, window, mss };
    assert_eq!(
        script.steps,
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
                    len: 0,
                    ack: Some(2),
                    window: None,
                    mss: None,
                },
                TcpExpectation {
                    flags: TCP_FLAG_FIN | TCP_FLAG_ACK,
                    seq_start: 5,
                    len: 0,
                    ack: Some(2),
                    window: None,
                    mss: None,
                },
            ]),
        ]
    );
}

#[test]
fn pkt_parser_rejects_invalid_inputs() {
    let expect_err = |src: &str, needle: &str| {
        let err = PktScript::parse(src).unwrap_err();
        assert!(err.contains(needle), "expected '{needle}' in '{err}'");
    };
    expect_err("backends: slirp\n\n< S 0:0(0)\n", "missing 'name:'");
    expect_err("name:\nbackends: slirp\n\n< S 0:0(0)\n", "empty 'name:'");
    expect_err("name: x\nbackends: slirp\nhostfwd: a\n\n< S 0:0(0)\n", "not implemented");
    expect_err("name: x\nbackends: slirp\n\n< P. 1:999(4096)\n", "does not match length");
    expect_err("name: x\nbackends: slirp\n\n< S 0:0(0) <mss 1460\n", "missing closing '>'");
    expect_err("name: x\nbackends: slirp\n\n> S. 0:0(0) <mss 1460>\n", "not supported on '>'");
    expect_err("name: x\nbackends: slirp\nxfail: slirp\n\n< S 0:0(0)\n", "xfail_reason");
    expect_err("name: x\nbackends: slirp\nguest_isn: abc\n\n< S 0:0(0)\n", "invalid guest_isn");
    expect_err(
        "name: x\nbackends: slirp\n\n> . 1:5(4) ack 1 | F. 1:1(0) ack 1\n",
        "only support zero-length",
    );
}
