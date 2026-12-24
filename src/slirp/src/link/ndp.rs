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

//! Stateless IPv6 Neighbor Discovery Protocol (RFC 4861) responder.

use std::{
    net::{IpAddr, Ipv6Addr},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    ALL_NODES_MAC, ALL_NODES_MULTICAST_V6, DEFAULT_IP_HOP_LIMIT, IPV6_ADDR_LEN, Icmpv6Header,
    Icmpv6Type, MacAddr, NDP_HOP_LIMIT, NDP_OPTION_UNIT_LEN, NeighborAdvertisementBuilder,
    NeighborSolicitation, PrefixInformationOption, RdnssOption, RouterAdvertisement,
    RouterAdvertisementBuilder, SOLICITED_NODE_PREFIX, SourceLinkLayerAddressOption,
    TargetLinkLayerAddressOption, na_flags, ndp_option, verify_icmpv6_checksum,
};
use zerocopy::FromBytes;

use crate::{
    config::{Config, GATEWAY_LINK_LOCAL_IPV6, Ipv6Config},
    link::frame::{FrameBuilder, IcmpMessage},
    stats::DropReason,
};

/// Interval between unsolicited Router Advertisements (matches prior `src/slirp`,
/// within RFC 4861 `MaxRtrAdvInterval <= 1800 s`).
pub const PERIODIC_RA_INTERVAL: Duration = Duration::from_mins(10);
// Matches RFC 4861 section 6.2.1's recommended 30-minute AdvDefaultLifetime
// (3x the periodic RA interval).
const RA_ROUTER_LIFETIME_SECS: u16 = {
    let secs = 3 * PERIODIC_RA_INTERVAL.as_secs();
    assert!(secs <= u16::MAX as u64);
    secs as u16
};
const NA_BODY_MAX_LEN: usize = IPV6_ADDR_LEN + TargetLinkLayerAddressOption::LEN;
const RA_BODY_MAX_LEN: usize = size_of::<RouterAdvertisement>()
    + size_of::<SourceLinkLayerAddressOption>()
    + size_of::<PrefixInformationOption>()
    + size_of::<RdnssOption>();
/// Link-local all-routers IPv6 multicast address `ff02::2` (RFC 4291 section 2.7.1).
const ALL_ROUTERS_MULTICAST_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);

pub struct NdpInput<'a> {
    pub config: &'a Config,
    pub guest_mac: MacAddr,
    pub hop_limit: u8,
    pub src_ip: Ipv6Addr,
    pub dst_ip: Ipv6Addr,
    pub icmpv6_bytes: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub enum NdpOutcome {
    Replied(Bytes),
    /// Valid NDP message intentionally left unanswered (for example, NS for a peer guest).
    Ignored,
    /// Not an NDP solicitation; caller should dispatch to general ICMPv6 handling.
    NotNdp,
}

enum NdpSolicitation {
    Neighbor,
    Router,
}

impl NdpSolicitation {
    const fn from_type(msg_type: Option<Icmpv6Type>) -> Option<Self> {
        match msg_type {
            Some(Icmpv6Type::NeighborSolicitation) => Some(Self::Neighbor),
            Some(Icmpv6Type::RouterSolicitation) => Some(Self::Router),
            _ => None,
        }
    }

    fn handle(self, input: &NdpInput<'_>, body: &[u8]) -> Result<NdpOutcome, DropReason> {
        match self {
            Self::Neighbor => input.handle_neighbor_solicitation(body),
            Self::Router => input.handle_router_solicitation(body),
        }
    }
}

impl NdpInput<'_> {
    fn solicited_node_multicast(target: Ipv6Addr) -> Ipv6Addr {
        let t = target.octets();
        let p = SOLICITED_NODE_PREFIX;
        Ipv6Addr::from([
            p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7], p[8], p[9], p[10], p[11], p[12], t[13],
            t[14], t[15],
        ])
    }

    pub fn handle(&self) -> Result<NdpOutcome, DropReason> {
        let Ok((hdr, body)) = Icmpv6Header::ref_from_prefix(self.icmpv6_bytes) else {
            return Err(DropReason::MalformedFrame);
        };
        let Some(kind) = NdpSolicitation::from_type(hdr.msg_type()) else {
            return Ok(NdpOutcome::NotNdp);
        };
        if self.config.ipv6.is_none() {
            return Err(DropReason::UnsupportedProtocol);
        }
        if self.src_ip.is_multicast()
            || self.src_ip.is_loopback()
            || self.src_ip.to_ipv4_mapped().is_some()
            || self.config.is_local_virtual_ip(IpAddr::V6(self.src_ip))
        {
            return Err(DropReason::NonUnicastSource);
        }
        if self.hop_limit != NDP_HOP_LIMIT || hdr.icmpv6_code != 0 {
            return Err(DropReason::MalformedFrame);
        }
        if !verify_icmpv6_checksum(self.icmpv6_bytes, self.src_ip, self.dst_ip) {
            return Err(DropReason::BadChecksum);
        }
        kind.handle(self, body)
    }

    fn handle_neighbor_solicitation(&self, body: &[u8]) -> Result<NdpOutcome, DropReason> {
        let is_unspecified_src = self.src_ip.is_unspecified();
        let Some(ns) = NeighborSolicitation::parse(body) else {
            return Err(DropReason::MalformedFrame);
        };
        let target_ip = Ipv6Addr::from(ns.target_addr);
        let options = body.get(IPV6_ADDR_LEN..).ok_or(DropReason::MalformedFrame)?;
        if target_ip.is_multicast() || !Self::validate_options(options, !is_unspecified_src) {
            return Err(DropReason::MalformedFrame);
        }
        let solicited_node = Self::solicited_node_multicast(target_ip);
        if is_unspecified_src {
            if self.dst_ip != solicited_node {
                return Err(DropReason::MalformedFrame);
            }
        } else if self.dst_ip != solicited_node
            && !self.config.is_local_virtual_ip(IpAddr::V6(self.dst_ip))
        {
            return Ok(NdpOutcome::Ignored);
        }
        if !self.config.is_local_virtual_ip(IpAddr::V6(target_ip)) {
            return Ok(NdpOutcome::Ignored);
        }
        let (dst_ip, dst_mac, flags) = if is_unspecified_src {
            (ALL_NODES_MULTICAST_V6, ALL_NODES_MAC, na_flags::ROUTER | na_flags::OVERRIDE)
        } else {
            (
                self.src_ip,
                self.guest_mac,
                na_flags::ROUTER | na_flags::SOLICITED | na_flags::OVERRIDE,
            )
        };
        let mut na_body = [0u8; NA_BODY_MAX_LEN];
        let Some(written) = NeighborAdvertisementBuilder::new(&mut na_body).and_then(|b| {
            b.target_addr(target_ip.octets())
                .target_link_layer_addr(self.config.gateway_mac.bytes)
                .build()
        }) else {
            return Err(DropReason::MalformedFrame);
        };
        let Some(body_slice) = na_body.get(..written) else {
            return Err(DropReason::MalformedFrame);
        };
        let frame = FrameBuilder { src_mac: self.config.gateway_mac, dst_mac }.icmpv6(
            target_ip,
            dst_ip,
            NDP_HOP_LIMIT,
            &IcmpMessage {
                kind: Icmpv6Type::NeighborAdvertisement,
                code: 0,
                rest: [flags, 0, 0, 0],
                body: body_slice,
            },
        );
        Ok(frame.map_or(NdpOutcome::Ignored, NdpOutcome::Replied))
    }

    fn handle_router_solicitation(&self, body: &[u8]) -> Result<NdpOutcome, DropReason> {
        let Some(v6) = self.config.ipv6.as_ref() else {
            return Err(DropReason::UnsupportedProtocol);
        };
        let is_unspecified_src = self.src_ip.is_unspecified();
        if !Self::validate_options(body, !is_unspecified_src) {
            return Err(DropReason::MalformedFrame);
        }
        if self.dst_ip != ALL_ROUTERS_MULTICAST_V6 && !v6.is_gateway_ip(self.dst_ip) {
            return Ok(NdpOutcome::Ignored);
        }
        let (dst_ip, dst_mac) = if is_unspecified_src {
            (ALL_NODES_MULTICAST_V6, ALL_NODES_MAC)
        } else {
            (self.src_ip, self.guest_mac)
        };
        let frame = RouterAdvertisementFrame {
            gateway_mac: self.config.gateway_mac,
            v6,
            advertised_dns: self.config.advertised_dns_v6(),
        }
        .encode(dst_mac, dst_ip);
        Ok(frame.map_or(NdpOutcome::Ignored, NdpOutcome::Replied))
    }

    fn validate_options(mut options: &[u8], allow_slla: bool) -> bool {
        while let Some((&[kind, units], _)) = options.split_first_chunk::<2>() {
            if units == 0 || (!allow_slla && kind == ndp_option::SOURCE_LINK_LAYER_ADDR) {
                return false;
            }
            let len = usize::from(units) * NDP_OPTION_UNIT_LEN;
            let Some(next) = options.get(len..) else {
                return false;
            };
            options = next;
        }
        options.is_empty()
    }
}

pub struct RouterAdvertisementFrame<'a> {
    pub gateway_mac: MacAddr,
    pub v6: &'a Ipv6Config,
    pub advertised_dns: Option<Ipv6Addr>,
}

impl RouterAdvertisementFrame<'_> {
    pub fn periodic(&self) -> Option<Bytes> {
        self.encode(ALL_NODES_MAC, ALL_NODES_MULTICAST_V6)
    }

    fn encode(&self, dst_mac: MacAddr, dst_ip: Ipv6Addr) -> Option<Bytes> {
        let mut ra_body = [0u8; RA_BODY_MAX_LEN];
        let mut ra = RouterAdvertisementBuilder::new(&mut ra_body)?;
        if let Some(dns) = self.advertised_dns {
            ra = ra.rdnss(dns.octets(), u32::from(RA_ROUTER_LIFETIME_SECS));
        }
        let body_len = ra.build(
            0,
            0,
            self.gateway_mac.bytes,
            self.v6.network().octets(),
            self.v6.subnet.prefix_len(),
        )?;
        let [lt_hi, lt_lo] = RA_ROUTER_LIFETIME_SECS.to_be_bytes();
        FrameBuilder { src_mac: self.gateway_mac, dst_mac }.icmpv6(
            GATEWAY_LINK_LOCAL_IPV6,
            dst_ip,
            NDP_HOP_LIMIT,
            &IcmpMessage {
                kind: Icmpv6Type::RouterAdvertisement,
                code: 0,
                rest: [DEFAULT_IP_HOP_LIMIT, 0, lt_hi, lt_lo],
                body: ra_body.get(..body_len)?,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use ipnet::Ipv6Net;
    use netsim_packets::{EthernetFrame, Ipv6Packet, icmpv6_checksum};

    use super::*;

    const TEST_GUEST_MAC: MacAddr = MacAddr { bytes: [0x02, 0, 0, 0, 0, 0x10] };
    const TEST_GUEST_LL: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x10);
    const ALL_ROUTERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
    const SOLICITED_NODE_GW: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 2);

    fn send_ndp(
        config: &Config,
        hop_limit: u8,
        src_ip: Ipv6Addr,
        dst_ip: Ipv6Addr,
        icmpv6_bytes: &[u8],
    ) -> Result<NdpOutcome, DropReason> {
        NdpInput { config, guest_mac: TEST_GUEST_MAC, hop_limit, src_ip, dst_ip, icmpv6_bytes }
            .handle()
    }

    fn build_ndp_msg(kind: Icmpv6Type, src: Ipv6Addr, dst: Ipv6Addr, body: &[u8]) -> Vec<u8> {
        let mut msg = [&[kind as u8, 0, 0, 0, 0, 0, 0, 0][..], body].concat();
        let csum = icmpv6_checksum(&msg, src, dst);
        msg[2..4].copy_from_slice(&csum.to_be_bytes());
        msg
    }

    #[test]
    fn periodic_ra_uses_link_local_source_and_dns_ipv6_rdnss() {
        let config = Config::default();
        let v6 = config.ipv6.as_ref().expect("default ipv6");
        let frame = RouterAdvertisementFrame {
            gateway_mac: config.gateway_mac,
            v6,
            advertised_dns: Some(v6.dns),
        }
        .periodic()
        .expect("RA frame");
        let (_, eth_payload) = EthernetFrame::parse(&frame).expect("eth");
        let Ipv6Packet { header: ipv6, payload } = Ipv6Packet::parse(eth_payload).expect("ipv6");
        assert_eq!(Ipv6Addr::from(ipv6.source_addr), GATEWAY_LINK_LOCAL_IPV6);
        assert_eq!(Ipv6Addr::from(ipv6.dest_addr), ALL_NODES_MULTICAST_V6);
        assert_eq!(ipv6.hop_limit, 255);
        assert_eq!(payload.first().copied(), Some(Icmpv6Type::RouterAdvertisement as u8));
        assert!(
            payload.windows(16).any(|w| w == v6.dns.octets()),
            "RA must advertise ipv6.dns (fec0::3) in RDNSS"
        );
    }

    #[test]
    fn handle_ndp_drops_invalid_checksum() {
        let config = Config::default();
        let rs_bad_csum = [Icmpv6Type::RouterSolicitation as u8, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            send_ndp(&config, NDP_HOP_LIMIT, TEST_GUEST_LL, GATEWAY_LINK_LOCAL_IPV6, &rs_bad_csum),
            Err(DropReason::BadChecksum)
        );
    }

    #[test]
    fn handle_ndp_rejects_wrong_hop_limit() {
        let config = Config::default();
        let rs = build_ndp_msg(
            Icmpv6Type::RouterSolicitation,
            TEST_GUEST_LL,
            GATEWAY_LINK_LOCAL_IPV6,
            &[],
        );
        assert_eq!(
            send_ndp(&config, 254, TEST_GUEST_LL, GATEWAY_LINK_LOCAL_IPV6, &rs),
            Err(DropReason::MalformedFrame)
        );
    }

    #[test]
    fn handle_ndp_returns_not_ndp_for_echo_request() {
        let config = Config::default();
        let echo = [Icmpv6Type::EchoRequest as u8, 0, 0, 0, 0, 1, 0, 1];
        assert_eq!(
            send_ndp(&config, 64, TEST_GUEST_LL, GATEWAY_LINK_LOCAL_IPV6, &echo),
            Ok(NdpOutcome::NotNdp)
        );
    }

    #[test]
    fn handle_ndp_sets_solicited_flag_only_for_unicast_ns() {
        let config = Config::default();
        let target = config.ipv6.as_ref().expect("default ipv6").gateway;
        for (src, dst, expect_flags) in [
            (Ipv6Addr::UNSPECIFIED, SOLICITED_NODE_GW, na_flags::ROUTER | na_flags::OVERRIDE),
            (TEST_GUEST_LL, target, na_flags::ROUTER | na_flags::SOLICITED | na_flags::OVERRIDE),
        ] {
            let ns = build_ndp_msg(Icmpv6Type::NeighborSolicitation, src, dst, &target.octets());
            let Ok(NdpOutcome::Replied(reply)) = send_ndp(&config, NDP_HOP_LIMIT, src, dst, &ns)
            else {
                panic!("expected NA reply for src={src}");
            };
            let (_, ep) = EthernetFrame::parse(&reply).expect("eth");
            let Ipv6Packet { payload: ip_p, .. } = Ipv6Packet::parse(ep).expect("ip6");
            assert_eq!(ip_p[4], expect_flags);
            assert_eq!(&ip_p[8..24], target.octets().as_slice());
            let mut expected_tlla = [0u8; 8];
            expected_tlla[0] = ndp_option::TARGET_LINK_LAYER_ADDR;
            expected_tlla[1] = 1;
            expected_tlla[2..8].copy_from_slice(&config.gateway_mac.bytes);
            assert_eq!(&ip_p[24..32], expected_tlla.as_slice());
        }
    }

    #[test]
    fn handle_ndp_rejects_malformed_options_and_dad_slla() {
        let config = Config::default();
        let target = config.ipv6.as_ref().expect("default ipv6").gateway.octets();
        let zero_len = [1u8, 0, 0, 0, 0, 0, 0, 0];
        let truncated = [1u8, 1, 0, 0];
        let slla = [1u8, 1, 2, 0, 0, 0, 0, 0x10];
        for (kind, dst, prefix, src, opts) in [
            (Icmpv6Type::RouterSolicitation, ALL_ROUTERS, &[][..], TEST_GUEST_LL, &zero_len[..]),
            (Icmpv6Type::RouterSolicitation, ALL_ROUTERS, &[][..], TEST_GUEST_LL, &truncated[..]),
            (
                Icmpv6Type::RouterSolicitation,
                ALL_ROUTERS,
                &[][..],
                Ipv6Addr::UNSPECIFIED,
                &slla[..],
            ),
            (
                Icmpv6Type::NeighborSolicitation,
                SOLICITED_NODE_GW,
                &target[..],
                TEST_GUEST_LL,
                &zero_len[..],
            ),
            (
                Icmpv6Type::NeighborSolicitation,
                SOLICITED_NODE_GW,
                &target[..],
                TEST_GUEST_LL,
                &truncated[..],
            ),
            (
                Icmpv6Type::NeighborSolicitation,
                SOLICITED_NODE_GW,
                &target[..],
                Ipv6Addr::UNSPECIFIED,
                &slla[..],
            ),
        ] {
            let msg = build_ndp_msg(kind, src, dst, &[prefix, opts].concat());
            assert_eq!(
                send_ndp(&config, NDP_HOP_LIMIT, src, dst, &msg),
                Err(DropReason::MalformedFrame),
                "kind={kind:?} src={src} opts={opts:?}"
            );
        }
    }

    #[test]
    fn handle_ndp_rejects_unspecified_ns_to_non_solicited_node_dst() {
        let config = Config::default();
        let gw = config.ipv6.as_ref().expect("default ipv6").gateway;
        let wrong_low_24 = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 3);
        for dst_ip in [gw, ALL_NODES_MULTICAST_V6, wrong_low_24] {
            let ns = build_ndp_msg(
                Icmpv6Type::NeighborSolicitation,
                Ipv6Addr::UNSPECIFIED,
                dst_ip,
                &gw.octets(),
            );
            assert_eq!(
                send_ndp(&config, NDP_HOP_LIMIT, Ipv6Addr::UNSPECIFIED, dst_ip, &ns),
                Err(DropReason::MalformedFrame),
                "dst_ip={dst_ip}"
            );
        }
    }

    #[test]
    fn handle_ndp_ignores_rs_and_unicast_ns_for_unrelated_destinations() {
        let config = Config::default();
        let gw = config.ipv6.as_ref().expect("default ipv6").gateway;
        let external = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);

        for dst_ip in [ALL_NODES_MULTICAST_V6, external] {
            let rs = build_ndp_msg(Icmpv6Type::RouterSolicitation, TEST_GUEST_LL, dst_ip, &[]);
            assert_eq!(
                send_ndp(&config, NDP_HOP_LIMIT, TEST_GUEST_LL, dst_ip, &rs),
                Ok(NdpOutcome::Ignored),
                "RS dst_ip={dst_ip}"
            );
        }
        let ns =
            build_ndp_msg(Icmpv6Type::NeighborSolicitation, TEST_GUEST_LL, external, &gw.octets());
        assert_eq!(
            send_ndp(&config, NDP_HOP_LIMIT, TEST_GUEST_LL, external, &ns),
            Ok(NdpOutcome::Ignored),
        );
    }

    #[test]
    fn encode_router_advertisement_masks_prefix_host_bits() {
        let config = Config::default();
        for (prefix, prefix_len, expected) in [
            (
                Ipv6Addr::new(0xfec0, 0, 0, 0, 0x1234, 0x5678, 0x9abc, 0xdef0),
                64,
                Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0),
            ),
            (Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 1), 0, Ipv6Addr::UNSPECIFIED),
        ] {
            let v6 = Ipv6Config {
                subnet: Ipv6Net::new(prefix, prefix_len).expect("valid prefix len"),
                ..Ipv6Config::default()
            };
            let frame = RouterAdvertisementFrame {
                gateway_mac: config.gateway_mac,
                v6: &v6,
                advertised_dns: Some(v6.dns),
            }
            .periodic()
            .expect("ra");
            let (_, ep) = EthernetFrame::parse(&frame).expect("eth");
            let Ipv6Packet { payload, .. } = Ipv6Packet::parse(ep).expect("ip6");
            assert!(
                payload.windows(16).any(|w| w == expected.octets()),
                "prefix={prefix}/{prefix_len} expected masked {expected}"
            );
            assert!(
                !payload.windows(16).any(|w| w == prefix.octets()),
                "unmasked prefix {prefix} must not appear in RA"
            );
        }
    }

    #[test]
    fn handle_ndp_accepts_multi_unit_non_slla_option_on_unspecified_ns() {
        let config = Config::default();
        let gw = config.ipv6.as_ref().expect("default ipv6").gateway;
        let non_slla_2_units = [255u8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let ns = build_ndp_msg(
            Icmpv6Type::NeighborSolicitation,
            Ipv6Addr::UNSPECIFIED,
            SOLICITED_NODE_GW,
            &[&gw.octets()[..], &non_slla_2_units].concat(),
        );
        let outcome =
            send_ndp(&config, NDP_HOP_LIMIT, Ipv6Addr::UNSPECIFIED, SOLICITED_NODE_GW, &ns);
        assert!(matches!(outcome, Ok(NdpOutcome::Replied(_))));
    }

    #[test]
    fn handle_ndp_rejects_invalid_source_addresses_on_ns_and_rs() {
        let config = Config::default();
        let v6 = config.ipv6.as_ref().expect("default ipv6");
        let target = v6.gateway.octets();
        let v4_mapped = Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x0a00, 0x0210);
        for bad_src in [
            ALL_NODES_MULTICAST_V6,
            Ipv6Addr::LOCALHOST,
            v4_mapped,
            GATEWAY_LINK_LOCAL_IPV6,
            v6.gateway,
        ] {
            for (kind, dst, body) in [
                (Icmpv6Type::RouterSolicitation, ALL_ROUTERS, &[][..]),
                (Icmpv6Type::NeighborSolicitation, SOLICITED_NODE_GW, &target[..]),
            ] {
                let msg = build_ndp_msg(kind, bad_src, dst, body);
                assert_eq!(
                    send_ndp(&config, NDP_HOP_LIMIT, bad_src, dst, &msg),
                    Err(DropReason::NonUnicastSource),
                    "src={bad_src} kind={kind:?}"
                );
            }
        }
    }

    #[test]
    fn handle_ndp_ignores_peer_ns_and_rejects_disabled_ipv6_bad_code_or_multicast_target() {
        let config = Config::default();
        let peer_ip = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x99);
        let peer_sn = NdpInput::solicited_node_multicast(peer_ip);
        for src in [Ipv6Addr::UNSPECIFIED, TEST_GUEST_LL] {
            let ns =
                build_ndp_msg(Icmpv6Type::NeighborSolicitation, src, peer_sn, &peer_ip.octets());
            assert_eq!(
                send_ndp(&config, NDP_HOP_LIMIT, src, peer_sn, &ns),
                Ok(NdpOutcome::Ignored),
                "peer NS src={src}"
            );
        }

        let no_v6 = Config { ipv6: None, ..Config::default() };
        let rs = build_ndp_msg(Icmpv6Type::RouterSolicitation, TEST_GUEST_LL, ALL_ROUTERS, &[]);
        assert_eq!(
            send_ndp(&no_v6, NDP_HOP_LIMIT, TEST_GUEST_LL, ALL_ROUTERS, &rs),
            Err(DropReason::UnsupportedProtocol)
        );

        let mut bad_code_rs = rs;
        bad_code_rs[1] = 1;
        bad_code_rs[2..4].copy_from_slice(&[0, 0]);
        let csum = icmpv6_checksum(&bad_code_rs, TEST_GUEST_LL, ALL_ROUTERS);
        bad_code_rs[2..4].copy_from_slice(&csum.to_be_bytes());
        assert_eq!(
            send_ndp(&config, NDP_HOP_LIMIT, TEST_GUEST_LL, ALL_ROUTERS, &bad_code_rs),
            Err(DropReason::MalformedFrame)
        );

        let mcast_target_ns = build_ndp_msg(
            Icmpv6Type::NeighborSolicitation,
            TEST_GUEST_LL,
            SOLICITED_NODE_GW,
            &ALL_NODES_MULTICAST_V6.octets(),
        );
        assert_eq!(
            send_ndp(&config, NDP_HOP_LIMIT, TEST_GUEST_LL, SOLICITED_NODE_GW, &mcast_target_ns),
            Err(DropReason::MalformedFrame)
        );
    }

    #[test]
    fn handle_router_solicitation_replies_unicast_and_multicast() {
        let config = Config::default();
        for (src_ip, expect_dst_ip, expect_dst_mac) in [
            (TEST_GUEST_LL, TEST_GUEST_LL, TEST_GUEST_MAC),
            (Ipv6Addr::UNSPECIFIED, ALL_NODES_MULTICAST_V6, ALL_NODES_MAC),
        ] {
            let rs = build_ndp_msg(Icmpv6Type::RouterSolicitation, src_ip, ALL_ROUTERS, &[]);
            let Ok(NdpOutcome::Replied(reply)) =
                send_ndp(&config, NDP_HOP_LIMIT, src_ip, ALL_ROUTERS, &rs)
            else {
                panic!("expected RA reply for src_ip={src_ip}");
            };
            let (eth, eth_p) = EthernetFrame::parse(&reply).expect("eth");
            assert_eq!(eth.dst_addr, expect_dst_mac);
            let Ipv6Packet { header, payload } = Ipv6Packet::parse(eth_p).expect("ipv6");
            assert_eq!(Ipv6Addr::from(header.source_addr), GATEWAY_LINK_LOCAL_IPV6);
            assert_eq!(Ipv6Addr::from(header.dest_addr), expect_dst_ip);
            assert_eq!(payload.first().copied(), Some(Icmpv6Type::RouterAdvertisement as u8));
        }
    }

    #[test]
    fn handle_ndp_ignores_dedicated_dns_ns_when_virtual_dns_disabled() {
        let config = Config { virtual_dns_enabled: false, ..Config::default() };
        let v6 = config.ipv6.as_ref().expect("default ipv6");
        for (target, expect_reply) in
            [(v6.dns, false), (v6.gateway, true), (GATEWAY_LINK_LOCAL_IPV6, true)]
        {
            let ns = build_ndp_msg(
                Icmpv6Type::NeighborSolicitation,
                TEST_GUEST_LL,
                target,
                &target.octets(),
            );
            let outcome = send_ndp(&config, NDP_HOP_LIMIT, TEST_GUEST_LL, target, &ns).expect("ok");
            assert_eq!(
                matches!(outcome, NdpOutcome::Replied(_)),
                expect_reply,
                "target={target} outcome={outcome:?}"
            );
        }
    }
}
