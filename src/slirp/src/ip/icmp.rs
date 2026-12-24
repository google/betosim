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

//! ICMP and ICMPv6 echo proxying plus RFC 792/4443 error generation.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    DEFAULT_IP_HOP_LIMIT, ICMPV6_INFO_TYPE_MIN, IP_P_HOPOPTS, IP_P_ICMP, IP_P_ICMPV6, IP_P_TCP,
    IP_P_UDP, IcmpEcho, IcmpHeader, IcmpType, Icmpv4UnreachableCode, Icmpv6Header,
    Icmpv6TimeExceededCode, Icmpv6Type, Icmpv6UnreachableCode, IpHeaderRef, Ipv4Header, Ipv6Header,
    Ipv6HopByHopHeader, MacAddr, verify_icmp_checksum, verify_icmpv6_checksum,
};
use zerocopy::FromBytes;

use crate::{
    actions::{
        HostAction, ICMPV4_ERROR_QUOTE_LEN, ICMPV6_ERROR_QUOTE_LEN, IcmpAction, IcmpEvent,
        IcmpFlowKey, IpFamily, IpPair,
    },
    config::{Config, GATEWAY_LINK_LOCAL_IPV6, MAX_UDP_FLOWS},
    core::CoreCtx,
    link::frame::{FrameBuilder, IcmpMessage},
    stats::DropReason,
    table::{IdleTable, TableEntry},
};

/// Conservative cap at one quarter of `MAX_UDP_FLOWS` (one host DGRAM socket per echo flow).
pub const MAX_ICMP_FLOWS: usize = MAX_UDP_FLOWS / 4;
// RFC 5508 REQ-2 requires at least a 60 s ICMP query session timeout.
const ICMP_IDLE_TIMEOUT: Duration = Duration::from_mins(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DstUnreachableKind {
    Net,
    Host,
    Port,
}

impl DstUnreachableKind {
    const fn v4_code(self) -> u8 {
        match self {
            Self::Net => Icmpv4UnreachableCode::NetUnreachable as u8,
            Self::Host => Icmpv4UnreachableCode::HostUnreachable as u8,
            Self::Port => Icmpv4UnreachableCode::PortUnreachable as u8,
        }
    }

    const fn v6_code(self) -> u8 {
        match self {
            Self::Net => Icmpv6UnreachableCode::NoRoute as u8,
            Self::Host => Icmpv6UnreachableCode::AddressUnreachable as u8,
            Self::Port => Icmpv6UnreachableCode::PortUnreachable as u8,
        }
    }
}

struct IcmpTypeCode<T> {
    kind: T,
    code: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcmpErrorKind {
    DestUnreachable(DstUnreachableKind),
    TimeExceeded,
}

impl IcmpErrorKind {
    const fn v4(self) -> IcmpTypeCode<IcmpType> {
        match self {
            Self::DestUnreachable(kind) => {
                IcmpTypeCode { kind: IcmpType::DestUnreachable, code: kind.v4_code() }
            }
            Self::TimeExceeded => IcmpTypeCode { kind: IcmpType::TimeExceeded, code: 0 },
        }
    }

    const fn v6(self) -> IcmpTypeCode<Icmpv6Type> {
        match self {
            Self::DestUnreachable(kind) => {
                IcmpTypeCode { kind: Icmpv6Type::DestinationUnreachable, code: kind.v6_code() }
            }
            Self::TimeExceeded => IcmpTypeCode {
                kind: Icmpv6Type::TimeExceeded,
                code: Icmpv6TimeExceededCode::HopLimitExceeded as u8,
            },
        }
    }
}

#[derive(Clone, Copy)]
struct IcmpFlow {
    guest_mac: MacAddr,
    generation: u64,
}

pub struct IcmpProxy {
    flows: IdleTable<(IpPair, u16), IcmpFlow>,
    next_generation: u64,
}

impl Default for IcmpProxy {
    fn default() -> Self {
        Self { flows: IdleTable::new(MAX_ICMP_FLOWS, ICMP_IDLE_TIMEOUT), next_generation: 0 }
    }
}

impl IcmpProxy {
    #[must_use = "flows are removed only as the iterator is consumed"]
    pub fn reap_idle(&mut self, now: Duration) -> impl Iterator<Item = IcmpAction> {
        self.flows.reap_expired(now).map(|TableEntry { key: (addrs, guest_id), value }| {
            IcmpAction::Close { key: IcmpFlowKey { addrs, guest_id, generation: value.generation } }
        })
    }

    #[must_use = "flows are removed only as the iterator is consumed"]
    pub fn remove_guest_mac(&mut self, mac: MacAddr) -> impl Iterator<Item = IcmpAction> {
        self.flows.remove_where(move |_, flow| flow.guest_mac == mac).map(
            |TableEntry { key: (addrs, guest_id), value }| IcmpAction::Close {
                key: IcmpFlowKey { addrs, guest_id, generation: value.generation },
            },
        )
    }

    pub fn handle_echo(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        guest_mac: MacAddr,
        addrs: IpPair,
        icmp_bytes: &[u8],
    ) -> Result<(), DropReason> {
        let ParsedEcho { rest, data, ident } = ParsedEcho::parse(addrs, icmp_bytes)?;
        let dest_ip = addrs.dest();
        if ctx.config.is_local_virtual_ip(dest_ip) {
            if let Some(frame) =
                (FrameBuilder { src_mac: ctx.config.gateway_mac, dst_mac: guest_mac })
                    .icmp_echo_reply(addrs, rest, data)
            {
                ctx.actions.push(HostAction::SendGuestFrame(frame));
            }
            return Ok(());
        }
        if ctx.config.is_non_unicast_ip(dest_ip) {
            return Err(DropReason::NonUnicastDestination);
        }
        let Some(target) = ctx.config.translate_destination(SocketAddr::new(dest_ip, 0)) else {
            return Err(DropReason::UnroutableDestination);
        };
        ctx.actions.extend(self.reap_idle(ctx.now).map(HostAction::Icmp));
        let lookup = (addrs, ident);
        if self.flows.get(&lookup).is_some_and(|flow| flow.guest_mac != guest_mac) {
            return Err(DropReason::MismatchedGuestMac);
        }
        let existing_generation =
            self.flows.get_mut_and_touch(&lookup, ctx.now).map(|existing| existing.generation);
        let generation = if let Some(generation) = existing_generation {
            generation
        } else {
            self.next_generation = self.next_generation.wrapping_add(1);
            let generation = self.next_generation;
            let evicted = self.flows.upsert(ctx.now, lookup, IcmpFlow { guest_mac, generation });
            if let Some(TableEntry { key: (ev_addrs, ev_id), value: ev_flow }) = evicted {
                ctx.actions.push(HostAction::Icmp(IcmpAction::Close {
                    key: IcmpFlowKey {
                        addrs: ev_addrs,
                        guest_id: ev_id,
                        generation: ev_flow.generation,
                    },
                }));
            }
            generation
        };
        let key = IcmpFlowKey { addrs, guest_id: ident, generation };
        ctx.actions.push(HostAction::Icmp(IcmpAction::EchoSend {
            key,
            target_ip: target.ip(),
            payload: Bytes::copy_from_slice(icmp_bytes),
        }));
        Ok(())
    }

    pub fn handle_event(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        event: IcmpEvent,
    ) -> Result<(), DropReason> {
        ctx.actions.extend(self.reap_idle(ctx.now).map(HostAction::Icmp));
        let IcmpEvent::EchoReply { key, seq_no, data } = event;
        let lookup = (key.addrs, key.guest_id);
        let Some(&flow) = self.flows.get(&lookup).filter(|flow| flow.generation == key.generation)
        else {
            return Err(DropReason::StaleHostEvent);
        };
        let echo = IcmpEcho { identifier: key.guest_id.into(), sequence_number: seq_no.into() };
        let rest: [u8; 4] = zerocopy::transmute!(echo);
        let frame = (FrameBuilder { src_mac: ctx.config.gateway_mac, dst_mac: flow.guest_mac })
            .icmp_echo_reply(key.addrs, rest, &data)
            .ok_or(DropReason::InvalidHostEvent)?;
        let _ = self.flows.get_mut_and_touch(&lookup, ctx.now);
        ctx.actions.push(HostAction::SendGuestFrame(frame));
        Ok(())
    }
}

struct ParsedEcho<'a> {
    rest: [u8; 4],
    data: &'a [u8],
    ident: u16,
}

impl<'a> ParsedEcho<'a> {
    fn parse(addrs: IpPair, icmp_bytes: &'a [u8]) -> Result<Self, DropReason> {
        match addrs {
            IpPair::V4 { .. } => {
                let (hdr, data) =
                    IcmpHeader::parse(icmp_bytes).ok_or(DropReason::MalformedFrame)?;
                if hdr.msg_type() != Some(IcmpType::EchoRequest) || hdr.icmp_code != 0 {
                    return Err(DropReason::UnsupportedIcmpMessage);
                }
                let Ok(echo) = IcmpEcho::ref_from_bytes(&hdr.rest) else {
                    return Err(DropReason::MalformedFrame);
                };
                if !verify_icmp_checksum(icmp_bytes) {
                    return Err(DropReason::BadChecksum);
                }
                Ok(Self { rest: hdr.rest, data, ident: echo.identifier.get() })
            }
            IpPair::V6 { guest, dest } => {
                let (hdr, data) =
                    Icmpv6Header::parse(icmp_bytes).ok_or(DropReason::MalformedFrame)?;
                if hdr.msg_type() != Some(Icmpv6Type::EchoRequest) || hdr.icmpv6_code != 0 {
                    return Err(DropReason::UnsupportedIcmpMessage);
                }
                let (ident, _) = hdr.echo_fields().ok_or(DropReason::MalformedFrame)?;
                if !verify_icmpv6_checksum(icmp_bytes, guest, dest) {
                    return Err(DropReason::BadChecksum);
                }
                Ok(Self { rest: hdr.rest, data, ident })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostIcmpReply<'a> {
    pub ident: u16,
    pub seq_no: u16,
    pub data: &'a [u8],
}

impl<'a> HostIcmpReply<'a> {
    /// Parses an ICMP or ICMPv6 echo reply returned by a host DGRAM ICMP socket.
    ///
    /// For IPv4, accepts either a bare ICMP echo reply (Linux `SOCK_DGRAM` + `IPPROTO_ICMP`)
    /// or one prefixed with an IPv4 header whose protocol is `IP_P_ICMP` (macOS/Darwin),
    /// slicing by `header_length()` because BSD/Darwin sockets can deliver `ip_len` in host
    /// byte order with the header length subtracted. For IPv6, expects a bare ICMPv6 echo
    /// reply (RFC 3542 section 3).
    pub fn parse(raw: &'a [u8], family: IpFamily) -> Option<Self> {
        match family {
            IpFamily::V6 => {
                let (hdr, data) = Icmpv6Header::parse(raw)?;
                if hdr.msg_type() != Some(Icmpv6Type::EchoReply) || hdr.icmpv6_code != 0 {
                    return None;
                }
                let (ident, seq_no) = hdr.echo_fields()?;
                Some(Self { ident, seq_no, data })
            }
            IpFamily::V4 => {
                let icmp_slice = match Ipv4Header::ref_from_prefix(raw) {
                    Ok((hdr, _))
                        if hdr.version() == 4
                            && hdr.header_length() >= Ipv4Header::LEN
                            && hdr.protocol == IP_P_ICMP =>
                    {
                        raw.get(hdr.header_length()..)?
                    }
                    _ => raw,
                };
                let (hdr, data) = IcmpHeader::parse(icmp_slice)?;
                if hdr.msg_type() != Some(IcmpType::EchoReply) || hdr.icmp_code != 0 {
                    return None;
                }
                let echo = IcmpEcho::ref_from_bytes(&hdr.rest).ok()?;
                Some(Self {
                    ident: echo.identifier.get(),
                    seq_no: echo.sequence_number.get(),
                    data,
                })
            }
        }
    }
}

impl IcmpErrorKind {
    pub fn send(
        self,
        ctx: &mut CoreCtx<'_>,
        guest_ip: IpAddr,
        dst_mac: MacAddr,
        offending_l3: &[u8],
    ) {
        if let Some(frame) = self.build(ctx.config, guest_ip, dst_mac, offending_l3) {
            ctx.actions.push(HostAction::SendGuestFrame(frame));
        } else {
            ctx.stats.record_icmp_error_suppressed();
        }
    }

    fn build(
        self,
        config: &Config,
        guest_ip: IpAddr,
        dst_mac: MacAddr,
        offending_l3: &[u8],
    ) -> Option<Bytes> {
        let QuotedError { addrs, body } =
            QuotedError::from_l3(config, offending_l3, IpFamily::of(guest_ip))?;
        if addrs.guest() != guest_ip {
            return None;
        }
        match addrs {
            IpPair::V4 { guest: dst_ip, dest: orig_dst } => {
                let v4 = config.ipv4.as_ref()?;
                let reply_src = if config.is_local_virtual_ip(IpAddr::V4(orig_dst)) {
                    orig_dst
                } else {
                    v4.gateway
                };
                let IcmpTypeCode { kind: icmp_kind, code } = self.v4();
                FrameBuilder { src_mac: config.gateway_mac, dst_mac }.icmpv4(
                    reply_src,
                    dst_ip,
                    &IcmpMessage { kind: icmp_kind, code, rest: [0; 4], body },
                )
            }
            IpPair::V6 { guest: dst_ip, dest: orig_dst } => {
                let v6 = config.ipv6.as_ref()?;
                let reply_src = if config.is_local_virtual_ip(IpAddr::V6(orig_dst)) {
                    orig_dst
                } else if dst_ip.is_unicast_link_local() {
                    GATEWAY_LINK_LOCAL_IPV6
                } else {
                    v6.gateway
                };
                let IcmpTypeCode { kind: icmp_kind, code } = self.v6();
                FrameBuilder { src_mac: config.gateway_mac, dst_mac }.icmpv6(
                    reply_src,
                    dst_ip,
                    DEFAULT_IP_HOP_LIMIT,
                    &IcmpMessage { kind: icmp_kind, code, rest: [0; 4], body },
                )
            }
        }
    }
}

struct QuotedError<'a> {
    addrs: IpPair,
    body: &'a [u8],
}

enum QuotedProto {
    V4 { header_len: usize, protocol: u8 },
    V6 { next_header: u8 },
}

struct QuoteMeta {
    addrs: IpPair,
    total_len: usize,
    quote_cap: usize,
    proto: QuotedProto,
}

impl QuoteMeta {
    fn parse(offending_l3: &[u8], family: IpFamily) -> Option<Self> {
        match (family, IpHeaderRef::parse_prefix(offending_l3)?) {
            (IpFamily::V4, IpHeaderRef::V4(hdr)) => {
                if hdr.frag_offset_bytes() != 0 {
                    return None;
                }
                let header_len = hdr.header_length();
                let total_len = usize::from(hdr.total_length.get());
                Some(Self {
                    addrs: IpPair::V4 {
                        guest: Ipv4Addr::from(hdr.source_addr),
                        dest: Ipv4Addr::from(hdr.dest_addr),
                    },
                    total_len,
                    quote_cap: header_len + ICMPV4_ERROR_QUOTE_LEN,
                    proto: QuotedProto::V4 { header_len, protocol: hdr.protocol },
                })
            }
            (IpFamily::V6, IpHeaderRef::V6(hdr)) => Some(Self {
                addrs: IpPair::V6 {
                    guest: Ipv6Addr::from(hdr.source_addr),
                    dest: Ipv6Addr::from(hdr.dest_addr),
                },
                total_len: Ipv6Header::LEN + usize::from(hdr.payload_length.get()),
                quote_cap: Ipv6Header::LEN + ICMPV6_ERROR_QUOTE_LEN,
                proto: QuotedProto::V6 { next_header: hdr.next_header },
            }),
            _ => None,
        }
    }
}

impl<'a> QuotedError<'a> {
    /// Quotes an invoking IP packet for an ICMP/ICMPv6 error reply, returning
    /// `None` for malformed prefixes, non-initial IPv4 fragments (RFC 1122
    /// section 3.2.2), invalid sources (non-unicast, loopback, Class E, or
    /// IPv4-mapped), non-unicast or IPv4-mapped destinations (loopback and
    /// Class E destinations remain allowed), or invoking ICMP errors.
    fn from_l3(config: &Config, offending_l3: &'a [u8], family: IpFamily) -> Option<Self> {
        // Accept pre-trimmed L3 prefixes where `len < total_length`.
        let meta = QuoteMeta::parse(offending_l3, family)?;
        if !config.is_valid_icmp_error_source(meta.addrs.guest())
            || config.is_non_unicast_ip(meta.addrs.dest())
            || Config::is_ipv4_mapped(meta.addrs.dest())
        {
            return None;
        }
        let quote_end = offending_l3.len().min(meta.total_len).min(meta.quote_cap);
        let body = offending_l3.get(..quote_end)?;
        let inner_icmp = match meta.proto {
            QuotedProto::V4 { header_len, protocol } if protocol == IP_P_ICMP => {
                Some(*body.get(header_len)?)
            }
            QuotedProto::V4 { .. } => None,
            QuotedProto::V6 { next_header } => {
                match Ipv6UpperLayer::classify(next_header, body.get(Ipv6Header::LEN..)?) {
                    Ipv6UpperLayer::Icmpv6(kind) => Some(kind),
                    Ipv6UpperLayer::Other => None,
                    Ipv6UpperLayer::Unclassifiable => return None,
                }
            }
        };
        if inner_icmp.is_some_and(|kind| Self::is_suppressed_icmp_type(family, kind)) {
            return None;
        }
        Some(Self { addrs: meta.addrs, body })
    }

    const fn is_suppressed_icmp_type(family: IpFamily, icmp_type: u8) -> bool {
        match family {
            IpFamily::V4 => {
                matches!(IcmpType::from_u8(icmp_type), Some(kind) if kind.is_error_or_redirect())
            }
            // RFC 4443 treats every type below 128 (including unassigned values) as
            // an error, and section 2.4(e.2) also forbids errors on Redirect.
            IpFamily::V6 => {
                icmp_type < ICMPV6_INFO_TYPE_MIN
                    || matches!(Icmpv6Type::from_u8(icmp_type), Some(Icmpv6Type::Redirect))
            }
        }
    }
}

enum Ipv6UpperLayer {
    Icmpv6(u8),
    Other,
    Unclassifiable,
}

impl Ipv6UpperLayer {
    /// Classifies an IPv6 upper-layer protocol after stepping past at most one
    /// leading Hop-by-Hop Options header (RFC 8200 section 4.1); repeated or
    /// unsupported extension headers return `Unclassifiable` so ICMPv6 errors
    /// are conservatively suppressed.
    fn classify(mut next_header: u8, mut rest: &[u8]) -> Self {
        if next_header == IP_P_HOPOPTS {
            let Some((ext, next)) = Ipv6HopByHopHeader::parse(rest) else {
                return Self::Unclassifiable;
            };
            next_header = ext.next_header;
            rest = next;
        }
        match next_header {
            IP_P_ICMPV6 => rest.first().copied().map_or(Self::Unclassifiable, Self::Icmpv6),
            IP_P_TCP | IP_P_UDP => Self::Other,
            _ => Self::Unclassifiable,
        }
    }
}

#[cfg(test)]
mod tests {
    use netsim_packets::{
        EthernetFrame, IP_P_IPV6_FRAG, IPV4_FLAG_MORE_FRAGS, Ipv4Builder, Ipv4Packet, Ipv6Builder,
        Ipv6FragmentHeader, Ipv6Packet, icmpv6_checksum, ipv4_checksum,
    };

    use super::*;
    use crate::stats::SlirpStats;

    const TEST_GUEST_MAC: MacAddr = MacAddr { bytes: [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee] };
    const GUEST_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 16);
    const REMOTE_V4: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
    const GUEST_V6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10);
    const REMOTE_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);

    fn echo_v4_bytes(kind: u8, code: u8, id: u16, seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; IcmpHeader::LEN + payload.len()];
        let (hdr, body) = IcmpHeader::mut_from_prefix(buf.as_mut_slice()).expect("hdr");
        hdr.icmp_type = kind;
        hdr.icmp_code = code;
        hdr.rest =
            zerocopy::transmute!(IcmpEcho { identifier: id.into(), sequence_number: seq.into() });
        body.copy_from_slice(payload);
        let csum = ipv4_checksum(&buf);
        IcmpHeader::mut_from_prefix(buf.as_mut_slice()).expect("hdr").0.icmp_checksum.set(csum);
        buf
    }

    fn echo_request_bytes() -> Vec<u8> {
        echo_v4_bytes(IcmpType::EchoRequest as u8, 0, 7, 2, b"ping")
    }

    fn echo_v6_bytes(
        src: Ipv6Addr,
        dst: Ipv6Addr,
        kind: u8,
        code: u8,
        id: u16,
        seq: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut buf = echo_v4_bytes(kind, code, id, seq, payload);
        buf[2..4].fill(0);
        let csum = icmpv6_checksum(&buf, src, dst);
        buf[2..4].copy_from_slice(&csum.to_be_bytes());
        buf
    }

    fn v4_l3_pkt(proto: u8, src: Ipv4Addr, dst: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
        let mut pkt = vec![0u8; Ipv4Header::LEN + payload.len()];
        let mut b = Ipv4Builder::new(&mut pkt, proto, src, dst).expect("v4");
        b.payload(payload).expect("payload");
        b.build().expect("build");
        pkt
    }

    fn v6_l3_pkt(next_hdr: u8, src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) -> Vec<u8> {
        let mut pkt = vec![0u8; Ipv6Header::LEN + payload.len()];
        let mut b = Ipv6Builder::new(&mut pkt, next_hdr, src, dst).expect("v6");
        b.payload(payload).expect("payload");
        b.build().expect("build");
        pkt
    }

    struct TestIcmp {
        config: Config,
        proxy: IcmpProxy,
        actions: Vec<HostAction>,
        stats: SlirpStats,
    }

    impl TestIcmp {
        fn with_config(config: Config) -> Self {
            Self {
                config,
                proxy: IcmpProxy::default(),
                actions: Vec::new(),
                stats: SlirpStats::default(),
            }
        }

        fn new() -> Self {
            Self::with_config(Config::default())
        }

        fn echo(
            &mut self,
            now: Duration,
            mac: MacAddr,
            addrs: IpPair,
            bytes: &[u8],
        ) -> Result<(), DropReason> {
            let mut ctx = CoreCtx {
                config: &self.config,
                now,
                actions: &mut self.actions,
                stats: &mut self.stats,
            };
            self.proxy.handle_echo(&mut ctx, mac, addrs, bytes)
        }

        fn event(&mut self, now: Duration, event: IcmpEvent) -> Result<(), DropReason> {
            let mut ctx = CoreCtx {
                config: &self.config,
                now,
                actions: &mut self.actions,
                stats: &mut self.stats,
            };
            self.proxy.handle_event(&mut ctx, event)
        }

        fn send_error(&mut self, kind: IcmpErrorKind, guest_ip: IpAddr, offending_l3: &[u8]) {
            let mut ctx = CoreCtx {
                config: &self.config,
                now: Duration::ZERO,
                actions: &mut self.actions,
                stats: &mut self.stats,
            };
            kind.send(&mut ctx, guest_ip, TEST_GUEST_MAC, offending_l3);
        }
    }

    #[test]
    fn virtual_echo_replies_use_source_mac() {
        let mut harness = TestIcmp::new();
        let v4 = harness.config.ipv4.clone().expect("default ipv4");
        let guest_ip = Ipv4Addr::new(10, 0, 2, 32);
        let req_buf = echo_request_bytes();

        for target in [v4.gateway, v4.dns] {
            harness
                .echo(
                    Duration::ZERO,
                    TEST_GUEST_MAC,
                    IpPair::V4 { guest: guest_ip, dest: target },
                    &req_buf,
                )
                .expect("echo ok");
            let Some(HostAction::SendGuestFrame(frame)) = harness.actions.pop() else {
                panic!("expected immediate echo reply for {target}");
            };
            let (eth, eth_p) = EthernetFrame::parse(&frame).expect("eth");
            assert_eq!(eth.dst_addr, TEST_GUEST_MAC);
            assert_eq!(eth.src_addr, harness.config.gateway_mac);
            let ip = Ipv4Packet::parse(eth_p).expect("ipv4");
            assert!(ip.verify_checksum());
            assert_eq!(Ipv4Addr::from(ip.header.source_addr), target);
            assert_eq!(Ipv4Addr::from(ip.header.dest_addr), guest_ip);
            let (icmp, payload) = IcmpHeader::parse(ip.payload).expect("icmp");
            assert_eq!(icmp.msg_type(), Some(IcmpType::EchoReply));
            assert_eq!(icmp.icmp_code, 0);
            assert!(verify_icmp_checksum(ip.payload));
            let echo = IcmpEcho::ref_from_bytes(&icmp.rest).expect("echo");
            assert_eq!(echo.identifier.get(), 7);
            assert_eq!(echo.sequence_number.get(), 2);
            assert_eq!(payload, b"ping");
        }
    }

    #[test]
    fn trimmed_ipv4_prefix_builds_port_unreachable() {
        let mut harness = TestIcmp::new();
        let mut payload = vec![0u8; 1400];
        payload[..4].copy_from_slice(&[0x13, 0x88, 0x00, 0x35]);
        let v4_pkt = v4_l3_pkt(IP_P_UDP, GUEST_V4, Ipv4Addr::new(198, 51, 100, 10), &payload);

        harness.send_error(
            IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port),
            IpAddr::V4(GUEST_V4),
            &v4_pkt[..Ipv4Header::LEN + ICMPV4_ERROR_QUOTE_LEN],
        );
        let Some(HostAction::SendGuestFrame(frame)) = harness.actions.pop() else {
            panic!("expected ICMPv4 port unreachable");
        };
        let (_, eth_payload) = EthernetFrame::parse(&frame).expect("eth");
        let Ipv4Packet { payload: ip_payload, .. } = Ipv4Packet::parse(eth_payload).expect("ip");
        assert!(verify_icmp_checksum(ip_payload));
        let (icmp, data) = IcmpHeader::parse(ip_payload).expect("icmp");
        assert_eq!(icmp.icmp_type, IcmpType::DestUnreachable as u8);
        assert_eq!(icmp.icmp_code, Icmpv4UnreachableCode::PortUnreachable as u8);
        assert_eq!(data.len(), 28);
        assert_eq!(
            Ipv4Header::ref_from_prefix(data).expect("quoted ip").0.total_length.get(),
            1420
        );
        assert_eq!(&data[20..24], &[0x13, 0x88, 0x00, 0x35]);
    }

    #[test]
    fn trimmed_ipv6_prefix_builds_port_unreachable() {
        let mut harness = TestIcmp::new();
        let v6_pkt = v6_l3_pkt(IP_P_UDP, GUEST_V6, REMOTE_V6, &[0u8; 1400]);

        harness.send_error(
            IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port),
            IpAddr::V6(GUEST_V6),
            &v6_pkt[..Ipv6Header::LEN + ICMPV6_ERROR_QUOTE_LEN],
        );
        let Some(HostAction::SendGuestFrame(frame_v6)) = harness.actions.pop() else {
            panic!("expected ICMPv6 port unreachable");
        };
        let (_, eth_payload) = EthernetFrame::parse(&frame_v6).expect("eth v6");
        let Ipv6Packet { header: ip_v6, payload: ip_payload } =
            Ipv6Packet::parse(eth_payload).expect("ip v6");
        assert!(verify_icmpv6_checksum(
            ip_payload,
            Ipv6Addr::from(ip_v6.source_addr),
            Ipv6Addr::from(ip_v6.dest_addr),
        ));
        let (icmp_v6, data) = Icmpv6Header::parse(ip_payload).expect("icmp v6");
        assert_eq!(icmp_v6.icmpv6_type, Icmpv6Type::DestinationUnreachable as u8);
        assert_eq!(icmp_v6.icmpv6_code, Icmpv6UnreachableCode::PortUnreachable as u8);
        assert_eq!(data.len(), 1232);
        assert_eq!(
            Ipv6Header::ref_from_prefix(data).expect("quoted ip6").0.payload_length.get(),
            1400
        );
    }

    #[test]
    fn external_echo_reaps_after_idle_timeout() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V4 { guest: Ipv4Addr::new(10, 0, 2, 32), dest: REMOTE_V4 };
        harness
            .echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &echo_request_bytes())
            .expect("echo ok");
        assert!(matches!(
            harness.actions.pop(),
            Some(HostAction::Icmp(IcmpAction::EchoSend { .. }))
        ));

        let mut closed: Vec<_> =
            harness.proxy.reap_idle(ICMP_IDLE_TIMEOUT + Duration::from_secs(1)).collect();
        assert!(matches!(closed.pop(), Some(IcmpAction::Close { .. })));
    }

    #[test]
    fn suppresses_icmpv4_errors_for_error_packets() {
        let config = Config::default();
        for (icmp_type, expect_some) in [
            (3u8, false),
            (4, false),
            (5, false),
            (11, false),
            (12, false),
            (IcmpType::EchoRequest as u8, true),
        ] {
            let mut body = [0u8; IcmpHeader::LEN];
            body[0] = icmp_type;
            let pkt = v4_l3_pkt(IP_P_ICMP, GUEST_V4, REMOTE_V4, &body);
            assert_eq!(
                IcmpErrorKind::TimeExceeded
                    .build(&config, IpAddr::V4(GUEST_V4), TEST_GUEST_MAC, &pkt)
                    .is_some(),
                expect_some,
                "ICMPv4 type {icmp_type}"
            );
        }
    }

    #[test]
    fn suppresses_icmpv4_error_for_empty_payload() {
        let config = Config::default();
        let mut pkt = vec![0u8; Ipv4Header::LEN + IcmpHeader::LEN];
        let mut b = Ipv4Builder::new(&mut pkt, IP_P_ICMP, GUEST_V4, REMOTE_V4).expect("v4");
        b.payload_len(0);
        b.build().expect("build");
        // Set the first trailing padding byte to Echo Request to confirm
        // declared payload length is honored rather than reading past the packet.
        pkt[Ipv4Header::LEN] = IcmpType::EchoRequest as u8;
        assert!(
            IcmpErrorKind::TimeExceeded
                .build(&config, IpAddr::V4(GUEST_V4), TEST_GUEST_MAC, &pkt)
                .is_none()
        );
    }

    #[test]
    fn suppresses_icmpv6_errors_for_error_packets() {
        let config = Config::default();
        for (icmpv6_type, expect_some) in
            [(1u8, false), (3, false), (127, false), (128, true), (137, false)]
        {
            let mut body = [0u8; IcmpHeader::LEN];
            body[0] = icmpv6_type;
            let pkt = v6_l3_pkt(IP_P_ICMPV6, GUEST_V6, REMOTE_V6, &body);
            assert_eq!(
                IcmpErrorKind::TimeExceeded
                    .build(&config, IpAddr::V6(GUEST_V6), TEST_GUEST_MAC, &pkt)
                    .is_some(),
                expect_some,
                "ICMPv6 type {icmpv6_type}"
            );
        }
    }

    #[test]
    fn suppresses_icmpv6_errors_behind_extension_headers() {
        let config = Config::default();
        let hbh = |next_hdr: u8| [next_hdr, 0, 0, 0, 0, 0, 0, 0];
        let icmp = |kind: u8| [kind, 0, 0, 0, 0, 0, 0, 0];
        let frag = |next_hdr: u8, off_units: u16, more: bool| {
            let hdr = Ipv6FragmentHeader::try_new(next_hdr, off_units, more, 1).expect("frag");
            zerocopy::IntoBytes::as_bytes(&hdr).to_vec()
        };

        for (label, next_hdr, payload, expect_some) in [
            (
                "hbh_icmpv6_dest_unreach",
                IP_P_HOPOPTS,
                [&hbh(IP_P_ICMPV6)[..], &icmp(1)].concat(),
                false,
            ),
            (
                "hbh_icmpv6_redirect",
                IP_P_HOPOPTS,
                [&hbh(IP_P_ICMPV6)[..], &icmp(Icmpv6Type::Redirect as u8)].concat(),
                false,
            ),
            ("hbh_udp", IP_P_HOPOPTS, [&hbh(IP_P_UDP)[..], &[0u8; 8]].concat(), true),
            (
                "hbh_icmpv6_echo_request",
                IP_P_HOPOPTS,
                [&hbh(IP_P_ICMPV6)[..], &icmp(Icmpv6Type::EchoRequest as u8)].concat(),
                true,
            ),
            ("truncated_hbh", IP_P_HOPOPTS, vec![IP_P_UDP, 2, 0, 0, 0, 0, 0, 0], false),
            (
                "repeated_hbh_suppressed",
                IP_P_HOPOPTS,
                [&hbh(IP_P_HOPOPTS)[..], &hbh(IP_P_UDP), &[0u8; 8]].concat(),
                false,
            ),
            (
                "fragment_extension_suppressed",
                IP_P_IPV6_FRAG,
                [frag(IP_P_ICMPV6, 0, true).as_slice(), &icmp(1)].concat(),
                false,
            ),
            (
                "unsupported_extension_suppressed",
                60,
                [&hbh(IP_P_UDP)[..], &[0u8; 8]].concat(),
                false,
            ),
        ] {
            let pkt = v6_l3_pkt(next_hdr, GUEST_V6, REMOTE_V6, &payload);
            assert_eq!(
                IcmpErrorKind::TimeExceeded
                    .build(&config, IpAddr::V6(GUEST_V6), TEST_GUEST_MAC, &pkt)
                    .is_some(),
                expect_some,
                "{label}"
            );
        }
    }

    #[test]
    fn suppresses_icmpv6_error_for_empty_payload() {
        let config = Config::default();
        let mut pkt = vec![0u8; Ipv6Header::LEN + IcmpHeader::LEN];
        let mut b = Ipv6Builder::new(&mut pkt, IP_P_ICMPV6, GUEST_V6, REMOTE_V6).expect("v6");
        b.payload_len(0);
        b.build().expect("build");
        // Set the first trailing padding byte to Echo Request (128) to confirm
        // declared payload length is honored rather than reading past the packet.
        pkt[Ipv6Header::LEN] = 128;
        assert!(
            IcmpErrorKind::TimeExceeded
                .build(&config, IpAddr::V6(GUEST_V6), TEST_GUEST_MAC, &pkt)
                .is_none()
        );
    }

    #[test]
    fn handle_echo_rejects_bad_checksum() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V4 { guest: GUEST_V4, dest: REMOTE_V4 };
        let mut bad = echo_request_bytes();
        bad[2] ^= 0xff;
        assert_eq!(
            harness.echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &bad),
            Err(DropReason::BadChecksum)
        );
    }

    #[test]
    fn handle_event_forwards_host_echo_reply() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V4 { guest: GUEST_V4, dest: REMOTE_V4 };
        harness.echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &echo_request_bytes()).expect("ok");
        let key = match harness.actions.pop() {
            Some(HostAction::Icmp(IcmpAction::EchoSend { key, .. })) => key,
            other => panic!("expected EchoSend, got {other:?}"),
        };
        harness
            .event(
                Duration::ZERO,
                IcmpEvent::EchoReply { key, seq_no: 2, data: Bytes::from_static(b"pong") },
            )
            .expect("reply");
        let [HostAction::SendGuestFrame(reply)] = harness.actions.as_slice() else {
            panic!("expected single SendGuestFrame, got {:?}", harness.actions);
        };
        let (eth, eth_p) = EthernetFrame::parse(reply).expect("eth");
        assert_eq!(eth.dst_addr, TEST_GUEST_MAC);
        assert_eq!(eth.src_addr, harness.config.gateway_mac);
        let ip = Ipv4Packet::parse(eth_p).expect("ipv4");
        assert!(ip.verify_checksum());
        assert_eq!(Ipv4Addr::from(ip.header.source_addr), REMOTE_V4);
        assert_eq!(Ipv4Addr::from(ip.header.dest_addr), GUEST_V4);
        let (icmp, payload) = IcmpHeader::parse(ip.payload).expect("icmp");
        assert_eq!(icmp.msg_type(), Some(IcmpType::EchoReply));
        assert_eq!(icmp.icmp_code, 0);
        assert!(verify_icmp_checksum(ip.payload));
        let echo = IcmpEcho::ref_from_bytes(&icmp.rest).expect("echo");
        assert_eq!(echo.identifier.get(), key.guest_id);
        assert_eq!(echo.sequence_number.get(), 2);
        assert_eq!(payload, b"pong");
    }

    #[test]
    fn handle_event_rejects_stale_generation_after_guest_removal() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V4 { guest: GUEST_V4, dest: REMOTE_V4 };
        harness.echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &echo_request_bytes()).expect("ok");
        let key = match harness.actions.pop() {
            Some(HostAction::Icmp(IcmpAction::EchoSend { key, .. })) => key,
            other => panic!("expected EchoSend, got {other:?}"),
        };

        let replacement_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x22]);
        let _ = harness.proxy.remove_guest_mac(TEST_GUEST_MAC).count();
        harness
            .echo(Duration::ZERO, replacement_mac, addrs, &echo_request_bytes())
            .expect("reopen");
        harness.actions.clear();
        assert_eq!(
            harness.event(
                Duration::ZERO,
                IcmpEvent::EchoReply { key, seq_no: 3, data: Bytes::from_static(b"stale") },
            ),
            Err(DropReason::StaleHostEvent)
        );
        assert!(harness.actions.is_empty());
    }

    #[test]
    fn oversized_echo_reply_returns_invalid_host_event_without_refreshing_idle_timer() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V4 { guest: GUEST_V4, dest: REMOTE_V4 };
        harness.echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &echo_request_bytes()).expect("ok");
        let key = match harness.actions.pop() {
            Some(HostAction::Icmp(IcmpAction::EchoSend { key, .. })) => key,
            other => panic!("expected EchoSend, got {other:?}"),
        };

        assert_eq!(
            harness.event(
                ICMP_IDLE_TIMEOUT - Duration::from_secs(1),
                IcmpEvent::EchoReply { key, seq_no: 1, data: Bytes::from(vec![0u8; 70_000]) },
            ),
            Err(DropReason::InvalidHostEvent)
        );
        assert!(harness.actions.is_empty());

        // At ICMP_IDLE_TIMEOUT from t=0 (un-refreshed by oversized reply), late event reaps flow.
        assert_eq!(
            harness.event(
                ICMP_IDLE_TIMEOUT,
                IcmpEvent::EchoReply { key, seq_no: 2, data: Bytes::from_static(b"late") },
            ),
            Err(DropReason::StaleHostEvent)
        );
        assert_eq!(harness.actions.as_slice(), &[HostAction::Icmp(IcmpAction::Close { key })]);
    }

    #[test]
    fn active_echo_request_and_reply_reuse_generation_and_refresh_idle_timer() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V4 { guest: GUEST_V4, dest: REMOTE_V4 };
        let req = echo_request_bytes();

        harness.echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &req).expect("first echo");
        let Some(HostAction::Icmp(IcmpAction::EchoSend { key: key_1, .. })) = harness.actions.pop()
        else {
            panic!("expected first EchoSend");
        };

        let mid = ICMP_IDLE_TIMEOUT / 2;
        harness.echo(mid, TEST_GUEST_MAC, addrs, &req).expect("second echo");
        let Some(HostAction::Icmp(IcmpAction::EchoSend { key: key_2, .. })) = harness.actions.pop()
        else {
            panic!("expected second EchoSend");
        };
        assert_eq!(key_2.generation, key_1.generation);
        assert!(harness.proxy.reap_idle(ICMP_IDLE_TIMEOUT).next().is_none());

        let reply_at = mid + ICMP_IDLE_TIMEOUT - Duration::from_secs(1);
        harness
            .event(reply_at, IcmpEvent::EchoReply { key: key_1, seq_no: 1, data: Bytes::new() })
            .expect("valid reply refreshes idle timer");
        assert!(harness.proxy.reap_idle(mid + ICMP_IDLE_TIMEOUT).next().is_none());
        assert_eq!(
            harness.proxy.reap_idle(reply_at + ICMP_IDLE_TIMEOUT).collect::<Vec<_>>(),
            vec![IcmpAction::Close { key: key_1 }]
        );
    }

    #[test]
    fn handle_echo_rejects_unroutable_nonzero_v4_code_and_bad_v6_checksum() {
        let mut harness =
            TestIcmp::with_config(Config { disable_host_loopback: true, ..Config::default() });
        let loopback = IpPair::V4 { guest: GUEST_V4, dest: Ipv4Addr::LOCALHOST };
        assert_eq!(
            harness.echo(Duration::ZERO, TEST_GUEST_MAC, loopback, &echo_request_bytes()),
            Err(DropReason::UnroutableDestination)
        );

        let nonzero_code = echo_v4_bytes(IcmpType::EchoRequest as u8, 1, 7, 1, b"x");
        assert_eq!(
            harness.echo(
                Duration::ZERO,
                TEST_GUEST_MAC,
                IpPair::V4 { guest: GUEST_V4, dest: REMOTE_V4 },
                &nonzero_code,
            ),
            Err(DropReason::UnsupportedIcmpMessage)
        );

        let mut bad_v6 =
            echo_v6_bytes(GUEST_V6, REMOTE_V6, Icmpv6Type::EchoRequest as u8, 0, 7, 1, b"ping");
        bad_v6[2] ^= 0xff;
        assert_eq!(
            harness.echo(
                Duration::ZERO,
                TEST_GUEST_MAC,
                IpPair::V6 { guest: GUEST_V6, dest: REMOTE_V6 },
                &bad_v6,
            ),
            Err(DropReason::BadChecksum)
        );
    }

    #[test]
    fn handle_echo_rejects_different_mac_before_expiry_without_refreshing_idle_timer() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V4 { guest: GUEST_V4, dest: REMOTE_V4 };
        let req = echo_request_bytes();

        harness.echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &req).expect("open");
        let key = match harness.actions.pop() {
            Some(HostAction::Icmp(IcmpAction::EchoSend { key, .. })) => key,
            other => panic!("expected EchoSend, got {other:?}"),
        };

        let other_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x33]);
        assert_eq!(
            harness.echo(ICMP_IDLE_TIMEOUT - Duration::from_secs(1), other_mac, addrs, &req),
            Err(DropReason::MismatchedGuestMac)
        );
        assert!(harness.actions.is_empty());

        let closed: Vec<_> = harness.proxy.reap_idle(ICMP_IDLE_TIMEOUT).collect();
        assert_eq!(closed, vec![IcmpAction::Close { key }]);
    }

    #[test]
    fn handle_echo_reaps_expired_flow_before_mac_mismatch_check() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V4 { guest: GUEST_V4, dest: REMOTE_V4 };
        let req = echo_request_bytes();

        harness.echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &req).expect("open");
        harness.actions.clear();

        let new_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x33]);
        harness.echo(ICMP_IDLE_TIMEOUT, new_mac, addrs, &req).expect("new mac after expiry");
        assert!(
            harness.actions.iter().any(|a| matches!(a, HostAction::Icmp(IcmpAction::Close { .. })))
        );
        assert!(
            harness
                .actions
                .iter()
                .any(|a| matches!(a, HostAction::Icmp(IcmpAction::EchoSend { .. })))
        );
    }

    #[test]
    fn build_error_suppresses_non_initial_ipv4_fragment_and_allows_first() {
        let config = Config::default();
        for (flags_frag, expect_error) in
            [(IPV4_FLAG_MORE_FRAGS, true), (1u16, false), (IPV4_FLAG_MORE_FRAGS | 1u16, false)]
        {
            let mut frag = vec![0u8; Ipv4Header::LEN + 8];
            let mut b = Ipv4Builder::new(&mut frag, IP_P_UDP, GUEST_V4, REMOTE_V4).expect("v4");
            b.flags_fragment_offset(flags_frag).payload_len(8);
            b.build().expect("build");
            assert_eq!(
                IcmpErrorKind::TimeExceeded
                    .build(&config, IpAddr::V4(GUEST_V4), TEST_GUEST_MAC, &frag)
                    .is_some(),
                expect_error,
                "flags_frag={flags_frag:#x}"
            );
        }
    }

    #[test]
    fn build_error_suppresses_non_unicast_ipv4_endpoints() {
        let config = Config::default();
        let subnet_bcast = Ipv4Addr::new(10, 0, 2, 255);
        let mcast = Ipv4Addr::new(224, 0, 0, 1);
        let class_e = Ipv4Addr::new(240, 0, 0, 1);
        for (src, dst) in [
            (Ipv4Addr::UNSPECIFIED, REMOTE_V4),
            (Ipv4Addr::LOCALHOST, REMOTE_V4),
            (mcast, REMOTE_V4),
            (class_e, REMOTE_V4),
            (Ipv4Addr::BROADCAST, REMOTE_V4),
            (subnet_bcast, REMOTE_V4),
            (GUEST_V4, Ipv4Addr::UNSPECIFIED),
            (GUEST_V4, mcast),
            (GUEST_V4, Ipv4Addr::BROADCAST),
            (GUEST_V4, subnet_bcast),
        ] {
            let pkt = v4_l3_pkt(IP_P_UDP, src, dst, &[0u8; 8]);
            assert!(
                IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port)
                    .build(&config, IpAddr::V4(src), TEST_GUEST_MAC, &pkt)
                    .is_none(),
                "expected suppression for {src} -> {dst}"
            );
        }

        // Loopback destinations from a valid guest source still elicit Port Unreachable.
        let to_loopback = v4_l3_pkt(IP_P_UDP, GUEST_V4, Ipv4Addr::new(127, 0, 0, 42), &[0u8; 8]);
        assert!(
            IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port)
                .build(&config, IpAddr::V4(GUEST_V4), TEST_GUEST_MAC, &to_loopback)
                .is_some()
        );
    }

    #[test]
    fn build_error_suppresses_non_unicast_ipv6_endpoints() {
        let config = Config::default();
        let mcast = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
        let v4_mapped = Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0xc633, 0x6401);
        for (src, dst) in [
            (Ipv6Addr::UNSPECIFIED, REMOTE_V6),
            (Ipv6Addr::LOCALHOST, REMOTE_V6),
            (mcast, REMOTE_V6),
            (v4_mapped, REMOTE_V6),
            (GUEST_V6, Ipv6Addr::UNSPECIFIED),
            (GUEST_V6, mcast),
            (GUEST_V6, v4_mapped),
        ] {
            let pkt = v6_l3_pkt(IP_P_UDP, src, dst, &[0u8; 8]);
            assert!(
                IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port)
                    .build(&config, IpAddr::V6(src), TEST_GUEST_MAC, &pkt)
                    .is_none(),
                "expected suppression for {src} -> {dst}"
            );
        }
    }

    #[test]
    fn send_port_unreachable_suppresses_mismatched_quote_source() {
        let mut harness = TestIcmp::new();
        let pkt = v4_l3_pkt(IP_P_UDP, Ipv4Addr::new(10, 0, 2, 99), REMOTE_V4, &[0u8; 8]);
        harness.send_error(
            IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port),
            IpAddr::V4(GUEST_V4),
            &pkt,
        );
        assert!(harness.actions.is_empty());
        assert_eq!(harness.stats.icmp_errors_suppressed, 1);
    }

    #[test]
    fn build_error_uses_virtual_dns_ip_as_source_when_targeted() {
        let config = Config::default();
        let v4 = config.ipv4.as_ref().expect("v4");
        let v6 = config.ipv6.as_ref().expect("v6");
        let kind = IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port);

        for (target, expected_src) in [(v4.dns, v4.dns), (REMOTE_V4, v4.gateway)] {
            let pkt = v4_l3_pkt(IP_P_UDP, GUEST_V4, target, &[0u8; 8]);
            let frame =
                kind.build(&config, IpAddr::V4(GUEST_V4), TEST_GUEST_MAC, &pkt).expect("err");
            let (_, ep) = EthernetFrame::parse(&frame).expect("eth");
            let Ipv4Packet { header: ip, .. } = Ipv4Packet::parse(ep).expect("ip4");
            assert_eq!(Ipv4Addr::from(ip.source_addr), expected_src, "target={target}");
        }

        for (target, expected_src) in [(v6.dns, v6.dns), (REMOTE_V6, v6.gateway)] {
            let pkt = v6_l3_pkt(IP_P_UDP, GUEST_V6, target, &[0u8; 8]);
            let frame =
                kind.build(&config, IpAddr::V6(GUEST_V6), TEST_GUEST_MAC, &pkt).expect("err");
            let (_, ep) = EthernetFrame::parse(&frame).expect("eth");
            let Ipv6Packet { header: ip, .. } = Ipv6Packet::parse(ep).expect("ip6");
            assert_eq!(Ipv6Addr::from(ip.source_addr), expected_src, "target={target}");
        }
    }

    #[test]
    fn build_error_uses_gateway_as_source_for_dns_ip_when_virtual_dns_disabled() {
        let config = Config { virtual_dns_enabled: false, ..Config::default() };
        let v4 = config.ipv4.as_ref().expect("v4");
        let v6 = config.ipv6.as_ref().expect("v6");
        let kind = IcmpErrorKind::TimeExceeded;

        let pkt4 = v4_l3_pkt(IP_P_UDP, GUEST_V4, v4.dns, &[0u8; 8]);
        let frame4 =
            kind.build(&config, IpAddr::V4(GUEST_V4), TEST_GUEST_MAC, &pkt4).expect("err4");
        let (_, ep4) = EthernetFrame::parse(&frame4).expect("eth4");
        assert_eq!(
            Ipv4Addr::from(Ipv4Packet::parse(ep4).expect("ip4").header.source_addr),
            v4.gateway
        );

        let pkt6 = v6_l3_pkt(IP_P_UDP, GUEST_V6, v6.dns, &[0u8; 8]);
        let frame6 =
            kind.build(&config, IpAddr::V6(GUEST_V6), TEST_GUEST_MAC, &pkt6).expect("err6");
        let (_, ep6) = EthernetFrame::parse(&frame6).expect("eth6");
        assert_eq!(
            Ipv6Addr::from(Ipv6Packet::parse(ep6).expect("ip6").header.source_addr),
            v6.gateway
        );
    }

    #[test]
    fn handle_echo_forwards_dedicated_dns_ip_when_virtual_dns_disabled() {
        let mut harness =
            TestIcmp::with_config(Config { virtual_dns_enabled: false, ..Config::default() });
        let v4 = harness.config.ipv4.clone().expect("v4");
        let v6 = harness.config.ipv6.clone().expect("v6");

        let req4 = echo_request_bytes();
        for (dest, expect_local) in [(v4.dns, false), (v4.gateway, true)] {
            harness.actions.clear();
            harness
                .echo(Duration::ZERO, TEST_GUEST_MAC, IpPair::V4 { guest: GUEST_V4, dest }, &req4)
                .expect("v4 echo");
            let is_local = matches!(harness.actions.as_slice(), [HostAction::SendGuestFrame(_)]);
            let is_fwd = matches!(
                harness.actions.as_slice(),
                [HostAction::Icmp(IcmpAction::EchoSend { .. })]
            );
            assert_eq!(is_local, expect_local, "v4 dest={dest} actions={:?}", harness.actions);
            assert_eq!(is_fwd, !expect_local, "v4 dest={dest} actions={:?}", harness.actions);
        }

        for (dest, expect_local) in [(v6.dns, false), (v6.gateway, true)] {
            harness.actions.clear();
            let req6 =
                echo_v6_bytes(GUEST_V6, dest, Icmpv6Type::EchoRequest as u8, 0, 7, 2, b"ping");
            harness
                .echo(Duration::ZERO, TEST_GUEST_MAC, IpPair::V6 { guest: GUEST_V6, dest }, &req6)
                .expect("v6 echo");
            let is_local = matches!(harness.actions.as_slice(), [HostAction::SendGuestFrame(_)]);
            let is_fwd = matches!(
                harness.actions.as_slice(),
                [HostAction::Icmp(IcmpAction::EchoSend { .. })]
            );
            assert_eq!(is_local, expect_local, "v6 dest={dest} actions={:?}", harness.actions);
            assert_eq!(is_fwd, !expect_local, "v6 dest={dest} actions={:?}", harness.actions);
        }
    }

    #[test]
    fn handle_echo_rejects_non_echo_and_nonzero_code_ipv6() {
        let mut harness = TestIcmp::new();
        let addrs = IpPair::V6 { guest: GUEST_V6, dest: REMOTE_V6 };
        for (kind, code) in
            [(Icmpv6Type::EchoReply as u8, 0u8), (Icmpv6Type::EchoRequest as u8, 1u8)]
        {
            let pkt = echo_v6_bytes(GUEST_V6, REMOTE_V6, kind, code, 7, 1, b"x");
            assert_eq!(
                harness.echo(Duration::ZERO, TEST_GUEST_MAC, addrs, &pkt),
                Err(DropReason::UnsupportedIcmpMessage),
                "kind={kind} code={code}"
            );
        }
    }

    #[test]
    fn build_error_truncates_oversized_v4_quote() {
        let config = Config::default();
        let v4_pkt = v4_l3_pkt(IP_P_UDP, GUEST_V4, REMOTE_V4, &[0u8; 200]);
        let v4_err = IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port)
            .build(&config, IpAddr::V4(GUEST_V4), TEST_GUEST_MAC, &v4_pkt)
            .expect("v4 err");
        let (_, ep4) = EthernetFrame::parse(&v4_err).expect("eth4");
        assert_eq!(Ipv4Packet::parse(ep4).expect("ip4").payload.len(), 36);
    }

    #[test]
    fn build_error_truncates_oversized_v6_quote() {
        let config = Config::default();
        let v6_pkt = v6_l3_pkt(IP_P_UDP, GUEST_V6, REMOTE_V6, &[0u8; 1400]);
        let v6_err = IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port)
            .build(&config, IpAddr::V6(GUEST_V6), TEST_GUEST_MAC, &v6_pkt)
            .expect("v6 err");
        let (_, ep6) = EthernetFrame::parse(&v6_err).expect("eth6");
        assert_eq!(Ipv6Packet::parse(ep6).expect("ip6").payload.len(), 1240);
    }

    #[test]
    fn capacity_eviction_closes_oldest_icmp_flow_before_new_send() {
        let mut harness = TestIcmp::new();
        let req = echo_request_bytes();

        let mut first_key = None;
        for i in 0..MAX_ICMP_FLOWS {
            let addrs = IpPair::V4 {
                guest: GUEST_V4,
                dest: Ipv4Addr::new(198, 51, (i / 254) as u8, (i % 254 + 1) as u8),
            };
            harness
                .echo(Duration::from_millis(i as u64), TEST_GUEST_MAC, addrs, &req)
                .expect("echo");
            if i == 0
                && let Some(HostAction::Icmp(IcmpAction::EchoSend { key, .. })) =
                    harness.actions.last()
            {
                first_key = Some(*key);
            }
            harness.actions.clear();
        }
        let oldest_key = first_key.expect("first key");
        let overflow_addrs = IpPair::V4 { guest: GUEST_V4, dest: Ipv4Addr::new(203, 0, 113, 1) };
        harness
            .echo(
                Duration::from_millis(MAX_ICMP_FLOWS as u64),
                TEST_GUEST_MAC,
                overflow_addrs,
                &req,
            )
            .expect("overflow");
        assert!(matches!(
            harness.actions.as_slice(),
            [
                HostAction::Icmp(IcmpAction::Close { key }),
                HostAction::Icmp(IcmpAction::EchoSend { key: new_key, .. })
            ] if *key == oldest_key && new_key.addrs == overflow_addrs
        ));
    }

    #[test]
    fn build_error_uses_link_local_gateway_for_link_local_ipv6_guest() {
        let config = Config::default();
        let guest_ll = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x10);
        let pkt = v6_l3_pkt(IP_P_UDP, guest_ll, REMOTE_V6, &[0u8; 8]);
        let frame = IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port)
            .build(&config, IpAddr::V6(guest_ll), TEST_GUEST_MAC, &pkt)
            .expect("icmpv6 error");
        let (_, ep) = EthernetFrame::parse(&frame).expect("eth");
        let ip = Ipv6Packet::parse(ep).expect("ip6");
        assert_eq!(Ipv6Addr::from(ip.header.source_addr), GATEWAY_LINK_LOCAL_IPV6);
        assert_eq!(Ipv6Addr::from(ip.header.dest_addr), guest_ll);
    }

    #[test]
    fn parse_host_icmp_reply_extracts_valid_v4_and_v6_replies() {
        let bare_v4 = echo_v4_bytes(IcmpType::EchoReply as u8, 0, 7, 0x0102, b"pong");
        let wrapped_v4 = v4_l3_pkt(IP_P_ICMP, Ipv4Addr::new(1, 1, 1, 1), GUEST_V4, &bare_v4);
        let mut bsd_v4 = wrapped_v4.clone();
        // BSD/Darwin host-order ip_len with header length subtracted (12 -> 0x0c00 BE).
        bsd_v4[2..4].copy_from_slice(&(bare_v4.len() as u16).to_le_bytes());
        let bare_v6 = echo_v4_bytes(Icmpv6Type::EchoReply as u8, 0, 7, 0x0102, b"pong");
        let expected = Some(HostIcmpReply { ident: 7, seq_no: 0x0102, data: b"pong" });

        for (label, raw, family) in [
            ("bare_v4", bare_v4.as_slice(), IpFamily::V4),
            ("wrapped_v4", wrapped_v4.as_slice(), IpFamily::V4),
            ("bsd_host_order_v4", bsd_v4.as_slice(), IpFamily::V4),
            ("bare_v6", bare_v6.as_slice(), IpFamily::V6),
        ] {
            assert_eq!(HostIcmpReply::parse(raw, family), expected, "{label}");
        }
    }

    #[test]
    fn parse_host_icmp_reply_rejects_invalid_or_truncated_inputs() {
        let bare = echo_v4_bytes(IcmpType::EchoReply as u8, 0, 7, 1, b"pong");
        let wrapped = v4_l3_pkt(IP_P_ICMP, Ipv4Addr::new(1, 1, 1, 1), GUEST_V4, &bare);
        let mut truncated_v4_opts = wrapped[..22].to_vec();
        truncated_v4_opts[0] = 0x46;
        let truncated_v4_icmp = wrapped[..Ipv4Header::LEN + IcmpHeader::LEN - 1].to_vec();
        let non_icmp_wrapped = v4_l3_pkt(IP_P_UDP, Ipv4Addr::new(1, 1, 1, 1), GUEST_V4, &bare);

        for (label, raw, family) in [
            (
                "wrong_type_v4",
                echo_v4_bytes(IcmpType::EchoRequest as u8, 0, 7, 1, b"x"),
                IpFamily::V4,
            ),
            (
                "nonzero_code_v4",
                echo_v4_bytes(IcmpType::EchoReply as u8, 1, 7, 1, b"x"),
                IpFamily::V4,
            ),
            ("truncated_v4_icmp", truncated_v4_icmp, IpFamily::V4),
            ("truncated_v4_opts", truncated_v4_opts, IpFamily::V4),
            ("non_icmp_wrapped", non_icmp_wrapped, IpFamily::V4),
            ("short_v4", vec![0u8; 4], IpFamily::V4),
            (
                "wrong_type_v6",
                echo_v4_bytes(Icmpv6Type::EchoRequest as u8, 0, 7, 1, b"x"),
                IpFamily::V6,
            ),
            (
                "nonzero_code_v6",
                echo_v4_bytes(Icmpv6Type::EchoReply as u8, 1, 7, 1, b"x"),
                IpFamily::V6,
            ),
            ("short_v6", vec![0u8; 4], IpFamily::V6),
        ] {
            assert_eq!(HostIcmpReply::parse(&raw, family), None, "{label}");
        }
    }
}
