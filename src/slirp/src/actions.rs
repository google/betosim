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

//! Public address types, host I/O actions, and completion events for the sans-IO SLIRP core.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

use bytes::Bytes;
use netsim_packets::{IPV6_MIN_MTU, Icmpv6Header, IpHeaderRef, Ipv6Header};

/// RFC 792 quotes the invoking IPv4 header plus the first 8 bytes of payload.
pub const ICMPV4_ERROR_QUOTE_LEN: usize = 8;
/// RFC 4443 section 2.4(c): quote as much of the invoking packet as fits within
/// the 1,280-byte IPv6 minimum MTU after outer IPv6 and ICMPv6 headers.
pub const ICMPV6_ERROR_QUOTE_LEN: usize = IPV6_MIN_MTU - 2 * Ipv6Header::LEN - Icmpv6Header::LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IpFamily {
    V4,
    V6,
}

impl IpFamily {
    pub const fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => Self::V4,
            IpAddr::V6(_) => Self::V6,
        }
    }
}

/// Bounded detached prefix of an invoking IP packet for ICMP error replies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotedPacket(Bytes);

impl QuotedPacket {
    /// Returns a bounded, detached prefix when `raw_l3` begins with a valid IPv4
    /// or IPv6 header, or `None` if `raw_l3` cannot be quoted.
    pub fn from_l3(raw_l3: &[u8]) -> Option<Self> {
        let cap = match IpHeaderRef::parse_prefix(raw_l3)? {
            IpHeaderRef::V4(hdr) => {
                let total_len = usize::from(hdr.total_length.get());
                hdr.header_length().saturating_add(ICMPV4_ERROR_QUOTE_LEN).min(total_len)
            }
            IpHeaderRef::V6(hdr) => {
                Ipv6Header::LEN + usize::from(hdr.payload_length.get()).min(ICMPV6_ERROR_QUOTE_LEN)
            }
        };
        raw_l3.get(..raw_l3.len().min(cap)).map(Bytes::copy_from_slice).map(Self)
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }
}

/// Same-family `(guest, dest)` IP pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IpPair {
    V4 { guest: Ipv4Addr, dest: Ipv4Addr },
    V6 { guest: Ipv6Addr, dest: Ipv6Addr },
}

impl IpPair {
    pub const fn guest(self) -> IpAddr {
        match self {
            IpPair::V4 { guest, .. } => IpAddr::V4(guest),
            IpPair::V6 { guest, .. } => IpAddr::V6(guest),
        }
    }

    pub const fn dest(self) -> IpAddr {
        match self {
            IpPair::V4 { dest, .. } => IpAddr::V4(dest),
            IpPair::V6 { dest, .. } => IpAddr::V6(dest),
        }
    }

    pub const fn with_ports(self, guest_port: u16, dest_port: u16) -> SocketPair {
        match self {
            IpPair::V4 { guest, dest } => SocketPair::v4(
                SocketAddrV4::new(guest, guest_port),
                SocketAddrV4::new(dest, dest_port),
            ),
            IpPair::V6 { guest, dest } => SocketPair::v6(
                SocketAddrV6::new(guest, guest_port, 0, 0),
                SocketAddrV6::new(dest, dest_port, 0, 0),
            ),
        }
    }
}

/// Same-family `(guest, dest)` transport endpoint pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SocketPair {
    V4 { guest: SocketAddrV4, dest: SocketAddrV4 },
    V6 { guest: SocketAddrV6, dest: SocketAddrV6 },
}

impl SocketPair {
    pub const fn v4(guest: SocketAddrV4, dest: SocketAddrV4) -> Self {
        Self::V4 { guest, dest }
    }

    pub const fn v6(guest: SocketAddrV6, dest: SocketAddrV6) -> Self {
        Self::V6 { guest, dest }
    }

    pub const fn guest(self) -> SocketAddr {
        match self {
            SocketPair::V4 { guest, .. } => SocketAddr::V4(guest),
            SocketPair::V6 { guest, .. } => SocketAddr::V6(guest),
        }
    }

    pub const fn dest(self) -> SocketAddr {
        match self {
            SocketPair::V4 { dest, .. } => SocketAddr::V4(dest),
            SocketPair::V6 { dest, .. } => SocketAddr::V6(dest),
        }
    }

    pub const fn guest_ip(self) -> IpAddr {
        self.guest().ip()
    }

    pub const fn dest_ip(self) -> IpAddr {
        self.dest().ip()
    }

    pub const fn dest_port(self) -> u16 {
        self.dest().port()
    }

    pub const fn ips(self) -> IpPair {
        match self {
            SocketPair::V4 { guest, dest } => IpPair::V4 { guest: *guest.ip(), dest: *dest.ip() },
            SocketPair::V6 { guest, dest } => IpPair::V6 { guest: *guest.ip(), dest: *dest.ip() },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TcpFlowKey {
    pub pair: SocketPair,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UdpFlowKey {
    pub guest: SocketAddr,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IcmpFlowKey {
    pub addrs: IpPair,
    pub guest_id: u16,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DnsQueryId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectRoute {
    Direct(SocketAddr),
    ViaProxy(SocketAddr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpConnectResult {
    Connected,
    Failed,
    HostUnreachable,
    NetworkUnreachable,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TcpAction {
    Connect { key: TcpFlowKey, route: ConnectRoute },
    Send { key: TcpFlowKey, data: Bytes },
    ShutdownWrite { key: TcpFlowKey },
    Close { key: TcpFlowKey },
    GrantReadCredits { key: TcpFlowKey, chunks: usize },
}

#[derive(Debug, PartialEq, Eq)]
pub enum UdpAction {
    Send { key: UdpFlowKey, target: SocketAddr, payload: Bytes, offending_l3: QuotedPacket },
    Close { key: UdpFlowKey },
}

#[derive(Debug, PartialEq, Eq)]
pub enum DnsAction {
    Query { id: DnsQueryId, servers: Vec<SocketAddr>, query: Bytes },
    Cancel { id: DnsQueryId },
}

#[derive(Debug, PartialEq, Eq)]
pub enum IcmpAction {
    EchoSend { key: IcmpFlowKey, target_ip: IpAddr, payload: Bytes },
    Close { key: IcmpFlowKey },
}

/// Host I/O operations requested by the sans-IO SLIRP core.
///
/// The core tracks finite fallback deadlines on connects and terminal uplink
/// drains, but relies on the shell to deliver the matching [`HostEvent`] once
/// each requested operation finishes:
/// - [`TcpAction::Connect`] expects one [`TcpEvent::ConnectFinished`] (unless canceled by
///   [`TcpAction::Close`]).
/// - [`TcpAction::Send`] expects one [`TcpEvent::WriteReady`] (or [`TcpEvent::Reset`] on failure).
/// - [`TcpAction::GrantReadCredits`] authorizes `chunks` [`TcpEvent::Data`] deliveries (or
///   `Eof`/`Reset`).
/// - [`DnsAction::Query`] expects one [`DnsEvent::Reply`] or [`DnsEvent::Failed`] (unless canceled
///   by [`DnsAction::Cancel`], which is idempotent for races with `poll()`).
/// - [`UdpAction::Send`] and [`IcmpAction::EchoSend`] deliver replies via [`UdpEvent`] and
///   [`IcmpEvent`] until closed.
#[derive(Debug, PartialEq, Eq)]
pub enum HostAction {
    SendGuestFrame(Bytes),
    Tcp(TcpAction),
    Udp(UdpAction),
    Dns(DnsAction),
    Icmp(IcmpAction),
}

#[derive(Debug, PartialEq, Eq)]
pub enum TcpEvent {
    ConnectFinished { key: TcpFlowKey, result: TcpConnectResult },
    Data { key: TcpFlowKey, data: Bytes },
    Eof { key: TcpFlowKey },
    Reset { key: TcpFlowKey },
    WriteReady { key: TcpFlowKey },
}

#[derive(Debug, PartialEq, Eq)]
pub enum UdpEvent {
    Datagram { key: UdpFlowKey, from: SocketAddr, payload: Bytes },
    PortUnreachable { key: UdpFlowKey, offending_l3: QuotedPacket },
}

#[derive(Debug, PartialEq, Eq)]
pub enum DnsEvent {
    Reply { id: DnsQueryId, payload: Bytes },
    Failed { id: DnsQueryId },
}

impl DnsEvent {
    pub const fn id(&self) -> DnsQueryId {
        match *self {
            Self::Reply { id, .. } | Self::Failed { id } => id,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum IcmpEvent {
    EchoReply { key: IcmpFlowKey, seq_no: u16, data: Bytes },
}

/// Host I/O completions delivered back into the sans-IO SLIRP core.
#[derive(Debug, PartialEq, Eq)]
pub enum HostEvent {
    Tcp(TcpEvent),
    Udp(UdpEvent),
    Dns(DnsEvent),
    Icmp(IcmpEvent),
}

#[cfg(test)]
mod tests {
    use netsim_packets::{IP_P_UDP, Ipv4Builder, Ipv4Header, Ipv6Builder};

    use super::*;

    #[test]
    fn quoted_packet_bounds_v4_v6_and_rejects_malformed_prefixes() {
        let mut v4_pkt = vec![0u8; Ipv4Header::LEN + 1400];
        let mut b4 = Ipv4Builder::new(
            &mut v4_pkt,
            IP_P_UDP,
            Ipv4Addr::new(10, 0, 2, 16),
            Ipv4Addr::new(198, 51, 100, 10),
        )
        .expect("v4");
        b4.payload_len(1400);
        b4.build().expect("build v4");
        assert_eq!(QuotedPacket::from_l3(&v4_pkt).expect("v4 quote").as_bytes().len(), 28);

        let mut v6_pkt = vec![0u8; Ipv6Header::LEN + 1400];
        let mut b6 = Ipv6Builder::new(
            &mut v6_pkt,
            IP_P_UDP,
            Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10),
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1),
        )
        .expect("v6");
        b6.payload_len(1400);
        b6.build().expect("build v6");
        assert_eq!(QuotedPacket::from_l3(&v6_pkt).expect("v6 quote").as_bytes().len(), 1232);

        for raw in [&[0u8; 4][..], &[0x65; 20]] {
            assert_eq!(QuotedPacket::from_l3(raw), None);
        }
    }
}
