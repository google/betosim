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

//! Pure sans-IO user-mode networking core and per-dispatch context.

use std::{
    mem,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ops::Range,
    time::Duration,
    vec::Drain,
};

use bytes::{Buf, Bytes};
use netsim_packets::{
    ALL_DHCP_RELAY_AGENTS_AND_SERVERS, DHCP_SERVER_PORT, DHCPV6_SERVER_PORT, EthernetPacket,
    IP_P_ICMP, IP_P_ICMPV6, IP_P_TCP, IP_P_UDP, Ipv4Packet, Ipv6Header, Ipv6Packet,
    MAX_ETHERNET_FRAME_LEN, MacAddr, UdpDatagram, UdpHeader, ether_type,
};
use zerocopy::FromBytes;

use crate::{
    actions::{HostAction, HostEvent, IpPair},
    config::{Config, Ipv4Config},
    ip::{Fragmenter, IcmpProxy, Ipv4Reassembler, L2Delivery, icmp::IcmpErrorKind},
    link::{
        ArpInput,
        ndp::{NdpInput, NdpOutcome, PERIODIC_RA_INTERVAL, RouterAdvertisementFrame},
    },
    services::{DhcpServer, DnsProxy, dhcp::DhcpRequest, dhcpv6::Dhcpv6Request},
    stats::{DropReason, SlirpStats},
    transport::{TcpProxy, UdpProxy, tcp::InboundTcpPacket, udp::InboundUdp},
};

/// Coarse sweep cadence for expiring idle UDP flows, pending DNS queries, idle
/// ICMP flows, and incomplete IPv4 reassembly entries (TCP uses its own
/// per-flow deadline set).
pub const GC_INTERVAL: Duration = Duration::from_secs(15);

/// Shared per-dispatch context passed into protocol submodules.
pub struct CoreCtx<'a> {
    pub config: &'a Config,
    pub now: Duration,
    pub actions: &'a mut Vec<HostAction>,
    pub stats: &'a mut SlirpStats,
}

enum NdpDispatch {
    Handled,
    NotNdp,
}

struct ParsedIp {
    addrs: IpPair,
    protocol: u8,
    // IPv4 TTL or IPv6 hop limit.
    hop_limit: u8,
    payload_range: Range<usize>,
    l3: Bytes,
    is_ttl_exempt: bool,
}

impl ParsedIp {
    fn payload(&self) -> Result<&[u8], DropReason> {
        self.l3.get(self.payload_range.clone()).ok_or(DropReason::MalformedFrame)
    }
}

/// Pure sans-IO user-mode networking core.
///
/// Holds no sockets, threads, or runtime handles; callers drive it with
/// explicit `now: Duration` timestamps and execute the emitted [`HostAction`]s.
pub struct SlirpCore {
    config: Config,
    dhcp: DhcpServer,
    dns: DnsProxy,
    reassembler: Ipv4Reassembler,
    tcp: TcpProxy,
    udp: UdpProxy,
    icmp: IcmpProxy,
    next_router_advertisement_at: Duration,
    next_gc_at: Duration,
    last_now: Duration,
    fragmenter: Fragmenter,
    actions: Vec<HostAction>,
    stats: SlirpStats,
}

impl SlirpCore {
    /// Creates a new core instance. `random_seed` seeds std `DefaultHasher`
    /// TCP initial sequence numbers and should be unpredictable in production.
    pub fn new(config: Config, random_seed: u64) -> Self {
        let tcp = TcpProxy::new(random_seed);
        Self {
            config,
            dhcp: DhcpServer::default(),
            dns: DnsProxy::default(),
            reassembler: Ipv4Reassembler::default(),
            tcp,
            udp: UdpProxy::default(),
            icmp: IcmpProxy::default(),
            next_router_advertisement_at: PERIODIC_RA_INTERVAL,
            next_gc_at: GC_INTERVAL,
            last_now: Duration::ZERO,
            fragmenter: Fragmenter::new(),
            actions: Vec::new(),
            stats: SlirpStats::default(),
        }
    }

    pub const fn stats(&self) -> &SlirpStats {
        &self.stats
    }

    /// Drains all pending [`HostAction`]s, flushing dirty TCP flows, stamping
    /// IPv4 identifications, and splitting oversized guest frames into MTU-sized
    /// fragments. Dropping the returned iterator early discards unconsumed actions.
    pub fn drain_actions(&mut self) -> Drain<'_, HostAction> {
        let mut ctx = CoreCtx {
            config: &self.config,
            now: self.last_now,
            actions: &mut self.actions,
            stats: &mut self.stats,
        };
        self.tcp.flush_if_dirty(&mut ctx);
        // Fast path stamps sub-MTU frames in place to avoid reallocating `self.actions` per drain.
        let has_oversized = self.actions.iter().any(|action| {
            matches!(action, HostAction::SendGuestFrame(frame) if frame.len() > MAX_ETHERNET_FRAME_LEN)
        });
        if has_oversized {
            let raw = mem::take(&mut self.actions);
            self.actions.reserve(raw.len());
            for action in raw {
                match action {
                    HostAction::SendGuestFrame(frame) => {
                        self.fragmenter.fragment(frame, |frag| {
                            self.actions.push(HostAction::SendGuestFrame(frag));
                        });
                    }
                    other => self.actions.push(other),
                }
            }
        } else {
            for action in &mut self.actions {
                if let HostAction::SendGuestFrame(frame) = action {
                    *frame = self.fragmenter.stamp_ipv4_ident(mem::take(frame));
                }
            }
        }
        self.actions.drain(..)
    }

    pub fn next_deadline(&self, now: Duration) -> Duration {
        if self.tcp.is_dirty() {
            return now;
        }
        let mut deadline = self.next_gc_at;
        if self.config.ipv6.is_some() && self.next_router_advertisement_at < deadline {
            deadline = self.next_router_advertisement_at;
        }
        if let Some(tcp_at) = self.tcp.next_deadline() {
            deadline = deadline.min(tcp_at);
        }
        deadline.max(now)
    }

    pub fn poll(&mut self, now: Duration) {
        self.last_now = now;
        let mut ctx = CoreCtx {
            config: &self.config,
            now,
            actions: &mut self.actions,
            stats: &mut self.stats,
        };
        self.tcp.poll(&mut ctx);
        if let Some(v6) = &self.config.ipv6
            && now >= self.next_router_advertisement_at
        {
            self.next_router_advertisement_at = now.saturating_add(PERIODIC_RA_INTERVAL);
            if let Some(ra) = (RouterAdvertisementFrame {
                gateway_mac: self.config.gateway_mac,
                v6,
                advertised_dns: self.config.advertised_dns_v6(),
            })
            .periodic()
            {
                self.actions.push(HostAction::SendGuestFrame(ra));
            }
        }
        if now >= self.next_gc_at {
            self.next_gc_at = now.saturating_add(GC_INTERVAL);
            self.actions.extend(self.udp.reap_idle(now).map(HostAction::Udp));
            self.actions.extend(self.dns.reap_expired(now).map(HostAction::Dns));
            self.actions.extend(self.icmp.reap_idle(now).map(HostAction::Icmp));
            self.reassembler.expire(now, &mut self.stats);
        }
    }

    /// Drops all active and pending flows and DHCPv4 bindings associated with `mac`.
    pub fn remove_guest(&mut self, mac: MacAddr) {
        self.tcp.remove_guest_mac(mac, &mut self.actions);
        self.actions.extend(self.udp.remove_guest_mac(mac).map(HostAction::Udp));
        self.actions.extend(self.icmp.remove_guest_mac(mac).map(HostAction::Icmp));
        self.actions.extend(self.dns.remove_guest_mac(mac).map(HostAction::Dns));
        self.dhcp.remove_guest_mac(mac);
        self.reassembler.remove_guest_mac(mac);
    }

    pub fn handle_guest_frame(&mut self, now: Duration, frame: Bytes) {
        self.last_now = now;
        let result = self.dispatch_guest_frame(now, frame);
        if let Err(reason) = result {
            self.stats.record_drop(reason);
        }
    }

    pub fn handle_host_event(&mut self, now: Duration, event: HostEvent) {
        self.last_now = now;
        let mut ctx = CoreCtx {
            config: &self.config,
            now,
            actions: &mut self.actions,
            stats: &mut self.stats,
        };
        let result = match event {
            HostEvent::Tcp(ev) => self.tcp.handle_event(&mut ctx, ev),
            HostEvent::Udp(ev) => self.udp.handle_event(&mut ctx, ev),
            HostEvent::Dns(ev) => self.dns.handle_event(&mut ctx, ev),
            HostEvent::Icmp(ev) => self.icmp.handle_event(&mut ctx, ev),
        };
        if let Err(reason) = result {
            self.stats.record_drop(reason);
        }
    }

    fn dispatch_guest_frame(&mut self, now: Duration, frame: Bytes) -> Result<(), DropReason> {
        let parsed_eth = EthernetPacket::parse(frame.as_ref()).ok_or(DropReason::MalformedFrame)?;
        let (eth, ethertype, eth_payload) = match parsed_eth {
            EthernetPacket::Untagged { frame: eth, payload } => (eth, eth.ethertype.get(), payload),
            EthernetPacket::Vlan { frame: eth, vlan_header, payload } => {
                (eth, vlan_header.ethertype.get(), payload)
            }
        };
        let guest_mac = eth.src_addr;
        if !guest_mac.is_unicast() {
            return Err(DropReason::NonUnicastSourceMac);
        }
        let to_gateway = eth.dst_addr == self.config.gateway_mac;
        if !to_gateway && (eth.dst_addr.bytes == [0; MacAddr::LEN] || eth.dst_addr.is_unicast()) {
            return Ok(());
        }
        let delivery = if to_gateway { L2Delivery::Gateway } else { L2Delivery::Group };
        let l3_offset = frame.len() - eth_payload.len();
        if ethertype == ether_type::ARP {
            let reply =
                ArpInput { config: &self.config, guest_mac, payload: eth_payload }.handle()?;
            if let Some(reply) = reply {
                self.actions.push(HostAction::SendGuestFrame(reply));
            }
            return Ok(());
        }
        let mut frame = frame;
        frame.advance(l3_offset);
        let parsed = match ethertype {
            ether_type::IPV4 => self.parse_ipv4_frame(now, guest_mac, delivery, frame)?,
            ether_type::IPV6 => self.parse_ipv6_frame(frame)?,
            _ => return Err(DropReason::UnsupportedProtocol),
        };
        if let Some(pkt) = parsed {
            self.dispatch_ip(now, guest_mac, to_gateway, pkt)?;
        }
        Ok(())
    }

    fn reassemble_ipv4_if_needed(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        delivery: L2Delivery,
        l3_slice: Bytes,
    ) -> Result<Option<Bytes>, DropReason> {
        let Some(v4) = &self.config.ipv4 else {
            return Err(DropReason::UnsupportedProtocol);
        };
        let ip_check = Ipv4Packet::parse(l3_slice.as_ref()).ok_or(DropReason::MalformedFrame)?;
        if !ip_check.verify_checksum() {
            return Err(DropReason::BadChecksum);
        }
        if !ip_check.header.more_frags() && ip_check.header.frag_offset_bytes() == 0 {
            return Ok(Some(l3_slice));
        }
        let proto = ip_check.header.protocol;
        let src_v4 = Ipv4Addr::from(ip_check.header.source_addr);
        let dst_v4 = Ipv4Addr::from(ip_check.header.dest_addr);
        if delivery != L2Delivery::Gateway
            && !Self::is_l2_group_dhcp_fragment(v4, proto, dst_v4, &ip_check)
        {
            return Ok(None);
        }
        if v4.is_non_unicast(src_v4) && !(src_v4.is_unspecified() && proto == IP_P_UDP) {
            return Err(DropReason::NonUnicastSource);
        }
        Ok(self
            .reassembler
            .insert(now, guest_mac, delivery, l3_slice.as_ref(), &mut self.stats)?
            .map(Bytes::from))
    }

    fn parse_ipv4_frame(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        delivery: L2Delivery,
        l3_slice: Bytes,
    ) -> Result<Option<ParsedIp>, DropReason> {
        let Some(mut l3) = self.reassemble_ipv4_if_needed(now, guest_mac, delivery, l3_slice)?
        else {
            return Ok(None);
        };
        let ipv4 = Ipv4Packet::parse(l3.as_ref()).ok_or(DropReason::MalformedFrame)?.header;
        let header_len = ipv4.header_length();
        let total_len = usize::from(ipv4.total_length.get());
        let protocol = ipv4.protocol;
        let hop_limit = ipv4.ttl;
        let src_ip = Ipv4Addr::from(ipv4.source_addr);
        let dst_ip = Ipv4Addr::from(ipv4.dest_addr);
        l3.truncate(total_len);
        Ok(Some(ParsedIp {
            addrs: IpPair::V4 { guest: src_ip, dest: dst_ip },
            protocol,
            hop_limit,
            payload_range: header_len..total_len,
            l3,
            is_ttl_exempt: self.config.is_ttl_exempt(IpAddr::V4(dst_ip)),
        }))
    }

    fn parse_ipv6_frame(&self, mut l3: Bytes) -> Result<Option<ParsedIp>, DropReason> {
        if self.config.ipv6.is_none() {
            return Err(DropReason::UnsupportedProtocol);
        }
        let Ipv6Packet { header: ipv6, payload: ip_payload } =
            Ipv6Packet::parse(l3.as_ref()).ok_or(DropReason::MalformedFrame)?;
        let payload_len = ip_payload.len();
        let protocol = ipv6.next_header;
        let hop_limit = ipv6.hop_limit;
        let src_ip = Ipv6Addr::from(ipv6.source_addr);
        let dst_ip = Ipv6Addr::from(ipv6.dest_addr);
        l3.truncate(Ipv6Header::LEN + payload_len);
        Ok(Some(ParsedIp {
            addrs: IpPair::V6 { guest: src_ip, dest: dst_ip },
            protocol,
            hop_limit,
            payload_range: Ipv6Header::LEN..Ipv6Header::LEN + payload_len,
            l3,
            is_ttl_exempt: self.config.is_ttl_exempt(IpAddr::V6(dst_ip)),
        }))
    }

    fn handle_ndp(
        &mut self,
        guest_mac: MacAddr,
        hop_limit: u8,
        src_ip: Ipv6Addr,
        dst_ip: Ipv6Addr,
        icmpv6_bytes: &[u8],
    ) -> Result<NdpDispatch, DropReason> {
        let outcome =
            (NdpInput { config: &self.config, guest_mac, hop_limit, src_ip, dst_ip, icmpv6_bytes })
                .handle()?;
        match outcome {
            NdpOutcome::Replied(reply) => {
                self.actions.push(HostAction::SendGuestFrame(reply));
                Ok(NdpDispatch::Handled)
            }
            NdpOutcome::Ignored => Ok(NdpDispatch::Handled),
            NdpOutcome::NotNdp => Ok(NdpDispatch::NotNdp),
        }
    }

    fn dispatch_group_ip(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        pkt: &ParsedIp,
    ) -> Result<(), DropReason> {
        let ip_payload = pkt.payload()?;
        match (pkt.addrs, pkt.protocol) {
            (IpPair::V6 { guest, dest: dst_ip }, IP_P_ICMPV6) => {
                let _ = self.handle_ndp(guest_mac, pkt.hop_limit, guest, dst_ip, ip_payload)?;
                Ok(())
            }
            (_, IP_P_UDP) => self.dispatch_udp(now, guest_mac, pkt, false),
            _ => Ok(()),
        }
    }

    fn dispatch_icmpv6(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        pkt: &ParsedIp,
        ip_payload: &[u8],
    ) -> Result<(), DropReason> {
        let IpPair::V6 { guest, dest: dst_ip } = pkt.addrs else {
            return Err(DropReason::UnsupportedProtocol);
        };
        if matches!(
            self.handle_ndp(guest_mac, pkt.hop_limit, guest, dst_ip, ip_payload)?,
            NdpDispatch::Handled
        ) {
            return Ok(());
        }
        if guest.is_unspecified() {
            return Err(DropReason::NonUnicastSource);
        }
        let mut ctx = CoreCtx {
            config: &self.config,
            now,
            actions: &mut self.actions,
            stats: &mut self.stats,
        };
        self.icmp.handle_echo(&mut ctx, guest_mac, pkt.addrs, ip_payload)
    }

    fn validate_gateway_ip(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        pkt: &ParsedIp,
    ) -> Result<(), DropReason> {
        let src_ip = pkt.addrs.guest();
        let may_be_unspecified = matches!(
            (pkt.addrs, pkt.protocol),
            (IpPair::V4 { .. }, IP_P_UDP) | (IpPair::V6 { .. }, IP_P_ICMPV6)
        );
        if self.config.is_non_unicast_ip(src_ip) && !(src_ip.is_unspecified() && may_be_unspecified)
        {
            return Err(DropReason::NonUnicastSource);
        }
        if src_ip == pkt.addrs.dest() {
            return Err(DropReason::UnroutableDestination);
        }
        // Guest IPv6 extension headers and fragments are ignored; reject unsupported
        // IPv6 next headers before hop-limit checks so an extension-header-wrapped
        // ICMPv6 error with hop limit 1 cannot elicit an ICMPv6 Time Exceeded reply.
        if matches!(pkt.addrs, IpPair::V6 { .. })
            && !matches!(pkt.protocol, IP_P_TCP | IP_P_UDP | IP_P_ICMPV6)
        {
            return Err(DropReason::UnsupportedProtocol);
        }
        if pkt.hop_limit <= 1 && !pkt.is_ttl_exempt {
            let mut ctx = CoreCtx {
                config: &self.config,
                now,
                actions: &mut self.actions,
                stats: &mut self.stats,
            };
            IcmpErrorKind::TimeExceeded.send(&mut ctx, src_ip, guest_mac, pkt.l3.as_ref());
            return Err(DropReason::TtlExceeded);
        }
        Ok(())
    }

    fn dispatch_ip(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        to_gateway: bool,
        pkt: ParsedIp,
    ) -> Result<(), DropReason> {
        // RFC 4291 section 2.5.5.2 / RFC 4038 section 4.2: IPv4-mapped IPv6
        // addresses must not appear on the wire as guest sources or destinations.
        if Config::is_ipv4_mapped(pkt.addrs.guest()) {
            return Err(DropReason::NonUnicastSource);
        }
        if Config::is_ipv4_mapped(pkt.addrs.dest()) {
            return Err(DropReason::UnroutableDestination);
        }
        if !to_gateway {
            return self.dispatch_group_ip(now, guest_mac, &pkt);
        }
        self.validate_gateway_ip(now, guest_mac, &pkt)?;
        let ip_payload = pkt.payload()?;
        match (pkt.addrs, pkt.protocol) {
            (IpPair::V4 { .. }, IP_P_ICMP) => {
                let mut ctx = CoreCtx {
                    config: &self.config,
                    now,
                    actions: &mut self.actions,
                    stats: &mut self.stats,
                };
                self.icmp.handle_echo(&mut ctx, guest_mac, pkt.addrs, ip_payload)
            }
            (IpPair::V6 { .. }, IP_P_ICMPV6) => {
                self.dispatch_icmpv6(now, guest_mac, &pkt, ip_payload)
            }
            (_, IP_P_UDP) => self.dispatch_udp(now, guest_mac, &pkt, true),
            (_, IP_P_TCP) => {
                let mut ctx = CoreCtx {
                    config: &self.config,
                    now,
                    actions: &mut self.actions,
                    stats: &mut self.stats,
                };
                self.tcp.handle_guest_segment(
                    &mut ctx,
                    InboundTcpPacket {
                        guest_mac,
                        addrs: pkt.addrs,
                        raw_l3: &pkt.l3,
                        tcp_range: pkt.payload_range,
                    },
                )
            }
            _ => Err(DropReason::UnsupportedProtocol),
        }
    }

    fn try_dispatch_dhcpv4(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        guest: Ipv4Addr,
        dst_ip: Ipv4Addr,
        udp_payload: &[u8],
    ) -> Result<bool, DropReason> {
        let Some(v4) = &self.config.ipv4 else {
            return Ok(false);
        };
        if !v4.is_dhcp_target(dst_ip) {
            return Ok(false);
        }
        if v4.is_non_unicast(guest) && !guest.is_unspecified() {
            return Err(DropReason::NonUnicastSource);
        }
        let reply = self.dhcp.handle_packet(&DhcpRequest {
            gateway_mac: self.config.gateway_mac,
            v4,
            advertised_dns: self.config.advertised_dns_v4(),
            now,
            guest_mac,
            payload: udp_payload,
        })?;
        if let Some(reply) = reply {
            self.actions.push(HostAction::SendGuestFrame(reply));
        }
        Ok(true)
    }

    fn try_dispatch_dhcpv6(
        &mut self,
        guest_mac: MacAddr,
        guest_ip: Ipv6Addr,
        dst_ip: Ipv6Addr,
        udp_payload: &[u8],
    ) -> Result<bool, DropReason> {
        let Some(v6) = &self.config.ipv6 else {
            return Ok(false);
        };
        if dst_ip == ALL_DHCP_RELAY_AGENTS_AND_SERVERS {
            let reply = (Dhcpv6Request {
                gateway_mac: self.config.gateway_mac,
                advertised_dns: self.config.advertised_dns_v6(),
                guest_mac,
                guest_ip,
                payload: udp_payload,
            })
            .handle()?;
            if let Some(reply) = reply {
                self.actions.push(HostAction::SendGuestFrame(reply));
            }
            return Ok(true);
        }
        // RFC 8415 section 16: server has no Server Unicast option, so discard
        // direct unicast DHCPv6 requests to gateway addresses without proxying.
        Ok(v6.is_gateway_ip(dst_ip))
    }

    fn try_dispatch_dhcp(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        addrs: IpPair,
        dst_port: u16,
        udp_payload: &[u8],
    ) -> Result<bool, DropReason> {
        match addrs {
            IpPair::V4 { guest, dest } if dst_port == DHCP_SERVER_PORT => {
                self.try_dispatch_dhcpv4(now, guest_mac, guest, dest, udp_payload)
            }
            IpPair::V6 { guest, dest } if dst_port == DHCPV6_SERVER_PORT => {
                self.try_dispatch_dhcpv6(guest_mac, guest, dest, udp_payload)
            }
            _ => Ok(false),
        }
    }

    fn dispatch_udp(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        pkt: &ParsedIp,
        allow_routed: bool,
    ) -> Result<(), DropReason> {
        let ip_payload = pkt.payload()?;
        let dgram = UdpDatagram::parse(ip_payload).ok_or(DropReason::MalformedFrame)?;
        let (udp, udp_payload) = (dgram.header, dgram.payload);
        let valid_checksum = match pkt.addrs {
            IpPair::V4 { guest, dest } => dgram.verify_checksum_v4(guest, dest),
            IpPair::V6 { guest, dest } => dgram.verify_checksum_v6(guest, dest),
        };
        if !valid_checksum {
            return Err(DropReason::BadChecksum);
        }
        let src_port = udp.source_port.get();
        let dst_port = udp.dest_port.get();
        if self.try_dispatch_dhcp(now, guest_mac, pkt.addrs, dst_port, udp_payload)? {
            return Ok(());
        }
        if !allow_routed {
            return Ok(());
        }
        if pkt.addrs.guest().is_unspecified() {
            return Err(DropReason::NonUnicastSource);
        }
        if src_port == 0 {
            return Err(DropReason::MalformedFrame);
        }
        let mut ctx = CoreCtx {
            config: &self.config,
            now,
            actions: &mut self.actions,
            stats: &mut self.stats,
        };
        let flow = pkt.addrs.with_ports(src_port, dst_port);
        if ctx.config.is_dns_endpoint(flow.dest()) {
            self.dns.handle_query(&mut ctx, guest_mac, flow, udp_payload)
        } else {
            let udp_start = pkt.payload_range.start + UdpHeader::LEN;
            let payload = pkt.l3.slice(udp_start..udp_start + udp_payload.len());
            self.udp.handle_datagram(
                &mut ctx,
                InboundUdp { guest_mac, flow, payload, raw_l3: pkt.l3.as_ref() },
            )
        }
    }

    fn is_l2_group_dhcp_fragment(
        v4: &Ipv4Config,
        proto: u8,
        dst_v4: Ipv4Addr,
        ip_check: &Ipv4Packet<'_>,
    ) -> bool {
        proto == IP_P_UDP
            && v4.dhcp.is_some()
            && v4.is_dhcp_target(dst_v4)
            && (ip_check.header.frag_offset_bytes() != 0
                || UdpHeader::ref_from_prefix(ip_check.payload)
                    .is_ok_and(|(u, _)| u.dest_port.get() == DHCP_SERVER_PORT))
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddrV4;

    use netsim_packets::EthernetFrame;

    use super::*;
    use crate::link::frame::FrameBuilder;

    #[test]
    fn drain_actions_fragments_oversized_frames_and_stamps_distinct_ids() {
        let mut core = SlirpCore::new(Config::default(), 1);
        let guest_mac = MacAddr { bytes: [0x02, 0x00, 0x00, 0x00, 0x00, 0x16] };
        let big_frame = FrameBuilder { src_mac: core.config.gateway_mac, dst_mac: guest_mac }
            .udp_v4(
                SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 5000),
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 5001),
                &vec![0xab; 3000],
            )
            .expect("big frame");
        let small_frame = FrameBuilder { src_mac: core.config.gateway_mac, dst_mac: guest_mac }
            .udp_v4(
                SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 5000),
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 5002),
                b"tail",
            )
            .expect("small frame");
        core.actions.push(HostAction::SendGuestFrame(big_frame));
        core.actions.push(HostAction::SendGuestFrame(small_frame));

        let drained: Vec<_> = core.drain_actions().collect();
        let [
            HostAction::SendGuestFrame(frag1),
            HostAction::SendGuestFrame(frag2),
            HostAction::SendGuestFrame(frag3),
            HostAction::SendGuestFrame(tail),
        ] = drained.as_slice()
        else {
            panic!("expected three fragments and trailing small frame, got {}", drained.len());
        };
        let mut reassembler = crate::ip::frag::Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        let mut frag_ids = Vec::new();
        let mut assembled = None;
        for frag in [frag1, frag2, frag3] {
            let (_, eth_p) = EthernetFrame::parse(frag).expect("eth");
            let ip = Ipv4Packet::parse(eth_p).expect("ipv4");
            assert!(ip.verify_checksum());
            frag_ids.push(ip.header.identification.get());
            if let Some(pkt) = reassembler
                .insert(Duration::ZERO, guest_mac, L2Delivery::Gateway, eth_p, &mut stats)
                .expect("frag")
            {
                assembled = Some(pkt);
            }
        }
        let first_id = frag_ids.first().copied().expect("first id");
        assert_ne!(first_id, 0);
        assert_eq!(frag_ids, vec![first_id; 3]);
        let assembled_l3 = assembled.expect("fragments must reassemble");
        let assembled_ip = Ipv4Packet::parse(&assembled_l3).expect("reassembled ipv4");
        let (assembled_udp, assembled_payload) =
            UdpHeader::parse(assembled_ip.payload).expect("udp");
        assert_eq!(assembled_udp.dest_port.get(), 5001);
        assert_eq!(assembled_payload, vec![0xab; 3000].as_slice());

        let (_, eth_p) = EthernetFrame::parse(tail).expect("eth");
        let ip = Ipv4Packet::parse(eth_p).expect("ipv4");
        assert!(ip.verify_checksum());
        assert_ne!(ip.header.identification.get(), 0);
        assert_ne!(ip.header.identification.get(), first_id);
        let (udp, udp_p) = UdpHeader::parse(ip.payload).expect("udp");
        assert_eq!(udp.dest_port.get(), 5002);
        assert_eq!(udp_p, b"tail");
        assert!(core.drain_actions().next().is_none());
    }

    #[test]
    fn drain_actions_stamps_distinct_non_zero_ids_on_sub_mtu_frames() {
        let mut core = SlirpCore::new(Config::default(), 1);
        let guest_mac = MacAddr { bytes: [0x02, 0x00, 0x00, 0x00, 0x00, 0x16] };
        for port in [5001u16, 5002] {
            let frame = FrameBuilder { src_mac: core.config.gateway_mac, dst_mac: guest_mac }
                .udp_v4(
                    SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 5000),
                    SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), port),
                    b"small",
                )
                .expect("small frame");
            core.actions.push(HostAction::SendGuestFrame(frame));
        }
        let drained: Vec<_> = core.drain_actions().collect();
        let [HostAction::SendGuestFrame(first), HostAction::SendGuestFrame(second)] =
            drained.as_slice()
        else {
            panic!("expected two sub-MTU frames, got {}", drained.len());
        };
        let extract_id = |frame: &Bytes| {
            let (_, eth_p) = EthernetFrame::parse(frame).expect("eth");
            let ip = Ipv4Packet::parse(eth_p).expect("ipv4");
            assert!(ip.verify_checksum());
            ip.header.identification.get()
        };
        let id1 = extract_id(first);
        let id2 = extract_id(second);
        assert_ne!(id1, 0);
        assert_ne!(id2, 0);
        assert_ne!(id1, id2);
        assert!(core.drain_actions().next().is_none());
    }
}
