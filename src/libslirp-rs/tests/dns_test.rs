// Copyright 2024 The Android Open Source Project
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
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};

use libslirp_rs::SlirpConfig;
use netsim_packets::Icmpv6UnreachableCode;

use crate::world::{PAYLOAD, PAYLOAD_PONG, World};

// Feature: Virtual DNS Name Resolution
//
//   As a virtual guest network stack
//   I want to issue DNS queries through LibSlirp to configured host DNS servers
//   So that name resolution succeeds across IPv4, IPv6, custom ports, and
// multi-server setups

// Scenario: IPv4 guest DNS queries translated to a host IPv6 DNS server
//   Given a running IPv6 DNS server on the host
//   And a LibSlirp stack configured with the host IPv6 DNS server
//   When the guest sends an IPv4 DNS query to the virtual nameserver
//   Then the guest receives the DNS reply on the guest query port
#[test]
fn test_udp_cross_family_dns() {
    // Given
    let mut world = World::new();
    let server_idx = world.given_ipv6_dns_server();
    world.given_slirp_with_dns(&[server_idx]);

    // When
    let guest_port = world.next_guest_port();
    world.when_send_ipv4_udp(World::VNAMESERVER_IPV4_1, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_receive_reply(Duration::from_secs(2));

    // Then
    world.then_received_reply_matches(
        World::VNAMESERVER_IPV4_1,
        World::GUEST_IPV4,
        World::DNS_PORT,
        guest_port,
        PAYLOAD_PONG,
    );
}

// Scenario: IPv4 guest DNS queries to a host DNS server on a custom port
//   Given a running IPv4 DNS server on the host on a custom port
//   And a LibSlirp stack configured with the custom port DNS server
//   When the guest sends an IPv4 DNS query to the virtual nameserver
//   Then the guest receives the DNS reply with port translation
#[test]
fn test_udp_ipv4_dns_custom_port() {
    // Given
    let mut world = World::new();
    let server_idx = world.given_ipv4_dns_server();
    world.given_slirp_with_dns(&[server_idx]);

    // When
    let guest_port = world.next_guest_port();
    world.when_send_ipv4_udp(World::VNAMESERVER_IPV4_1, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_receive_reply(Duration::from_secs(2));

    // Then
    world.then_received_reply_matches(
        World::VNAMESERVER_IPV4_1,
        World::GUEST_IPV4,
        World::DNS_PORT,
        guest_port,
        PAYLOAD_PONG,
    );
}

// Scenario: IPv6 guest DNS queries to a host IPv6 DNS server on a custom port
//   Given a running IPv6 DNS server on the host on a custom port
//   And an IPv6-only LibSlirp stack configured with the host DNS server
//   When the guest sends an IPv6 DNS query to the IPv6 virtual nameserver
//   Then the guest receives the DNS reply on the query port
#[test]
fn test_udp_ipv6_dns_custom_port() {
    // Given
    let mut world = World::new();
    let server_idx = world.given_ipv6_dns_server();
    world.given_slirp(SlirpConfig {
        in_enabled: false,
        in6_enabled: true,
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    // When
    let guest_port = world.next_guest_port();
    world.when_send_ipv6_udp(World::VNAMESERVER_IPV6, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_receive_reply(Duration::from_secs(2));

    // Then
    world.then_received_reply_matches(
        World::VNAMESERVER_IPV6,
        World::GUEST_IPV6,
        World::DNS_PORT,
        guest_port,
        PAYLOAD_PONG,
    );
}

// Scenario: Reverse cross-family DNS routing IPv6 guest queries to host IPv4
// server   Given a running IPv4 DNS server on the host
//   And a dual-stack LibSlirp stack configured with the host IPv4 DNS server
//   When the guest sends an IPv6 DNS query to the IPv6 virtual nameserver
//   Then the guest receives the translated DNS reply
#[test]
fn test_udp_reverse_cross_family_dns() {
    // Given
    let mut world = World::new();
    let server_idx = world.given_ipv4_dns_server();
    world.given_slirp(SlirpConfig {
        in_enabled: true,
        in6_enabled: true,
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    // When
    let guest_port = world.next_guest_port();
    world.when_send_ipv6_udp(World::VNAMESERVER_IPV6, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_receive_reply(Duration::from_secs(2));

    // Then
    world.then_received_reply_matches(
        World::VNAMESERVER_IPV6,
        World::GUEST_IPV6,
        World::DNS_PORT,
        guest_port,
        PAYLOAD_PONG,
    );
}

// Scenario: Multiple custom DNS server targets queried concurrently
//   Given two running IPv4 DNS servers on the host
//   And a LibSlirp stack configured with both DNS servers
//   When the guest sends distinct queries to both virtual nameservers
//   Then the guest receives corresponding replies for both queries
#[test]
fn test_udp_multiple_dns_servers() {
    // Given
    let mut world = World::new();
    let server1_idx = world.given_ipv4_dns_server();
    let server2_idx = world.given_ipv4_dns_server();
    world.given_slirp_with_dns(&[server1_idx, server2_idx]);

    // When
    let guest_port1 = world.next_guest_port();
    let guest_port2 = world.next_guest_port();
    world.when_send_ipv4_udp(World::VNAMESERVER_IPV4_1, guest_port1, World::DNS_PORT, PAYLOAD);
    world.when_send_ipv4_udp(World::VNAMESERVER_IPV4_2, guest_port2, World::DNS_PORT, PAYLOAD);
    world.when_collect_replies(2, Duration::from_secs(4));

    // Then
    world.then_received_reply_on_port_matches(
        guest_port1,
        World::VNAMESERVER_IPV4_1,
        World::GUEST_IPV4,
        World::DNS_PORT,
        PAYLOAD_PONG,
    );
    world.then_received_reply_on_port_matches(
        guest_port2,
        World::VNAMESERVER_IPV4_2,
        World::GUEST_IPV4,
        World::DNS_PORT,
        PAYLOAD_PONG,
    );
}

// Scenario: Multiple IPv4 host DNS servers queried via IPv6 guest queries
//   Given two running IPv4 DNS servers on the host
//   And a dual-stack LibSlirp stack configured with both DNS servers
//   When the guest sends distinct IPv6 DNS queries to both IPv6 virtual
// nameservers   Then the guest receives corresponding replies for both queries
#[test]
fn test_udp_reverse_cross_family_multiple_dns_servers() {
    // Given
    let mut world = World::new();
    let server1_idx = world.given_ipv4_dns_server();
    let server2_idx = world.given_ipv4_dns_server();
    world.given_slirp_with_dns(&[server1_idx, server2_idx]);

    // When
    let guest_port1 = world.next_guest_port();
    let guest_port2 = world.next_guest_port();
    world.when_send_ipv6_udp(World::VNAMESERVER_IPV6_1, guest_port1, World::DNS_PORT, PAYLOAD);
    world.when_send_ipv6_udp(World::VNAMESERVER_IPV6_2, guest_port2, World::DNS_PORT, PAYLOAD);
    world.when_collect_replies(2, Duration::from_secs(4));

    // Then
    world.then_received_reply_on_port_matches(
        guest_port1,
        World::VNAMESERVER_IPV6_1,
        World::GUEST_IPV6,
        World::DNS_PORT,
        PAYLOAD_PONG,
    );
    world.then_received_reply_on_port_matches(
        guest_port2,
        World::VNAMESERVER_IPV6_2,
        World::GUEST_IPV6,
        World::DNS_PORT,
        PAYLOAD_PONG,
    );
}

// Scenario: Secondary IPv6 DNS server queried in a mixed IPv4/IPv6
// configuration   Given an IPv4 DNS server and an IPv6 DNS server configured on
// the host   And a dual-stack LibSlirp stack configured with [IPv4, IPv6] host
// DNS   When the guest sends an IPv6 query to the secondary nameserver
// (VNAMESERVER_IPV6_2)   Then the guest receives the DNS reply matching
// VNAMESERVER_IPV6_2
#[test]
fn test_udp_ipv6_multi_server_mixed_family_dns() {
    // Given
    let mut world = World::new();
    let server1_ipv4 = world.given_ipv4_dns_server();
    let server2_ipv6 = world.given_ipv6_dns_server();
    world.given_slirp_with_dns(&[server1_ipv4, server2_ipv6]);

    // When: Guest queries secondary nameserver (VNAMESERVER_IPV6_2 -> server2_ipv6)
    let guest_port = world.next_guest_port();
    world.when_send_ipv6_udp(World::VNAMESERVER_IPV6_2, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_receive_reply(Duration::from_secs(2));

    // Then: Response is received from VNAMESERVER_IPV6_2 with port 53
    world.then_received_reply_matches(
        World::VNAMESERVER_IPV6_2,
        World::GUEST_IPV6,
        World::DNS_PORT,
        guest_port,
        PAYLOAD_PONG,
    );
}

// Scenario: Non-DNS UDP traffic to virtual nameserver address is not
// intercepted   Given a running echo server on the host
//   And a LibSlirp stack with configured DNS
//   When the guest sends non-DNS UDP traffic (port 8080) to the virtual
// nameserver IP   Then the packet is not rewritten to the host DNS server
#[test]
fn test_udp_ipv6_non_dns_to_vnameserver_not_intercepted() {
    // Given
    let mut world = World::new();
    let dns_idx = world.given_ipv6_dns_server();
    world.given_slirp_with_dns(&[dns_idx]);

    // When: Guest sends UDP to port 8080 (non-DNS)
    let guest_port = world.next_guest_port();
    world.when_send_ipv6_udp(World::VNAMESERVER_IPV6_1, guest_port, 8080, PAYLOAD);
    world.when_collect_replies(1, Duration::from_millis(500));

    // Then: No DNS reply received (packet was rejected/not forwarded as DNS)
    world.then_no_replies_received();
}

/// RFC 5737 `TEST-NET-2` address (not assigned to any host interface) used as
/// `outbound_addr` so `udp_attach(so, AF_INET)` fails via `slirp_bind_outbound`
/// without process-global syscall hooks.
const UNBINDABLE_IPV4: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 0);

/// RFC 3849 documentation address (not assigned to any host interface) used as
/// `outbound_addr6` so `udp_attach(so, AF_INET6)` / `udp_reattach(so, AF_INET6)`
/// fail via `slirp_bind_outbound`.
const UNBINDABLE_IPV6: SocketAddrV6 =
    SocketAddrV6::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 0, 0, 0);

/// RFC 5737 `TEST-NET-3` address used as a non-DNS port-53 destination so its
/// role is distinct from `UNBINDABLE_IPV4`.
const NON_DNS_TEST_IPV4: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 1);

/// RFC 3849 documentation address used as a non-DNS IPv6 port-53 destination so
/// its role is distinct from `UNBINDABLE_IPV6`.
const NON_DNS_TEST_IPV6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x53);

#[cfg(target_os = "linux")]
fn closed_ipv6_loopback_addr() -> std::net::SocketAddr {
    let sock =
        std::net::UdpSocket::bind("[::1]:0").expect("Failed to reserve ephemeral [::1] UDP port");
    sock.local_addr().expect("Bound [::1] UDP socket must have local_addr")
}

// Scenario: IPv4 DNS query is dropped without cross-family fallback when AF_INET attach fails
#[test]
fn test_udp_ipv4_dns_dropped_when_af_inet_attach_fails() {
    // Given a running IPv6 host DNS server and a LibSlirp stack with unbindable IPv4 outbound_addr
    let mut world = World::new();
    let server_idx = world.given_ipv6_dns_server();
    world.given_slirp(SlirpConfig {
        outbound_addr: Some(UNBINDABLE_IPV4),
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    // When the guest sends an IPv4 DNS query to 10.0.2.3:53
    let guest_port = world.next_guest_port();
    world.when_send_ipv4_udp(World::VNAMESERVER_IPV4_1, guest_port, World::DNS_PORT, PAYLOAD);
    // Exceed libslirp's 500 ms post-ARP slowtimo flush so a spurious fallback reply is not missed.
    world.when_collect_replies(1, Duration::from_secs(2));

    // Then no UDP reply or ICMPv4 Destination Unreachable is emitted
    world.then_no_replies_received();
    world.then_no_icmpv4_unreach_received();
}

// Scenario: IPv6 DNS query falls back to an IPv4 host DNS socket when AF_INET6 attach fails
#[test]
fn test_udp_ipv6_dns_fallback_when_af_inet6_attach_fails() {
    // Given a running IPv4 host DNS server and a dual-stack LibSlirp stack with unbindable IPv6
    // outbound_addr6
    let mut world = World::new();
    let server_idx = world.given_ipv4_dns_server();
    world.given_slirp(SlirpConfig {
        in_enabled: true,
        in6_enabled: true,
        outbound_addr6: Some(UNBINDABLE_IPV6),
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    // When the guest sends an IPv6 DNS query to fec0::3:53
    let guest_port = world.next_guest_port();
    world.when_send_ipv6_udp(World::VNAMESERVER_IPV6, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_receive_reply(Duration::from_secs(2));

    // Then the guest receives the DNS reply from fec0::3:53
    world.then_received_reply_matches(
        World::VNAMESERVER_IPV6,
        World::GUEST_IPV6,
        World::DNS_PORT,
        guest_port,
        PAYLOAD_PONG,
    );
}

// Scenario: Reusing an IPv6 DNS client port for non-DNS port 53 traffic when IPv6 reattach fails
// returns ICMPv6 No Route to Destination and shuts down cleanly
#[test]
fn test_udp_ipv6_non_dns_port53_on_reused_dns_port_returns_unreach() {
    // Given a dual-stack LibSlirp stack with unbindable IPv6 outbound_addr6 and an IPv6 DNS query
    // already answered on an AF_INET fallback socket
    let mut world = World::new();
    let server_idx = world.given_ipv4_dns_server();
    world.given_slirp(SlirpConfig {
        in_enabled: true,
        in6_enabled: true,
        outbound_addr6: Some(UNBINDABLE_IPV6),
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    let guest_port = world.next_guest_port();
    world.when_send_ipv6_udp(World::VNAMESERVER_IPV6, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_receive_reply(Duration::from_secs(2));

    // When the guest sends IPv6 UDP from the same port to [2001:db8::53]:53
    world.when_send_ipv6_udp(NON_DNS_TEST_IPV6, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_wait_for_icmpv6_unreach(Duration::from_secs(2));

    // Then the guest receives ICMPv6 Destination Unreachable (No Route to Destination, code 0)
    world.then_received_icmpv6_unreach_code(Icmpv6UnreachableCode::NoRoute);
}

// Scenario: Non-virtual port 53 traffic does not fall back to a cross-family socket when AF_INET
// attach fails
#[test]
fn test_udp_ipv4_non_dns_port53_does_not_fallback_when_af_inet_attach_fails() {
    // Given a running IPv6 host DNS server and a LibSlirp stack with unbindable IPv4 outbound_addr
    let mut world = World::new();
    let server_idx = world.given_ipv6_dns_server();
    world.given_slirp(SlirpConfig {
        outbound_addr: Some(UNBINDABLE_IPV4),
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    // When the guest sends IPv4 UDP from a fresh port to 203.0.113.1:53
    let guest_port = world.next_guest_port();
    world.when_send_ipv4_udp(NON_DNS_TEST_IPV4, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_collect_replies(1, Duration::from_millis(500));

    // Then no UDP reply or ICMPv4 Destination Unreachable is emitted
    world.then_no_replies_received();
    world.then_no_icmpv4_unreach_received();
}

// Scenario: Non-virtual IPv6 port 53 traffic does not fall back to a cross-family socket when
// AF_INET6 attach fails
#[test]
fn test_udp_ipv6_non_dns_port53_does_not_fallback_when_af_inet6_attach_fails() {
    // Given a running IPv4 host DNS server and a dual-stack LibSlirp stack with unbindable IPv6
    // outbound_addr6
    let mut world = World::new();
    let server_idx = world.given_ipv4_dns_server();
    world.given_slirp(SlirpConfig {
        in_enabled: true,
        in6_enabled: true,
        outbound_addr6: Some(UNBINDABLE_IPV6),
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    // When the guest sends IPv6 UDP from a fresh port to [2001:db8::53]:53
    let guest_port = world.next_guest_port();
    world.when_send_ipv6_udp(NON_DNS_TEST_IPV6, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_collect_replies(1, Duration::from_millis(500));

    // Then no UDP reply or ICMPv6 error or Neighbor Solicitation is emitted
    world.then_no_replies_received();
    world.then_no_icmpv6_errors_or_ns_received();
}

// Scenario: Virtual DNS query with disable_dns set does not fall back to a cross-family socket
// when AF_INET attach fails
#[test]
fn test_udp_ipv4_dns_disabled_does_not_fallback_when_af_inet_attach_fails() {
    // Given a running IPv6 host DNS server and a LibSlirp stack with disable_dns enabled and
    // unbindable IPv4 outbound_addr
    let mut world = World::new();
    let server_idx = world.given_ipv6_dns_server();
    world.given_slirp(SlirpConfig {
        disable_dns: true,
        outbound_addr: Some(UNBINDABLE_IPV4),
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    // When the guest sends an IPv4 DNS query to 10.0.2.3:53
    let guest_port = world.next_guest_port();
    world.when_send_ipv4_udp(World::VNAMESERVER_IPV4_1, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_collect_replies(1, Duration::from_millis(500));

    // Then no UDP reply or ICMPv4 Destination Unreachable is emitted
    world.then_no_replies_received();
    world.then_no_icmpv4_unreach_received();
}

// Scenario: Non-port-53 UDP packet to the virtual nameserver does not fall back to a cross-family
// socket when AF_INET attach fails
#[test]
fn test_udp_ipv4_non_port53_to_vnameserver_does_not_fallback_when_af_inet_attach_fails() {
    // Given a running IPv6 host DNS server and a LibSlirp stack with unbindable IPv4 outbound_addr
    let mut world = World::new();
    let server_idx = world.given_ipv6_dns_server();
    world.given_slirp(SlirpConfig {
        outbound_addr: Some(UNBINDABLE_IPV4),
        host_dns: vec![world.server_addr(server_idx)],
        ..Default::default()
    });

    // When the guest sends IPv4 UDP to 10.0.2.3:8080
    let guest_port = world.next_guest_port();
    world.when_send_ipv4_udp(World::VNAMESERVER_IPV4_1, guest_port, 8080, PAYLOAD);
    world.when_collect_replies(1, Duration::from_millis(500));

    // Then no UDP reply or ICMPv4 Destination Unreachable is emitted
    world.then_no_replies_received();
    world.then_no_icmpv4_unreach_received();
}

// Scenario: Cross-family IPv4 DNS query to an unreachable IPv6 host DNS port does not emit an
// ICMPv6 error or Neighbor Solicitation into the guest
#[cfg(target_os = "linux")]
#[test]
fn test_udp_ipv4_dns_cross_family_icmp6_errqueue_no_icmp6_error() {
    // Given an unreachable [::1] UDP port configured as the host DNS server
    let closed_v6 = closed_ipv6_loopback_addr();
    let mut world = World::new();
    world.given_slirp(SlirpConfig { host_dns: vec![closed_v6], ..Default::default() });

    // When the guest sends an IPv4 DNS query to 10.0.2.3:53
    let guest_port = world.next_guest_port();
    world.when_send_ipv4_udp(World::VNAMESERVER_IPV4_1, guest_port, World::DNS_PORT, PAYLOAD);
    world.when_collect_replies(1, Duration::from_millis(500));

    // Then neither a UDP reply nor an ICMPv6 error or Neighbor Solicitation is delivered
    world.then_no_replies_received();
    world.then_no_icmpv6_errors_or_ns_received();
}
