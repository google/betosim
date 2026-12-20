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
    mem::offset_of,
    net::{Ipv4Addr, Ipv6Addr},
};

use actor_framework::{ActorLifecycle, DynContext};
use bytes::Bytes;
use netsim_packets::{
    ArpPacket, EthernetFrame, IP_P_ICMPV6, Icmpv6Header, Icmpv6Type, Ipv6Header,
    NeighborSolicitation, PrefixInformationOption, RouterAdvertisement, TransportPacket,
    ether_type, icmpv6_checksum, ndp_option, pio_flags,
};
use tracing::info;

use crate::slirp_actor::{ClientInfo, SlirpActor};

// RFC 4861 section 4.6 measures NDP option lengths in units of 8 octets.
const NDP_OPTION_UNIT_BYTES: usize = 8;

enum MulticastDelivery {
    RouterAdvertisement { cellular_frame: Option<Bytes> },
    IsolatedOnly,
    NonIsolatedOnly,
    SingleClient(u32),
}

fn is_router_advertisement(frame: &EthernetFrame, msg: &[u8]) -> bool {
    frame.ethertype.get() == ether_type::IPV6
        && matches!(
            netsim_packets::parse(msg).and_then(|p| p.transport),
            Some(TransportPacket::Icmpv6(hdr, _))
                if hdr.icmpv6_type == Icmpv6Type::RouterAdvertisement as u8
        )
}

// TODO(b/596976399): Replace this off-link RA and learned-IPv6 stopgap with a
// dedicated Native Rust SLiRP instance per isolated cellular link.
fn rewrite_ra_off_link(frame: &Bytes) -> Option<Bytes> {
    let (eth_hdr, ip_slice) = EthernetFrame::parse(frame)?;
    if eth_hdr.ethertype.get() != ether_type::IPV6 {
        return None;
    }
    let (ip_hdr, ip_remainder) = Ipv6Header::parse(ip_slice)?;
    if ip_hdr.next_header != IP_P_ICMPV6 {
        return None;
    }
    let icmp_len = usize::from(ip_hdr.payload_length.get());
    let icmp_slice = ip_remainder.get(..icmp_len)?;

    let (icmp_hdr, icmp_body) = Icmpv6Header::parse(icmp_slice)?;
    if icmp_hdr.icmpv6_type != Icmpv6Type::RouterAdvertisement as u8 || icmp_hdr.icmpv6_code != 0 {
        return None;
    }
    let _ = RouterAdvertisement::parse(icmp_body)?;

    let src_addr = Ipv6Addr::from(ip_hdr.source_addr);
    let dst_addr = Ipv6Addr::from(ip_hdr.dest_addr);
    if icmpv6_checksum(icmp_slice, src_addr, dst_addr) != 0 {
        return None;
    }

    let icmp_offset = size_of::<EthernetFrame>() + size_of::<Ipv6Header>();
    let mut buf = frame.to_vec();
    let icmp_buf = buf.get_mut(icmp_offset..icmp_offset.checked_add(icmp_len)?)?;

    let options_start = size_of::<Icmpv6Header>() + size_of::<RouterAdvertisement>();
    let mut options = icmp_buf.get_mut(options_start..)?;
    let mut cleared_any = false;

    while let Some(&[opt_type, opt_len_units]) = options.first_chunk::<2>() {
        let opt_bytes = usize::from(opt_len_units).checked_mul(NDP_OPTION_UNIT_BYTES)?;
        if opt_bytes == 0 {
            return None;
        }
        let (opt, rest) = options.split_at_mut_checked(opt_bytes)?;
        if opt_type == ndp_option::PREFIX_INFORMATION {
            if opt_len_units != PrefixInformationOption::LENGTH_UNITS {
                return None;
            }
            let flags = opt.get_mut(offset_of!(PrefixInformationOption, flags))?;
            if *flags & pio_flags::ON_LINK != 0 {
                *flags &= !pio_flags::ON_LINK;
                cleared_any = true;
            }
        }
        options = rest;
    }
    if !options.is_empty() {
        return None;
    }
    if !cleared_any {
        return Some(frame.clone());
    }

    let cksum_offset = offset_of!(Icmpv6Header, icmpv6_checksum);
    let cksum_range = cksum_offset..cksum_offset + size_of::<u16>();
    icmp_buf.get_mut(cksum_range.clone())?.fill(0);
    let checksum = icmpv6_checksum(icmp_buf, src_addr, dst_addr);
    icmp_buf.get_mut(cksum_range)?.copy_from_slice(&checksum.to_be_bytes());
    Some(Bytes::from(buf))
}

impl SlirpActor {
    fn learn_client_ipv6(&mut self, id: u32, remainder: &[u8]) {
        let Some(client) = self.clients.get(&id) else {
            return;
        };
        let Some((ip_hdr, _)) = Ipv6Header::parse(remainder) else {
            return;
        };
        let src_ip = Ipv6Addr::from(ip_hdr.source_addr);
        if src_ip.is_unspecified()
            || src_ip.is_multicast()
            || src_ip.is_loopback()
            || self.matches_static_ipv6(src_ip)
        {
            return;
        }
        if !client.has_learned_ipv6(src_ip)
            && self
                .clients
                .iter()
                .any(|(&other_id, c)| other_id != id && c.has_learned_ipv6(src_ip))
        {
            tracing::debug!("SlirpActor: Ignoring duplicate IPv6 source {src_ip} from client {id}");
            return;
        }
        if let Some(client) = self.clients.get_mut(&id) {
            client.learn_ipv6(src_ip);
        }
    }

    fn classify_multicast_delivery(
        &self,
        msg: &Bytes,
        frame: &EthernetFrame,
        remainder: &[u8],
    ) -> MulticastDelivery {
        if frame.ethertype.get() == ether_type::ARP
            && let Some(arp) = ArpPacket::parse(remainder)
        {
            let ar_tip = Ipv4Addr::from(arp.target_protocol_addr);
            if self.static_ips.values().any(|&ip| ip == ar_tip) {
                return MulticastDelivery::IsolatedOnly;
            }
            return MulticastDelivery::NonIsolatedOnly;
        }

        if frame.ethertype.get() == ether_type::IPV6
            && let Some(packet) = netsim_packets::parse(msg)
            && let Some(TransportPacket::Icmpv6(icmpv6_header, icmpv6_payload)) = packet.transport
        {
            if icmpv6_header.icmpv6_type == Icmpv6Type::RouterAdvertisement as u8 {
                let cellular_frame = if self.clients.values().any(ClientInfo::is_isolated) {
                    rewrite_ra_off_link(msg)
                } else {
                    None
                };
                return MulticastDelivery::RouterAdvertisement { cellular_frame };
            }
            if icmpv6_header.icmpv6_type == Icmpv6Type::NeighborSolicitation as u8
                && let Some(ns) = NeighborSolicitation::parse(icmpv6_payload)
            {
                let target = Ipv6Addr::from(ns.target_addr);
                if self.matches_static_ipv6(target) {
                    return MulticastDelivery::IsolatedOnly;
                }
                if let Some(&owner_id) = self
                    .clients
                    .iter()
                    .find(|(_, c)| c.is_isolated() && c.has_learned_ipv6(target))
                    .map(|(id, _)| id)
                {
                    return MulticastDelivery::SingleClient(owner_id);
                }
            }
        }

        MulticastDelivery::NonIsolatedOnly
    }

    fn disconnect_client(&mut self, id: u32) {
        self.mac_table.retain(|_, v| *v != id);
        if let Some(client) = self.clients.remove(&id) {
            client.notify_disconnected(id);
        }
    }
}

impl ActorLifecycle for SlirpActor {
    async fn on_start(&mut self, _ctx: &mut DynContext<Self>) {
        info!("SlirpActor starting");
    }

    async fn on_tick(&mut self, _ctx: &mut DynContext<Self>) {}

    async fn on_stream(&mut self, id: u32, msg: bytes::Bytes, ctx: &mut DynContext<Self>) {
        let Some((frame, remainder)) = EthernetFrame::parse(&msg) else {
            tracing::warn!("SlirpActor: Dropping runt uplink packet from {id}, len {}", msg.len());
            return;
        };

        let src_mac = frame.src_addr;

        // MAC Address Learning & Conflict Detection
        if let Some(&existing_id) = self.mac_table.get(&src_mac)
            && existing_id != id
            && self.clients.contains_key(&existing_id)
        {
            tracing::warn!(
                "SlirpActor: MAC conflict! Client {id} tried to claim {src_mac} owned by {existing_id}, disconnecting {id}"
            );
            // Disconnect the offending client `id` using the same teardown
            // as `on_stream_closed` since `ctx.remove_stream` bypasses it.
            self.disconnect_client(id);
            ctx.remove_stream(id);
            return;
        }
        self.mac_table.insert(src_mac, id);

        if frame.ethertype.get() == ether_type::IPV6 {
            self.learn_client_ipv6(id, remainder);
        }

        // UPLINK FLOW (Client -> backend)
        if let Some(instance) = &self.backend_instance {
            instance.input(msg);
        }
    }

    async fn on_stream_closed(&mut self, id: u32, _ctx: &mut DynContext<Self>) {
        info!("SlirpActor: Client {id} disconnected");
        self.disconnect_client(id);
    }

    async fn on_typed_stream(
        &mut self,
        _id: usize,
        msg: bytes::Bytes,
        _ctx: &mut DynContext<Self>,
    ) {
        let Some((frame, remainder)) = netsim_packets::EthernetFrame::parse(&msg) else {
            tracing::warn!("SlirpActor: Dropping runt downlink packet, len {}", msg.len());
            return;
        };

        let dest_mac = frame.dst_addr;

        // DOWNLINK FLOW (libslirp -> SlirpActor -> Clients)
        if dest_mac.is_multicast() {
            match self.classify_multicast_delivery(&msg, &frame, remainder) {
                MulticastDelivery::RouterAdvertisement { cellular_frame } => {
                    for client in self.clients.values() {
                        if !client.is_isolated() {
                            client.send(msg.clone());
                        } else if let Some(frame) = &cellular_frame {
                            client.send(frame.clone());
                        }
                    }
                }
                MulticastDelivery::IsolatedOnly => {
                    for client in self.clients.values().filter(|c| c.is_isolated()) {
                        client.send(msg.clone());
                    }
                }
                MulticastDelivery::NonIsolatedOnly => {
                    for client in self.clients.values().filter(|c| !c.is_isolated()) {
                        client.send(msg.clone());
                    }
                }
                MulticastDelivery::SingleClient(client_id) => {
                    if let Some(client) = self.clients.get(&client_id) {
                        client.send(msg);
                    }
                }
            }
        } else {
            if let Some(&client_id) = self.mac_table.get(&dest_mac) {
                if let Some(client) = self.clients.get(&client_id) {
                    if client.is_isolated() && is_router_advertisement(&frame, &msg) {
                        if let Some(rewritten) = rewrite_ra_off_link(&msg) {
                            client.send(rewritten);
                        }
                        return;
                    }
                    client.send(msg);
                    return;
                }
                tracing::warn!("SlirpActor: Stale MAC mapping {dest_mac} -> {client_id}, flooding");
            } else {
                tracing::warn!("SlirpActor: Unknown unicast MAC {dest_mac}, flooding");
            }
            for client in self.clients.values() {
                if !client.is_isolated() {
                    client.send(msg.clone());
                }
            }
        }
    }

    async fn on_typed_stream_closed(&mut self, id: usize, _ctx: &mut DynContext<Self>) {
        if Some(id) != self.active_stream_id {
            tracing::info!(
                "SlirpActor: Ignored closed event for stale gateway downlink stream, id {id} (active: {:?})",
                self.active_stream_id
            );
            return;
        }
        tracing::warn!(
            "SlirpActor: Gateway downlink stream closed, id {id}. Clearing network stack."
        );
        self.active_stream_id = None;
        self.active_task_id = None;
        if let Some(instance) = self.backend_instance.take() {
            instance.shutdown();
        }
    }

    async fn on_task_closed(&mut self, id: u32, _ctx: &mut DynContext<Self>) {
        if Some(id) == self.active_task_id {
            tracing::warn!("SlirpActor: Active native loop task closed, id {id}");
            self.active_task_id = None;
            self.active_stream_id = None;
            if let Some(instance) = self.backend_instance.take() {
                instance.shutdown();
            }
        } else {
            tracing::info!("SlirpActor: Ignored closed event for stale task, id {id}");
        }
    }
}

#[cfg(test)]
mod tests {
    use actor_framework::{ActorService, Context};
    use tokio::sync::mpsc;

    use super::*;
    use crate::slirp_actor::SlirpReq;

    struct TestContext {
        streams: std::collections::HashSet<u32>,
    }

    impl Context<SlirpActor> for TestContext {
        fn set_interval(&mut self, _duration: std::time::Duration) {}
        fn add_stream(&mut self, id: u32, _stream: actor_framework::BoxStream) {
            self.streams.insert(id);
        }
        fn remove_stream(&mut self, id: u32) {
            self.streams.remove(&id);
        }
        fn add_typed_stream(
            &mut self,
            _id: usize,
            _stream: actor_framework::BoxTypedStream<bytes::Bytes>,
        ) {
        }
        fn remove_typed_stream(&mut self, _id: usize) {}
        fn spawn(&mut self, _id: u32, task: futures::future::BoxFuture<'static, u32>) {
            tokio::spawn(task);
        }
        fn abort(&mut self, _id: u32) {}
        fn shutdown(&mut self) {}
        fn run_later(
            &mut self,
            _duration: std::time::Duration,
            _f: Box<dyn FnOnce(&mut SlirpActor, &mut dyn Context<SlirpActor>) + Send>,
        ) -> actor_framework::TimerKey {
            unimplemented!("run_later not implemented for TestContext")
        }
        fn cancel_timer(&mut self, _key: actor_framework::TimerKey) {}
    }

    #[tokio::test]
    async fn test_mac_address_conflict_disconnection() {
        // Create actor
        let mut actor = SlirpActor::new(Default::default(), None, None).await;
        let mut ctx = TestContext { streams: std::collections::HashSet::new() };

        // Setup client 1
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (_stream_tx1, stream_rx1) = mpsc::unbounded_channel();
        let stream1 = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx1));
        let sink1: netsim_model::PacketSink =
            Box::pin(futures::sink::unfold(tx1, |tx, bytes| async move {
                let _ = tx.send(bytes);
                Ok(tx)
            }));

        // Register client 1
        actor
            .handle_action(
                None,
                SlirpReq::Register {
                    client_id: 1,
                    stream: stream1,
                    sink: sink1,
                    notifier: None,
                    isolated: false,
                },
                &mut ctx,
            )
            .await
            .unwrap();
        ctx.streams.insert(1);

        // Setup client 2 with a disconnect notifier (matching EthernetActor)
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let (_stream_tx2, stream_rx2) = mpsc::unbounded_channel();
        let (notifier_tx2, mut notifier_rx2) = mpsc::unbounded_channel();
        let stream2 = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx2));
        let sink2: netsim_model::PacketSink =
            Box::pin(futures::sink::unfold(tx2, |tx, bytes| async move {
                let _ = tx.send(bytes);
                Ok(tx)
            }));

        // Register client 2
        actor
            .handle_action(
                None,
                SlirpReq::Register {
                    client_id: 2,
                    stream: stream2,
                    sink: sink2,
                    notifier: Some(notifier_tx2),
                    isolated: false,
                },
                &mut ctx,
            )
            .await
            .expect("register client 2");
        ctx.streams.insert(2);

        // Learn an initial non-conflicting MAC for client 2
        let prior_mac = netsim_packets::MacAddress::new([0x00, 0x11, 0x22, 0x33, 0x44, 0x66]);
        let prior_packet = bytes::Bytes::from(vec![
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // Dst MAC
            0x00, 0x11, 0x22, 0x33, 0x44, 0x66, // Src MAC
            0x08, 0x00, // EtherType (IPv4)
        ]);
        actor.on_stream(2, prior_packet, &mut ctx).await;
        assert_eq!(actor.mac_table.get(&prior_mac), Some(&2));

        // Create an Ethernet packet from client 1 with MAC 00:11:22:33:44:55
        let packet1 = bytes::Bytes::from(vec![
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // Dst MAC
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, // Src MAC
            0x08, 0x00, // EtherType (IPv4)
        ]);

        // Deliver packet 1 from client 1
        actor.on_stream(1, packet1, &mut ctx).await;

        // Assert client 1 is learned in mac_table
        let mac = netsim_packets::MacAddress::new([0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);
        assert_eq!(actor.mac_table.get(&mac), Some(&1));
        assert!(actor.clients.contains_key(&1));
        assert!(ctx.streams.contains(&1));

        // Create a packet from client 2 with the SAME MAC (conflict!)
        let packet2 = bytes::Bytes::from(vec![
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // Dst MAC
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, // Src MAC
            0x08, 0x00, // EtherType
        ]);

        // Deliver packet 2 from client 2
        actor.on_stream(2, packet2, &mut ctx).await;

        // Assert client 2 is disconnected due to conflict, its prior MAC is
        // evicted, and its disconnect notifier receives client ID 2.
        assert!(!actor.clients.contains_key(&2), "Client 2 should be removed from clients map");
        assert!(!ctx.streams.contains(&2), "Client 2 stream should be removed from context");
        assert_eq!(
            actor.mac_table.get(&mac),
            Some(&1),
            "MAC route should still belong to client 1"
        );
        assert!(
            !actor.mac_table.contains_key(&prior_mac),
            "Client 2 prior MAC should be removed from mac_table on conflict disconnect"
        );
        assert_eq!(
            notifier_rx2.try_recv(),
            Ok(netsim_model::ChipId(2)),
            "Client 2 disconnect notifier should receive chip ID 2"
        );
    }

    fn build_ra_frame_with_options(options: &[u8]) -> Bytes {
        let gw_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
        let all_nodes = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
        let ra_payload = [&[0u8; size_of::<RouterAdvertisement>()][..], options].concat();
        Bytes::from(
            netsim_packets::PacketBuilder::new(
                [0x33, 0x33, 0x00, 0x00, 0x00, 0x01],
                [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
                ether_type::IPV6,
            )
            .ipv6(gw_link_local.octets(), all_nodes.octets(), IP_P_ICMPV6)
            .hop_limit(netsim_packets::NDP_HOP_LIMIT)
            .icmpv6(Icmpv6Type::RouterAdvertisement as u8, 0, [64, 0, 0x07, 0x08])
            .payload(&ra_payload),
        )
    }

    fn encode_pio(flags: u8, prefix: Ipv6Addr) -> Vec<u8> {
        use zerocopy::IntoBytes;
        PrefixInformationOption::new(64, flags, 86_400, 14_400, prefix.octets()).as_bytes().to_vec()
    }

    #[test]
    fn test_rewrite_ra_off_link_clears_l_preserves_options_and_updates_checksum() {
        use zerocopy::IntoBytes;
        let slla =
            netsim_packets::SourceLinkLayerAddressOption::new([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        let pio1 = encode_pio(
            pio_flags::ON_LINK | pio_flags::AUTONOMOUS,
            Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0),
        );
        let pio2 = encode_pio(
            pio_flags::ON_LINK | pio_flags::AUTONOMOUS,
            Ipv6Addr::new(0xfec0, 1, 0, 0, 0, 0, 0, 0),
        );
        let rdnss = netsim_packets::RdnssOption::new(
            1200,
            Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3).octets(),
        );
        let options =
            [slla.as_bytes(), pio1.as_slice(), pio2.as_slice(), rdnss.as_bytes()].concat();
        let original = build_ra_frame_with_options(&options);

        let rewritten = rewrite_ra_off_link(&original).expect("valid RA should rewrite");
        let icmp_offset = size_of::<EthernetFrame>() + size_of::<Ipv6Header>();
        let gw_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
        let all_nodes = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
        assert_eq!(
            icmpv6_checksum(&rewritten[icmp_offset..], gw_link_local, all_nodes),
            0,
            "rewritten ICMPv6 checksum must verify"
        );

        let parsed = netsim_packets::parse(&rewritten).expect("rewritten RA must parse");
        let Some(TransportPacket::Icmpv6(_, body)) = parsed.transport else {
            panic!("expected ICMPv6 transport");
        };
        let opt_bytes = &body[size_of::<RouterAdvertisement>()..];
        let parsed_slla =
            netsim_packets::SourceLinkLayerAddressOption::parse(opt_bytes).expect("SLLA");
        assert_eq!(parsed_slla.addr, slla.addr);

        let pio1_offset = size_of::<netsim_packets::SourceLinkLayerAddressOption>();
        let parsed_pio1 = PrefixInformationOption::parse(&opt_bytes[pio1_offset..]).expect("PIO 1");
        assert_eq!(parsed_pio1.flags, pio_flags::AUTONOMOUS);

        let pio2_offset = pio1_offset + size_of::<PrefixInformationOption>();
        let parsed_pio2 = PrefixInformationOption::parse(&opt_bytes[pio2_offset..]).expect("PIO 2");
        assert_eq!(parsed_pio2.flags, pio_flags::AUTONOMOUS);

        let rdnss_offset = pio2_offset + size_of::<PrefixInformationOption>();
        let parsed_rdnss =
            netsim_packets::RdnssOption::parse(&opt_bytes[rdnss_offset..]).expect("RDNSS");
        assert_eq!(parsed_rdnss.dns_servers, rdnss.dns_servers);
    }

    #[test]
    fn test_rewrite_ra_off_link_keeps_already_off_link_ra_unchanged() {
        let pio = encode_pio(pio_flags::AUTONOMOUS, Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0));
        let original = build_ra_frame_with_options(&pio);
        let rewritten = rewrite_ra_off_link(&original).expect("off-link RA should pass through");
        assert_eq!(rewritten, original);
    }

    #[test]
    fn test_rewrite_ra_off_link_fails_closed_on_malformed_options() {
        let cases: &[(&str, Vec<u8>)] = &[
            ("zero-length option", vec![ndp_option::PREFIX_INFORMATION, 0, 0, 0, 0, 0, 0, 0]),
            ("truncated option", vec![ndp_option::PREFIX_INFORMATION, 4, 64, 0xc0]),
            ("trailing single byte", vec![0x01]),
            ("wrong PIO length", vec![ndp_option::PREFIX_INFORMATION, 1, 64, 0xc0, 0, 0, 0, 0]),
        ];
        for (name, options) in cases {
            let frame = build_ra_frame_with_options(options);
            assert!(rewrite_ra_off_link(&frame).is_none(), "case '{name}' must fail closed");
        }
    }

    #[test]
    fn test_rewrite_ra_off_link_rejects_corrupted_checksum() {
        let pio = encode_pio(
            pio_flags::ON_LINK | pio_flags::AUTONOMOUS,
            Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0),
        );
        let mut corrupted = build_ra_frame_with_options(&pio).to_vec();
        let cksum_byte = size_of::<EthernetFrame>()
            + size_of::<Ipv6Header>()
            + offset_of!(Icmpv6Header, icmpv6_checksum);
        corrupted[cksum_byte] ^= 0xff;
        assert!(rewrite_ra_off_link(&Bytes::from(corrupted)).is_none());
    }
}
