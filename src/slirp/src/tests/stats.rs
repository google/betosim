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

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};

use bytes::Bytes;
use netsim_packets::{IcmpType, Icmpv6Type, MacAddr, NDP_HOP_LIMIT, arp_op};

use super::{
    DEFAULT_GUEST_V4, DEFAULT_REMOTE_V4, DEFAULT_REMOTE_V6, GuestPeer, TestNet, guest_mac, v4_pair,
};
use crate::{
    actions::{HostAction, HostEvent, TcpEvent, TcpFlowKey, UdpAction, UdpEvent},
    config::GATEWAY_LINK_LOCAL_IPV6,
    link::frame::{ArpFields, FrameBuilder, IcmpMessage},
    stats::DropReason,
    transport::tcp::TCP_HANDSHAKE_TIMEOUT,
};

#[test]
fn stats_count_malformed_frame_drop() {
    let mut net = TestNet::new();
    net.send_frame(Bytes::from_static(&[0u8; 4]));
    assert_eq!(net.core.stats().drop_count(DropReason::MalformedFrame), 1);
    assert_eq!(net.core.stats().total_drops(), 1);
}

#[test]
fn stats_count_non_unicast_source_mac_drop() {
    let mut net = TestNet::new();
    let mut bad_mac =
        GuestPeer::new(MacAddr::BROADCAST, net.gateway_mac(), v4_pair(41030, 443)).with_isn(1);
    net.send_frame(bad_mac.syn_frame());
    assert_eq!(net.core.stats().drop_count(DropReason::NonUnicastSourceMac), 1);
    assert_eq!(net.core.stats().total_drops(), 1);
}

#[test]
fn stats_count_mismatched_guest_mac_drop() {
    let mut net = TestNet::new();
    let pair = v4_pair(41030, 443);
    let mut peer_a = GuestPeer::new(guest_mac(0x90), net.gateway_mac(), pair);
    net.send_frame(peer_a.syn_frame());
    let mut spoof_b = GuestPeer::new(guest_mac(0x91), net.gateway_mac(), pair);
    spoof_b.next_seq = peer_a.next_seq;
    net.send_frame(spoof_b.rst_frame());
    assert_eq!(net.core.stats().drop_count(DropReason::MismatchedGuestMac), 1);
    assert_eq!(net.core.stats().total_drops(), 1);
}

#[test]
fn stats_count_stale_host_event_drop() {
    let mut net = TestNet::new();
    net.tcp_event(TcpEvent::WriteReady {
        key: TcpFlowKey { pair: v4_pair(41030, 443), generation: 99 },
    });
    assert_eq!(net.core.stats().drop_count(DropReason::StaleHostEvent), 1);
    assert_eq!(net.core.stats().total_drops(), 1);
}

#[test]
fn stats_count_pending_tcp_connect_timeout_and_reset() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0x90), net.gateway_mac(), v4_pair(41030, 443));
    net.send_frame(peer.syn_frame());
    let _ = net.drain();
    let _ = net.poll_at(TCP_HANDSHAKE_TIMEOUT);
    assert_eq!(net.core.stats().tcp_timeouts, 1);
    assert_eq!(net.core.stats().tcp_resets_sent, 1);
    assert_eq!(net.core.stats().total_drops(), 0);
}

#[test]
fn stats_count_non_echo_icmpv4_drop() {
    let mut net = TestNet::new();
    net.send_frame(
        FrameBuilder { src_mac: guest_mac(0x9b), dst_mac: net.gateway_mac() }
            .icmpv4(
                DEFAULT_GUEST_V4,
                DEFAULT_REMOTE_V4,
                &IcmpMessage { kind: IcmpType::EchoReply, code: 0, rest: [0; 4], body: &[] },
            )
            .expect("icmp"),
    );
    assert_eq!(net.core.stats().drop_count(DropReason::UnsupportedIcmpMessage), 1);
    assert_eq!(net.core.stats().total_drops(), 1);
}

#[test]
fn stats_count_unexpected_tcp_segment_while_connecting() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0x9b), net.gateway_mac(), v4_pair(43001, 443));
    net.send_frame(peer.syn_frame());
    net.send_frame(peer.frame(peer.next_seq, Some(1), 0, &[]));
    assert_eq!(net.core.stats().drop_count(DropReason::UnexpectedTcpSegment), 1);
    assert_eq!(net.core.stats().total_drops(), 1);
}

#[test]
fn stats_count_cross_family_udp_reply_drop() {
    let mut net = TestNet::new();
    let guest_udp = SocketAddrV4::new(DEFAULT_GUEST_V4, 52001);
    net.send_frame(
        FrameBuilder { src_mac: guest_mac(0x9b), dst_mac: net.gateway_mac() }
            .udp_v4(guest_udp, SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000), b"hi")
            .expect("udp"),
    );
    let udp_key = net
        .drain()
        .into_iter()
        .find_map(|a| match a {
            HostAction::Udp(UdpAction::Send { key, .. }) => Some(key),
            _ => None,
        })
        .expect("udp send");
    net.host_event(HostEvent::Udp(UdpEvent::Datagram {
        key: udp_key,
        from: SocketAddr::new(DEFAULT_REMOTE_V6.into(), 9000),
        payload: Bytes::from_static(b"bad"),
    }));
    assert_eq!(net.core.stats().drop_count(DropReason::InvalidHostEvent), 1);
    assert_eq!(net.core.stats().total_drops(), 1);
}

#[test]
fn stats_ignore_arp_for_peer_guest_without_dropping() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9b);
    net.send_frame(
        FrameBuilder { src_mac: mac, dst_mac: MacAddr::BROADCAST }
            .arp(&ArpFields {
                opcode: arp_op::REQUEST,
                sender_mac: mac,
                sender_ip: DEFAULT_GUEST_V4,
                target_mac: MacAddr::new([0; 6]),
                target_ip: Ipv4Addr::new(10, 0, 2, 99),
            })
            .expect("arp"),
    );
    assert_eq!(net.core.stats().total_drops(), 0);
}

#[test]
fn stats_count_ndp_wrong_hop_limit_as_malformed() {
    let mut net = TestNet::new();
    net.send_frame(
        FrameBuilder { src_mac: guest_mac(0x9b), dst_mac: net.gateway_mac() }
            .icmpv6(
                Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x10),
                GATEWAY_LINK_LOCAL_IPV6,
                NDP_HOP_LIMIT - 1,
                &IcmpMessage {
                    kind: Icmpv6Type::RouterSolicitation,
                    code: 0,
                    rest: [0; 4],
                    body: &[],
                },
            )
            .expect("rs"),
    );
    assert_eq!(net.core.stats().drop_count(DropReason::MalformedFrame), 1);
    assert_eq!(net.core.stats().total_drops(), 1);
}
