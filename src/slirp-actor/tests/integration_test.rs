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

pub mod packet_helpers;
pub mod test_driver;
pub mod world;

#[cfg(test)]
mod actor_bdd_test;
#[cfg(test)]
mod arp_icmp_test;
#[cfg(test)]
mod backend_perf_test;
#[cfg(test)]
mod backend_test;
#[cfg(test)]
mod deficiencies_test;
#[cfg(test)]
mod dhcp_compact_test;
#[cfg(test)]
mod dhcp_dns_test;
#[cfg(test)]
mod http_proxy_test;
#[cfg(test)]
mod ip_frag_multicast_test;
#[cfg(test)]
mod ipv6_advanced_test;
#[cfg(test)]
mod mac_routing_test;
#[cfg(test)]
mod napt_test;
#[cfg(test)]
mod ndp_ipv6_test;
#[cfg(test)]
mod ndp_rfc4861_regression_test;
#[cfg(test)]
mod port_forwarding_test;
#[cfg(test)]
mod recent_fixes_test;
#[cfg(test)]
mod risk_areas_test;
#[cfg(test)]
mod snapshot_test;
#[cfg(test)]
mod tcp_options_test;
#[cfg(test)]
mod tcp_state_test;
#[cfg(test)]
mod tftp_test;

use actor_framework::{ActorLifecycle, ActorService, BoxStream, Context};
use futures::future::BoxFuture;
use slirp_actor::{SlirpActor, SlirpReq};
use tokio::sync::mpsc;
use zerocopy::FromBytes;

struct MockContext;

impl Context<SlirpActor> for MockContext {
    fn set_interval(&mut self, _duration: std::time::Duration) {}
    fn add_stream(&mut self, _id: u32, _stream: BoxStream) {}
    fn remove_stream(&mut self, _id: u32) {}
    fn add_typed_stream(
        &mut self,
        _id: usize,
        _stream: actor_framework::BoxTypedStream<bytes::Bytes>,
    ) {
    }
    fn remove_typed_stream(&mut self, _id: usize) {}
    fn spawn(&mut self, _id: u32, task: BoxFuture<'static, u32>) {
        tokio::spawn(task);
    }
    fn abort(&mut self, _id: u32) {}
    fn shutdown(&mut self) {}
    fn run_later(
        &mut self,
        _duration: std::time::Duration,
        _f: Box<dyn FnOnce(&mut SlirpActor, &mut dyn Context<SlirpActor>) + Send>,
    ) -> actor_framework::TimerKey {
        unimplemented!("run_later not implemented for MockContext")
    }
    fn cancel_timer(&mut self, _key: actor_framework::TimerKey) {}
}

#[tokio::test]
async fn test_slirp_actor_lifecycle() {
    // Scenario: SlirpActor initializes on client registration and handles packet
    // input
    // Given a SlirpActor
    let (tx_out, _rx_out) = mpsc::unbounded_channel::<bytes::Bytes>();
    let mut actor = SlirpActor::new(Default::default(), None, None).await;
    let mut ctx = MockContext;

    // Register Sink
    let (_stream_tx, stream_rx) = mpsc::unbounded_channel::<bytes::Bytes>();
    let stream = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx));
    let sink: netsim_model::PacketSink =
        Box::pin(futures::sink::unfold(tx_out, |tx, bytes| async move {
            let _ = tx.send(bytes);
            Ok(tx)
        }));
    let _ = actor
        .handle_action(
            None,
            SlirpReq::Register { client_id: 0, stream, sink, notifier: None, isolated: false },
            &mut ctx,
        )
        .await;

    // When I start the actor
    actor.on_start(&mut ctx).await;

    // Then it should initialize (we can check via handle_get)
    let status = actor.handle_get(0, &mut ctx).await;
    assert!(status.is_ok());
    assert!(status.unwrap().unwrap().initialized);

    // When I send a packet
    let dummy_packet = bytes::Bytes::from(vec![0u8; 64]);
    let req = SlirpReq::SendPacket(dummy_packet);

    // handle_action
    let result = actor.handle_action(None, req, &mut ctx).await;

    // Then the request should be handled successfully
    assert!(result.is_ok());

    // When I drop the actor, it shuts down (via Drop)
    drop(actor);
}

#[tokio::test]
async fn test_slirp_mac_learning_and_switching() {
    // Scenario: SlirpActor learns source MAC on uplink and switches unicast and
    // broadcast downlink frames
    // Given a SlirpActor with two registered clients
    let (tx_out1, mut rx_out1) = mpsc::unbounded_channel::<bytes::Bytes>();
    let (tx_out2, mut rx_out2) = mpsc::unbounded_channel::<bytes::Bytes>();
    let mut actor = SlirpActor::new(Default::default(), None, None).await;
    let mut ctx = MockContext;

    let (_stream_tx1, stream_rx1) = mpsc::unbounded_channel::<bytes::Bytes>();
    let (_stream_tx2, stream_rx2) = mpsc::unbounded_channel::<bytes::Bytes>();
    let stream1: std::pin::Pin<Box<dyn tokio_stream::Stream<Item = bytes::Bytes> + Sync + Send>> =
        Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx1));
    let stream2: std::pin::Pin<Box<dyn tokio_stream::Stream<Item = bytes::Bytes> + Sync + Send>> =
        Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx2));

    let sink1: netsim_model::PacketSink =
        Box::pin(futures::sink::unfold(tx_out1, |tx, bytes| async move {
            let _ = tx.send(bytes);
            Ok(tx)
        }));
    let sink2: netsim_model::PacketSink =
        Box::pin(futures::sink::unfold(tx_out2, |tx, bytes| async move {
            let _ = tx.send(bytes);
            Ok(tx)
        }));
    let _ = actor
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
        .await;
    let _ = actor
        .handle_action(
            None,
            SlirpReq::Register {
                client_id: 2,
                stream: stream2,
                sink: sink2,
                notifier: None,
                isolated: false,
            },
            &mut ctx,
        )
        .await;

    actor.on_start(&mut ctx).await;

    // 1. Client 1 sends uplink packet with source MAC 00:11:22:33:44:55 (dest MAC
    //    00:00:00:00:00:00 is unknown unicast)
    let mut uplink_payload = vec![0u8; 64];
    uplink_payload[6..12].copy_from_slice(&[0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);
    actor.on_stream(1, bytes::Bytes::from(uplink_payload), &mut ctx).await;

    // Verify client 2 does not receive the uplink packet (uplink is unicast to
    // libslirp only)
    assert!(rx_out2.try_recv().is_err());

    // 2. Downlink unicast packet arrives for 00:11:22:33:44:55
    let mut downlink_unicast = vec![0u8; 64];
    downlink_unicast[0..6].copy_from_slice(&[0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);
    actor.on_typed_stream(0, bytes::Bytes::from(downlink_unicast), &mut ctx).await;
    tokio::task::yield_now().await;

    // Verify client 1 receives it
    let pkt1 = rx_out1.try_recv();
    assert!(pkt1.is_ok());
    assert!(rx_out2.try_recv().is_err());

    // 3. Downlink broadcast packet arrives
    let mut downlink_bcast = vec![0u8; 64];
    downlink_bcast[0..6].copy_from_slice(&[0xff; 6]);
    actor.on_typed_stream(0, bytes::Bytes::from(downlink_bcast), &mut ctx).await;
    tokio::task::yield_now().await;

    // Verify both clients receive it
    assert!(rx_out1.try_recv().is_ok());
    assert!(rx_out2.try_recv().is_ok());
}

async fn run_slirp_backend_lifecycle_test(backend: slirp_actor::SlirpBackend) {
    let (tx_out, _rx_out) = mpsc::unbounded_channel::<bytes::Bytes>();
    let mut actor = SlirpActor::new_with_backend(Default::default(), None, None, backend).await;
    let mut ctx = MockContext;

    let (_stream_tx, stream_rx) = mpsc::unbounded_channel::<bytes::Bytes>();
    let stream = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx));
    let sink: netsim_model::PacketSink =
        Box::pin(futures::sink::unfold(tx_out, |tx, bytes| async move {
            let _ = tx.send(bytes);
            Ok(tx)
        }));
    let result = actor
        .handle_action(
            None,
            SlirpReq::Register { client_id: 0, stream, sink, notifier: None, isolated: false },
            &mut ctx,
        )
        .await;
    assert!(result.is_ok());

    actor.on_start(&mut ctx).await;

    let status = actor.handle_get(0, &mut ctx).await;
    assert!(status.is_ok());
    assert!(status.unwrap().unwrap().initialized);

    let dummy_packet = bytes::Bytes::from(vec![0u8; 64]);
    let req = SlirpReq::SendPacket(dummy_packet);
    let result = actor.handle_action(None, req, &mut ctx).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_slirp_backend_lifecycle() {
    // Scenario: SlirpActor initializes and accepts packets for requested
    // SlirpBackend variants (CFfi falls back to Native on cuttlefish builds)
    for backend in [slirp_actor::SlirpBackend::CFfi, slirp_actor::SlirpBackend::Native] {
        run_slirp_backend_lifecycle_test(backend).await;
    }
}

#[tokio::test]
async fn test_switch_backend() {
    // Scenario: SlirpActor updates backend type on SwitchBackend action
    // Given a SlirpActor with default configuration
    let mut actor = SlirpActor::new(Default::default(), None, None).await;
    let mut ctx = MockContext;

    // When SwitchBackend(Native) is dispatched
    let result = actor
        .handle_action(None, SlirpReq::SwitchBackend(slirp_actor::SlirpBackend::Native), &mut ctx)
        .await;

    // Then the backend switches to Native
    assert!(result.is_ok());
    assert_eq!(actor.backend(), slirp_actor::SlirpBackend::Native);
}

async fn run_slirp_backend_icmp_ping_test(backend: slirp_actor::SlirpBackend) {
    let (tx_out, _rx_out) = mpsc::unbounded_channel::<bytes::Bytes>();
    let mut actor = SlirpActor::new_with_backend(Default::default(), None, None, backend).await;
    let mut ctx = MockContext;

    let (_stream_tx, stream_rx) = mpsc::unbounded_channel::<bytes::Bytes>();
    let stream = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx));
    let sink: netsim_model::PacketSink =
        Box::pin(futures::sink::unfold(tx_out, |tx, bytes| async move {
            let _ = tx.send(bytes);
            Ok(tx)
        }));
    let result = actor
        .handle_action(
            None,
            SlirpReq::Register { client_id: 0, stream, sink, notifier: None, isolated: false },
            &mut ctx,
        )
        .await;
    assert!(result.is_ok());

    actor.on_start(&mut ctx).await;

    let icmp_header_len = std::mem::size_of::<netsim_packets::IcmpHeader>();
    let payload = b"netsim icmp ping payload";
    let total_icmp_len = icmp_header_len + payload.len();

    let mut icmp_data = vec![0u8; total_icmp_len];
    let (icmp_hdr_slice, echo_payload_slice) = icmp_data.split_at_mut(icmp_header_len);
    let icmp_header = netsim_packets::IcmpHeader::mut_from_bytes(icmp_hdr_slice).unwrap();
    icmp_header.icmp_type = 8;
    icmp_header.icmp_code = 0;
    icmp_header.icmp_checksum.set(0);
    icmp_header.rest[..2].copy_from_slice(&0x1234u16.to_be_bytes());
    icmp_header.rest[2..].copy_from_slice(&1u16.to_be_bytes());
    echo_payload_slice.copy_from_slice(payload);

    let checksum = netsim_packets::ipv4_checksum(&icmp_data);
    let icmp_header_mut =
        netsim_packets::IcmpHeader::mut_from_bytes(&mut icmp_data[..icmp_header_len]).unwrap();
    icmp_header_mut.icmp_checksum.set(checksum);

    let mut ip_data = vec![0u8; 20 + total_icmp_len];
    let mut ipv4_builder = netsim_packets::Ipv4Builder::new(
        &mut ip_data,
        netsim_packets::IP_P_ICMP,
        std::net::Ipv4Addr::new(10, 0, 2, 15),
        std::net::Ipv4Addr::new(8, 8, 8, 8),
    )
    .unwrap();
    ipv4_builder.payload(&icmp_data).unwrap();
    ipv4_builder.build().unwrap();

    let mut eth_data = vec![0u8; 14 + ip_data.len()];
    let (eth_header_slice, eth_payload_slice) = eth_data.split_at_mut(14);
    let eth_frame = netsim_packets::EthernetFrame::mut_from_bytes(eth_header_slice).unwrap();
    eth_frame.dst_addr = netsim_packets::MacAddr { bytes: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56] };
    eth_frame.src_addr = netsim_packets::MacAddr { bytes: [0x02, 0x15, 0xb2, 0x00, 0x00, 0x00] };
    eth_frame.ethertype = 0x0800.into();
    eth_payload_slice.copy_from_slice(&ip_data);

    let icmp_packet = eth_data;

    let req = SlirpReq::SendPacket(bytes::Bytes::from(icmp_packet));
    let result = actor.handle_action(None, req, &mut ctx).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_slirp_backend_icmp_ping() {
    // Scenario: Both CFfi and Native backend configurations (with CFfi falling back
    // to Native on cuttlefish builds) accept ICMPv4 Echo Request frames
    for backend in [slirp_actor::SlirpBackend::CFfi, slirp_actor::SlirpBackend::Native] {
        run_slirp_backend_icmp_ping_test(backend).await;
    }
}

#[tokio::test]
async fn test_static_ip_allocation_and_reclamation() {
    // Scenario: Static IPv4/IPv6 lease pool allocates, deduplicates, reclaims, and
    // bounds leases
    use std::net::{Ipv4Addr, Ipv6Addr};

    use netsim_model::ChipId;
    use tokio::sync::oneshot;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;

    async fn allocate_lease(
        actor: &mut SlirpActor,
        chip_id: ChipId,
        ctx: &mut MockContext,
    ) -> Option<slirp_actor::SlirpLease> {
        let (tx, rx) = oneshot::channel();
        actor
            .handle_action(None, SlirpReq::AllocateLease { chip_id, respond_to: tx }, ctx)
            .await
            .unwrap();
        rx.await.unwrap()
    }

    async fn release_lease(actor: &mut SlirpActor, chip_id: ChipId, ctx: &mut MockContext) {
        actor.handle_action(None, SlirpReq::ReleaseLease { chip_id }, ctx).await.unwrap();
    }

    let chip1 = ChipId(1);
    let lease1 =
        allocate_lease(&mut actor, chip1, &mut ctx).await.expect("first allocation should succeed");
    assert_eq!(lease1.v4.ip_address, Ipv4Addr::new(10, 0, 2, 32));
    assert_eq!(lease1.v4.prefixlen, 24);
    assert_eq!(lease1.v4.gateway, Ipv4Addr::new(10, 0, 2, 2));
    let (expected_dns, expected_dns6) = if cfg!(feature = "cuttlefish") {
        (Ipv4Addr::new(10, 0, 2, 2), Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2))
    } else {
        (Ipv4Addr::new(10, 0, 2, 3), Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3))
    };
    assert_eq!(lease1.v4.dns, expected_dns);
    assert!(lease1.v6.is_some());
    let v6_1 = lease1.v6.unwrap();
    assert_eq!(v6_1.ip_address, Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x20));
    assert_eq!(v6_1.prefixlen, 64);
    assert_eq!(v6_1.gateway, Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2));
    assert_eq!(v6_1.dns, expected_dns6);

    let lease1_repeat = allocate_lease(&mut actor, chip1, &mut ctx)
        .await
        .expect("repeat allocation should succeed");
    assert_eq!(lease1, lease1_repeat);

    let chip2 = ChipId(2);
    let lease2 = allocate_lease(&mut actor, chip2, &mut ctx)
        .await
        .expect("second allocation should succeed");
    assert_eq!(lease2.v4.ip_address, Ipv4Addr::new(10, 0, 2, 33));

    release_lease(&mut actor, chip1, &mut ctx).await;
    let chip3 = ChipId(3);
    let lease3 =
        allocate_lease(&mut actor, chip3, &mut ctx).await.expect("third allocation should succeed");
    assert_eq!(lease3.v4.ip_address, Ipv4Addr::new(10, 0, 2, 32));

    for id in 4..=224 {
        assert!(allocate_lease(&mut actor, ChipId(id), &mut ctx).await.is_some());
    }

    assert!(allocate_lease(&mut actor, ChipId(999), &mut ctx).await.is_none());
}

#[tokio::test]
async fn test_downlink_arp_and_broadcast_scoping() {
    // Scenario: Downlink ARP, broadcast, unknown unicast, and IPv6 Neighbor
    // Solicitation frames respect client isolation scoping
    use std::net::{Ipv4Addr, Ipv6Addr};

    use netsim_model::{ChipId, PacketSink};
    use tokio::sync::oneshot;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;

    let (tx1, mut rx1) = mpsc::unbounded_channel();
    let (_stream_tx1, stream_rx1) = mpsc::unbounded_channel();
    let stream1 = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx1));
    let sink1: PacketSink = Box::pin(futures::sink::unfold(tx1, |tx, bytes| async move {
        let _ = tx.send(bytes);
        Ok(tx)
    }));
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

    let (tx2, mut rx2) = mpsc::unbounded_channel();
    let (_stream_tx2, stream_rx2) = mpsc::unbounded_channel();
    let stream2 = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx2));
    let sink2: PacketSink = Box::pin(futures::sink::unfold(tx2, |tx, bytes| async move {
        let _ = tx.send(bytes);
        Ok(tx)
    }));
    actor
        .handle_action(
            None,
            SlirpReq::Register {
                client_id: 2,
                stream: stream2,
                sink: sink2,
                notifier: None,
                isolated: true,
            },
            &mut ctx,
        )
        .await
        .unwrap();

    let (tx_alloc, rx_alloc) = oneshot::channel();
    actor
        .handle_action(
            None,
            SlirpReq::AllocateLease { chip_id: ChipId(2), respond_to: tx_alloc },
            &mut ctx,
        )
        .await
        .unwrap();
    let lease1 = rx_alloc.await.unwrap().unwrap();
    assert_eq!(lease1.v4.ip_address, Ipv4Addr::new(10, 0, 2, 32));
    assert_eq!(lease1.v6.unwrap().ip_address, Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x20));

    let static_arp = netsim_packets::build_arp_frame(
        [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
        Ipv4Addr::new(10, 0, 2, 2),
        Ipv4Addr::new(10, 0, 2, 32),
    );
    actor.on_typed_stream(0, static_arp, &mut ctx).await;
    let rx2_pkt = rx2.recv().await;
    assert!(rx2_pkt.is_some(), "isolated client must receive static IP ARP");
    assert!(rx1.try_recv().is_err(), "non-isolated client must not receive static IP ARP");

    let dhcp_arp = netsim_packets::build_arp_frame(
        [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
        Ipv4Addr::new(10, 0, 2, 2),
        Ipv4Addr::new(10, 0, 2, 15),
    );
    actor.on_typed_stream(0, dhcp_arp, &mut ctx).await;
    let rx1_pkt = rx1.recv().await;
    assert!(rx1_pkt.is_some(), "non-isolated client must receive DHCP ARP");
    assert!(rx2.try_recv().is_err(), "isolated client must not receive DHCP ARP");

    let non_arp_bcast = bytes::Bytes::from(vec![
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x08, 0x00,
    ]);
    actor.on_typed_stream(0, non_arp_bcast, &mut ctx).await;
    let rx1_pkt = rx1.recv().await;
    assert!(rx1_pkt.is_some(), "non-isolated client receives LAN broadcast");
    assert!(rx2.try_recv().is_err(), "isolated client must not receive LAN broadcast");

    let unknown_unicast = bytes::Bytes::from(vec![
        0x00, 0x99, 0x88, 0x77, 0x66, 0x55, 0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0x08, 0x00,
    ]);
    actor.on_typed_stream(0, unknown_unicast, &mut ctx).await;
    assert!(rx1.recv().await.is_some(), "non-isolated client must receive unknown unicast");
    assert!(rx2.try_recv().is_err(), "isolated client must not receive unknown LAN unicast");

    let static_ns = netsim_packets::build_icmpv6_ns_frame(
        [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
        [0x33, 0x33, 0xff, 0x00, 0x00, 0x20],
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2),
        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 0x20),
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x20),
    );
    actor.on_typed_stream(0, static_ns, &mut ctx).await;
    let rx2_v6_pkt = rx2.recv().await;
    assert!(rx2_v6_pkt.is_some(), "isolated client must receive static IPv6 NS");
    assert!(rx1.try_recv().is_err(), "non-isolated client must not receive static IPv6 NS");

    let lan_ns = netsim_packets::build_icmpv6_ns_frame(
        [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
        [0x33, 0x33, 0xff, 0x00, 0x00, 0x15],
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2),
        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 0x15),
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x15),
    );
    actor.on_typed_stream(0, lan_ns, &mut ctx).await;
    let rx1_v6_pkt = rx1.recv().await;
    assert!(rx1_v6_pkt.is_some(), "non-isolated client must receive LAN IPv6 NS");
    assert!(rx2.try_recv().is_err(), "isolated client must not receive LAN IPv6 NS");
}

async fn register_test_client(
    actor: &mut SlirpActor,
    ctx: &mut MockContext,
    client_id: u32,
    isolated: bool,
) -> mpsc::UnboundedReceiver<bytes::Bytes> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (_stream_tx, stream_rx) = mpsc::unbounded_channel();
    let stream = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(stream_rx));
    let sink: netsim_model::PacketSink =
        Box::pin(futures::sink::unfold(tx, |tx, bytes| async move {
            let _ = tx.send(bytes);
            Ok(tx)
        }));
    actor
        .handle_action(
            None,
            SlirpReq::Register { client_id, stream, sink, notifier: None, isolated },
            ctx,
        )
        .await
        .unwrap();
    rx
}

async fn recv_frame(rx: &mut mpsc::UnboundedReceiver<bytes::Bytes>, context: &str) -> bytes::Bytes {
    tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for frame: {context}"))
        .unwrap_or_else(|| panic!("client channel closed unexpectedly: {context}"))
}

fn build_local_ipv6_uplink_frame(src_mac: [u8; 6], src_ip: std::net::Ipv6Addr) -> bytes::Bytes {
    // IPv6 next header 59 (No Next Header) to RFC 3849 address avoids external host egress.
    const IPV6_NO_NEXT_HEADER: u8 = 59;
    let dst_ip: std::net::Ipv6Addr = "2001:db8::1".parse().unwrap();
    bytes::Bytes::from(
        netsim_packets::PacketBuilder::new(
            [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            src_mac,
            netsim_packets::ether_type::IPV6,
        )
        .ipv6(src_ip.octets(), dst_ip.octets(), IPV6_NO_NEXT_HEADER)
        .payload(&[]),
    )
}

fn build_ra_downlink_frame_to(
    dst_mac: [u8; 6],
    dst_ip: std::net::Ipv6Addr,
    options: &[u8],
) -> bytes::Bytes {
    let gw_link_local = std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
    let body = [&[0u8; size_of::<netsim_packets::RouterAdvertisement>()][..], options].concat();
    bytes::Bytes::from(
        netsim_packets::PacketBuilder::new(
            dst_mac,
            [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            netsim_packets::ether_type::IPV6,
        )
        .ipv6(gw_link_local.octets(), dst_ip.octets(), netsim_packets::IP_P_ICMPV6)
        .hop_limit(netsim_packets::NDP_HOP_LIMIT)
        .icmpv6(netsim_packets::Icmpv6Type::RouterAdvertisement as u8, 0, [64, 0, 0x07, 0x08])
        .payload(&body),
    )
}

fn build_ra_downlink_frame(options: &[u8]) -> bytes::Bytes {
    build_ra_downlink_frame_to(
        [0x33, 0x33, 0x00, 0x00, 0x00, 0x01],
        std::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
        options,
    )
}

fn build_solicited_node_ns_downlink_frame(target: std::net::Ipv6Addr) -> bytes::Bytes {
    let gw_link_local = std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
    let octets = target.octets();
    let solicited_dst = std::net::Ipv6Addr::new(
        0xff02,
        0,
        0,
        0,
        0,
        1,
        u16::from_be_bytes([0xff, octets[13]]),
        u16::from_be_bytes([octets[14], octets[15]]),
    );
    let solicited_mac = [0x33, 0x33, 0xff, octets[13], octets[14], octets[15]];
    netsim_packets::build_icmpv6_ns_frame(
        [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
        solicited_mac,
        gw_link_local,
        solicited_dst,
        target,
    )
}

fn extract_ra_pio_flags(pkt: &[u8]) -> u8 {
    let parsed = netsim_packets::parse(pkt).expect("RA frame must parse");
    let Some(netsim_packets::TransportPacket::Icmpv6(_, body)) = parsed.transport else {
        panic!("expected ICMPv6");
    };
    netsim_packets::PrefixInformationOption::parse(
        &body[size_of::<netsim_packets::RouterAdvertisement>()..],
    )
    .expect("PIO must parse")
    .flags
}

#[tokio::test]
async fn test_isolated_client_receives_offlink_ra_while_lan_keeps_onlink() {
    use std::net::Ipv6Addr;

    use netsim_packets::{
        EthernetFrame, Ipv6Header, PrefixInformationOption, icmpv6_checksum, pio_flags,
    };
    use zerocopy::IntoBytes;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let mut rx_isolated = register_test_client(&mut actor, &mut ctx, 1, true).await;
    let mut rx_lan = register_test_client(&mut actor, &mut ctx, 2, false).await;

    let pio = PrefixInformationOption::new(
        64,
        pio_flags::ON_LINK | pio_flags::AUTONOMOUS,
        86_400,
        14_400,
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0).octets(),
    );
    actor.on_typed_stream(0, build_ra_downlink_frame(pio.as_bytes()), &mut ctx).await;

    let iso_pkt = recv_frame(&mut rx_isolated, "isolated off-link RA").await;
    let lan_pkt = recv_frame(&mut rx_lan, "LAN on-link RA").await;

    let icmp_offset = size_of::<EthernetFrame>() + size_of::<Ipv6Header>();
    let gw = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
    let all_nodes = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    assert_eq!(icmpv6_checksum(&iso_pkt[icmp_offset..], gw, all_nodes), 0);
    assert_eq!(icmpv6_checksum(&lan_pkt[icmp_offset..], gw, all_nodes), 0);

    assert_eq!(extract_ra_pio_flags(&iso_pkt), pio_flags::AUTONOMOUS);
    assert_eq!(extract_ra_pio_flags(&lan_pkt), pio_flags::ON_LINK | pio_flags::AUTONOMOUS);
}

#[tokio::test]
async fn test_malformed_ra_drops_for_isolated_client_while_lan_receives_it() {
    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let mut rx_isolated = register_test_client(&mut actor, &mut ctx, 1, true).await;
    let mut rx_lan = register_test_client(&mut actor, &mut ctx, 2, false).await;

    let bad_opt = [netsim_packets::ndp_option::PREFIX_INFORMATION, 0, 0, 0, 0, 0, 0, 0];
    actor.on_typed_stream(0, build_ra_downlink_frame(&bad_opt), &mut ctx).await;

    let _ = recv_frame(&mut rx_lan, "LAN receives unmodified malformed RA").await;
    tokio::task::yield_now().await;
    assert!(rx_isolated.try_recv().is_err(), "isolated client must drop malformed RA");
}

#[tokio::test]
async fn test_isolated_client_ns_routing_enforces_exclusive_slaac_ownership() {
    use std::net::Ipv6Addr;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let mut rx_iso_1 = register_test_client(&mut actor, &mut ctx, 1, true).await;
    let mut rx_lan = register_test_client(&mut actor, &mut ctx, 2, false).await;
    let mut rx_iso_3 = register_test_client(&mut actor, &mut ctx, 3, true).await;

    let slaac_ip: Ipv6Addr = "fec0::5054:ff:feeb:75ee".parse().unwrap();
    actor
        .on_stream(
            1,
            build_local_ipv6_uplink_frame([0x02, 0xaa, 0xbb, 0, 0, 1], slaac_ip),
            &mut ctx,
        )
        .await;
    actor
        .on_stream(
            3,
            build_local_ipv6_uplink_frame([0x02, 0xaa, 0xbb, 0, 0, 3], slaac_ip),
            &mut ctx,
        )
        .await;

    actor.on_typed_stream(0, build_solicited_node_ns_downlink_frame(slaac_ip), &mut ctx).await;

    let iso1_pkt = recv_frame(&mut rx_iso_1, "owning isolated client SLAAC NS").await;
    let parsed = netsim_packets::parse(&iso1_pkt).expect("NS frame must parse");
    let Some(netsim_packets::TransportPacket::Icmpv6(hdr, payload)) = parsed.transport else {
        panic!("expected ICMPv6 NeighborSolicitation");
    };
    assert_eq!(hdr.icmpv6_type, netsim_packets::Icmpv6Type::NeighborSolicitation as u8);
    let ns = netsim_packets::NeighborSolicitation::parse(payload).expect("NS body");
    assert_eq!(Ipv6Addr::from(ns.target_addr), slaac_ip);

    tokio::task::yield_now().await;
    assert!(rx_lan.try_recv().is_err(), "LAN must not receive isolated client's NS");
    assert!(rx_iso_3.try_recv().is_err(), "peer isolated client must not hijack learned IPv6 NS");
}

#[tokio::test]
async fn test_isolated_ipv6_learning_ignores_special_source_addrs() {
    use std::net::Ipv6Addr;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let mut rx_iso = register_test_client(&mut actor, &mut ctx, 1, true).await;
    let mut rx_lan = register_test_client(&mut actor, &mut ctx, 2, false).await;

    let mac = [0x02, 0xaa, 0xbb, 0, 0, 1];
    let special_addrs =
        [Ipv6Addr::UNSPECIFIED, Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1), Ipv6Addr::LOCALHOST];
    for addr in special_addrs {
        actor.on_stream(1, build_local_ipv6_uplink_frame(mac, addr), &mut ctx).await;
        actor.on_typed_stream(0, build_solicited_node_ns_downlink_frame(addr), &mut ctx).await;
        let _ = recv_frame(&mut rx_lan, "LAN fallback NS for non-learnable IPv6").await;
    }
    tokio::task::yield_now().await;
    assert!(rx_iso.try_recv().is_err(), "isolated client must not learn special IPv6 sources");
}

#[tokio::test]
async fn test_isolated_ipv6_learning_clears_on_disconnect() {
    use std::net::Ipv6Addr;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let _rx_iso_old = register_test_client(&mut actor, &mut ctx, 1, true).await;
    let mut rx_lan = register_test_client(&mut actor, &mut ctx, 2, false).await;

    let slaac_ip: Ipv6Addr = "fec0::5054:ff:fe11:2233".parse().unwrap();
    actor
        .on_stream(
            1,
            build_local_ipv6_uplink_frame([0x02, 0xaa, 0xbb, 0, 0, 1], slaac_ip),
            &mut ctx,
        )
        .await;
    actor.on_stream_closed(1, &mut ctx).await;
    let mut rx_iso_new = register_test_client(&mut actor, &mut ctx, 1, true).await;

    actor.on_typed_stream(0, build_solicited_node_ns_downlink_frame(slaac_ip), &mut ctx).await;
    let _ = recv_frame(&mut rx_lan, "LAN fallback NS after disconnect").await;
    tokio::task::yield_now().await;
    assert!(rx_iso_new.try_recv().is_err(), "re-registered client must not inherit stale IPv6");
}

#[tokio::test]
async fn test_isolated_client_receives_offlink_unicast_ra_while_lan_keeps_onlink() {
    use std::net::Ipv6Addr;

    use netsim_packets::{
        EthernetFrame, Ipv6Header, PrefixInformationOption, icmpv6_checksum, pio_flags,
    };
    use zerocopy::IntoBytes;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let mut rx_iso = register_test_client(&mut actor, &mut ctx, 1, true).await;
    let mut rx_lan = register_test_client(&mut actor, &mut ctx, 2, false).await;

    let iso_mac = [0x02, 0xaa, 0xbb, 0, 0, 1];
    let lan_mac = [0x02, 0xaa, 0xbb, 0, 0, 2];
    let iso_ll: Ipv6Addr = "fe80::aa:bbff:fe00:1".parse().unwrap();
    let lan_ll: Ipv6Addr = "fe80::aa:bbff:fe00:2".parse().unwrap();
    actor.on_stream(1, build_local_ipv6_uplink_frame(iso_mac, iso_ll), &mut ctx).await;
    actor.on_stream(2, build_local_ipv6_uplink_frame(lan_mac, lan_ll), &mut ctx).await;

    let pio = PrefixInformationOption::new(
        64,
        pio_flags::ON_LINK | pio_flags::AUTONOMOUS,
        86_400,
        14_400,
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0).octets(),
    );
    actor
        .on_typed_stream(0, build_ra_downlink_frame_to(iso_mac, iso_ll, pio.as_bytes()), &mut ctx)
        .await;
    actor
        .on_typed_stream(0, build_ra_downlink_frame_to(lan_mac, lan_ll, pio.as_bytes()), &mut ctx)
        .await;

    let iso_pkt = recv_frame(&mut rx_iso, "isolated unicast off-link RA").await;
    let lan_pkt = recv_frame(&mut rx_lan, "LAN unicast on-link RA").await;

    let icmp_offset = size_of::<EthernetFrame>() + size_of::<Ipv6Header>();
    let gw = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
    assert_eq!(icmpv6_checksum(&iso_pkt[icmp_offset..], gw, iso_ll), 0);
    assert_eq!(icmpv6_checksum(&lan_pkt[icmp_offset..], gw, lan_ll), 0);

    assert_eq!(extract_ra_pio_flags(&iso_pkt), pio_flags::AUTONOMOUS);
    assert_eq!(extract_ra_pio_flags(&lan_pkt), pio_flags::ON_LINK | pio_flags::AUTONOMOUS);
}

#[tokio::test]
async fn test_malformed_unicast_ra_drops_for_isolated_client() {
    use std::net::Ipv6Addr;

    use netsim_packets::{PrefixInformationOption, ndp_option, pio_flags};
    use zerocopy::IntoBytes;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let mut rx_iso = register_test_client(&mut actor, &mut ctx, 1, true).await;

    let iso_mac = [0x02, 0xaa, 0xbb, 0, 0, 1];
    let iso_ll: Ipv6Addr = "fe80::aa:bbff:fe00:1".parse().unwrap();
    actor.on_stream(1, build_local_ipv6_uplink_frame(iso_mac, iso_ll), &mut ctx).await;

    let bad_opt = [ndp_option::PREFIX_INFORMATION, 0, 0, 0, 0, 0, 0, 0];
    let valid_pio = PrefixInformationOption::new(
        64,
        pio_flags::ON_LINK | pio_flags::AUTONOMOUS,
        86_400,
        14_400,
        Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0).octets(),
    );
    actor.on_typed_stream(0, build_ra_downlink_frame_to(iso_mac, iso_ll, &bad_opt), &mut ctx).await;
    actor
        .on_typed_stream(
            0,
            build_ra_downlink_frame_to(iso_mac, iso_ll, valid_pio.as_bytes()),
            &mut ctx,
        )
        .await;

    // First received frame on the FIFO channel must be the valid rewritten RA, proving the malformed one dropped.
    let pkt = recv_frame(&mut rx_iso, "valid unicast RA sentinel").await;
    assert_eq!(extract_ra_pio_flags(&pkt), pio_flags::AUTONOMOUS);
    assert!(rx_iso.try_recv().is_err());
}

#[tokio::test]
async fn test_isolated_client_cannot_hijack_static_ipv6_lease_ns() {
    use netsim_model::ChipId;
    use tokio::sync::oneshot;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let mut rx_iso_1 = register_test_client(&mut actor, &mut ctx, 1, true).await;
    let mut rx_lan = register_test_client(&mut actor, &mut ctx, 2, false).await;
    let mut rx_iso_3 = register_test_client(&mut actor, &mut ctx, 3, true).await;

    let (tx_alloc, rx_alloc) = oneshot::channel();
    actor
        .handle_action(
            None,
            SlirpReq::AllocateLease { chip_id: ChipId(3), respond_to: tx_alloc },
            &mut ctx,
        )
        .await
        .unwrap();
    let static_v6 = rx_alloc.await.unwrap().unwrap().v6.unwrap().ip_address;
    actor
        .on_stream(
            1,
            build_local_ipv6_uplink_frame([0x02, 0xaa, 0xbb, 0, 0, 1], static_v6),
            &mut ctx,
        )
        .await;
    actor.on_typed_stream(0, build_solicited_node_ns_downlink_frame(static_v6), &mut ctx).await;

    let _ = recv_frame(&mut rx_iso_1, "static lease NS to isolated 1").await;
    let _ = recv_frame(&mut rx_iso_3, "static lease NS still reaches isolated 3").await;
    tokio::task::yield_now().await;
    assert!(rx_lan.try_recv().is_err());
}

#[tokio::test]
async fn test_isolated_client_cannot_hijack_lan_ipv6_ns() {
    use std::net::Ipv6Addr;

    let mut actor = SlirpActor::new(Default::default(), None::<String>, None::<String>).await;
    let mut ctx = MockContext;
    let mut rx_iso_1 = register_test_client(&mut actor, &mut ctx, 1, true).await;
    let mut rx_lan = register_test_client(&mut actor, &mut ctx, 2, false).await;

    let lan_ip: Ipv6Addr = "fec0::5054:ff:fe99:8877".parse().unwrap();
    actor
        .on_stream(2, build_local_ipv6_uplink_frame([0x02, 0xaa, 0xbb, 0, 0, 2], lan_ip), &mut ctx)
        .await;
    actor
        .on_stream(1, build_local_ipv6_uplink_frame([0x02, 0xaa, 0xbb, 0, 0, 1], lan_ip), &mut ctx)
        .await;
    actor.on_typed_stream(0, build_solicited_node_ns_downlink_frame(lan_ip), &mut ctx).await;

    let _ = recv_frame(&mut rx_lan, "LAN client retains NS for its own IPv6").await;
    tokio::task::yield_now().await;
    assert!(rx_iso_1.try_recv().is_err(), "isolated client must not hijack LAN IPv6 NS");
}
