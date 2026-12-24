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

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    ALL_DHCP_RELAY_AGENTS_AND_SERVERS, BootpHeader, DHCP_CLIENT_PORT, DHCP_SERVER_PORT,
    DHCPV6_CLIENT_PORT, DHCPV6_SERVER_PORT, EthernetFrame, IP_P_ICMP, IP_P_ICMPV6, IP_P_IPV6_FRAG,
    IP_P_TCP, IP_P_UDP, IPV4_FLAG_MORE_FRAGS, IcmpHeader, IcmpType, Icmpv6Type, Ipv4Builder,
    Ipv4Header, Ipv4Packet, Ipv6Builder, Ipv6Header, Ipv6Packet, MAX_ETHERNET_FRAME_LEN,
    MSG_INFORMATION_REQUEST, MacAddr, NDP_HOP_LIMIT, UdpHeader, arp_op, ether_type,
};
use zerocopy::FromBytes;

use super::{
    DEFAULT_GUEST_V4, DEFAULT_GUEST_V6, DEFAULT_REMOTE_V4, DEFAULT_REMOTE_V6, GuestPeer, ParsedTcp,
    TestNet, build_dhcpv4_discover_frame, build_dns_query, corrupt_ipv4_header_checksum, guest_mac,
    has_tcp_close, v4_pair,
};
use crate::{
    DropReason,
    actions::{
        DnsAction, HostAction, HostEvent, IcmpAction, IcmpEvent, SocketPair, TcpAction, TcpEvent,
        UdpAction, UdpEvent,
    },
    config::{Config, GATEWAY_LINK_LOCAL_IPV6, Ipv4Config},
    core::GC_INTERVAL,
    link::{
        frame::{ArpFields, FrameBuilder, IcmpMessage},
        ndp::PERIODIC_RA_INTERVAL,
    },
};

#[test]
fn ipv4_ttl_1_multicast_and_subnet_broadcast_do_not_emit_icmp_error() {
    let mut net = TestNet::new();
    for dst_ip in [Ipv4Addr::new(224, 0, 0, 22), Ipv4Addr::new(10, 0, 2, 255)] {
        let mut raw = FrameBuilder { src_mac: guest_mac(0x60), dst_mac: net.gateway_mac() }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 5000),
                SocketAddrV4::new(dst_ip, 5355),
                b"ttl1",
            )
            .expect("udp")
            .to_vec();
        let (ip, _) = Ipv4Header::mut_from_prefix(&mut raw[EthernetFrame::LEN..]).expect("ip");
        ip.ttl = 1;
        ip.update_checksum();

        net.send_frame(Bytes::from(raw));
        assert!(net.drain().is_empty(), "expected no ICMP Time Exceeded for {dst_ip}");
    }
}

#[test]
fn remove_guest_closes_only_that_guests_flows() {
    let mut net = TestNet::new();
    let mac_a = guest_mac(0x7b);
    let mac_b = guest_mac(0x7c);
    let ip_b = Ipv4Addr::new(10, 0, 2, 17);

    let peer_a = net.connect(mac_a, v4_pair(41011, 443));
    let mut pending_a = GuestPeer::new(mac_a, net.gateway_mac(), v4_pair(41012, 443));
    net.send_frame(pending_a.syn_frame());
    let pending_key = net
        .drain()
        .into_iter()
        .find_map(|a| match a {
            HostAction::Tcp(TcpAction::Connect { key, .. }) => Some(key),
            _ => None,
        })
        .expect("pending connect");
    let peer_b = net.connect(
        mac_b,
        SocketPair::v4(SocketAddrV4::new(ip_b, 41013), SocketAddrV4::new(DEFAULT_REMOTE_V4, 443)),
    );

    net.send_frame(
        FrameBuilder { src_mac: mac_a, dst_mac: net.gateway_mac() }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 50000),
                SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
                b"hi",
            )
            .expect("udp"),
    );
    net.send_frame(
        FrameBuilder { src_mac: mac_a, dst_mac: net.gateway_mac() }
            .icmpv4(
                DEFAULT_GUEST_V4,
                DEFAULT_REMOTE_V4,
                &IcmpMessage {
                    kind: IcmpType::EchoRequest,
                    code: 0,
                    rest: [0, 7, 0, 1],
                    body: &[],
                },
            )
            .expect("icmp"),
    );
    let pre_close_actions = net.drain();
    let udp_key = pre_close_actions
        .iter()
        .find_map(|a| match a {
            HostAction::Udp(UdpAction::Send { key, .. }) => Some(*key),
            _ => None,
        })
        .expect("udp key");
    let icmp_key = pre_close_actions
        .iter()
        .find_map(|a| match a {
            HostAction::Icmp(IcmpAction::EchoSend { key, .. }) => Some(*key),
            _ => None,
        })
        .expect("icmp key");

    net.core.remove_guest(mac_a);
    let actions = net.drain();
    assert!(has_tcp_close(&actions, peer_a.key()));
    assert!(has_tcp_close(&actions, pending_key));
    assert!(actions.contains(&HostAction::Udp(UdpAction::Close { key: udp_key })));
    assert!(actions.contains(&HostAction::Icmp(IcmpAction::Close { key: icmp_key })));
    assert!(!has_tcp_close(&actions, peer_b.key()));
}

#[test]
fn udp_drops_bad_ipv4_header_checksum() {
    let mut net = TestNet::new();
    let mut raw = FrameBuilder { src_mac: guest_mac(0x7d), dst_mac: net.gateway_mac() }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, 50001),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
            b"badip",
        )
        .expect("udp")
        .to_vec();
    corrupt_ipv4_header_checksum(&mut raw);

    net.send_frame(Bytes::from(raw));
    assert!(net.drain().is_empty());
}

#[test]
fn udp_drops_bad_ipv4_udp_checksum() {
    let mut net = TestNet::new();
    let mut raw = FrameBuilder { src_mac: guest_mac(0x7e), dst_mac: net.gateway_mac() }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, 50002),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
            b"badudp",
        )
        .expect("udp")
        .to_vec();
    let (udp, _) =
        UdpHeader::mut_from_prefix(&mut raw[EthernetFrame::LEN + Ipv4Header::LEN..]).expect("udp");
    udp.checksum.set(udp.checksum.get().wrapping_add(1).max(1));

    net.send_frame(Bytes::from(raw));
    assert!(net.drain().is_empty());
}

#[test]
fn udp_drops_zero_ipv6_udp_checksum() {
    let mut net = TestNet::new();
    let mut buf = FrameBuilder { src_mac: guest_mac(0x7f), dst_mac: net.gateway_mac() }
        .udp_v6(
            SocketAddrV6::new(DEFAULT_GUEST_V6, 50003, 0, 0),
            SocketAddrV6::new(DEFAULT_REMOTE_V6, 9000, 0, 0),
            b"v6",
        )
        .expect("udp6")
        .to_vec();
    UdpHeader::mut_from_prefix(&mut buf[EthernetFrame::LEN + Ipv6Header::LEN..])
        .expect("udp6")
        .0
        .checksum
        .set(0);

    net.send_frame(Bytes::from(buf));
    assert!(net.drain().is_empty());
}

#[test]
fn simulated_time_emits_periodic_ra_at_600s() {
    let mut net = TestNet::new();
    assert_eq!(net.core.next_deadline(Duration::ZERO), GC_INTERVAL);

    let actions = net.poll_at(PERIODIC_RA_INTERVAL);
    assert!(
        has_icmpv6_type(&actions, Icmpv6Type::RouterAdvertisement),
        "expected periodic RA frame at 600s"
    );
}

fn has_icmpv6_type(actions: &[HostAction], kind: Icmpv6Type) -> bool {
    actions.iter().any(|a| {
        let HostAction::SendGuestFrame(frame) = a else {
            return false;
        };
        EthernetFrame::parse(frame)
            .filter(|(e, _)| e.ethertype.get() == ether_type::IPV6)
            .and_then(|(_, ep)| Ipv6Packet::parse(ep))
            .is_some_and(|pkt| {
                pkt.header.next_header == IP_P_ICMPV6
                    && pkt.payload.first().copied() == Some(kind as u8)
            })
    })
}

fn has_icmpv4_time_exceeded(actions: &[HostAction]) -> bool {
    actions.iter().any(|a| {
        let HostAction::SendGuestFrame(frame) = a else {
            return false;
        };
        EthernetFrame::parse(frame)
            .filter(|(e, _)| e.ethertype.get() == ether_type::IPV4)
            .and_then(|(_, ep)| Ipv4Packet::parse(ep))
            .filter(|pkt| pkt.header.protocol == IP_P_ICMP)
            .and_then(|pkt| IcmpHeader::parse(pkt.payload))
            .is_some_and(|(icmp, _)| {
                icmp.msg_type() == Some(IcmpType::TimeExceeded) && icmp.icmp_code == 0
            })
    })
}

#[test]
fn rs_with_hop_limit_254_gets_no_ra() {
    let mut net = TestNet::new();
    let rs = FrameBuilder { src_mac: guest_mac(0x8a), dst_mac: net.gateway_mac() }
        .icmpv6(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x10),
            GATEWAY_LINK_LOCAL_IPV6,
            NDP_HOP_LIMIT - 1,
            &IcmpMessage { kind: Icmpv6Type::RouterSolicitation, code: 0, rest: [0; 4], body: &[] },
        )
        .expect("rs");
    net.send_frame(rs);
    assert!(!has_icmpv6_type(&net.drain(), Icmpv6Type::RouterAdvertisement));
}

#[test]
fn ns_with_hop_limit_254_gets_no_na() {
    let mut net = TestNet::new();
    let v6_gateway = net.config.ipv6.as_ref().expect("ipv6").gateway;
    let ns = FrameBuilder { src_mac: guest_mac(0x8a), dst_mac: net.gateway_mac() }
        .icmpv6(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x10),
            v6_gateway,
            NDP_HOP_LIMIT - 1,
            &IcmpMessage {
                kind: Icmpv6Type::NeighborSolicitation,
                code: 0,
                rest: [0; 4],
                body: &v6_gateway.octets(),
            },
        )
        .expect("ns");
    net.send_frame(ns);
    assert!(!has_icmpv6_type(&net.drain(), Icmpv6Type::NeighborAdvertisement));
}

#[test]
fn spoofed_guest_ip_does_not_redirect_or_close_existing_tcp_flow() {
    let mut net = TestNet::new();
    let mac_a = guest_mac(0x84);
    let mac_b = guest_mac(0x85);
    let peer_a = net.connect(mac_a, v4_pair(41022, 443));

    net.send_frame(
        FrameBuilder { src_mac: mac_b, dst_mac: net.gateway_mac() }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 50099),
                SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
                b"spoof",
            )
            .expect("udp"),
    );
    let _ = net.drain();

    net.tcp_event(TcpEvent::Data { key: peer_a.key(), data: Bytes::from_static(b"ok") });
    let dst_mac = net.drain().into_iter().find_map(|a| {
        let HostAction::SendGuestFrame(f) = a else {
            return None;
        };
        ParsedTcp::parse(&f).map(|t| t.dst_mac)
    });
    assert_eq!(dst_mac, Some(mac_a));

    net.core.remove_guest(mac_b);
    assert!(!has_tcp_close(&net.drain(), peer_a.key()));

    net.core.remove_guest(mac_a);
    assert!(has_tcp_close(&net.drain(), peer_a.key()));
}

#[test]
fn mismatched_mac_is_ignored_on_existing_flows() {
    let mut net = TestNet::new();
    let mac_a = guest_mac(0x88);
    let mac_b = guest_mac(0x89);
    let peer_active = net.connect(mac_a, v4_pair(41025, 443));
    let mut peer_pending =
        GuestPeer::new(mac_a, net.gateway_mac(), v4_pair(41026, 443)).with_isn(2000);
    net.send_frame(peer_pending.syn_frame());
    net.send_frame(
        FrameBuilder { src_mac: mac_a, dst_mac: net.gateway_mac() }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 50100),
                SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
                b"a",
            )
            .expect("udp"),
    );
    let gw_mac = net.gateway_mac();
    let echo = |src_mac| {
        FrameBuilder { src_mac, dst_mac: gw_mac }
            .icmpv4(
                DEFAULT_GUEST_V4,
                DEFAULT_REMOTE_V4,
                &IcmpMessage {
                    kind: IcmpType::EchoRequest,
                    code: 0,
                    rest: [0, 9, 0, 1],
                    body: &[],
                },
            )
            .expect("icmp")
    };
    net.send_frame(echo(mac_a));
    let _ = net.drain();

    let mut spoof_active = GuestPeer::new(mac_b, net.gateway_mac(), peer_active.pair);
    spoof_active.next_seq = peer_active.next_seq;
    let mut spoof_pending = GuestPeer::new(mac_b, net.gateway_mac(), peer_pending.pair);
    spoof_pending.next_seq = peer_pending.next_seq;
    net.send_frame(spoof_active.rst_frame());
    net.send_frame(spoof_pending.rst_frame());
    net.send_frame(
        FrameBuilder { src_mac: mac_b, dst_mac: net.gateway_mac() }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 50100),
                SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
                b"spoof",
            )
            .expect("udp"),
    );
    net.send_frame(echo(mac_b));
    assert!(net.drain().is_empty());

    net.tcp_event(TcpEvent::Data { key: peer_active.key(), data: Bytes::from_static(b"ok") });
    let dst_mac = net.drain().into_iter().find_map(|a| {
        let HostAction::SendGuestFrame(f) = a else {
            return None;
        };
        ParsedTcp::parse(&f).map(|t| t.dst_mac)
    });
    assert_eq!(dst_mac, Some(mac_a));
}

fn build_ipv4_udp_fragment(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    id: u16,
    offset_bytes: u16,
    more_frags: bool,
    payload: &[u8],
) -> Bytes {
    Ipv4FragSpec {
        src_mac,
        dst_mac,
        proto: IP_P_UDP,
        src_ip: DEFAULT_GUEST_V4,
        dst_ip: DEFAULT_REMOTE_V4,
        id,
        offset_bytes,
        more_frags,
        payload,
    }
    .build()
}

#[test]
fn core_replies_to_arp_for_gateway() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9c);
    let gw_ip = net.config.ipv4.as_ref().expect("v4").gateway;
    let arp = FrameBuilder { src_mac: mac, dst_mac: MacAddr::BROADCAST }
        .arp(&ArpFields {
            opcode: arp_op::REQUEST,
            sender_mac: mac,
            sender_ip: DEFAULT_GUEST_V4,
            target_mac: MacAddr::new([0; 6]),
            target_ip: gw_ip,
        })
        .expect("arp");
    net.send_frame(arp);
    assert!(net.drain().iter().any(|a| matches!(a, HostAction::SendGuestFrame(_))));
}

#[test]
fn core_forwards_valid_ipv6_udp() {
    let mut net = TestNet::new();
    let frame = FrameBuilder { src_mac: guest_mac(0x9c), dst_mac: net.gateway_mac() }
        .udp_v6(
            SocketAddrV6::new(DEFAULT_GUEST_V6, 51000, 0, 0),
            SocketAddrV6::new(DEFAULT_REMOTE_V6, 9000, 0, 0),
            b"hello-v6",
        )
        .expect("v6 udp");
    net.send_frame(frame);
    assert!(net.drain().iter().any(
        |a| matches!(a, HostAction::Udp(UdpAction::Send { payload, .. }) if payload.as_ref() == b"hello-v6")
    ));
}

#[test]
fn core_drops_bad_ipv6_udp_checksum() {
    let mut net = TestNet::new();
    let mut bad = FrameBuilder { src_mac: guest_mac(0x9c), dst_mac: net.gateway_mac() }
        .udp_v6(
            SocketAddrV6::new(DEFAULT_GUEST_V6, 51000, 0, 0),
            SocketAddrV6::new(DEFAULT_REMOTE_V6, 9000, 0, 0),
            b"hello-v6",
        )
        .expect("v6 udp")
        .to_vec();
    let (udp, _) =
        UdpHeader::mut_from_prefix(&mut bad[EthernetFrame::LEN + Ipv6Header::LEN..]).expect("udp");
    udp.checksum.set(udp.checksum.get() ^ 0x00ff);
    net.send_frame(Bytes::from(bad));
    assert!(net.drain().is_empty());
}

#[test]
fn core_reassembles_fragmented_ipv4_udp() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9c);
    let full = FrameBuilder { src_mac: mac, dst_mac: net.gateway_mac() }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, 51001),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, 9001),
            b"0123456789abcdef",
        )
        .expect("udp");
    let udp_raw = &full[EthernetFrame::LEN + Ipv4Header::LEN..];
    net.send_frame(build_ipv4_udp_fragment(mac, net.gateway_mac(), 42, 8, false, &udp_raw[8..]));
    net.send_frame(build_ipv4_udp_fragment(mac, net.gateway_mac(), 42, 0, true, &udp_raw[..8]));
    let forwarded = net.drain().into_iter().any(|a| match a {
        HostAction::Udp(UdpAction::Send { payload, .. }) => payload.as_ref() == b"0123456789abcdef",
        _ => false,
    });
    assert!(forwarded);
}

fn send_ttl1_udp_v4(
    net: &mut TestNet,
    mac: MacAddr,
    src_port: u16,
    dst: Ipv4Addr,
    dst_port: u16,
) -> Vec<HostAction> {
    let mut raw = FrameBuilder { src_mac: mac, dst_mac: net.gateway_mac() }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, src_port),
            SocketAddrV4::new(dst, dst_port),
            b"x",
        )
        .expect("udp")
        .to_vec();
    let ip_end = EthernetFrame::LEN + Ipv4Header::LEN;
    assert!(Ipv4Header::update_with_checksum(&mut raw[EthernetFrame::LEN..ip_end], |ip| {
        ip.ttl = 1;
    }));
    net.send_frame(Bytes::from(raw));
    net.drain()
}

fn send_hl1_udp_v6(
    net: &mut TestNet,
    mac: MacAddr,
    src_port: u16,
    dst: Ipv6Addr,
    dst_port: u16,
) -> Vec<HostAction> {
    let mut raw = FrameBuilder { src_mac: mac, dst_mac: net.gateway_mac() }
        .udp_v6(
            SocketAddrV6::new(DEFAULT_GUEST_V6, src_port, 0, 0),
            SocketAddrV6::new(dst, dst_port, 0, 0),
            b"x",
        )
        .expect("udp6")
        .to_vec();
    let (ip, _) = Ipv6Header::mut_from_prefix(&mut raw[EthernetFrame::LEN..]).expect("ip6");
    ip.hop_limit = 1;
    net.send_frame(Bytes::from(raw));
    net.drain()
}

#[test]
fn core_emits_icmpv4_time_exceeded_only_for_external_ttl_1() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9c);
    let gw_ip = net.config.ipv4.as_ref().expect("v4").gateway;

    let external_actions = send_ttl1_udp_v4(&mut net, mac, 51002, DEFAULT_REMOTE_V4, 9002);
    assert!(has_icmpv4_time_exceeded(&external_actions), "expected ICMPv4 Time Exceeded");

    let gw_actions = send_ttl1_udp_v4(&mut net, mac, 51002, gw_ip, 9002);
    assert!(
        matches!(gw_actions.as_slice(), [HostAction::Udp(UdpAction::Send { .. })]),
        "expected only forwarded UDP send for gateway, got {gw_actions:?}"
    );
}

#[test]
fn ttl_1_to_dedicated_dns_ip_expires_when_virtual_dns_disabled() {
    let mut net = TestNet::with_config(crate::config::Config {
        virtual_dns_enabled: false,
        ..Default::default()
    });
    let mac = guest_mac(0x9b);
    let v4 = net.config.ipv4.as_ref().expect("v4").clone();
    assert!(has_icmpv4_time_exceeded(&send_ttl1_udp_v4(&mut net, mac, 51003, v4.dns, 80)));
    let v4_gw_actions = send_ttl1_udp_v4(&mut net, mac, 51003, v4.gateway, 80);
    assert!(
        matches!(v4_gw_actions.as_slice(), [HostAction::Udp(UdpAction::Send { .. })]),
        "expected only forwarded UDP send for v4 gateway, got {v4_gw_actions:?}"
    );

    let v6 = net.config.ipv6.as_ref().expect("v6").clone();
    assert!(has_icmpv6_type(
        &send_hl1_udp_v6(&mut net, mac, 51004, v6.dns, 80),
        Icmpv6Type::TimeExceeded
    ));
    for gw in [v6.gateway, GATEWAY_LINK_LOCAL_IPV6] {
        let actions = send_hl1_udp_v6(&mut net, mac, 51004, gw, 80);
        assert!(
            matches!(actions.as_slice(), [HostAction::Udp(UdpAction::Send { .. })]),
            "expected only forwarded UDP send for v6 gateway {gw}, got {actions:?}"
        );
    }
}

#[test]
fn next_deadline_returns_periodic_ra_when_sooner_than_gc() {
    let mut net = TestNet::new();
    let _ = net.poll_at(Duration::from_secs(595));
    assert_eq!(net.core.next_deadline(Duration::from_secs(595)), PERIODIC_RA_INTERVAL);
}

#[test]
fn next_deadline_clamps_overdue_timers_to_now() {
    let mut net = TestNet::new();
    let _ = net.poll_at(Duration::from_secs(595));
    assert_eq!(net.core.next_deadline(Duration::from_secs(700)), Duration::from_secs(700));
}

#[test]
fn core_drops_non_unicast_endpoints() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9d);
    let gw = net.gateway_mac();
    let bcast_udp = FrameBuilder { src_mac: mac, dst_mac: gw }
        .udp_v4(
            SocketAddrV4::new(Ipv4Addr::BROADCAST, 41000),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, 80),
            b"x",
        )
        .expect("udp");
    let unspec_udp = FrameBuilder { src_mac: mac, dst_mac: gw }
        .udp_v4(
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 41001),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, 80),
            b"x",
        )
        .expect("udp");
    let unspec_tcp = GuestPeer::new(
        mac,
        gw,
        SocketPair::v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, 41002),
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 80),
        ),
    )
    .syn_frame();
    let unspec_echo = FrameBuilder { src_mac: mac, dst_mac: gw }
        .icmpv4(
            DEFAULT_GUEST_V4,
            Ipv4Addr::UNSPECIFIED,
            &IcmpMessage { kind: IcmpType::EchoRequest, code: 0, rest: [0, 1, 0, 1], body: b"p" },
        )
        .expect("icmp");
    let unspec_v6_echo = FrameBuilder { src_mac: mac, dst_mac: gw }
        .icmpv6(
            Ipv6Addr::UNSPECIFIED,
            DEFAULT_REMOTE_V6,
            64,
            &IcmpMessage { kind: Icmpv6Type::EchoRequest, code: 0, rest: [0, 1, 0, 1], body: b"p" },
        )
        .expect("icmpv6");
    for (frame, reason) in [
        (bcast_udp, DropReason::NonUnicastSource),
        (unspec_udp, DropReason::NonUnicastSource),
        (unspec_v6_echo, DropReason::NonUnicastSource),
        (unspec_tcp, DropReason::NonUnicastDestination),
        (unspec_echo, DropReason::NonUnicastDestination),
    ] {
        let before = net.core.stats().drop_count(reason);
        net.send_frame(frame);
        assert!(net.drain().is_empty());
        assert_eq!(net.core.stats().drop_count(reason), before + 1, "{reason:?}");
    }
}

#[test]
fn udp_67_to_non_gateway_is_proxied() {
    let mut net = TestNet::new();
    let ext_67 = FrameBuilder { src_mac: guest_mac(0x9d), dst_mac: net.gateway_mac() }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, DHCP_CLIENT_PORT),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, DHCP_SERVER_PORT),
            b"bootp",
        )
        .expect("udp");
    net.send_frame(ext_67);
    assert!(
        matches!(net.drain().as_slice(), [HostAction::Udp(UdpAction::Send { target, .. })] if target.port() == 67)
    );
}

#[test]
fn udp_dispatch_routes_dhcpv4_locally() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9e);
    net.send_frame(build_dhcpv4_discover_frame(mac));
    assert!(matches!(net.drain().as_slice(), [HostAction::SendGuestFrame(_)]));
}

#[test]
fn udp_dispatch_routes_multicast_dhcpv6_locally_and_discards_unicast_gateway() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9e);
    let gw = net.gateway_mac();
    let v6_gw = net.config.ipv6.as_ref().expect("v6").gateway;
    let link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
    let dhcp6_req: &[u8] = &[MSG_INFORMATION_REQUEST, 1, 2, 3, 0, 1, 0, 4, 0xaa, 0xbb, 0xcc, 0xdd];

    let multicast = FrameBuilder { src_mac: mac, dst_mac: gw }
        .udp_v6(
            SocketAddrV6::new(link_local, DHCPV6_CLIENT_PORT, 0, 0),
            SocketAddrV6::new(ALL_DHCP_RELAY_AGENTS_AND_SERVERS, DHCPV6_SERVER_PORT, 0, 0),
            dhcp6_req,
        )
        .expect("dhcp6");
    net.send_frame(multicast);
    assert!(matches!(net.drain().as_slice(), [HostAction::SendGuestFrame(_)]));

    for unicast_gw in [v6_gw, GATEWAY_LINK_LOCAL_IPV6] {
        let frame = FrameBuilder { src_mac: mac, dst_mac: gw }
            .udp_v6(
                SocketAddrV6::new(link_local, DHCPV6_CLIENT_PORT, 0, 0),
                SocketAddrV6::new(unicast_gw, DHCPV6_SERVER_PORT, 0, 0),
                dhcp6_req,
            )
            .expect("unicast dhcp6");
        net.send_frame(frame);
        assert!(net.drain().is_empty(), "unicast dst={unicast_gw} must be discarded");
    }
}

#[test]
fn udp_547_to_non_gateway_is_proxied() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9e);
    let dhcp6_req: &[u8] = &[MSG_INFORMATION_REQUEST, 1, 2, 3, 0, 1, 0, 4, 0xaa, 0xbb, 0xcc, 0xdd];
    let frame = FrameBuilder { src_mac: mac, dst_mac: net.gateway_mac() }
        .udp_v6(
            SocketAddrV6::new(DEFAULT_GUEST_V6, DHCPV6_CLIENT_PORT, 0, 0),
            SocketAddrV6::new(DEFAULT_REMOTE_V6, DHCPV6_SERVER_PORT, 0, 0),
            dhcp6_req,
        )
        .expect("ext547");
    net.send_frame(frame);
    assert!(
        matches!(net.drain().as_slice(), [HostAction::Udp(UdpAction::Send { target, .. })] if target.port() == 547)
    );
}

fn insert_vlan_tag(untagged: &[u8], vid: u16) -> Bytes {
    Bytes::from(
        [&untagged[..12], &ether_type::VLAN.to_be_bytes(), &vid.to_be_bytes(), &untagged[12..]]
            .concat(),
    )
}

#[test]
fn core_accepts_vlan_tagged_arp_ingress() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9f);
    let gw_ip = net.config.ipv4.as_ref().expect("v4").gateway;
    let arp = FrameBuilder { src_mac: mac, dst_mac: MacAddr::BROADCAST }
        .arp(&ArpFields {
            opcode: arp_op::REQUEST,
            sender_mac: mac,
            sender_ip: DEFAULT_GUEST_V4,
            target_mac: MacAddr::new([0; 6]),
            target_ip: gw_ip,
        })
        .expect("arp");
    net.send_frame(insert_vlan_tag(&arp, 100));
    assert!(matches!(net.drain().as_slice(), [HostAction::SendGuestFrame(_)]));
}

#[test]
fn core_accepts_vlan_tagged_ipv4_udp_ingress() {
    let mut net = TestNet::new();
    let udp4 = FrameBuilder { src_mac: guest_mac(0x9f), dst_mac: net.gateway_mac() }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, 51010),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
            b"vlan4",
        )
        .expect("udp4");
    net.send_frame(insert_vlan_tag(&udp4, 100));
    assert!(matches!(net.drain().as_slice(), [HostAction::Udp(UdpAction::Send { .. })]));
}

#[test]
fn core_accepts_vlan_tagged_ipv6_udp_ingress() {
    let mut net = TestNet::new();
    let udp6 = FrameBuilder { src_mac: guest_mac(0x9f), dst_mac: net.gateway_mac() }
        .udp_v6(
            SocketAddrV6::new(DEFAULT_GUEST_V6, 51011, 0, 0),
            SocketAddrV6::new(DEFAULT_REMOTE_V6, 9000, 0, 0),
            b"vlan6",
        )
        .expect("udp6");
    net.send_frame(insert_vlan_tag(&udp6, 100));
    assert!(matches!(net.drain().as_slice(), [HostAction::Udp(UdpAction::Send { .. })]));
}

#[test]
fn core_ignores_unicast_frames_addressed_to_other_stations() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9f);
    let peer_mac = guest_mac(0xaa);
    let peer_udp = FrameBuilder { src_mac: mac, dst_mac: peer_mac }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, 51012),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
            b"peer",
        )
        .expect("udp");
    let drops_before = net.core.stats().total_drops();
    net.send_frame(peer_udp);
    assert!(net.drain().is_empty());
    assert_eq!(net.core.stats().total_drops(), drops_before);
}

#[test]
fn core_ignores_zero_and_unrelated_multicast_dst_mac_for_routed_ip() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9f);
    let mcast_mac = MacAddr::new([0x01, 0x00, 0x5e, 0x00, 0x00, 0x01]);
    for dst_mac in [MacAddr::new([0; 6]), mcast_mac, MacAddr::BROADCAST] {
        let mut udp = FrameBuilder { src_mac: mac, dst_mac }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 51013),
                SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
                b"group",
            )
            .expect("udp")
            .to_vec();
        let ip_end = EthernetFrame::LEN + Ipv4Header::LEN;
        assert!(Ipv4Header::update_with_checksum(&mut udp[EthernetFrame::LEN..ip_end], |ip| {
            ip.ttl = 1;
        }));
        net.send_frame(Bytes::from(udp));
        assert!(net.drain().is_empty(), "dst_mac={dst_mac:?}");
    }
}

#[test]
fn ipv6_extension_header_with_hop_limit_1_is_ignored_without_time_exceeded() {
    const IP_P_IPV6_DEST_OPTS: u8 = 60;
    let mut net = TestNet::new();
    let mac = guest_mac(0xa0);
    // 8-byte extension header chaining to ICMPv6, followed by an ICMPv6 Destination Unreachable.
    let payload = [IP_P_ICMPV6, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0];
    for next_header in [IP_P_IPV6_DEST_OPTS, IP_P_IPV6_FRAG] {
        let mut frame = vec![0u8; EthernetFrame::LEN + Ipv6Header::LEN + payload.len()];
        let eth_p = FrameBuilder { src_mac: mac, dst_mac: net.gateway_mac() }
            .write_eth_header(&mut frame, ether_type::IPV6)
            .expect("eth");
        let mut ip =
            Ipv6Builder::new(eth_p, next_header, DEFAULT_GUEST_V6, DEFAULT_REMOTE_V6).expect("ip6");
        ip.hop_limit(1);
        ip.payload_mut()[..payload.len()].copy_from_slice(&payload);
        ip.payload_len(payload.len());
        ip.build().expect("build");

        let unsupported_before = net.core.stats().drop_count(DropReason::UnsupportedProtocol);
        let ttl_before = net.core.stats().drop_count(DropReason::TtlExceeded);
        net.send_frame(Bytes::from(frame));
        assert!(net.drain().is_empty(), "next_header={next_header}");
        assert_eq!(
            net.core.stats().drop_count(DropReason::UnsupportedProtocol),
            unsupported_before + 1,
            "next_header={next_header}"
        );
        assert_eq!(
            net.core.stats().drop_count(DropReason::TtlExceeded),
            ttl_before,
            "next_header={next_header}"
        );
    }
}

#[test]
fn mixed_gateway_and_group_l2_fragments_never_merge_in_either_order() {
    let mut net = TestNet::new();
    let mac = guest_mac(0xa1);
    let gw_mac = net.gateway_mac();
    let full = FrameBuilder { src_mac: mac, dst_mac: gw_mac }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, 51020),
            SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
            b"0123456789abcdef",
        )
        .expect("udp");
    let (_, eth_p) = EthernetFrame::parse(&full).expect("eth");
    let udp_bytes = Ipv4Packet::parse(eth_p).expect("ipv4").payload;
    let (head, tail) = udp_bytes.split_at(16);

    for (id, first_dst, second_dst) in
        [(0x4201u16, gw_mac, MacAddr::BROADCAST), (0x4202u16, MacAddr::BROADCAST, gw_mac)]
    {
        net.send_frame(build_ipv4_udp_fragment(mac, first_dst, id, 0, true, head));
        assert!(net.drain().is_empty(), "id={id:#x} first fragment");
        net.send_frame(build_ipv4_udp_fragment(mac, second_dst, id, 16, false, tail));
        assert!(net.drain().is_empty(), "id={id:#x} mixed L2 classes must not merge");
    }

    // Completing the first datagram's gateway bucket with a matching gateway tail succeeds.
    net.send_frame(build_ipv4_udp_fragment(mac, gw_mac, 0x4201, 16, false, tail));
    assert!(
        net.drain().iter().any(|a| matches!(a, HostAction::Udp(UdpAction::Send { .. }))),
        "matching gateway fragments must still reassemble"
    );
}

#[test]
fn land_packet_with_equal_src_and_dst_ip_is_dropped() {
    let mut net = TestNet::new();
    let mac = guest_mac(0xa2);
    let gw = net.gateway_mac();

    let land_udp = FrameBuilder { src_mac: mac, dst_mac: gw }
        .udp_v4(
            SocketAddrV4::new(DEFAULT_GUEST_V4, 51000),
            SocketAddrV4::new(DEFAULT_GUEST_V4, 51001),
            b"land",
        )
        .expect("land udp");
    net.send_frame(land_udp);
    assert!(net.drain().is_empty());
    assert_eq!(net.core.stats().drop_count(DropReason::UnroutableDestination), 1);
}

#[test]
fn routed_udp_with_zero_src_or_dst_port_is_dropped() {
    for (label, src_port, dst_port, expected) in [
        ("zero_src", 0u16, 9000u16, DropReason::MalformedFrame),
        ("zero_dst", 51001, 0, DropReason::UnroutableDestination),
    ] {
        let mut net = TestNet::new();
        let frame = FrameBuilder { src_mac: guest_mac(0xa3), dst_mac: net.gateway_mac() }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, src_port),
                SocketAddrV4::new(DEFAULT_REMOTE_V4, dst_port),
                b"zero",
            )
            .expect("zero port udp");
        net.send_frame(frame);
        assert!(net.drain().is_empty(), "{label}");
        assert_eq!(net.core.stats().drop_count(expected), 1, "{label}");
    }
}

struct Ipv4FragSpec<'a> {
    src_mac: MacAddr,
    dst_mac: MacAddr,
    proto: u8,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    id: u16,
    offset_bytes: u16,
    more_frags: bool,
    payload: &'a [u8],
}

impl Ipv4FragSpec<'_> {
    fn build(&self) -> Bytes {
        let mut frame = vec![0u8; EthernetFrame::LEN + Ipv4Header::LEN + self.payload.len()];
        let eth_p = FrameBuilder { src_mac: self.src_mac, dst_mac: self.dst_mac }
            .write_eth_header(&mut frame, ether_type::IPV4)
            .expect("eth");
        let mut ip = Ipv4Builder::new(eth_p, self.proto, self.src_ip, self.dst_ip).expect("ip");
        let flags_offset =
            (self.offset_bytes / 8) | if self.more_frags { IPV4_FLAG_MORE_FRAGS } else { 0 };
        ip.identification(self.id)
            .flags_fragment_offset(flags_offset)
            .payload(self.payload)
            .expect("pay");
        ip.build().expect("build");
        Bytes::from(frame)
    }
}

#[test]
fn l2_group_non_udp_ipv4_fragment_is_ignored_before_reassembly() {
    let mut net = TestNet::new();
    let mac = guest_mac(0xa4);
    // Match DHCPv4 ports (68 -> 67) so only the non-UDP protocol guard blocks admission.
    let payload = [0, 68, 0, 67, 0, 0, 0, 0];
    // Send more than 64 L2-broadcast TCP fragments; pre-admission filtering must ignore them
    // without allocating or evicting any IPv4 reassembly slots.
    for id in 1..=80u16 {
        net.send_frame(
            Ipv4FragSpec {
                src_mac: mac,
                dst_mac: MacAddr::BROADCAST,
                proto: IP_P_TCP,
                src_ip: DEFAULT_GUEST_V4,
                dst_ip: Ipv4Addr::BROADCAST,
                id,
                offset_bytes: 0,
                more_frags: true,
                payload: &payload,
            }
            .build(),
        );
    }
    assert!(net.drain().is_empty());
    assert_eq!(net.core.stats().drop_count(DropReason::ReassemblyFailed), 0);
}

#[test]
fn non_unicast_source_ipv4_fragment_is_rejected_before_reassembly() {
    for (label, proto, src_ip, id) in [
        ("multicast_udp", IP_P_UDP, Ipv4Addr::new(224, 0, 0, 1), 0x5501u16),
        ("unspecified_tcp", IP_P_TCP, Ipv4Addr::UNSPECIFIED, 0x5502),
    ] {
        let mut net = TestNet::new();
        let frag = Ipv4FragSpec {
            src_mac: guest_mac(0xa5),
            dst_mac: net.gateway_mac(),
            proto,
            src_ip,
            dst_ip: DEFAULT_REMOTE_V4,
            id,
            offset_bytes: 0,
            more_frags: true,
            payload: &[0u8; 8],
        }
        .build();
        net.send_frame(frag);
        assert!(net.drain().is_empty(), "{label}");
        assert_eq!(net.core.stats().drop_count(DropReason::NonUnicastSource), 1, "{label}");
    }
}

#[test]
fn fragmented_unspecified_source_dhcpv4_udp_reassembles() {
    let mut net = TestNet::new();
    let mac = guest_mac(0xa6);
    let dhcp_frame = build_dhcpv4_discover_frame(mac);
    let (_, eth_p) = EthernetFrame::parse(&dhcp_frame).expect("eth");
    let ip = Ipv4Packet::parse(eth_p).expect("ipv4");
    let (head, tail) = ip.payload.split_at(16);
    net.send_frame(
        Ipv4FragSpec {
            src_mac: mac,
            dst_mac: MacAddr::BROADCAST,
            proto: IP_P_UDP,
            src_ip: Ipv4Addr::UNSPECIFIED,
            dst_ip: Ipv4Addr::BROADCAST,
            id: 0x5503,
            offset_bytes: 0,
            more_frags: true,
            payload: head,
        }
        .build(),
    );
    assert!(net.drain().is_empty());
    net.send_frame(
        Ipv4FragSpec {
            src_mac: mac,
            dst_mac: MacAddr::BROADCAST,
            proto: IP_P_UDP,
            src_ip: Ipv4Addr::UNSPECIFIED,
            dst_ip: Ipv4Addr::BROADCAST,
            id: 0x5503,
            offset_bytes: 16,
            more_frags: false,
            payload: tail,
        }
        .build(),
    );
    assert!(
        net.drain().iter().any(|a| matches!(a, HostAction::SendGuestFrame(_))),
        "fragmented unspecified-source DHCPv4 discover must reassemble and elicit an offer"
    );
    assert_eq!(net.core.stats().drop_count(DropReason::NonUnicastSource), 0);
}

#[test]
fn multicast_mac_ndp_and_dhcpv6_elicit_replies() {
    let mut net = TestNet::new();
    let mac = guest_mac(0xa7);
    let guest_ll = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x10);
    let v6_gw = net.config.ipv6.as_ref().expect("v6").gateway;

    let rs =
        FrameBuilder { src_mac: mac, dst_mac: MacAddr::new([0x33, 0x33, 0x00, 0x00, 0x00, 0x02]) }
            .icmpv6(
                guest_ll,
                Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2),
                NDP_HOP_LIMIT,
                &IcmpMessage {
                    kind: Icmpv6Type::RouterSolicitation,
                    code: 0,
                    rest: [0; 4],
                    body: &[],
                },
            )
            .expect("rs");
    net.send_frame(rs);
    assert!(has_icmpv6_type(&net.drain(), Icmpv6Type::RouterAdvertisement));

    let solicited_dst = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 2);
    let ns =
        FrameBuilder { src_mac: mac, dst_mac: MacAddr::new([0x33, 0x33, 0xff, 0x00, 0x00, 0x02]) }
            .icmpv6(
                guest_ll,
                solicited_dst,
                NDP_HOP_LIMIT,
                &IcmpMessage {
                    kind: Icmpv6Type::NeighborSolicitation,
                    code: 0,
                    rest: [0; 4],
                    body: &v6_gw.octets(),
                },
            )
            .expect("ns");
    net.send_frame(ns);
    assert!(has_icmpv6_type(&net.drain(), Icmpv6Type::NeighborAdvertisement));

    let dhcp6_req: &[u8] = &[MSG_INFORMATION_REQUEST, 1, 2, 3, 0, 1, 0, 4, 0xaa, 0xbb, 0xcc, 0xdd];
    let dhcp6 =
        FrameBuilder { src_mac: mac, dst_mac: MacAddr::new([0x33, 0x33, 0x00, 0x01, 0x00, 0x02]) }
            .udp_v6(
                SocketAddrV6::new(guest_ll, DHCPV6_CLIENT_PORT, 0, 0),
                SocketAddrV6::new(ALL_DHCP_RELAY_AGENTS_AND_SERVERS, DHCPV6_SERVER_PORT, 0, 0),
                dhcp6_req,
            )
            .expect("dhcp6");
    net.send_frame(dhcp6);
    assert!(matches!(net.drain().as_slice(), [HostAction::SendGuestFrame(_)]));
}

#[test]
fn l2_group_ipv4_rejects_multicast_source_dhcp() {
    let mut net = TestNet::new();
    let mac = guest_mac(0xa8);
    let discover = build_dhcpv4_discover_frame(mac);
    let (_, eth_p) = EthernetFrame::parse(&discover).expect("eth");
    let (_, udp_p) = UdpHeader::parse(Ipv4Packet::parse(eth_p).expect("ip").payload).expect("udp");
    let bad_src_dhcp = FrameBuilder { src_mac: mac, dst_mac: MacAddr::BROADCAST }
        .udp_v4(
            SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 1), DHCP_CLIENT_PORT),
            SocketAddrV4::new(Ipv4Addr::BROADCAST, DHCP_SERVER_PORT),
            udp_p,
        )
        .expect("bad dhcp");
    net.send_frame(bad_src_dhcp);
    assert!(net.drain().is_empty());
    assert_eq!(net.core.stats().drop_count(DropReason::NonUnicastSource), 1);
}

#[test]
fn l2_group_ipv4_ignores_non_dhcp_udp_fragments() {
    let mac = guest_mac(0xa8);
    let no_dhcp_cfg = Config {
        ipv4: Some(Ipv4Config { dhcp: None, ..Ipv4Config::default() }),
        ..Config::default()
    };
    for (label, config, dst_ip, dst_port) in [
        ("broadcast non-67 UDP", Config::default(), Ipv4Addr::BROADCAST, 5353u16),
        ("broadcast port 67 with dhcp disabled", no_dhcp_cfg, Ipv4Addr::BROADCAST, 67),
        ("non-DHCP multicast port 67", Config::default(), Ipv4Addr::new(224, 0, 0, 251), 67),
    ] {
        let mut net = TestNet::with_config(config);
        let mut udp = vec![0u8; 16];
        udp[..2].copy_from_slice(&68u16.to_be_bytes());
        udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        // 80 L2-broadcast fragments must be ignored before reassembly (cap is 64).
        for id in 1..=80u16 {
            net.send_frame(
                Ipv4FragSpec {
                    src_mac: mac,
                    dst_mac: MacAddr::BROADCAST,
                    proto: IP_P_UDP,
                    src_ip: DEFAULT_GUEST_V4,
                    dst_ip,
                    id,
                    offset_bytes: 0,
                    more_frags: true,
                    payload: &udp,
                }
                .build(),
            );
        }
        assert!(net.drain().is_empty(), "{label}");
        assert_eq!(net.core.stats().drop_count(DropReason::ReassemblyFailed), 0, "{label}");
    }
}

#[test]
fn ipv4_mapped_ipv6_tcp_destination_is_rejected_without_rst() {
    let mut net = TestNet::new();
    let mapped_dst = Ipv4Addr::new(198, 51, 100, 10).to_ipv6_mapped();
    let pair = SocketPair::v6(
        SocketAddrV6::new(DEFAULT_GUEST_V6, 51001, 0, 0),
        SocketAddrV6::new(mapped_dst, 443, 0, 0),
    );
    let mut peer = GuestPeer::new(guest_mac(0xaa), net.gateway_mac(), pair);
    net.send_frame(peer.syn_frame());
    assert!(net.drain().is_empty(), "IPv4-mapped IPv6 TCP destination must not elicit a RST");
    assert_eq!(net.core.stats().drop_count(DropReason::UnroutableDestination), 1);
}

#[test]
fn ipv4_mapped_ipv6_source_is_rejected() {
    let mut net = TestNet::new();
    let mapped_src = Ipv4Addr::new(10, 0, 2, 16).to_ipv6_mapped();
    let frame = FrameBuilder { src_mac: guest_mac(0xa9), dst_mac: net.gateway_mac() }
        .udp_v6(
            SocketAddrV6::new(mapped_src, 51000, 0, 0),
            SocketAddrV6::new(DEFAULT_REMOTE_V6, 9000, 0, 0),
            b"mapped",
        )
        .expect("udp6");
    net.send_frame(frame);
    assert!(net.drain().is_empty());
    assert_eq!(net.core.stats().drop_count(DropReason::NonUnicastSource), 1);
}

#[test]
fn remove_guest_releases_dhcpv4_offer_for_next_guest() {
    let mut net = TestNet::new();
    let mac_a = guest_mac(0xaa);
    let mac_b = guest_mac(0xab);

    let offer_ip = |net: &mut TestNet, mac: MacAddr| {
        net.send_frame(build_dhcpv4_discover_frame(mac));
        let actions = net.drain();
        let [HostAction::SendGuestFrame(frame)] = actions.as_slice() else {
            panic!("expected single DHCP offer");
        };
        let (_, ep) = EthernetFrame::parse(frame).expect("eth");
        let (_, udp_p) = UdpHeader::parse(Ipv4Packet::parse(ep).expect("ip").payload).expect("udp");
        let (bootp, _) = BootpHeader::ref_from_prefix(udp_p).expect("bootp");
        Ipv4Addr::from(bootp.yiaddr)
    };

    let ip_a = offer_ip(&mut net, mac_a);
    net.core.remove_guest(mac_a);
    let _ = net.drain();
    assert_eq!(offer_ip(&mut net, mac_b), ip_a);
}

#[test]
fn poll_gc_reaps_expired_udp_icmp_and_dns_entries() {
    let mut net = TestNet::with_config(Config {
        dns_servers: vec![SocketAddr::from(([198, 51, 100, 53], 53))],
        ..Config::default()
    });
    let mac = guest_mac(0xac);
    let gw = net.gateway_mac();

    net.send_frame(
        FrameBuilder { src_mac: mac, dst_mac: gw }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 52000),
                SocketAddrV4::new(DEFAULT_REMOTE_V4, 9000),
                b"u",
            )
            .expect("udp"),
    );
    net.send_frame(
        FrameBuilder { src_mac: mac, dst_mac: gw }
            .icmpv4(
                DEFAULT_GUEST_V4,
                DEFAULT_REMOTE_V4,
                &IcmpMessage {
                    kind: IcmpType::EchoRequest,
                    code: 0,
                    rest: [0, 7, 0, 1],
                    body: &[],
                },
            )
            .expect("icmp"),
    );
    net.send_frame(
        FrameBuilder { src_mac: mac, dst_mac: gw }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 52001),
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 3), 53),
                &build_dns_query(0x4242),
            )
            .expect("dns udp"),
    );
    let opened = net.drain();
    let udp_key = opened
        .iter()
        .find_map(|a| match a {
            HostAction::Udp(UdpAction::Send { key, .. }) => Some(*key),
            _ => None,
        })
        .expect("udp key");
    let icmp_key = opened
        .iter()
        .find_map(|a| match a {
            HostAction::Icmp(IcmpAction::EchoSend { key, .. }) => Some(*key),
            _ => None,
        })
        .expect("icmp key");
    let dns_id = opened
        .iter()
        .find_map(|a| match a {
            HostAction::Dns(DnsAction::Query { id, .. }) => Some(*id),
            _ => None,
        })
        .expect("dns id");

    let reaped = net.poll_at(Duration::from_mins(5));
    assert!(reaped.contains(&HostAction::Udp(UdpAction::Close { key: udp_key })));
    assert!(reaped.contains(&HostAction::Icmp(IcmpAction::Close { key: icmp_key })));
    assert!(reaped.contains(&HostAction::Dns(DnsAction::Cancel { id: dns_id })));
}

#[test]
fn host_icmp_event_delivers_echo_reply_to_guest() {
    let mut net = TestNet::new();
    let mac = guest_mac(0xad);
    let gw = net.gateway_mac();

    net.send_frame(
        FrameBuilder { src_mac: mac, dst_mac: gw }
            .icmpv4(
                DEFAULT_GUEST_V4,
                DEFAULT_REMOTE_V4,
                &IcmpMessage {
                    kind: IcmpType::EchoRequest,
                    code: 0,
                    rest: [0, 5, 0, 1],
                    body: b"a",
                },
            )
            .expect("icmp"),
    );
    let icmp_key = net
        .drain()
        .into_iter()
        .find_map(|a| match a {
            HostAction::Icmp(IcmpAction::EchoSend { key, .. }) => Some(key),
            _ => None,
        })
        .expect("icmp key");
    net.host_event(HostEvent::Icmp(IcmpEvent::EchoReply {
        key: icmp_key,
        seq_no: 1,
        data: Bytes::from_static(b"pong"),
    }));
    let reply_actions = net.drain();
    let [HostAction::SendGuestFrame(reply)] = reply_actions.as_slice() else {
        panic!("expected single ICMP echo reply frame");
    };
    let (_, ep) = EthernetFrame::parse(reply).expect("eth");
    let ip = Ipv4Packet::parse(ep).expect("ip4");
    assert_eq!(ip.header.protocol, IP_P_ICMP);
    let (icmp, body) = IcmpHeader::parse(ip.payload).expect("icmp");
    assert_eq!(icmp.msg_type(), Some(IcmpType::EchoReply));
    assert_eq!(body, b"pong");
}

#[test]
fn ipv6_egress_fragments_oversized_udp_reply() {
    let mut net = TestNet::new();
    let mac = guest_mac(0xad);
    let gw = net.gateway_mac();
    let remote_v6 = SocketAddrV6::new(DEFAULT_REMOTE_V6, 9000, 0, 0);
    net.send_frame(
        FrameBuilder { src_mac: mac, dst_mac: gw }
            .udp_v6(SocketAddrV6::new(DEFAULT_GUEST_V6, 53000, 0, 0), remote_v6, b"q")
            .expect("udp6"),
    );
    let udp_key = net
        .drain()
        .into_iter()
        .find_map(|a| match a {
            HostAction::Udp(UdpAction::Send { key, .. }) => Some(key),
            _ => None,
        })
        .expect("udp6 key");
    net.host_event(HostEvent::Udp(UdpEvent::Datagram {
        key: udp_key,
        from: SocketAddr::V6(remote_v6),
        payload: Bytes::from(vec![0xcd; 2600]),
    }));
    let frags = net.drain();
    assert!(frags.len() >= 2, "oversized IPv6 UDP reply must fragment");
    for action in &frags {
        let HostAction::SendGuestFrame(f) = action else {
            panic!("expected fragment frame, got {action:?}");
        };
        assert!(f.len() <= MAX_ETHERNET_FRAME_LEN);
        let (_, ep) = EthernetFrame::parse(f).expect("eth");
        let ip6 = Ipv6Packet::parse(ep).expect("ip6");
        assert_eq!(ip6.header.next_header, IP_P_IPV6_FRAG);
    }
}
