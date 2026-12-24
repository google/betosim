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

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

use bytes::Bytes;
use netsim_packets::{
    ALL_DHCP_RELAY_AGENTS_AND_SERVERS, BootpHeader, DHCP_MAGIC_COOKIE, DHCPV6_CLIENT_PORT,
    DHCPV6_SERVER_PORT, DhcpOption, DhcpOptions, Dhcpv6Header, Dhcpv6OptionIterator, EthernetFrame,
    Ipv4Packet, Ipv6Packet, MSG_INFORMATION_REQUEST, OPTION_DNS_SERVERS, UdpHeader,
};
use zerocopy::FromBytes;

use super::{
    DEFAULT_GUEST_V4, GuestPeer, TestNet, build_dhcpv4_discover_frame, build_dns_query, guest_mac,
    has_tcp_rst,
};
use crate::{
    actions::{ConnectRoute, DnsAction, DnsEvent, HostAction, HostEvent, SocketPair, TcpAction},
    config::Config,
    link::{frame::FrameBuilder, ndp::PERIODIC_RA_INTERVAL},
    stats::DropReason,
};

#[test]
fn remove_guest_drops_pending_dns_reply() {
    let config = Config {
        dns_servers: vec![SocketAddr::from(([198, 51, 100, 53], 53))],
        ..Config::default()
    };
    let mut net = TestNet::with_config(config);
    let mac_a = guest_mac(0x81);
    let dns_query = build_dns_query(0x1111);
    net.send_frame(
        FrameBuilder { src_mac: mac_a, dst_mac: net.gateway_mac() }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 50053),
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 3), 53),
                &dns_query,
            )
            .expect("dns udp"),
    );
    let dns_id = net
        .drain()
        .into_iter()
        .find_map(|a| match a {
            HostAction::Dns(DnsAction::Query { id, .. }) => Some(id),
            _ => None,
        })
        .expect("expected DnsQuery");

    net.core.remove_guest(mac_a);
    assert_eq!(net.drain(), vec![HostAction::Dns(DnsAction::Cancel { id: dns_id })]);
    net.host_event(HostEvent::Dns(DnsEvent::Reply {
        id: dns_id,
        payload: Bytes::from_static(b"late"),
    }));
    assert!(net.drain().is_empty());
}

#[test]
fn tcp_dns_connect_uses_first_matching_family_server() {
    let v6: SocketAddr = "[2001:db8::53]:53".parse().expect("v6");
    let v4_first = SocketAddr::from(([198, 51, 100, 53], 53));
    let v4_second = SocketAddr::from(([203, 0, 113, 53], 53));
    let mut net = TestNet::with_config(Config {
        dns_servers: vec![v6, v4_first, v4_second],
        ..Config::default()
    });
    let dns_pair = SocketPair::v4(
        SocketAddrV4::new(DEFAULT_GUEST_V4, 51053),
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 3), 53),
    );
    let mut peer = GuestPeer::new(guest_mac(0x82), net.gateway_mac(), dns_pair);
    net.send_frame(peer.syn_frame());
    let expected = ConnectRoute::Direct(v4_first);
    assert!(net.drain().iter().any(
        |a| matches!(a, HostAction::Tcp(TcpAction::Connect { route, .. }) if *route == expected)
    ));
}

#[test]
fn tcp_dns_connect_rejects_cross_family_only_server() {
    let v6: SocketAddr = "[2001:db8::53]:53".parse().expect("v6");
    let mut net = TestNet::with_config(Config { dns_servers: vec![v6], ..Config::default() });
    let dns_pair = SocketPair::v4(
        SocketAddrV4::new(DEFAULT_GUEST_V4, 51054),
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 3), 53),
    );
    let mut peer = GuestPeer::new(guest_mac(0x83), net.gateway_mac(), dns_pair);
    net.send_frame(peer.syn_frame());
    let actions = net.drain();
    assert!(!actions.iter().any(|a| matches!(a, HostAction::Tcp(TcpAction::Connect { .. }))));
    assert!(has_tcp_rst(&actions));
}

#[test]
fn udp_dns_drops_cross_family_only_server() {
    let v6: SocketAddr = "[2001:db8::53]:53".parse().expect("v6");
    let mut net = TestNet::with_config(Config { dns_servers: vec![v6], ..Config::default() });
    let dns_query = build_dns_query(0x2222);
    net.send_frame(
        FrameBuilder { src_mac: guest_mac(0x84), dst_mac: net.gateway_mac() }
            .udp_v4(
                SocketAddrV4::new(DEFAULT_GUEST_V4, 50054),
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 3), 53),
                &dns_query,
            )
            .expect("dns udp"),
    );
    assert!(net.drain().is_empty());
    assert_eq!(net.core.stats().drop_count(DropReason::DnsUnconfigured), 1);
}

#[test]
fn guest_dns_advertisements_keep_v4_and_gate_v6_on_static_family() {
    let v4_upstream = SocketAddr::from(([198, 51, 100, 53], 53));
    let v6_upstream: SocketAddr = "[2001:db8::53]:53".parse().expect("v6");
    let mac = guest_mac(0x87);
    let link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 7);

    let dhcp4_req = build_dhcpv4_discover_frame(mac);
    let dhcp6_payload = [MSG_INFORMATION_REQUEST, 1, 2, 3];

    let cases = [
        ("both", vec![v4_upstream, v6_upstream], true, true),
        ("v4_only", vec![v4_upstream], true, false),
        ("v6_only", vec![v6_upstream], true, true),
        ("empty", Vec::new(), true, false),
        ("virtual_dns_disabled", vec![v4_upstream, v6_upstream], false, false),
    ];
    for (label, dns_servers, virtual_dns_enabled, expect_v6) in cases {
        let mut net =
            TestNet::with_config(Config { dns_servers, virtual_dns_enabled, ..Config::default() });
        let v4_dns = net.config.ipv4.as_ref().expect("v4").dns;
        let v6_dns = net.config.ipv6.as_ref().expect("v6").dns;

        net.send_frame(dhcp4_req.clone());
        let offer_actions = net.drain();
        let [HostAction::SendGuestFrame(offer)] = offer_actions.as_slice() else {
            panic!("{label}: expected DHCPv4 offer");
        };
        let (_, ep) = EthernetFrame::parse(offer).expect("eth");
        let ip = Ipv4Packet::parse(ep).expect("ipv4");
        let (_, udp_p) = UdpHeader::parse(ip.payload).expect("udp");
        let (_, trailing) = BootpHeader::ref_from_prefix(udp_p).expect("bootp");
        let opts = DhcpOptions::parse(trailing.strip_prefix(&DHCP_MAGIC_COOKIE).expect("cookie"))
            .expect("dhcp opts");
        assert_eq!(
            opts.find(DhcpOption::Dns),
            virtual_dns_enabled.then_some(v4_dns.octets().as_slice()),
            "{label}: DHCPv4 Option 6"
        );

        let ra_actions = net.poll_at(PERIODIC_RA_INTERVAL);
        let ra_frame = ra_actions
            .iter()
            .find_map(|a| match a {
                HostAction::SendGuestFrame(f) => Some(f),
                _ => None,
            })
            .expect("periodic RA");
        let (_, ep) = EthernetFrame::parse(ra_frame).expect("eth");
        let ra_ip = Ipv6Packet::parse(ep).expect("ipv6");
        assert_eq!(
            ra_ip.payload.windows(16).any(|w| w == v6_dns.octets()),
            expect_v6,
            "{label}: NDP RA RDNSS"
        );

        let dhcp6_req = FrameBuilder { src_mac: mac, dst_mac: net.gateway_mac() }
            .udp_v6(
                SocketAddrV6::new(link_local, DHCPV6_CLIENT_PORT, 0, 0),
                SocketAddrV6::new(ALL_DHCP_RELAY_AGENTS_AND_SERVERS, DHCPV6_SERVER_PORT, 0, 0),
                &dhcp6_payload,
            )
            .expect("dhcp6");
        net.send_frame(dhcp6_req);
        let reply6_actions = net.drain();
        let [HostAction::SendGuestFrame(reply6)] = reply6_actions.as_slice() else {
            panic!("{label}: expected DHCPv6 reply");
        };
        let (_, ep) = EthernetFrame::parse(reply6).expect("eth");
        let ip6 = Ipv6Packet::parse(ep).expect("ipv6");
        let (_, udp6_p) = UdpHeader::parse(ip6.payload).expect("udp6");
        let (_, opts6) = Dhcpv6Header::parse(udp6_p).expect("dhcpv6");
        let has_dns6 = Dhcpv6OptionIterator::new(opts6)
            .any(|(code, val)| code == OPTION_DNS_SERVERS && val == v6_dns.octets().as_slice());
        assert_eq!(has_dns6, expect_v6, "{label}: DHCPv6 OPTION_DNS_SERVERS");
    }
}
