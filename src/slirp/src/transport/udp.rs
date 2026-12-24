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

//! Endpoint-independent UDP NAT proxy (RFC 4787).

use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::MacAddr;

use crate::{
    actions::{HostAction, QuotedPacket, SocketPair, UdpAction, UdpEvent, UdpFlowKey},
    config::{Config, MAX_UDP_FLOWS},
    core::CoreCtx,
    ip::icmp::{DstUnreachableKind, IcmpErrorKind},
    link::frame::FrameBuilder,
    stats::DropReason,
    table::{GetOrInsert, IdleTable, TableEntry},
};

// Matches C libslirp's SO_EXPIRE (240 s) and satisfies RFC 4787 REQ-5's 120 s minimum.
const UDP_IDLE_TIMEOUT: Duration = Duration::from_mins(4);

// Bounds per-socket gateway-to-loopback alias tracking to prevent unbounded map growth.
const MAX_LOOPBACK_ALIASES_PER_FLOW: usize = 64;

struct UdpMapping {
    guest_mac: MacAddr,
    generation: u64,
    // Maps host loopback targets whose guest-visible destination IP differs from
    // `Config::translate_reply_source` (e.g. `fe80::2` or literal `127.0.0.1`/`::1`).
    // Because RFC 4787 endpoint-independent NAT shares one host socket per guest
    // `(ip, port)`, concurrent sends to different virtual aliases targeting the
    // same host loopback address and port collapse to the most recent alias.
    // Reuses `IdleTable` for bounded oldest-touched eviction; `Duration::MAX`
    // leaves expiry to the owning `UdpMapping`.
    loopback_aliases: IdleTable<SocketAddr, IpAddr>,
}

pub struct InboundUdp<'a> {
    pub guest_mac: MacAddr,
    pub flow: SocketPair,
    pub payload: Bytes,
    /// Unparsed IPv4/IPv6 packet starting at the IP header (Ethernet header
    /// stripped, post-reassembly), retained for ICMP/ICMPv6 error quoting.
    pub raw_l3: &'a [u8],
}

/// Endpoint-independent UDP NAT table keyed by guest `(ip, port)` (RFC 4787 REQ-1).
pub struct UdpProxy {
    flows: IdleTable<SocketAddr, UdpMapping>,
    next_generation: u64,
}

impl Default for UdpProxy {
    fn default() -> Self {
        Self { flows: IdleTable::new(MAX_UDP_FLOWS, UDP_IDLE_TIMEOUT), next_generation: 0 }
    }
}

impl UdpProxy {
    #[must_use = "flows are removed only as the iterator is consumed"]
    pub fn reap_idle(&mut self, now: Duration) -> impl Iterator<Item = UdpAction> {
        self.flows.reap_expired(now).map(|TableEntry { key: guest, value }| UdpAction::Close {
            key: UdpFlowKey { guest, generation: value.generation },
        })
    }

    #[must_use = "flows are removed only as the iterator is consumed"]
    pub fn remove_guest_mac(&mut self, mac: MacAddr) -> impl Iterator<Item = UdpAction> {
        self.flows.remove_where(move |_, mapping| mapping.guest_mac == mac).map(
            |TableEntry { key: guest, value }| UdpAction::Close {
                key: UdpFlowKey { guest, generation: value.generation },
            },
        )
    }

    fn reap_key_if_expired(
        &mut self,
        key: &SocketAddr,
        now: Duration,
        actions: &mut Vec<HostAction>,
    ) {
        if let Some(expired) = self.flows.remove_if_expired(key, now) {
            actions.push(HostAction::Udp(UdpAction::Close {
                key: UdpFlowKey { guest: *key, generation: expired.generation },
            }));
        }
    }

    pub fn handle_datagram(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        dgram: InboundUdp<'_>,
    ) -> Result<(), DropReason> {
        let InboundUdp { guest_mac, flow, payload, raw_l3 } = dgram;
        if flow.dest_port() == 0 {
            return Err(DropReason::UnroutableDestination);
        }
        // Ignore broadcast/multicast UDP so host `send_to` does not hit EINVAL/EACCES.
        if ctx.config.is_non_unicast_ip(flow.dest_ip()) {
            return Err(DropReason::NonUnicastDestination);
        }

        let offending_l3 = QuotedPacket::from_l3(raw_l3).ok_or(DropReason::MalformedFrame)?;
        let Some(target) = ctx.config.translate_destination(flow.dest()) else {
            IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port).send(
                ctx,
                flow.guest_ip(),
                guest_mac,
                offending_l3.as_bytes(),
            );
            return Err(DropReason::UnroutableDestination);
        };

        let guest = flow.guest();
        self.reap_key_if_expired(&guest, ctx.now, ctx.actions);
        if self.flows.get(&guest).is_some_and(|existing| existing.guest_mac != guest_mac) {
            return Err(DropReason::MismatchedGuestMac);
        }
        if self.flows.is_full() && self.flows.get(&guest).is_none() {
            ctx.actions.extend(self.reap_idle(ctx.now).map(HostAction::Udp));
        }
        let _ = self.flows.get_mut_and_touch(&guest, ctx.now);
        let next_generation = &mut self.next_generation;
        let GetOrInsert { value: mapping, evicted } =
            self.flows.get_or_insert_with(ctx.now, guest, || {
                *next_generation = next_generation.wrapping_add(1);
                UdpMapping {
                    guest_mac,
                    generation: *next_generation,
                    loopback_aliases: IdleTable::new(MAX_LOOPBACK_ALIASES_PER_FLOW, Duration::MAX),
                }
            });
        if ctx.config.is_gateway_ip(flow.dest_ip()) || target.ip().is_loopback() {
            if flow.dest_ip() == ctx.config.translate_reply_source(target.ip()) {
                let _ = mapping.loopback_aliases.remove(&target);
            } else {
                let _ = mapping.loopback_aliases.upsert(ctx.now, target, flow.dest_ip());
            }
        }
        let key = UdpFlowKey { guest, generation: mapping.generation };
        if let Some(TableEntry { key: evicted_guest, value: evicted_mapping }) = evicted {
            ctx.actions.push(HostAction::Udp(UdpAction::Close {
                key: UdpFlowKey { guest: evicted_guest, generation: evicted_mapping.generation },
            }));
        }
        ctx.actions.push(HostAction::Udp(UdpAction::Send { key, target, payload, offending_l3 }));
        Ok(())
    }

    pub fn handle_event(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        event: UdpEvent,
    ) -> Result<(), DropReason> {
        let key_guest = match &event {
            UdpEvent::Datagram { key, .. } | UdpEvent::PortUnreachable { key, .. } => key.guest,
        };
        self.reap_key_if_expired(&key_guest, ctx.now, ctx.actions);
        match event {
            UdpEvent::Datagram { key, from, payload } => {
                // RFC 4291 section 2.5.5.2 / RFC 4038 section 4.2: never emit IPv4-mapped IPv6
                // source addresses onto the guest wire.
                if Config::is_ipv4_mapped(from.ip())
                    || (ctx.config.disable_host_loopback && from.ip().is_loopback())
                {
                    return Err(DropReason::InvalidHostEvent);
                }
                let Some(mapping) =
                    self.flows.get(&key.guest).filter(|m| m.generation == key.generation)
                else {
                    return Err(DropReason::StaleHostEvent);
                };
                let guest_visible_ip = mapping
                    .loopback_aliases
                    .get(&from)
                    .copied()
                    .unwrap_or_else(|| ctx.config.translate_reply_source(from.ip()));
                let remote = SocketAddr::new(guest_visible_ip, from.port());
                let flow = match (key.guest, remote) {
                    (SocketAddr::V4(guest), SocketAddr::V4(dest)) => SocketPair::v4(guest, dest),
                    (SocketAddr::V6(guest), SocketAddr::V6(dest)) => SocketPair::v6(guest, dest),
                    _ => return Err(DropReason::InvalidHostEvent),
                };
                let guest_mac = mapping.guest_mac;
                let frame = (FrameBuilder { src_mac: ctx.config.gateway_mac, dst_mac: guest_mac })
                    .udp_reply(flow, &payload)
                    .ok_or(DropReason::InvalidHostEvent)?;
                let touched = self.flows.get_mut_and_touch(&key.guest, ctx.now);
                if let Some(mapping) = touched {
                    let _ = mapping.loopback_aliases.get_mut_and_touch(&from, ctx.now);
                }
                ctx.actions.push(HostAction::SendGuestFrame(frame));
            }
            UdpEvent::PortUnreachable { key, offending_l3 } => {
                let Some(mapping) =
                    self.flows.get(&key.guest).filter(|m| m.generation == key.generation)
                else {
                    return Err(DropReason::StaleHostEvent);
                };
                IcmpErrorKind::DestUnreachable(DstUnreachableKind::Port).send(
                    ctx,
                    key.guest.ip(),
                    mapping.guest_mac,
                    offending_l3.as_bytes(),
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

    use netsim_packets::{
        EthernetFrame, IP_P_ICMP, IcmpHeader, IcmpType, Icmpv4UnreachableCode, Ipv4Header,
        Ipv4Packet, Ipv6Packet,
    };

    use super::*;
    use crate::{
        config::{Config, GATEWAY_LINK_LOCAL_IPV6},
        stats::SlirpStats,
    };

    const TEST_GUEST_MAC: MacAddr = MacAddr { bytes: [0x02, 0x00, 0x00, 0x00, 0x00, 0x16] };

    fn udp_l3(flow: SocketPair, payload: &[u8]) -> Bytes {
        let builder = FrameBuilder { src_mac: TEST_GUEST_MAC, dst_mac: TEST_GUEST_MAC };
        let frame = match flow {
            SocketPair::V4 { guest, dest } => builder.udp_v4(guest, dest, payload),
            SocketPair::V6 { guest, dest } => builder.udp_v6(guest, dest, payload),
        }
        .expect("udp frame");
        frame.slice(EthernetFrame::LEN..)
    }

    struct TestUdp {
        config: Config,
        proxy: UdpProxy,
        actions: Vec<HostAction>,
        stats: SlirpStats,
        now: Duration,
    }

    impl TestUdp {
        fn with_config(config: Config) -> Self {
            Self {
                config,
                proxy: UdpProxy::default(),
                actions: Vec::new(),
                stats: SlirpStats::default(),
                now: Duration::ZERO,
            }
        }

        fn new() -> Self {
            Self::with_config(Config::default())
        }

        fn send_from(
            &mut self,
            mac: MacAddr,
            flow: SocketPair,
            payload: &'static [u8],
        ) -> Result<(), DropReason> {
            let raw_l3 = udp_l3(flow, payload);
            let mut ctx = CoreCtx {
                config: &self.config,
                now: self.now,
                actions: &mut self.actions,
                stats: &mut self.stats,
            };
            self.proxy.handle_datagram(
                &mut ctx,
                InboundUdp {
                    guest_mac: mac,
                    flow,
                    payload: Bytes::from_static(payload),
                    raw_l3: &raw_l3,
                },
            )
        }

        fn send_key(&mut self, flow: SocketPair, payload: &'static [u8]) -> UdpFlowKey {
            self.send_from(TEST_GUEST_MAC, flow, payload).expect("udp send");
            match self.actions.pop() {
                Some(HostAction::Udp(UdpAction::Send { key, .. })) => key,
                other => panic!("expected UdpSend, got {other:?}"),
            }
        }

        fn event(&mut self, event: UdpEvent) -> Result<(), DropReason> {
            let mut ctx = CoreCtx {
                config: &self.config,
                now: self.now,
                actions: &mut self.actions,
                stats: &mut self.stats,
            };
            self.proxy.handle_event(&mut ctx, event)
        }

        fn send_v6(&mut self, guest: SocketAddrV6, dst_ip: Ipv6Addr, port: u16) -> UdpFlowKey {
            self.send_key(SocketPair::v6(guest, SocketAddrV6::new(dst_ip, port, 0, 0)), b"hi")
        }

        fn v6_reply_source(&mut self, key: UdpFlowKey, port: u16) -> Ipv6Addr {
            self.event(UdpEvent::Datagram {
                key,
                from: SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0)),
                payload: Bytes::from_static(b"ok"),
            })
            .expect("reply");
            let Some(HostAction::SendGuestFrame(frame)) = self.actions.pop() else {
                panic!("expected guest frame for port {port}");
            };
            let (_, eth_p) = EthernetFrame::parse(&frame).expect("eth");
            Ipv6Addr::from(Ipv6Packet::parse(eth_p).expect("ip6").header.source_addr)
        }
    }

    #[test]
    fn multi_peer_udp_reuses_single_guest_endpoint_key() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 54321);
        let flow_a = SocketPair::v4(guest, SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 1000));
        let flow_b = SocketPair::v4(guest, SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 2000));

        let key_a = t.send_key(flow_a, b"a");
        let key_b = t.send_key(flow_b, b"b");
        assert_eq!(key_a.guest, SocketAddr::V4(guest));
        assert_eq!(key_b, key_a);

        let closed: Vec<_> = t.proxy.reap_idle(UDP_IDLE_TIMEOUT + Duration::from_secs(5)).collect();
        assert_eq!(closed, vec![UdpAction::Close { key: key_a }]);
    }

    #[test]
    fn udp_reply_rewrites_loopback_to_gateway_alias() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 54321);
        let flow = SocketPair::v4(guest, SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 5000));
        let key = t.send_key(flow, b"ping");

        t.event(UdpEvent::Datagram {
            key,
            from: SocketAddr::from(([127, 0, 0, 1], 5000)),
            payload: Bytes::from_static(b"pong"),
        })
        .expect("pong");
        let Some(HostAction::SendGuestFrame(frame)) = t.actions.pop() else {
            panic!("expected reply frame");
        };
        let (_, eth_p) = EthernetFrame::parse(&frame).expect("eth");
        let (ip, _) = Ipv4Header::parse(eth_p).expect("ip");
        assert_eq!(Ipv4Addr::from(ip.source_addr), Ipv4Addr::new(10, 0, 2, 2));
    }

    #[test]
    fn reaps_idle_udp_flows() {
        let mut t = TestUdp::new();
        let dest = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 1000);
        let key_a = t.send_key(
            SocketPair::v4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 54321), dest),
            b"a",
        );
        t.now = Duration::from_secs(120);
        let _ = t.send_key(
            SocketPair::v4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 54322), dest),
            b"b",
        );

        let closed: Vec<_> = t.proxy.reap_idle(UDP_IDLE_TIMEOUT + Duration::from_secs(5)).collect();
        assert_eq!(closed, vec![UdpAction::Close { key: key_a }]);
    }

    #[test]
    fn udp_ipv6_reply_frames_packet() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 55000, 0, 0);
        let dest = SocketAddrV6::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9000, 0, 0);
        let key = t.send_key(SocketPair::v6(guest, dest), b"q");
        t.event(UdpEvent::Datagram {
            key,
            from: SocketAddr::V6(dest),
            payload: Bytes::from_static(b"a"),
        })
        .expect("reply");
        assert!(matches!(t.actions.as_slice(), [HostAction::SendGuestFrame(_)]));
    }

    #[test]
    fn inbound_loopback_udp_is_dropped_when_host_loopback_disabled() {
        let mut t =
            TestUdp::with_config(Config { disable_host_loopback: true, ..Config::default() });
        let guest_v4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 41000);
        let remote_v4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 9000);
        let guest_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 41001, 0, 0);
        let remote_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9000, 0, 0);
        let key_v4 = t.send_key(SocketPair::v4(guest_v4, remote_v4), b"q");
        let key_v6 = t.send_key(SocketPair::v6(guest_v6, remote_v6), b"q");

        for (key, from) in [
            (key_v4, SocketAddr::from(([127, 0, 0, 1], 9000))),
            (key_v6, "[::1]:9000".parse().expect("v6 loopback")),
            (key_v6, "[::ffff:127.0.0.1]:9000".parse().expect("v4-mapped loopback")),
        ] {
            assert_eq!(
                t.event(UdpEvent::Datagram { key, from, payload: Bytes::from_static(b"spoof") }),
                Err(DropReason::InvalidHostEvent),
                "from={from}"
            );
        }
        assert!(t.actions.is_empty());
    }

    #[test]
    fn inbound_ipv4_mapped_udp_is_dropped_under_default_config() {
        let mut t = TestUdp::new();
        let guest_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 41002, 0, 0);
        let remote_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9000, 0, 0);
        let key = t.send_key(SocketPair::v6(guest_v6, remote_v6), b"q");

        for addr in ["[::ffff:127.0.0.1]:9000", "[::ffff:198.51.100.1]:9000"] {
            assert_eq!(
                t.event(UdpEvent::Datagram {
                    key,
                    from: addr.parse().expect("mapped"),
                    payload: Bytes::from_static(b"mapped"),
                }),
                Err(DropReason::InvalidHostEvent),
                "from={addr}"
            );
        }
        assert!(t.actions.is_empty());
    }

    #[test]
    fn stale_udp_events_rejected_after_remove_and_endpoint_reuse() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 55000);
        let remote = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 9000);
        let flow = SocketPair::v4(guest, remote);
        let quote = QuotedPacket::from_l3(&udp_l3(flow, b"hi")).expect("quote");
        let old_key = t.send_key(flow, b"hi");

        let _ = t.proxy.remove_guest_mac(TEST_GUEST_MAC).count();
        let replacement_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x99]);
        t.send_from(replacement_mac, flow, b"hi2").expect("reopen");
        t.actions.clear();

        assert_eq!(
            t.event(UdpEvent::Datagram {
                key: old_key,
                from: SocketAddr::V4(remote),
                payload: Bytes::from_static(b"late"),
            }),
            Err(DropReason::StaleHostEvent)
        );
        assert_eq!(
            t.event(UdpEvent::PortUnreachable { key: old_key, offending_l3: quote }),
            Err(DropReason::StaleHostEvent)
        );
        assert!(t.actions.is_empty());
    }

    #[test]
    fn interleaved_gateway_aliases_and_direct_loopback_preserve_sources() {
        let mut t = TestUdp::new();
        let v6_gw = t.config.ipv6.as_ref().expect("v6").gateway;
        let guest = SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 56000, 0, 0);

        let targets = [
            (SocketAddrV6::new(v6_gw, 7001, 0, 0), v6_gw),
            (SocketAddrV6::new(GATEWAY_LINK_LOCAL_IPV6, 7002, 0, 0), GATEWAY_LINK_LOCAL_IPV6),
            (SocketAddrV6::new(Ipv6Addr::LOCALHOST, 7003, 0, 0), Ipv6Addr::LOCALHOST),
        ];
        let mut key = None;
        for (dst, _) in targets {
            key = Some(t.send_v6(guest, *dst.ip(), dst.port()));
        }
        let key = key.expect("udp key");

        for (dst, expected_src) in targets {
            assert_eq!(t.v6_reply_source(key, dst.port()), expected_src, "port={}", dst.port());
        }
    }

    #[test]
    fn interleaved_gateway_and_distinct_loopback_on_same_port_preserve_sources() {
        let config = Config::default();
        let gw_v4 = config.ipv4.as_ref().expect("v4").gateway;
        let alt_loopback = Ipv4Addr::new(127, 0, 0, 2);
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56001);

        for send_order in [[gw_v4, alt_loopback], [alt_loopback, gw_v4]] {
            let mut t = TestUdp::with_config(config.clone());
            let mut key = None;
            for dst_ip in send_order {
                key =
                    Some(t.send_key(SocketPair::v4(guest, SocketAddrV4::new(dst_ip, 5000)), b"hi"));
            }
            let key = key.expect("udp key");

            for (from_ip, expected_src) in
                [(Ipv4Addr::LOCALHOST, gw_v4), (alt_loopback, alt_loopback)]
            {
                t.event(UdpEvent::Datagram {
                    key,
                    from: SocketAddr::V4(SocketAddrV4::new(from_ip, 5000)),
                    payload: Bytes::from_static(b"ok"),
                })
                .expect("reply");
                let Some(HostAction::SendGuestFrame(frame)) = t.actions.pop() else {
                    panic!("expected guest frame");
                };
                let (_, eth_p) = EthernetFrame::parse(&frame).expect("eth");
                let (ip, _) = Ipv4Header::parse(eth_p).expect("ip");
                assert_eq!(
                    Ipv4Addr::from(ip.source_addr),
                    expected_src,
                    "send_order={send_order:?} from={from_ip}"
                );
            }
        }
    }

    #[test]
    fn unsolicited_ipv4_loopback_udp_reply_rewrites_to_virtual_gateway() {
        let mut t = TestUdp::new();
        let gw_v4 = t.config.ipv4.as_ref().expect("v4").gateway;
        let guest_v4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56002);
        let key = t.send_key(SocketPair::v4(guest_v4, SocketAddrV4::new(gw_v4, 5000)), b"hi");
        t.event(UdpEvent::Datagram {
            key,
            from: SocketAddr::from((Ipv4Addr::LOCALHOST, 5999)),
            payload: Bytes::from_static(b"unsolicited"),
        })
        .expect("unsolicited v4 reply");
        let Some(HostAction::SendGuestFrame(frame)) = t.actions.pop() else {
            panic!("expected v4 guest frame");
        };
        let (_, eth_p) = EthernetFrame::parse(&frame).expect("eth");
        let (ip, _) = Ipv4Header::parse(eth_p).expect("ip");
        assert_eq!(Ipv4Addr::from(ip.source_addr), gw_v4);
    }

    #[test]
    fn unsolicited_ipv6_loopback_udp_reply_rewrites_to_virtual_gateway() {
        let mut t = TestUdp::new();
        let gw_v6 = t.config.ipv6.as_ref().expect("v6").gateway;
        let guest_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 56002, 0, 0);
        let key = t.send_v6(guest_v6, gw_v6, 5000);
        assert_eq!(t.v6_reply_source(key, 5999), gw_v6);
    }

    #[test]
    fn rejects_dest_port_zero_without_allocating_flow() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56003);
        let flow = SocketPair::v4(guest, SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 0));
        assert_eq!(
            t.send_from(TEST_GUEST_MAC, flow, b"zero"),
            Err(DropReason::UnroutableDestination)
        );
        assert!(t.actions.is_empty());
        assert_eq!(t.proxy.reap_idle(UDP_IDLE_TIMEOUT).count(), 0);
    }

    fn assert_icmpv4_port_unreachable(frame: &[u8]) {
        let (_, ep) = EthernetFrame::parse(frame).expect("eth");
        let ip = Ipv4Packet::parse(ep).expect("ipv4");
        assert_eq!(ip.header.protocol, IP_P_ICMP);
        let (icmp, _) = IcmpHeader::parse(ip.payload).expect("icmp");
        assert_eq!(icmp.msg_type(), Some(IcmpType::DestUnreachable));
        assert_eq!(icmp.icmp_code, Icmpv4UnreachableCode::PortUnreachable as u8);
    }

    #[test]
    fn unroutable_destination_emits_icmp_port_unreachable() {
        let mut t =
            TestUdp::with_config(Config { disable_host_loopback: true, ..Config::default() });
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56004);
        let unroutable = SocketPair::v4(guest, SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 9000));
        assert_eq!(
            t.send_from(TEST_GUEST_MAC, unroutable, b"blocked"),
            Err(DropReason::UnroutableDestination)
        );
        let Some(HostAction::SendGuestFrame(err_frame)) = t.actions.pop() else {
            panic!("expected ICMP port unreachable on unroutable destination");
        };
        assert_icmpv4_port_unreachable(&err_frame);
    }

    #[test]
    fn host_port_unreachable_event_emits_icmp_port_unreachable() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56005);
        let ok_flow =
            SocketPair::v4(guest, SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 9001));
        t.send_from(TEST_GUEST_MAC, ok_flow, b"knock").expect("admit");
        let Some(HostAction::Udp(UdpAction::Send { key, offending_l3, .. })) = t.actions.pop()
        else {
            panic!("expected UdpSend");
        };
        t.event(UdpEvent::PortUnreachable { key, offending_l3 }).expect("port unreachable");
        let Some(HostAction::SendGuestFrame(pu_frame)) = t.actions.pop() else {
            panic!("expected ICMP port unreachable frame");
        };
        assert_icmpv4_port_unreachable(&pu_frame);
    }

    #[test]
    fn capacity_eviction_closes_oldest_udp_flow() {
        let mut t = TestUdp::new();
        let remote = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 5000);
        let flow_at = |idx: usize| {
            SocketPair::v4(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 10_000 + idx as u16),
                remote,
            )
        };
        let oldest_key = t.send_key(flow_at(0), b"x");
        for i in 1..MAX_UDP_FLOWS {
            t.now = Duration::from_millis(i as u64);
            let _ = t.send_key(flow_at(i), b"x");
        }
        t.actions.clear();

        t.now = Duration::from_millis(MAX_UDP_FLOWS as u64);
        t.send_from(TEST_GUEST_MAC, flow_at(MAX_UDP_FLOWS), b"x").expect("overflow");
        assert!(
            t.actions.iter().any(
                |a| matches!(a, HostAction::Udp(UdpAction::Close { key }) if *key == oldest_key)
            ),
            "expected oldest flow eviction Close({oldest_key:?}), got {:?}",
            t.actions
        );
    }

    #[test]
    fn loopback_alias_eviction_drops_oldest_touched_entry() {
        let mut t = TestUdp::new();
        let v6_gw = t.config.ipv6.as_ref().expect("v6").gateway;
        let guest = SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 56010, 0, 0);

        let mut key = None;
        for i in 0..MAX_LOOPBACK_ALIASES_PER_FLOW {
            t.now = Duration::from_millis(i as u64);
            key = Some(t.send_v6(guest, GATEWAY_LINK_LOCAL_IPV6, 7000 + i as u16));
        }
        let key = key.expect("udp key");
        // Refresh port 7000 via outbound send and port 7001 via inbound reply so
        // port 7002 becomes the oldest-touched alias.
        t.now = Duration::from_millis(MAX_LOOPBACK_ALIASES_PER_FLOW as u64);
        let _ = t.send_v6(guest, GATEWAY_LINK_LOCAL_IPV6, 7000);
        t.now = Duration::from_millis(MAX_LOOPBACK_ALIASES_PER_FLOW as u64 + 1);
        let _ = t.v6_reply_source(key, 7001);
        t.now = Duration::from_millis(MAX_LOOPBACK_ALIASES_PER_FLOW as u64 + 2);
        let overflow_port = 7000 + MAX_LOOPBACK_ALIASES_PER_FLOW as u16;
        let _ = t.send_v6(guest, GATEWAY_LINK_LOCAL_IPV6, overflow_port);

        assert_eq!(t.v6_reply_source(key, 7000), GATEWAY_LINK_LOCAL_IPV6);
        assert_eq!(t.v6_reply_source(key, 7001), GATEWAY_LINK_LOCAL_IPV6);
        assert_eq!(t.v6_reply_source(key, 7002), v6_gw);
        assert_eq!(t.v6_reply_source(key, overflow_port), GATEWAY_LINK_LOCAL_IPV6);
    }

    #[test]
    fn switching_alias_back_to_default_gateway_clears_and_frees_slot() {
        let mut t = TestUdp::new();
        let v6_gw = t.config.ipv6.as_ref().expect("v6").gateway;
        let guest = SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 56011, 0, 0);

        let mut key = None;
        for i in 0..MAX_LOOPBACK_ALIASES_PER_FLOW {
            t.now = Duration::from_millis(i as u64);
            key = Some(t.send_v6(guest, GATEWAY_LINK_LOCAL_IPV6, 8000 + i as u16));
        }
        let key = key.expect("udp key");
        // Refresh port 8000 so port 8001 becomes oldest; without removing 8000
        // on revert, the immediate reply stays link-local or extra_port evicts 8001.
        t.now = Duration::from_millis(MAX_LOOPBACK_ALIASES_PER_FLOW as u64);
        assert_eq!(t.v6_reply_source(key, 8000), GATEWAY_LINK_LOCAL_IPV6);
        t.now = Duration::from_millis(MAX_LOOPBACK_ALIASES_PER_FLOW as u64 + 1);
        let _ = t.send_v6(guest, v6_gw, 8000);
        assert_eq!(t.v6_reply_source(key, 8000), v6_gw);
        t.now = Duration::from_millis(MAX_LOOPBACK_ALIASES_PER_FLOW as u64 + 2);
        let extra_port = 8000 + MAX_LOOPBACK_ALIASES_PER_FLOW as u16;
        let _ = t.send_v6(guest, GATEWAY_LINK_LOCAL_IPV6, extra_port);

        assert_eq!(t.v6_reply_source(key, 8000), v6_gw);
        assert_eq!(t.v6_reply_source(key, 8001), GATEWAY_LINK_LOCAL_IPV6);
        assert_eq!(t.v6_reply_source(key, extra_port), GATEWAY_LINK_LOCAL_IPV6);
    }

    #[test]
    fn expired_udp_mapping_reaps_lazily_on_host_event() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56020);
        let remote = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 9000);
        t.now = Duration::from_secs(1);
        let old_key = t.send_key(SocketPair::v4(guest, remote), b"hi");

        t.now = Duration::from_secs(1) + UDP_IDLE_TIMEOUT;
        let stale = t.event(UdpEvent::Datagram {
            key: old_key,
            from: SocketAddr::V4(remote),
            payload: Bytes::from_static(b"late"),
        });
        assert_eq!(stale, Err(DropReason::StaleHostEvent));
        assert_eq!(t.actions.as_slice(), &[HostAction::Udp(UdpAction::Close { key: old_key })]);
    }

    #[test]
    fn expired_udp_mapping_reaps_lazily_on_guest_reuse() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56022);
        let remote = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 9000);
        let flow = SocketPair::v4(guest, remote);
        t.now = Duration::from_secs(1);
        let old_key = t.send_key(flow, b"hi");

        t.now = Duration::from_secs(1) + UDP_IDLE_TIMEOUT;
        let replacement_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x77]);
        t.send_from(replacement_mac, flow, b"new").expect("replacement MAC admitted after expiry");
        match t.actions.as_slice() {
            [
                HostAction::Udp(UdpAction::Close { key: closed_key }),
                HostAction::Udp(UdpAction::Send { key: new_key, payload, .. }),
            ] => {
                assert_eq!(*closed_key, old_key);
                assert_eq!(new_key.guest, old_key.guest);
                assert!(new_key.generation > old_key.generation);
                assert_eq!(payload.as_ref(), b"new");
            }
            other => panic!("expected [Close(old), Send(new)], got {other:?}"),
        }
    }

    #[test]
    fn active_flow_send_leaves_unrelated_expired_flow_for_periodic_gc() {
        let mut t = TestUdp::new();
        let remote = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 9000);
        let flow_a = SocketPair::v4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56030), remote);
        let flow_b = SocketPair::v4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56031), remote);
        let key_a = t.send_key(flow_a, b"a");

        t.now = UDP_IDLE_TIMEOUT + Duration::from_secs(1);
        t.send_from(TEST_GUEST_MAC, flow_b, b"b").expect("send b");
        assert!(
            !t.actions.iter().any(|a| matches!(a, HostAction::Udp(UdpAction::Close { .. }))),
            "per-packet send must not O(N)-sweep unrelated expired flows"
        );
        let closed: Vec<_> = t.proxy.reap_idle(t.now).collect();
        assert_eq!(closed, vec![UdpAction::Close { key: key_a }]);
    }

    #[test]
    fn oversized_udp_reply_returns_invalid_host_event_without_refreshing_expiry() {
        let mut t = TestUdp::new();
        let guest = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 56021);
        let remote = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 9000);
        let key = t.send_key(SocketPair::v4(guest, remote), b"hi");

        // 20 (IPv4) + 8 (UDP) + 65,508 = 65,536 > u16::MAX.
        t.now = UDP_IDLE_TIMEOUT - Duration::from_secs(10);
        let err = t.event(UdpEvent::Datagram {
            key,
            from: SocketAddr::V4(remote),
            payload: Bytes::from(vec![0u8; 65_508]),
        });
        assert_eq!(err, Err(DropReason::InvalidHostEvent));
        assert!(t.actions.is_empty());

        let closed: Vec<_> = t.proxy.reap_idle(UDP_IDLE_TIMEOUT).collect();
        assert_eq!(closed, vec![UdpAction::Close { key }]);
    }
}
