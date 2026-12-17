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

#![cfg_attr(windows, allow(dead_code))]

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use libslirp_rs::{LibSlirp, SlirpConfig};
use netsim_packets::{
    ArpPacket, EthernetPacket, IP_P_ICMPV6, IP_P_UDP, IcmpType, Icmpv6Header, Icmpv6Type,
    Icmpv6UnreachableCode, IpPacket, Ipv6Header, MacAddr, NDP_HOP_LIMIT, PacketBuilder,
    PrefixInformationOption, RdnssOption, RouterAdvertisement, TransportPacket, arp_op, ether_type,
    na_flags, ndp_option, parse,
};

/// RFC 4443 §2.1 reserves ICMPv6 types 0..=127 for error messages and 128..=255
/// for informational messages.
const ICMPV6_INFO_TYPE_MIN: u8 = 128;

pub const PAYLOAD: &[u8; 23] = b"Hello, UDP echo server!";
pub const PAYLOAD_PONG: &[u8; 23] = b"Hello, UDP echo client!";

/// Unified open file descriptor count for detecting FD leaks.
///
/// NOTE: Because `/proc/self/fd` is shared across the entire process, tests
/// that assert FD leak freedom MUST be executed serially (`--test-threads=1`).
#[cfg(target_os = "linux")]
pub fn count_open_fds() -> io::Result<usize> {
    let entries = std::fs::read_dir("/proc/self/fd")?;
    Ok(entries.count())
}

#[cfg(not(target_os = "linux"))]
pub fn count_open_fds() -> io::Result<usize> {
    Ok(0)
}

/// RAII Mock UDP/DNS Server that joins its worker thread upon shutdown or drop.
pub struct MockServer {
    addr: SocketAddr,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    /// Creates a one-shot IPv4 UDP echo server.
    pub fn echo_ipv4() -> io::Result<Self> {
        Self::spawn_echo("0.0.0.0:0")
    }

    /// Creates a one-shot IPv6 UDP echo server.
    pub fn echo_ipv6() -> io::Result<Self> {
        Self::spawn_echo("[::]:0")
    }

    /// Creates a one-shot IPv4 DNS server on localhost.
    pub fn dns_ipv4() -> io::Result<Self> {
        Self::spawn_dns("127.0.0.1:0")
    }

    /// Creates a one-shot IPv6 DNS server on localhost.
    pub fn dns_ipv6() -> io::Result<Self> {
        Self::spawn_dns("[::1]:0")
    }

    fn spawn_echo(bind_addr: &str) -> io::Result<Self> {
        let socket = UdpSocket::bind(bind_addr)?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        let addr = socket.local_addr()?;
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 1024];
            if let Ok((len, client_addr)) = socket.recv_from(&mut buf) {
                let data = &buf[..len];
                assert_eq!(data, PAYLOAD);
                let _ = socket.send_to(PAYLOAD_PONG, client_addr);
            }
        });
        Ok(Self { addr, handle: Some(handle) })
    }

    fn spawn_dns(bind_addr: &str) -> io::Result<Self> {
        let socket = UdpSocket::bind(bind_addr)?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        let addr = socket.local_addr()?;
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 1024];
            if let Ok((len, client_addr)) = socket.recv_from(&mut buf) {
                assert_eq!(&buf[..len], PAYLOAD);
                let _ = socket.send_to(PAYLOAD_PONG, client_addr);
            }
        });
        Ok(Self { addr, handle: Some(handle) })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn join(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.join().unwrap();
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Represents a received UDP packet decoded from guest Ethernet frames.
#[derive(Clone, Debug)]
pub struct UdpReply {
    pub source_ip: IpAddr,
    pub destination_ip: IpAddr,
    pub source_port: u16,
    pub destination_port: u16,
    pub payload: Vec<u8>,
}

impl UdpReply {
    /// Asserts all reply fields against expected values with clear diagnostic
    /// messages.
    pub fn assert_matches(
        &self,
        expected_src_ip: impl Into<IpAddr>,
        expected_dst_ip: impl Into<IpAddr>,
        expected_src_port: u16,
        expected_dst_port: u16,
        expected_payload: &[u8],
    ) {
        assert_eq!(self.source_ip, expected_src_ip.into(), "source IP mismatch");
        assert_eq!(self.destination_ip, expected_dst_ip.into(), "destination IP mismatch");
        assert_eq!(self.source_port, expected_src_port, "source port mismatch");
        assert_eq!(self.destination_port, expected_dst_port, "destination port mismatch");
        assert_eq!(self.payload, expected_payload, "payload mismatch");
    }
}

const NDP_OPTION_LEN_UNIT_BYTES: usize = 8;

/// Parsed ICMPv6 RDNSS option (RFC 8106) carried in a Router Advertisement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RdnssOptionRecord {
    lifetime: u32,
    dns_servers: Vec<Ipv6Addr>,
}

/// Parsed ICMPv6 Router Advertisement packet observed from LibSlirp.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RouterAdvertisementPacket {
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    router_lifetime: u16,
    prefixes: Vec<(u8, Ipv6Addr)>,
    rdnss: Option<RdnssOptionRecord>,
}

/// Parses an ICMPv6 Router Advertisement body and its NDP options.
fn parse_router_advertisement(
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    icmpv6_header: &Icmpv6Header,
    icmpv6_payload: &[u8],
) -> Option<RouterAdvertisementPacket> {
    let ra_len = std::mem::size_of::<RouterAdvertisement>();
    let _ra = RouterAdvertisement::parse(icmpv6_payload.get(..ra_len)?)?;
    let (_, _, router_lifetime) = icmpv6_header.ra_fields();

    let mut prefixes = Vec::new();
    let mut rdnss = None;
    let mut rest = icmpv6_payload.get(ra_len..)?;
    while !rest.is_empty() {
        let opt_type = *rest.first()?;
        let opt_len_units = *rest.get(1)?;
        let opt_len = usize::from(opt_len_units).checked_mul(NDP_OPTION_LEN_UNIT_BYTES)?;
        if opt_len < NDP_OPTION_LEN_UNIT_BYTES || rest.len() < opt_len {
            return None;
        }
        let opt_bytes = rest.get(..opt_len)?;
        match opt_type {
            ndp_option::PREFIX_INFORMATION => {
                if opt_len_units != PrefixInformationOption::LENGTH_UNITS {
                    return None;
                }
                let pio = PrefixInformationOption::parse(opt_bytes)?;
                prefixes.push((pio.prefix_length, Ipv6Addr::from(pio.prefix)));
            }
            ndp_option::RDNSS => {
                if opt_len_units < RdnssOption::LENGTH_UNITS
                    || !(opt_len_units - RdnssOption::LENGTH_UNITS).is_multiple_of(2)
                {
                    return None;
                }
                let rdnss_opt = RdnssOption::parse(opt_bytes)?;
                let (extra_addrs, remainder) =
                    opt_bytes.get(std::mem::size_of::<RdnssOption>()..)?.as_chunks::<16>();
                if !remainder.is_empty() {
                    return None;
                }
                let dns_servers = rdnss_opt
                    .dns_servers
                    .iter()
                    .chain(extra_addrs)
                    .copied()
                    .map(Ipv6Addr::from)
                    .collect();
                rdnss = Some(RdnssOptionRecord { lifetime: rdnss_opt.lifetime.get(), dns_servers });
            }
            _ => {}
        }
        rest = rest.get(opt_len..)?;
    }

    Some(RouterAdvertisementPacket { src_ip, dst_ip, router_lifetime, prefixes, rdnss })
}

/// BDD World managing test state, MockServers, LibSlirp, and step assertions.
pub struct World {
    pub slirp: Option<LibSlirp>,
    pub rx: Option<mpsc::Receiver<Bytes>>,
    pub servers: Vec<MockServer>,
    pub replies: Vec<UdpReply>,
    ra_packets: Vec<RouterAdvertisementPacket>,
    icmpv4_unreach_codes: Vec<u8>,
    icmpv6_unreach_codes: Vec<u8>,
    icmpv6_error_count: usize,
    icmpv6_ns_targets: Vec<Ipv6Addr>,
    initial_fd_count: usize,
    next_guest_port: u16,
}

impl World {
    pub const GUEST_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
    pub const GUEST_IPV6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x15);
    pub const VHOST_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
    pub const VHOST_IPV6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x2);
    const VHOST_LINK_LOCAL: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x2);
    pub const VNAMESERVER_IPV4_1: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
    pub const VNAMESERVER_IPV4_2: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 4);
    pub const VNAMESERVER_IPV6_1: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x3);
    pub const VNAMESERVER_IPV6_2: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x4);
    pub const VNAMESERVER_IPV6: Ipv6Addr = Self::VNAMESERVER_IPV6_1;

    const ALL_NODES_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    const ALL_ROUTERS_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
    const ALL_ROUTERS_MAC: [u8; 6] = [0x33, 0x33, 0x00, 0x00, 0x00, 0x02];
    const SLAAC_PREFIX: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0);
    const SLAAC_PREFIX_LEN: u8 = 64;
    pub const GUEST_MAC: [u8; 6] = [1, 2, 3, 4, 5, 6];
    pub const VHOST_MAC: [u8; 6] = [7, 8, 9, 10, 11, 12];
    pub const DNS_PORT: u16 = 53;
    const EPHEMERAL_PORT_START: u16 = 49152;

    /// Initializes a new BDD World and captures baseline FD counts.
    pub fn new() -> Self {
        let initial_fd_count = count_open_fds().unwrap();
        Self {
            slirp: None,
            rx: None,
            servers: Vec::new(),
            replies: Vec::new(),
            ra_packets: Vec::new(),
            icmpv4_unreach_codes: Vec::new(),
            icmpv6_unreach_codes: Vec::new(),
            icmpv6_error_count: 0,
            icmpv6_ns_targets: Vec::new(),
            initial_fd_count,
            next_guest_port: Self::EPHEMERAL_PORT_START,
        }
    }

    /// Allocates the next dynamic ephemeral guest source port.
    pub fn next_guest_port(&mut self) -> u16 {
        let port = self.next_guest_port;
        self.next_guest_port =
            self.next_guest_port.checked_add(1).unwrap_or(Self::EPHEMERAL_PORT_START);
        port
    }

    // =========================================================================
    // Given Steps (Environment & Configuration)
    // =========================================================================

    /// Given a running LibSlirp stack with default configuration.
    pub fn given_default_slirp(&mut self) {
        self.given_slirp(SlirpConfig::default());
    }

    /// Given a running LibSlirp stack with the specified configuration.
    pub fn given_slirp(&mut self, config: SlirpConfig) {
        let (tx, rx) = mpsc::channel::<Bytes>();
        let slirp = LibSlirp::new(config, Box::new(tx), None, None);
        self.slirp = Some(slirp);
        self.rx = Some(rx);
    }

    /// Given a running IPv4 UDP echo server on the host.
    pub fn given_ipv4_echo_server(&mut self) -> usize {
        let server = MockServer::echo_ipv4().expect("Failed to start IPv4 echo server");
        self.servers.push(server);
        self.servers.len() - 1
    }

    /// Given a running IPv6 UDP echo server on the host.
    pub fn given_ipv6_echo_server(&mut self) -> usize {
        let server = MockServer::echo_ipv6().expect("Failed to start IPv6 echo server");
        self.servers.push(server);
        self.servers.len() - 1
    }

    /// Given a running IPv4 DNS server on the host.
    pub fn given_ipv4_dns_server(&mut self) -> usize {
        let server = MockServer::dns_ipv4().expect("Failed to start IPv4 DNS server");
        self.servers.push(server);
        self.servers.len() - 1
    }

    /// Given a running IPv6 DNS server on the host.
    pub fn given_ipv6_dns_server(&mut self) -> usize {
        let server = MockServer::dns_ipv6().expect("Failed to start IPv6 DNS server");
        self.servers.push(server);
        self.servers.len() - 1
    }

    /// Given a LibSlirp stack configured with the specified host DNS servers.
    pub fn given_slirp_with_dns(&mut self, server_indices: &[usize]) {
        let host_dns = server_indices.iter().map(|&idx| self.server_addr(idx)).collect();
        self.given_slirp(SlirpConfig { host_dns, ..Default::default() });
    }

    /// Returns the socket address of a registered mock server.
    pub fn server_addr(&self, index: usize) -> SocketAddr {
        self.servers[index].addr()
    }

    /// Returns the port of a registered mock server.
    pub fn server_port(&self, index: usize) -> u16 {
        self.servers[index].port()
    }

    // =========================================================================
    // When Steps (Actions & Packet Transmission)
    // =========================================================================

    /// When the guest transmits an IPv4 UDP packet.
    pub fn when_send_ipv4_udp(
        &self,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) {
        let pkt = PacketBuilder::new(Self::VHOST_MAC, Self::GUEST_MAC, ether_type::IPV4)
            .ipv4(Self::GUEST_IPV4.octets(), dst_ip.octets(), IP_P_UDP)
            .udp(src_port, dst_port)
            .payload(payload);
        self.send_packet(pkt);
    }

    /// When the guest transmits an IPv6 UDP packet.
    pub fn when_send_ipv6_udp(
        &self,
        dst_ip: Ipv6Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) {
        let pkt = PacketBuilder::new(Self::VHOST_MAC, Self::GUEST_MAC, ether_type::IPV6)
            .ipv6(Self::GUEST_IPV6.octets(), dst_ip.octets(), IP_P_UDP)
            .udp(src_port, dst_port)
            .payload(payload);
        self.send_packet(pkt);
    }

    /// When the guest sends an ICMPv6 Router Solicitation to trigger an
    /// immediate Router Advertisement.
    pub fn when_send_router_solicitation(&self) {
        let pkt = PacketBuilder::new(Self::ALL_ROUTERS_MAC, Self::GUEST_MAC, ether_type::IPV6)
            .ipv6(Self::GUEST_IPV6.octets(), Self::ALL_ROUTERS_MULTICAST.octets(), IP_P_ICMPV6)
            .hop_limit(NDP_HOP_LIMIT)
            .icmpv6(Icmpv6Type::RouterSolicitation as u8, 0, [0; 4])
            .payload(&[]);
        self.send_packet(pkt);
    }

    /// When waiting for at least `expected_count` Router Advertisements within `timeout`.
    pub fn when_collect_ras(&mut self, expected_count: usize, timeout: Duration) {
        self.when_collect_until(timeout, |w| w.ra_packets.len() >= expected_count);
    }

    fn send_packet(&self, pkt: Vec<u8>) {
        if let Some(slirp) = &self.slirp {
            slirp.input(Bytes::from(pkt));
        }
    }

    /// When receiving a single UDP reply from the network stack.
    pub fn when_receive_reply(&mut self, timeout: Duration) -> &UdpReply {
        self.when_collect_replies(1, timeout);
        self.replies.first().expect("Expected at least one UDP reply")
    }

    /// When collecting multiple UDP replies from the network stack within a
    /// timeout.
    pub fn when_collect_replies(&mut self, expected_count: usize, timeout: Duration) {
        self.when_collect_until(timeout, |w| w.replies.len() >= expected_count);
    }

    /// When waiting for at least one ICMPv6 Destination Unreachable packet
    /// within a timeout.
    pub fn when_wait_for_icmpv6_unreach(&mut self, timeout: Duration) {
        self.when_collect_until(timeout, |w| !w.icmpv6_unreach_codes.is_empty());
    }

    fn when_collect_until(&mut self, timeout: Duration, mut stop: impl FnMut(&Self) -> bool) {
        let start = Instant::now();
        while start.elapsed() < timeout && !stop(self) {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break;
            }

            let Some(rx) = self.rx.as_ref() else {
                break;
            };

            match rx.recv_timeout(remaining.min(Duration::from_millis(500))) {
                Ok(bytes) => {
                    if let Some(packet) = parse(&bytes) {
                        if let EthernetPacket::Untagged { frame, payload } = &packet.ethernet
                            && frame.ethertype.get() == ether_type::ARP
                            && let Some(arp_packet) = ArpPacket::parse(payload)
                        {
                            self.handle_arp_request(&arp_packet);
                        }

                        if let Some(ip) = &packet.ip {
                            match ip {
                                IpPacket::V4(ipv4_header, _) => {
                                    if let Some(TransportPacket::Udp(udp_header, udp_payload)) =
                                        &packet.transport
                                    {
                                        self.replies.push(UdpReply {
                                            source_ip: IpAddr::V4(Ipv4Addr::from(
                                                ipv4_header.source_addr,
                                            )),
                                            destination_ip: IpAddr::V4(Ipv4Addr::from(
                                                ipv4_header.dest_addr,
                                            )),
                                            source_port: udp_header.source_port.get(),
                                            destination_port: udp_header.dest_port.get(),
                                            payload: udp_payload.to_vec(),
                                        });
                                    }
                                    if let Some(TransportPacket::Icmp(icmp_header, _)) =
                                        &packet.transport
                                        && icmp_header.icmp_type == IcmpType::DestUnreachable as u8
                                    {
                                        self.icmpv4_unreach_codes.push(icmp_header.icmp_code);
                                    }
                                }
                                IpPacket::V6(ipv6_header, _) => {
                                    if let Some(TransportPacket::Udp(udp_header, udp_payload)) =
                                        &packet.transport
                                    {
                                        self.replies.push(UdpReply {
                                            source_ip: IpAddr::V6(Ipv6Addr::from(
                                                ipv6_header.source_addr,
                                            )),
                                            destination_ip: IpAddr::V6(Ipv6Addr::from(
                                                ipv6_header.dest_addr,
                                            )),
                                            source_port: udp_header.source_port.get(),
                                            destination_port: udp_header.dest_port.get(),
                                            payload: udp_payload.to_vec(),
                                        });
                                    } else if let Some(TransportPacket::Icmpv6(
                                        icmpv6_header,
                                        icmpv6_payload,
                                    )) = &packet.transport
                                        && let EthernetPacket::Untagged { frame, .. } =
                                            &packet.ethernet
                                    {
                                        if icmpv6_header.icmpv6_type < ICMPV6_INFO_TYPE_MIN {
                                            self.icmpv6_error_count += 1;
                                            if icmpv6_header.icmpv6_type
                                                == Icmpv6Type::DestinationUnreachable as u8
                                            {
                                                self.icmpv6_unreach_codes
                                                    .push(icmpv6_header.icmpv6_code);
                                            }
                                        } else if icmpv6_header.icmpv6_type
                                            == Icmpv6Type::RouterAdvertisement as u8
                                            && let Some(ra) = parse_router_advertisement(
                                                Ipv6Addr::from(ipv6_header.source_addr),
                                                Ipv6Addr::from(ipv6_header.dest_addr),
                                                icmpv6_header,
                                                icmpv6_payload,
                                            )
                                        {
                                            self.ra_packets.push(ra);
                                        } else if icmpv6_header.icmpv6_type
                                            == Icmpv6Type::NeighborSolicitation as u8
                                            && let Some(target) = icmpv6_payload
                                                .get(..16)
                                                .and_then(|addr| <[u8; 16]>::try_from(addr).ok())
                                        {
                                            self.icmpv6_ns_targets.push(Ipv6Addr::from(target));
                                        }
                                        self.handle_ndp_request(
                                            frame.src_addr,
                                            ipv6_header,
                                            icmpv6_header,
                                            icmpv6_payload,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    /// When shutting down the LibSlirp network stack.
    pub fn when_shutdown_slirp(&mut self) {
        if let Some(slirp) = self.slirp.take() {
            slirp.shutdown();
        }
    }

    fn handle_arp_request(&self, arp_packet: &ArpPacket) {
        if arp_packet.opcode.get() == arp_op::REQUEST
            && arp_packet.target_protocol_addr == Self::GUEST_IPV4.octets()
        {
            let sender_mac = arp_packet.sender_hardware_addr;
            let reply = PacketBuilder::new(sender_mac.bytes, Self::GUEST_MAC, ether_type::ARP)
                .arp(
                    arp_op::REPLY,
                    Self::GUEST_MAC,
                    Self::GUEST_IPV4.octets(),
                    sender_mac.bytes,
                    arp_packet.sender_protocol_addr,
                )
                .build();
            self.send_packet(reply);
        }
    }

    fn handle_ndp_request(
        &self,
        source_mac: MacAddr,
        ipv6_header: &Ipv6Header,
        icmpv6_header: &Icmpv6Header,
        icmpv6_payload: &[u8],
    ) {
        if icmpv6_header.icmpv6_type != Icmpv6Type::NeighborSolicitation as u8 {
            return;
        }
        // `Icmpv6Header` already consumed the solicitation's 4 reserved bytes as
        // its `rest` field, so the target address starts the payload. A short
        // solicitation is simply ignored.
        let Some(target_addr) =
            icmpv6_payload.get(..16).and_then(|addr| <[u8; 16]>::try_from(addr).ok())
        else {
            return;
        };
        if Ipv6Addr::from(target_addr) == Self::GUEST_IPV6 {
            // The advertisement body is the target address followed by the
            // Target Link-Layer Address option, which is what lets the peer
            // populate its neighbor cache without a second round trip.
            let mut advertisement = Vec::with_capacity(24);
            advertisement.extend_from_slice(&Self::GUEST_IPV6.octets());
            advertisement.extend_from_slice(&[ndp_option::TARGET_LINK_LAYER_ADDR, 1]);
            advertisement.extend_from_slice(&Self::GUEST_MAC);

            let reply = PacketBuilder::new(source_mac.bytes, Self::GUEST_MAC, ether_type::IPV6)
                .ipv6(Self::GUEST_IPV6.octets(), ipv6_header.source_addr, IP_P_ICMPV6)
                .hop_limit(NDP_HOP_LIMIT)
                .icmpv6(
                    Icmpv6Type::NeighborAdvertisement as u8,
                    0,
                    [na_flags::SOLICITED | na_flags::OVERRIDE, 0, 0, 0],
                )
                .payload(&advertisement);
            self.send_packet(reply);
        }
    }

    // =========================================================================
    // Then Steps (Assertions & Verifications)
    // =========================================================================

    /// Then the received reply matches the expected header and payload.
    pub fn then_received_reply_matches(
        &self,
        expected_src_ip: impl Into<IpAddr>,
        expected_dst_ip: impl Into<IpAddr>,
        expected_src_port: u16,
        expected_dst_port: u16,
        expected_payload: &[u8],
    ) {
        let reply = self.replies.first().expect("No UDP replies were received");
        reply.assert_matches(
            expected_src_ip,
            expected_dst_ip,
            expected_src_port,
            expected_dst_port,
            expected_payload,
        );
    }

    /// Then the received reply on the specified destination port matches.
    pub fn then_received_reply_on_port_matches(
        &self,
        dst_port: u16,
        expected_src_ip: impl Into<IpAddr>,
        expected_dst_ip: impl Into<IpAddr>,
        expected_src_port: u16,
        expected_payload: &[u8],
    ) {
        let reply = self
            .replies
            .iter()
            .find(|r| r.destination_port == dst_port)
            .unwrap_or_else(|| panic!("No reply received on destination port {dst_port}"));
        reply.assert_matches(
            expected_src_ip,
            expected_dst_ip,
            expected_src_port,
            dst_port,
            expected_payload,
        );
    }

    /// Then no UDP replies were received from the network stack.
    pub fn then_no_replies_received(&self) {
        assert!(
            self.replies.is_empty(),
            "Expected no UDP replies, but received {} reply/replies: {:?}",
            self.replies.len(),
            self.replies
        );
    }

    /// Then at least one ICMPv6 Destination Unreachable with `expected_code`
    /// was received.
    pub fn then_received_icmpv6_unreach_code(&self, expected_code: Icmpv6UnreachableCode) {
        let code = expected_code as u8;
        assert!(
            self.icmpv6_unreach_codes.contains(&code),
            "Expected ICMPv6 Destination Unreachable code {code} ({expected_code:?}), got {:?}",
            self.icmpv6_unreach_codes
        );
    }

    /// Then no ICMPv4 Destination Unreachable packets were received.
    pub fn then_no_icmpv4_unreach_received(&self) {
        assert!(
            self.icmpv4_unreach_codes.is_empty(),
            "Expected no ICMPv4 Destination Unreachable packets, but received codes {:?}",
            self.icmpv4_unreach_codes
        );
    }

    /// Then no ICMPv6 error packets (type < 128) or unexpected Neighbor
    /// Solicitations were received.
    pub fn then_no_icmpv6_errors_or_ns_received(&self) {
        assert_eq!(
            self.icmpv6_error_count, 0,
            "Expected no ICMPv6 error packets, but received {}",
            self.icmpv6_error_count
        );
        assert!(
            self.icmpv6_ns_targets.is_empty(),
            "Expected no ICMPv6 Neighbor Solicitations, but received targets {:?}",
            self.icmpv6_ns_targets
        );
    }

    /// Then exactly `expected_count` Router Advertisements were received.
    pub fn then_received_ra_count(&self, expected_count: usize) {
        assert_eq!(
            self.ra_packets.len(),
            expected_count,
            "Expected {expected_count} Router Advertisement(s), got {}",
            self.ra_packets.len()
        );
    }

    /// Then the last Router Advertisement carries link-local source,
    /// all-nodes destination, expected router lifetime, and fec0::/64 prefix.
    pub fn then_last_ra_has_slaac_prefix(&self, expected_router_lifetime: u16) {
        let ra = self.ra_packets.last().expect("Expected a Router Advertisement");
        assert_eq!(ra.src_ip, Self::VHOST_LINK_LOCAL, "RA source IP mismatch");
        assert_eq!(ra.dst_ip, Self::ALL_NODES_MULTICAST, "RA dest IP mismatch");
        assert_eq!(ra.router_lifetime, expected_router_lifetime, "RA router lifetime mismatch");
        assert!(
            ra.prefixes.contains(&(Self::SLAAC_PREFIX_LEN, Self::SLAAC_PREFIX)),
            "RA missing fec0::/64 prefix option: {:?}",
            ra.prefixes
        );
    }

    /// Then the last Router Advertisement carries RDNSS with expected lifetime and server.
    pub fn then_last_ra_has_rdnss(
        &self,
        expected_rdnss_lifetime: u32,
        expected_dns_server: Ipv6Addr,
    ) {
        let ra = self.ra_packets.last().expect("Expected a Router Advertisement");
        let rdnss = ra.rdnss.as_ref().expect("Expected RDNSS option in Router Advertisement");
        assert_eq!(rdnss.lifetime, expected_rdnss_lifetime);
        assert_eq!(rdnss.dns_servers, vec![expected_dns_server]);
    }

    /// Then the last Router Advertisement omits RDNSS.
    pub fn then_last_ra_omits_rdnss(&self) {
        let ra = self.ra_packets.last().expect("Expected a Router Advertisement");
        assert!(ra.rdnss.is_none(), "Expected no RDNSS option: {:?}", ra.rdnss);
    }

    /// Then the packet receiver channel disconnects once buffered packets drain.
    pub fn then_receiver_disconnected(&self) {
        if let Some(rx) = &self.rx {
            let deadline = Instant::now() + Duration::from_millis(200);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    assert_eq!(
                        rx.try_recv(),
                        Err(mpsc::TryRecvError::Disconnected),
                        "Expected receiver channel to disconnect"
                    );
                    break;
                }
                match rx.recv_timeout(remaining) {
                    Ok(_) => {}
                    Err(err) => {
                        assert_eq!(err, mpsc::RecvTimeoutError::Disconnected);
                        break;
                    }
                }
            }
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.when_shutdown_slirp();
        for server in &mut self.servers {
            server.join();
        }

        if !std::thread::panicking() {
            let after_fd_count = count_open_fds().unwrap();
            assert_eq!(
                self.initial_fd_count, after_fd_count,
                "File descriptor leak detected: before={}, after={}",
                self.initial_fd_count, after_fd_count
            );
        }
    }
}
