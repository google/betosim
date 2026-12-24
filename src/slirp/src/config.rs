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

//! Virtual network configuration, address translation, and TCP route selection.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use ipnet::{Ipv4Net, Ipv6Net};
use netsim_packets::{DNS_PORT, MacAddr};

use crate::actions::{ConnectRoute, IpFamily};

/// Link-local IPv6 address assumed by the virtual gateway for NDP and DHCPv6 (matches C libslirp).
pub const GATEWAY_LINK_LOCAL_IPV6: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
/// Default locally administered virtual gateway MAC matching QEMU/libslirp's `52:55:0a:00:02:02`.
pub const DEFAULT_GATEWAY_MAC: MacAddr = MacAddr { bytes: [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02] };
/// Consecutive IPv4 addresses reserved for dynamic DHCP leases (matches C libslirp's 16-host pool).
pub const DHCP_POOL_SIZE: u8 = 16;
/// Cap on concurrent TCP flows (including pending connects), matching `MAX_UDP_FLOWS` (1,024)
/// to bound per-emulator memory (256 KiB stalled payload per direction per flow) and sockets.
pub const MAX_TCP_SESSIONS: usize = MAX_UDP_FLOWS;
/// Cap on concurrent UDP NAT mappings (matching legacy `slirp`'s 1,024-flow limit) to bound
/// per-emulator memory and host sockets.
pub const MAX_UDP_FLOWS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DhcpConfig {
    pub start: Ipv4Addr,
}

impl Default for DhcpConfig {
    /// Matches QEMU/C `libslirp` and `libslirp-rs` default `vdhcp_start`.
    fn default() -> Self {
        Self { start: Ipv4Addr::new(10, 0, 2, 16) }
    }
}

impl DhcpConfig {
    pub fn pool_ips(&self, v4: &Ipv4Config) -> impl Iterator<Item = Ipv4Addr> {
        let start = u32::from(self.start);
        (0..u32::from(DHCP_POOL_SIZE)).filter_map(move |offset| {
            let ip = Ipv4Addr::from(start.checked_add(offset)?);
            v4.is_assignable_guest_ip(ip).then_some(ip)
        })
    }

    pub fn contains(&self, v4: &Ipv4Config, ip: Ipv4Addr) -> bool {
        self.pool_ips(v4).any(|candidate| candidate == ip)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipv4Config {
    pub subnet: Ipv4Net,
    pub gateway: Ipv4Addr,
    pub dns: Ipv4Addr,
    /// DHCPv4 server configuration; `None` disables DHCPv4 (dropping UDP/67) for static addressing.
    pub dhcp: Option<DhcpConfig>,
}

impl Default for Ipv4Config {
    /// Matches QEMU/C `libslirp` and `libslirp-rs` default virtual IPv4 subnet.
    fn default() -> Self {
        Self {
            subnet: Ipv4Net::new_assert(Ipv4Addr::new(10, 0, 2, 0), 24),
            gateway: Ipv4Addr::new(10, 0, 2, 2),
            dns: Ipv4Addr::new(10, 0, 2, 3),
            dhcp: Some(DhcpConfig::default()),
        }
    }
}

impl Ipv4Config {
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        self.subnet.contains(&ip)
    }

    pub fn is_virtual_ip(&self, ip: Ipv4Addr) -> bool {
        ip == self.gateway || ip == self.dns
    }

    pub fn is_subnet_network(&self, ip: Ipv4Addr) -> bool {
        // RFC 3021 /31 point-to-point links and /32 host routes have no separate network address.
        self.subnet.prefix_len() < 31 && ip == self.subnet.network()
    }

    pub fn is_subnet_broadcast(&self, ip: Ipv4Addr) -> bool {
        self.subnet.prefix_len() < 31 && ip == self.subnet.broadcast()
    }

    pub fn is_non_unicast(&self, ip: Ipv4Addr) -> bool {
        ip.is_multicast()
            || ip.octets()[0] == 0
            || ip.is_broadcast()
            || self.is_subnet_network(ip)
            || self.is_subnet_broadcast(ip)
    }

    /// Returns true if `ip` is a unicast host address in the subnet (excluding
    /// network, broadcast, non-unicast, and virtual SLIRP addresses).
    pub fn is_assignable_guest_ip(&self, ip: Ipv4Addr) -> bool {
        self.contains(ip) && !self.is_non_unicast(ip) && !self.is_virtual_ip(ip)
    }

    /// Returns true if a DHCPv4 request to `ip` targets this gateway or a broadcast address.
    pub fn is_dhcp_target(&self, ip: Ipv4Addr) -> bool {
        ip == self.gateway || ip.is_broadcast() || self.is_subnet_broadcast(ip)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipv6Config {
    pub subnet: Ipv6Net,
    pub gateway: Ipv6Addr,
    pub dns: Ipv6Addr,
}

impl Default for Ipv6Config {
    /// Matches QEMU/C `libslirp` and `libslirp-rs` defaults (using the
    /// historical `fec0::/64` site-local prefix for guest parity).
    fn default() -> Self {
        Self {
            subnet: Ipv6Net::new_assert(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 64),
            gateway: Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2),
            dns: Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3),
        }
    }
}

impl Ipv6Config {
    pub fn network(&self) -> Ipv6Addr {
        self.subnet.network()
    }

    /// Builds an address in this prefix with `host` in the low byte, returning
    /// `None` if `host` does not fit within the prefix's host bits.
    pub fn host_addr(&self, host: u8) -> Option<Ipv6Addr> {
        let host_offset = u128::from(host);
        if (host_offset & !u128::from(self.subnet.hostmask())) != 0 {
            return None;
        }
        Some(Ipv6Addr::from(u128::from(self.subnet.network()) | host_offset))
    }

    pub fn contains(&self, ip: Ipv6Addr) -> bool {
        self.subnet.contains(&ip)
    }

    pub fn is_virtual_ip(&self, ip: Ipv6Addr) -> bool {
        ip == self.gateway || ip == self.dns || ip == GATEWAY_LINK_LOCAL_IPV6
    }

    pub fn is_gateway_ip(&self, ip: Ipv6Addr) -> bool {
        ip == self.gateway || ip == GATEWAY_LINK_LOCAL_IPV6
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub gateway_mac: MacAddr,
    /// IPv4 network configuration; `None` disables IPv4, ARP, ICMPv4, and DHCPv4 handling.
    pub ipv4: Option<Ipv4Config>,
    /// IPv6 network configuration; `None` disables IPv6, NDP, ICMPv6, and DHCPv6 handling.
    pub ipv6: Option<Ipv6Config>,
    pub dns_servers: Vec<SocketAddr>,
    /// When true, intercepts port 53 traffic to virtual DNS/gateway IPs and rejects non-DNS
    /// traffic to dedicated virtual DNS IPs.
    pub virtual_dns_enabled: bool,
    /// When true, rejects both gateway-to-loopback translation and explicit loopback destinations.
    pub disable_host_loopback: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            gateway_mac: DEFAULT_GATEWAY_MAC,
            ipv4: Some(Ipv4Config::default()),
            ipv6: Some(Ipv6Config::default()),
            dns_servers: Vec::new(),
            virtual_dns_enabled: true,
            disable_host_loopback: false,
        }
    }
}

impl Config {
    pub fn is_non_unicast_ip(&self, ip: IpAddr) -> bool {
        match ip.to_canonical() {
            IpAddr::V4(v4) => self.ipv4.as_ref().map_or_else(
                || v4.is_multicast() || v4.octets()[0] == 0 || v4.is_broadcast(),
                |cfg| cfg.is_non_unicast(v4),
            ),
            IpAddr::V6(v6) => v6.is_multicast() || v6.is_unspecified(),
        }
    }

    pub fn is_virtual_ip(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.ipv4.as_ref().is_some_and(|cfg| cfg.is_virtual_ip(v4)),
            IpAddr::V6(v6) => self.ipv6.as_ref().is_some_and(|cfg| cfg.is_virtual_ip(v6)),
        }
    }

    fn is_dns_addr(&self, ip: IpAddr) -> bool {
        self.virtual_dns_enabled && self.is_virtual_ip(ip)
    }

    /// Returns true if `ip` is handled locally as a gateway address (or the
    /// dedicated virtual DNS address when `virtual_dns_enabled` is true).
    pub fn is_local_virtual_ip(&self, ip: IpAddr) -> bool {
        self.is_gateway_ip(ip) || self.is_dns_addr(ip)
    }

    /// Returns true if `ip` terminates locally (gateway, multicast, or broadcast, plus the
    /// dedicated DNS IP when `virtual_dns_enabled` is true) without decrementing TTL/hop limit.
    pub fn is_ttl_exempt(&self, ip: IpAddr) -> bool {
        let local_virtual = self.is_local_virtual_ip(ip);
        match ip {
            IpAddr::V4(v4) => {
                local_virtual
                    || v4.is_broadcast()
                    || v4.is_multicast()
                    || self.ipv4.as_ref().is_some_and(|cfg| cfg.is_subnet_broadcast(v4))
            }
            IpAddr::V6(v6) => local_virtual || v6.is_multicast(),
        }
    }

    pub fn is_dns_endpoint(&self, addr: SocketAddr) -> bool {
        addr.port() == DNS_PORT && self.is_dns_addr(addr.ip())
    }

    /// Virtual IPv4 DNS address to advertise in DHCPv4, or `None` when IPv4 or
    /// virtual DNS is disabled.
    ///
    /// Matches C `libslirp` (`bootp.c`) in advertising the virtual address
    /// regardless of upstream family (though `bootp.c` gates on `!restricted`
    /// rather than `disable_dns`). Omitting Option 6 leaves Android's
    /// `DnsResolver` with no nameservers during DHCPv4-before-SLAAC, causing
    /// immediate `ESRCH` probe failures that temporarily disable Wi-Fi for no
    /// internet. Unmatched-family UDP queries are dropped rather than forwarded
    /// across families.
    pub fn advertised_dns_v4(&self) -> Option<Ipv4Addr> {
        self.virtual_dns_enabled.then_some(self.ipv4.as_ref()?.dns)
    }

    /// Virtual IPv6 DNS address to advertise in NDP RDNSS and DHCPv6, or `None`
    /// when virtual DNS is disabled or no IPv6 upstream DNS server is configured.
    pub fn advertised_dns_v6(&self) -> Option<Ipv6Addr> {
        let v6 = self.ipv6.as_ref()?;
        (self.virtual_dns_enabled
            && self.dns_servers.iter().any(|s| IpFamily::of(s.ip()) == IpFamily::V6))
        .then_some(v6.dns)
    }

    pub fn is_gateway_ip(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.ipv4.as_ref().is_some_and(|cfg| v4 == cfg.gateway),
            IpAddr::V6(v6) => self.ipv6.as_ref().is_some_and(|cfg| cfg.is_gateway_ip(v6)),
        }
    }

    pub const fn is_ipv4_mapped(ip: IpAddr) -> bool {
        matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some())
    }

    /// Returns true if `ip` is a valid invoking source address to receive an
    /// ICMP/ICMPv6 error reply (excludes non-unicast, loopback, IPv4 Class E
    /// `240.0.0.0/4`, and IPv4-mapped IPv6 per RFC 1122 section 3.2.2 / RFC 4291).
    pub fn is_valid_icmp_error_source(&self, ip: IpAddr) -> bool {
        if self.is_non_unicast_ip(ip) || Self::is_ipv4_mapped(ip) || ip.is_loopback() {
            return false;
        }
        !matches!(ip, IpAddr::V4(v4) if v4.octets()[0] >= 240)
    }

    fn is_dedicated_dns_ip(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                self.ipv4.as_ref().is_some_and(|cfg| v4 == cfg.dns && v4 != cfg.gateway)
            }
            IpAddr::V6(v6) => {
                self.ipv6.as_ref().is_some_and(|cfg| v6 == cfg.dns && !cfg.is_gateway_ip(v6))
            }
        }
    }

    /// Maps virtual gateway destinations (including IPv6 link-local `fe80::2`)
    /// to host loopback unless disabled, refuses traffic to the dedicated
    /// virtual DNS IP when `virtual_dns_enabled` is true (callers must
    /// intercept virtual DNS endpoints first), and rejects non-unicast,
    /// IPv4-mapped, and (when `disable_host_loopback` is set) explicit loopback
    /// destinations. Unlike C `libslirp`'s `sotranslate_out`, this does not
    /// alias arbitrary non-gateway addresses in `vprefix_addr6/vprefix_len` or
    /// translate virtual DNS destinations inline.
    pub fn translate_destination(&self, dst: SocketAddr) -> Option<SocketAddr> {
        // RFC 4291 section 2.5.5.2 / RFC 4038 section 4.2: IPv4-mapped IPv6
        // addresses must not appear on the wire and cannot bypass IPv4 checks.
        if self.is_non_unicast_ip(dst.ip()) || Self::is_ipv4_mapped(dst.ip()) {
            return None;
        }
        if self.virtual_dns_enabled && self.is_dedicated_dns_ip(dst.ip()) {
            return None;
        }
        if self.disable_host_loopback && (dst.ip().is_loopback() || self.is_gateway_ip(dst.ip())) {
            return None;
        }
        if self.is_gateway_ip(dst.ip()) {
            let loopback = match dst.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            };
            return Some(SocketAddr::new(loopback, dst.port()));
        }
        Some(dst)
    }

    /// Maps a host loopback reply source IP (`127.0.0.1` / `::1`) back to the
    /// configured virtual gateway IP (matching C libslirp reverse-NAT so guests
    /// do not drop loopback replies on non-loopback interfaces), leaving all
    /// other addresses unchanged.
    #[must_use]
    pub fn translate_reply_source(&self, from_ip: IpAddr) -> IpAddr {
        match from_ip {
            IpAddr::V4(v4) if v4 == Ipv4Addr::LOCALHOST => {
                self.ipv4.as_ref().map_or(from_ip, |c| IpAddr::V4(c.gateway))
            }
            IpAddr::V6(v6) if v6 == Ipv6Addr::LOCALHOST => {
                self.ipv6.as_ref().map_or(from_ip, |c| IpAddr::V6(c.gateway))
            }
            other => other,
        }
    }

    pub fn matching_dns_servers(&self, family: IpFamily) -> Vec<SocketAddr> {
        self.dns_servers.iter().copied().filter(|s| IpFamily::of(s.ip()) == family).collect()
    }

    pub fn resolve_tcp_connect_route(&self, dest: SocketAddr) -> Option<ConnectRoute> {
        if self.is_dns_endpoint(dest) {
            return self
                .dns_servers
                .iter()
                .copied()
                .find(|s| IpFamily::of(s.ip()) == IpFamily::of(dest.ip()))
                .map(ConnectRoute::Direct);
        }

        let target = self.translate_destination(dest)?;
        if self.is_gateway_ip(dest.ip()) {
            Some(ConnectRoute::Direct(target))
        } else {
            Some(ConnectRoute::ViaProxy(target))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translate_destination_refuses_traffic_to_virtual_dns_ip() {
        let config = Config::default();
        let v6_dns = IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3));
        for dst in [
            SocketAddr::from(([10, 0, 2, 3], 80)),
            SocketAddr::from(([10, 0, 2, 3], DNS_PORT)),
            SocketAddr::new(v6_dns, 80),
            SocketAddr::new(v6_dns, DNS_PORT),
        ] {
            assert_eq!(config.translate_destination(dst), None, "{dst}");
        }
    }

    #[test]
    fn translate_destination_maps_ipv4_gateway_to_loopback() {
        let config = Config::default();
        assert_eq!(
            config.translate_destination(SocketAddr::from(([10, 0, 2, 2], 8080))),
            Some(SocketAddr::from(([127, 0, 0, 1], 8080)))
        );
    }

    #[test]
    fn translate_destination_maps_ipv6_gateways_to_loopback_unless_disabled() {
        let config = Config::default();
        let v6_gw = IpAddr::V6(config.ipv6.as_ref().expect("v6").gateway);
        assert_eq!(
            config.translate_destination(SocketAddr::new(v6_gw, 8080)),
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080))
        );
        assert_eq!(
            config.translate_destination(SocketAddr::new(IpAddr::V6(GATEWAY_LINK_LOCAL_IPV6), 80)),
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 80))
        );
        let disabled = Config { disable_host_loopback: true, ..config };
        for addr in [
            v6_gw,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
        ] {
            assert_eq!(disabled.translate_destination(SocketAddr::new(addr, 8080)), None);
        }
    }

    #[test]
    fn dhcp_pool_excludes_network_gateway_dns_and_broadcast() {
        let v4 = Ipv4Config {
            subnet: Ipv4Net::new_assert(Ipv4Addr::new(10, 0, 2, 0), 29),
            gateway: Ipv4Addr::new(10, 0, 2, 1),
            dns: Ipv4Addr::new(10, 0, 2, 2),
            dhcp: Some(DhcpConfig { start: Ipv4Addr::new(10, 0, 2, 0) }),
        };
        let dhcp = v4.dhcp.as_ref().expect("dhcp");
        let ips: Vec<Ipv4Addr> = dhcp.pool_ips(&v4).collect();
        assert_eq!(ips, [3, 4, 5, 6].map(|last| Ipv4Addr::new(10, 0, 2, last)).to_vec());
        assert!(!dhcp.contains(&v4, Ipv4Addr::new(10, 0, 2, 0)));
        assert!(!dhcp.contains(&v4, Ipv4Addr::new(10, 0, 2, 7)));
    }

    #[test]
    fn dhcp_pool_allows_single_host_slash32_subnet() {
        let slash32 = Ipv4Config {
            subnet: Ipv4Net::new_assert(Ipv4Addr::new(10, 0, 2, 16), 32),
            dhcp: Some(DhcpConfig { start: Ipv4Addr::new(10, 0, 2, 16) }),
            ..Default::default()
        };
        assert_eq!(
            slash32.dhcp.as_ref().expect("dhcp").pool_ips(&slash32).collect::<Vec<_>>(),
            vec![Ipv4Addr::new(10, 0, 2, 16)]
        );
    }

    #[test]
    fn is_non_unicast_ip_catches_ipv4_mapped_ipv6() {
        let config = Config::default();
        for (v4, expected) in [
            (Ipv4Addr::UNSPECIFIED, true),
            (Ipv4Addr::BROADCAST, true),
            (Ipv4Addr::new(10, 0, 2, 255), true),
            (Ipv4Addr::new(224, 0, 0, 1), true),
            (Ipv4Addr::new(198, 51, 100, 1), false),
        ] {
            assert_eq!(config.is_non_unicast_ip(IpAddr::V6(v4.to_ipv6_mapped())), expected, "{v4}");
        }
    }

    #[test]
    fn matching_dns_servers_filters_to_requested_family() {
        let s4_a = SocketAddr::from(([192, 0, 2, 1], 53));
        let s4_b = SocketAddr::from(([192, 0, 2, 2], 53));
        let s6: SocketAddr = "[2001:db8::1]:53".parse().expect("v6");
        let mixed = Config { dns_servers: vec![s4_a, s6, s4_b], ..Config::default() };
        for (family, expected) in [(IpFamily::V6, vec![s6]), (IpFamily::V4, vec![s4_a, s4_b])] {
            assert_eq!(mixed.matching_dns_servers(family), expected);
        }
        let v6_only = Config { dns_servers: vec![s6], ..Config::default() };
        assert!(v6_only.matching_dns_servers(IpFamily::V4).is_empty());
    }

    #[test]
    fn is_dns_endpoint_requires_dns_port_and_enabled_virtual_ip() {
        let config = Config::default();
        assert!(config.is_dns_endpoint(SocketAddr::from(([10, 0, 2, 3], 53))));
        assert!(!config.is_dns_endpoint(SocketAddr::from(([10, 0, 2, 3], 80))));
        assert!(!config.is_dns_endpoint(SocketAddr::from(([198, 51, 100, 1], 53))));
        let disabled = Config { virtual_dns_enabled: false, ..config };
        assert!(!disabled.is_dns_endpoint(SocketAddr::from(([10, 0, 2, 3], 53))));
    }

    #[test]
    fn ipv6_virtual_ip_excludes_loopback() {
        let v6 = Ipv6Config::default();
        assert!(v6.is_virtual_ip(v6.gateway));
        assert!(!v6.is_virtual_ip(Ipv6Addr::LOCALHOST));
    }

    #[test]
    fn ipv4_dhcp_target_classifies_gateway_and_broadcast() {
        let v4 = Ipv4Config::default();
        for (ip, is_dhcp) in [
            (v4.gateway, true),
            (v4.dns, false),
            (Ipv4Addr::BROADCAST, true),
            (Ipv4Addr::new(10, 0, 2, 255), true),
            (Ipv4Addr::new(224, 0, 0, 1), false),
            (Ipv4Addr::new(198, 51, 100, 1), false),
        ] {
            assert_eq!(v4.is_dhcp_target(ip), is_dhcp, "dhcp_target {ip}");
        }
    }

    #[test]
    fn config_is_ttl_exempt_gates_dedicated_dns_on_virtual_dns_enabled() {
        let dns_on = Config::default();
        let dns_off = Config { virtual_dns_enabled: false, ..Config::default() };
        let v4 = Ipv4Config::default();
        let v6 = Ipv6Config::default();
        for (ip, expect_on, expect_off) in [
            (IpAddr::V4(v4.gateway), true, true),
            (IpAddr::V4(v4.dns), true, false),
            (IpAddr::V4(Ipv4Addr::BROADCAST), true, true),
            (IpAddr::V4(Ipv4Addr::new(10, 0, 2, 255)), true, true),
            (IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)), true, true),
            (IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), false, false),
            (IpAddr::V6(v6.gateway), true, true),
            (IpAddr::V6(v6.dns), true, false),
            (IpAddr::V6(GATEWAY_LINK_LOCAL_IPV6), true, true),
            (IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1)), true, true),
            (IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)), false, false),
        ] {
            assert_eq!(dns_on.is_ttl_exempt(ip), expect_on, "dns_on {ip}");
            assert_eq!(dns_off.is_ttl_exempt(ip), expect_off, "dns_off {ip}");
        }
    }

    #[test]
    fn config_is_local_virtual_ip_gates_dedicated_dns_on_virtual_dns_enabled() {
        let dns_on = Config::default();
        let dns_off = Config { virtual_dns_enabled: false, ..Config::default() };
        let v4 = Ipv4Config::default();
        let v6 = Ipv6Config::default();
        for (ip, expect_on, expect_off) in [
            (IpAddr::V4(v4.gateway), true, true),
            (IpAddr::V4(v4.dns), true, false),
            (IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), false, false),
            (IpAddr::V6(v6.gateway), true, true),
            (IpAddr::V6(v6.dns), true, false),
            (IpAddr::V6(GATEWAY_LINK_LOCAL_IPV6), true, true),
            (IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)), false, false),
        ] {
            assert_eq!(dns_on.is_local_virtual_ip(ip), expect_on, "dns_on {ip}");
            assert_eq!(dns_off.is_local_virtual_ip(ip), expect_off, "dns_off {ip}");
        }
    }

    #[test]
    fn is_non_unicast_ip_handles_disabled_ipv4() {
        let v4_off = Config { ipv4: None, ..Config::default() };
        for (v4, expected) in [
            (Ipv4Addr::UNSPECIFIED, true),
            (Ipv4Addr::new(0, 1, 2, 3), true),
            (Ipv4Addr::BROADCAST, true),
            (Ipv4Addr::new(224, 0, 0, 1), true),
            (Ipv4Addr::new(198, 51, 100, 1), false),
        ] {
            assert_eq!(v4_off.is_non_unicast_ip(IpAddr::V4(v4)), expected, "{v4}");
        }
    }

    #[test]
    fn translate_destination_allows_non_dns_to_dns_ip_when_virtual_dns_disabled() {
        let dns_off = Config { virtual_dns_enabled: false, ..Config::default() };
        let dns_http = SocketAddr::from(([10, 0, 2, 3], 80));
        assert_eq!(dns_off.translate_destination(dns_http), Some(dns_http));
    }

    #[test]
    fn ipv6_subnet_containment_and_host_addr() {
        let v6 = Ipv6Config {
            subnet: Ipv6Net::new_assert(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x0f), 124),
            ..Ipv6Config::default()
        };
        assert_eq!(v6.network(), Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0));
        assert!(v6.contains(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x0f)));
        assert!(!v6.contains(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10)));
        assert_eq!(v6.host_addr(0x0f), Some(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x0f)));
        assert_eq!(v6.host_addr(0x10), None);
    }

    #[test]
    fn translate_destination_rejects_this_network_subnet_network_and_ipv4_mapped_v6() {
        let config = Config::default();
        for addr in [
            SocketAddr::from(([0, 0, 0, 1], 80)),
            SocketAddr::from(([10, 0, 2, 0], 80)),
            SocketAddr::new(IpAddr::V6(Ipv4Addr::new(10, 0, 2, 3).to_ipv6_mapped()), 53),
            SocketAddr::new(IpAddr::V6(Ipv4Addr::new(10, 0, 2, 3).to_ipv6_mapped()), 80),
            SocketAddr::new(IpAddr::V6(Ipv4Addr::new(10, 0, 2, 2).to_ipv6_mapped()), 8080),
            SocketAddr::new(IpAddr::V6(Ipv4Addr::new(0, 1, 2, 3).to_ipv6_mapped()), 80),
        ] {
            assert_eq!(config.translate_destination(addr), None, "{addr}");
        }
    }

    #[test]
    fn resolve_tcp_connect_route_matrix() {
        let v4_loopback_dns = SocketAddr::from((Ipv4Addr::LOCALHOST, 53));
        let v6_dns: SocketAddr = "[2001:db8::53]:53".parse().expect("v6");
        let no_loopback = Config {
            dns_servers: vec![v4_loopback_dns],
            disable_host_loopback: true,
            ..Config::default()
        };
        let with_loopback = Config { dns_servers: vec![v6_dns], ..Config::default() };
        let dns_disabled = Config { virtual_dns_enabled: false, ..with_loopback.clone() };
        let v6_virtual_dns =
            SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3)), 53);

        for (label, cfg, dest, expected) in [
            (
                "dns bypasses disable_host_loopback",
                &no_loopback,
                SocketAddr::from(([10, 0, 2, 3], 53)),
                Some(ConnectRoute::Direct(v4_loopback_dns)),
            ),
            ("missing dns family returns None", &no_loopback, v6_virtual_dns, None),
            (
                "external routes via proxy",
                &no_loopback,
                SocketAddr::from(([198, 51, 100, 1], 443)),
                Some(ConnectRoute::ViaProxy(SocketAddr::from(([198, 51, 100, 1], 443)))),
            ),
            (
                "gateway routes directly to loopback",
                &with_loopback,
                SocketAddr::from(([10, 0, 2, 2], 8080)),
                Some(ConnectRoute::Direct(SocketAddr::from((Ipv4Addr::LOCALHOST, 8080)))),
            ),
            (
                "dns disabled routes virtual dns via proxy",
                &dns_disabled,
                SocketAddr::from(([10, 0, 2, 3], 53)),
                Some(ConnectRoute::ViaProxy(SocketAddr::from(([10, 0, 2, 3], 53)))),
            ),
            (
                "dns disabled routes gateway port 53 directly",
                &dns_disabled,
                SocketAddr::from(([10, 0, 2, 2], 53)),
                Some(ConnectRoute::Direct(SocketAddr::from((Ipv4Addr::LOCALHOST, 53)))),
            ),
        ] {
            assert_eq!(cfg.resolve_tcp_connect_route(dest), expected, "{label}");
        }
    }

    #[test]
    fn advertised_dns_gates_v4_on_virtual_dns_and_v6_on_v6_upstream() {
        let v4_upstream = SocketAddr::from(([192, 0, 2, 53], 53));
        let v6_upstream: SocketAddr = "[2001:db8::53]:53".parse().expect("v6");
        let default_v4 = Ipv4Config::default().dns;
        let default_v6 = Ipv6Config::default().dns;

        for (servers, virtual_dns_enabled, exp_v4, exp_v6) in [
            (vec![], true, Some(default_v4), None),
            (vec![v4_upstream], true, Some(default_v4), None),
            (vec![v6_upstream], true, Some(default_v4), Some(default_v6)),
            (vec![v4_upstream, v6_upstream], true, Some(default_v4), Some(default_v6)),
            (vec![v4_upstream, v6_upstream], false, None, None),
        ] {
            let cfg = Config { dns_servers: servers, virtual_dns_enabled, ..Config::default() };
            assert_eq!(cfg.advertised_dns_v4(), exp_v4);
            assert_eq!(cfg.advertised_dns_v6(), exp_v6);
        }
        assert_eq!(Config { ipv4: None, ..Config::default() }.advertised_dns_v4(), None);
    }
}
