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

//! Shared black-box test harness and per-protocol tests for [`crate::SlirpCore`].

mod dns;
mod ip;
mod stats;
mod tcp;

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    BootpHeader, BootpOp, DHCP_CLIENT_PORT, DHCP_MAGIC_COOKIE, DHCP_SERVER_PORT, DhcpMessageType,
    DhcpOption, DnsFlags, DnsPacketBuilder, EthernetFrame, IP_P_TCP, Ipv4Builder, Ipv4Header,
    Ipv4Packet, Ipv6Builder, Ipv6Header, Ipv6Packet, MacAddr, ResourceClass, ResourceType,
    TCP_FLAG_ACK, TCP_FLAG_FIN, TCP_FLAG_PSH, TCP_FLAG_RST, TCP_FLAG_SYN, TcpBuilder, TcpHeader,
    TcpOptionMss, TcpOptionWindowScale, TcpSegment, arp_hardware, ether_type, option_kind,
};
use zerocopy::FromBytes;

use crate::{
    SlirpCore,
    actions::{
        ConnectRoute, HostAction, HostEvent, IpPair, SocketPair, TcpAction, TcpConnectResult,
        TcpEvent, TcpFlowKey,
    },
    config::Config,
    link::frame::FrameBuilder,
    transport::tcp::{MAX_MSS_V4, MAX_MSS_V6},
};

pub const TEST_RANDOM_SEED: u64 = 0x5112_a5a5_c3c3_9999;

pub const DEFAULT_GUEST_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 16);
pub const DEFAULT_REMOTE_V4: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 10);
pub const DEFAULT_GUEST_V6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10);
pub const DEFAULT_REMOTE_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);

pub fn guest_mac(last_octet: u8) -> MacAddr {
    MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, last_octet])
}

pub fn v4_pair(guest_port: u16, dest_port: u16) -> SocketPair {
    SocketPair::v4(
        SocketAddrV4::new(DEFAULT_GUEST_V4, guest_port),
        SocketAddrV4::new(DEFAULT_REMOTE_V4, dest_port),
    )
}

pub fn v6_pair(guest_port: u16, dest_port: u16) -> SocketPair {
    SocketPair::v6(
        SocketAddrV6::new(DEFAULT_GUEST_V6, guest_port, 0, 0),
        SocketAddrV6::new(DEFAULT_REMOTE_V6, dest_port, 0, 0),
    )
}

/// Named TCP option builder avoiding raw option byte literals in tests.
#[must_use]
#[derive(Debug, Clone, Default)]
pub struct TcpOptions(Vec<u8>);

impl TcpOptions {
    pub fn mss(mut self, value: u16) -> Self {
        let mut buf = [0u8; 4];
        let opt = TcpOptionMss::mut_from_bytes(&mut buf).expect("mss option");
        opt.kind = option_kind::MSS;
        opt.len = 4;
        opt.mss.set(value);
        self.0.extend_from_slice(&buf);
        self
    }

    pub fn window_scale(mut self, shift: u8) -> Self {
        self.0.push(option_kind::NOP);
        let mut buf = [0u8; 3];
        let opt = TcpOptionWindowScale::mut_from_bytes(&mut buf).expect("ws option");
        opt.kind = option_kind::WS;
        opt.len = 3;
        opt.shift = shift;
        self.0.extend_from_slice(&buf);
        self
    }

    pub fn as_bytes(&self) -> &[u8] {
        debug_assert_eq!(self.0.len() % 4, 0);
        &self.0
    }
}

pub struct SegmentSpec<'a> {
    pub seq: u32,
    pub ack: Option<u32>,
    pub flags: u16,
    pub window: u16,
    pub options: &'a [u8],
    pub payload: &'a [u8],
}

pub fn build_tcp_segment(pair: SocketPair, spec: &SegmentSpec<'_>) -> Bytes {
    let hdr_len = TcpHeader::LEN + spec.options.len();
    assert_eq!(hdr_len % 4, 0, "TCP options must be 32-bit aligned");
    let mut buf = vec![0u8; hdr_len + spec.payload.len()];
    let mut tcp = match pair {
        SocketPair::V4 { guest, dest } => TcpBuilder::new(&mut buf, *guest.ip(), *dest.ip()),
        SocketPair::V6 { guest, dest } => TcpBuilder::new_v6(&mut buf, *guest.ip(), *dest.ip()),
    }
    .expect("tcp builder");
    let flags = spec.flags | if spec.ack.is_some() { TCP_FLAG_ACK } else { 0 };
    tcp.data_offset((hdr_len / 4) as u8)
        .source_port(pair.guest().port())
        .dest_port(pair.dest_port())
        .sequence_num(spec.seq)
        .ack_num(spec.ack.unwrap_or(0))
        .flags(flags)
        .window_size(spec.window)
        .payload_len(spec.payload.len());
    if !spec.options.is_empty() {
        tcp.options_mut().expect("tcp options").copy_from_slice(spec.options);
    }
    tcp.payload_mut().expect("tcp payload")[..spec.payload.len()].copy_from_slice(spec.payload);
    tcp.build().expect("tcp build");
    Bytes::from(buf)
}

pub fn build_tcp_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    pair: SocketPair,
    spec: &SegmentSpec<'_>,
) -> Bytes {
    let tcp_bytes = build_tcp_segment(pair, spec);
    match pair {
        SocketPair::V4 { guest, dest } => {
            let mut buf = vec![0u8; EthernetFrame::LEN + Ipv4Header::LEN + tcp_bytes.len()];
            let eth_p = FrameBuilder { src_mac, dst_mac }
                .write_eth_header(&mut buf, ether_type::IPV4)
                .expect("eth");
            let mut ip = Ipv4Builder::new(eth_p, IP_P_TCP, *guest.ip(), *dest.ip()).expect("ipv4");
            ip.payload_mut()[..tcp_bytes.len()].copy_from_slice(&tcp_bytes);
            ip.payload_len(tcp_bytes.len());
            ip.build().expect("ipv4 build");
            Bytes::from(buf)
        }
        SocketPair::V6 { guest, dest } => {
            let mut buf = vec![0u8; EthernetFrame::LEN + Ipv6Header::LEN + tcp_bytes.len()];
            let eth_p = FrameBuilder { src_mac, dst_mac }
                .write_eth_header(&mut buf, ether_type::IPV6)
                .expect("eth");
            let mut ip = Ipv6Builder::new(eth_p, IP_P_TCP, *guest.ip(), *dest.ip()).expect("ipv6");
            ip.payload_mut()[..tcp_bytes.len()].copy_from_slice(&tcp_bytes);
            ip.payload_len(tcp_bytes.len());
            ip.build().expect("ipv6 build");
            Bytes::from(buf)
        }
    }
}

pub fn corrupt_tcp_checksum(tcp_bytes: &mut [u8]) {
    let (hdr, _) = TcpHeader::mut_from_prefix(tcp_bytes).expect("tcp header");
    hdr.checksum.set(hdr.checksum.get() ^ 0xffff);
}

pub fn corrupt_ipv4_header_checksum(frame: &mut [u8]) {
    let (hdr, _) = Ipv4Header::mut_from_prefix(&mut frame[EthernetFrame::LEN..]).expect("ipv4");
    hdr.header_checksum.set(hdr.header_checksum.get() ^ 0xffff);
}

pub fn corrupt_frame_tcp_checksum(frame: &mut [u8]) {
    let (eth, eth_p) = EthernetFrame::parse(frame).expect("eth");
    let ip_hdr_len = match eth.ethertype.get() {
        ether_type::IPV4 => Ipv4Header::ref_from_prefix(eth_p).expect("ipv4").0.header_length(),
        ether_type::IPV6 => Ipv6Header::LEN,
        other => panic!("unexpected ethertype {other:#x}"),
    };
    corrupt_tcp_checksum(&mut frame[EthernetFrame::LEN + ip_hdr_len..]);
}

pub fn build_dns_query(tx_id: u16) -> Vec<u8> {
    let mut buf = [0u8; 256];
    let mut builder = DnsPacketBuilder::new(&mut buf).expect("dns builder");
    builder.transaction_id(tx_id);
    builder.flags(DnsFlags::RECURSION_DESIRED);
    builder
        .add_question("example.com", ResourceType::A as u16, ResourceClass::Internet as u16)
        .expect("question");
    let len = builder.build();
    buf[..len].to_vec()
}

pub fn build_dhcpv4_discover_frame(mac: MacAddr) -> Bytes {
    let mut discover = vec![0u8; BootpHeader::LEN];
    let hdr = BootpHeader::mut_from_bytes(&mut discover).expect("bootp header");
    hdr.op = BootpOp::Request as u8;
    hdr.htype = arp_hardware::ETHERNET as u8;
    hdr.hlen = MacAddr::LEN as u8;
    hdr.chaddr[..MacAddr::LEN].copy_from_slice(&mac.bytes);
    discover.extend_from_slice(&DHCP_MAGIC_COOKIE);
    discover.extend_from_slice(&[
        DhcpOption::MessageType as u8,
        1,
        DhcpMessageType::Discover as u8,
        DhcpOption::End as u8,
    ]);
    FrameBuilder { src_mac: mac, dst_mac: MacAddr::BROADCAST }
        .udp_v4(
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DHCP_CLIENT_PORT),
            SocketAddrV4::new(Ipv4Addr::BROADCAST, DHCP_SERVER_PORT),
            &discover,
        )
        .expect("dhcp4")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTcp {
    pub dst_mac: MacAddr,
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: Option<u32>,
    pub window: u16,
    pub syn: bool,
    pub fin: bool,
    pub rst: bool,
    pub psh: bool,
    pub options: Vec<u8>,
    pub payload: Vec<u8>,
}

impl ParsedTcp {
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let (eth, eth_p) = EthernetFrame::parse(raw)?;
        let (addrs, ip_p) = match eth.ethertype.get() {
            ether_type::IPV4 => {
                let pkt = Ipv4Packet::parse(eth_p)?;
                if !pkt.verify_checksum() || pkt.header.protocol != IP_P_TCP {
                    return None;
                }
                let Ipv4Packet { header: ip, payload: ip_p, .. } = pkt;
                (
                    IpPair::V4 {
                        guest: Ipv4Addr::from(ip.dest_addr),
                        dest: Ipv4Addr::from(ip.source_addr),
                    },
                    ip_p,
                )
            }
            ether_type::IPV6 => {
                let Ipv6Packet { header: ip, payload: ip_p } = Ipv6Packet::parse(eth_p)?;
                if ip.next_header != IP_P_TCP {
                    return None;
                }
                (
                    IpPair::V6 {
                        guest: Ipv6Addr::from(ip.dest_addr),
                        dest: Ipv6Addr::from(ip.source_addr),
                    },
                    ip_p,
                )
            }
            _ => return None,
        };
        let seg = TcpSegment::parse(ip_p)?;
        let valid_checksum = match addrs {
            IpPair::V4 { guest, dest } => seg.verify_checksum_v4(guest, dest),
            IpPair::V6 { guest, dest } => seg.verify_checksum_v6(guest, dest),
        };
        if !valid_checksum {
            return None;
        }
        let TcpSegment { header: hdr, options, payload, .. } = seg;
        Some(Self {
            dst_mac: eth.dst_addr,
            src_port: hdr.source_port.get(),
            dst_port: hdr.dest_port.get(),
            seq: hdr.sequence_num.get(),
            ack: hdr.ack().then_some(hdr.ack_num.get()),
            window: hdr.window_size.get(),
            syn: hdr.syn(),
            fin: hdr.fin(),
            rst: hdr.rst(),
            psh: hdr.psh(),
            options: options.to_vec(),
            payload: payload.to_vec(),
        })
    }
}

fn drain_actions(core: &mut SlirpCore) -> Vec<HostAction> {
    core.drain_actions().collect()
}

/// Thin driver over [`SlirpCore`] with an explicit simulated clock.
pub struct TestNet {
    pub config: Config,
    pub core: SlirpCore,
    pub now: Duration,
}

impl TestNet {
    pub fn new() -> Self {
        Self::with_config(Config::default())
    }

    pub fn with_config(config: Config) -> Self {
        let core = SlirpCore::new(config.clone(), TEST_RANDOM_SEED);
        Self { config, core, now: Duration::ZERO }
    }

    pub fn gateway_mac(&self) -> MacAddr {
        self.config.gateway_mac
    }

    pub fn send_frame(&mut self, frame: Bytes) {
        self.core.handle_guest_frame(self.now, frame);
    }

    pub fn host_event(&mut self, event: HostEvent) {
        self.core.handle_host_event(self.now, event);
    }

    pub fn tcp_event(&mut self, event: TcpEvent) {
        self.core.handle_host_event(self.now, HostEvent::Tcp(event));
    }

    pub fn drain(&mut self) -> Vec<HostAction> {
        drain_actions(&mut self.core)
    }

    pub fn poll_at(&mut self, at: Duration) -> Vec<HostAction> {
        self.now = at;
        self.core.poll(at);
        self.drain()
    }

    pub fn advance_to_deadline(&mut self) -> Vec<HostAction> {
        let next = self.core.next_deadline(self.now);
        self.poll_at(next)
    }

    pub fn connect(&mut self, mac: MacAddr, pair: SocketPair) -> GuestPeer {
        let mut peer = GuestPeer::new(mac, self.gateway_mac(), pair);
        self.handshake(&mut peer, ConnectRoute::ViaProxy(pair.dest()));
        peer
    }

    pub fn connect_with(&mut self, mut peer: GuestPeer) -> GuestPeer {
        let dest = peer.pair.dest();
        self.handshake(&mut peer, ConnectRoute::ViaProxy(dest));
        peer
    }

    fn handshake(&mut self, peer: &mut GuestPeer, expected_route: ConnectRoute) {
        self.send_frame(peer.syn_frame());
        let actions = self.drain();
        let key = actions
            .iter()
            .find_map(|a| match a {
                HostAction::Tcp(TcpAction::Connect { key, route })
                    if key.pair == peer.pair && *route == expected_route =>
                {
                    Some(*key)
                }
                _ => None,
            })
            .expect("expected matching TcpAction::Connect action");
        peer.key = Some(key);

        self.tcp_event(TcpEvent::ConnectFinished { key, result: TcpConnectResult::Connected });
        let actions = self.drain();
        assert!(
            actions
                .iter()
                .all(|a| !matches!(a, HostAction::Tcp(TcpAction::GrantReadCredits { .. }))),
            "read credits must wait until handshake completes"
        );
        let syn_ack = tcp_frames(&actions)
            .into_iter()
            .find(|t| t.syn && t.ack.is_some())
            .expect("expected SYN-ACK");
        peer.accept_syn_ack(&syn_ack);
        self.send_frame(peer.ack_frame());
        let ack_actions = self.drain();
        assert!(
            ack_actions
                .iter()
                .any(|a| matches!(a, HostAction::Tcp(TcpAction::GrantReadCredits { .. }))),
            "expected GrantReadCredits on Established transition"
        );
    }
}

/// Stateful guest TCP endpoint tracking sequence numbers and options.
pub struct GuestPeer {
    pub mac: MacAddr,
    pub gateway_mac: MacAddr,
    pub pair: SocketPair,
    pub key: Option<TcpFlowKey>,
    pub isn: u32,
    pub next_seq: u32,
    pub server_next_seq: u32,
    pub window: u16,
    pub syn_options: Vec<u8>,
}

impl GuestPeer {
    pub fn new(mac: MacAddr, gateway_mac: MacAddr, pair: SocketPair) -> Self {
        let default_mss = match pair {
            SocketPair::V4 { .. } => MAX_MSS_V4,
            SocketPair::V6 { .. } => MAX_MSS_V6,
        };
        Self {
            mac,
            gateway_mac,
            pair,
            key: None,
            isn: 1000,
            next_seq: 1000,
            server_next_seq: 0,
            window: u16::MAX,
            syn_options: TcpOptions::default().mss(default_mss).as_bytes().to_vec(),
        }
    }

    pub fn with_isn(mut self, isn: u32) -> Self {
        self.isn = isn;
        self.next_seq = isn;
        self
    }

    pub fn with_syn_options(mut self, options: TcpOptions) -> Self {
        self.syn_options = options.as_bytes().to_vec();
        self
    }

    pub fn key(&self) -> TcpFlowKey {
        self.key.expect("peer has not initiated TcpAction::Connect")
    }

    pub fn syn_frame(&mut self) -> Bytes {
        self.next_seq = self.isn.wrapping_add(1);
        build_tcp_frame(
            self.mac,
            self.gateway_mac,
            self.pair,
            &SegmentSpec {
                seq: self.isn,
                ack: None,
                flags: TCP_FLAG_SYN,
                window: self.window,
                options: &self.syn_options,
                payload: &[],
            },
        )
    }

    pub fn accept_syn_ack(&mut self, syn_ack: &ParsedTcp) {
        self.server_next_seq = syn_ack.seq.wrapping_add(1);
    }

    pub fn ack_frame(&self) -> Bytes {
        self.frame(self.next_seq, Some(self.server_next_seq), 0, &[])
    }

    pub fn ack_server(&mut self, bytes: u32) -> Bytes {
        self.server_next_seq = self.server_next_seq.wrapping_add(bytes);
        self.ack_frame()
    }

    pub fn send_frame(&mut self, payload: &[u8]) -> Bytes {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(payload.len() as u32);
        self.frame(seq, Some(self.server_next_seq), TCP_FLAG_PSH, payload)
    }

    pub fn send_at_offset(&self, offset: u32, payload: &[u8]) -> Bytes {
        let seq = self.isn.wrapping_add(1).wrapping_add(offset);
        self.frame(seq, Some(self.server_next_seq), 0, payload)
    }

    pub fn fin_frame(&mut self, payload: &[u8]) -> Bytes {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(payload.len() as u32 + 1);
        self.frame(seq, Some(self.server_next_seq), TCP_FLAG_FIN, payload)
    }

    pub fn rst_frame(&self) -> Bytes {
        self.frame(self.next_seq, None, TCP_FLAG_RST, &[])
    }

    pub fn frame(&self, seq: u32, ack: Option<u32>, flags: u16, payload: &[u8]) -> Bytes {
        build_tcp_frame(
            self.mac,
            self.gateway_mac,
            self.pair,
            &SegmentSpec { seq, ack, flags, window: self.window, options: &[], payload },
        )
    }
}

pub fn tcp_frames(actions: &[HostAction]) -> Vec<ParsedTcp> {
    actions
        .iter()
        .filter_map(|a| match a {
            HostAction::SendGuestFrame(f) => ParsedTcp::parse(f),
            _ => None,
        })
        .collect()
}

pub fn tcp_data_sent(actions: &[HostAction]) -> Vec<u8> {
    actions
        .iter()
        .filter_map(|a| match a {
            HostAction::Tcp(TcpAction::Send { data, .. }) => Some(data.as_ref()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect()
}

pub fn has_tcp_rst(actions: &[HostAction]) -> bool {
    tcp_frames(actions).iter().any(|t| t.rst)
}

pub fn has_tcp_fin(actions: &[HostAction]) -> bool {
    tcp_frames(actions).iter().any(|t| t.fin)
}

pub fn has_tcp_close(actions: &[HostAction], key: TcpFlowKey) -> bool {
    actions.contains(&HostAction::Tcp(TcpAction::Close { key }))
}
