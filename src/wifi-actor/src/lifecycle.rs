// Copyright 2025 The Android Open Source Project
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

use actor_framework::{ActorLifecycle, DynContext};
use ap_actor::ApDownlinkFrame;
use futures::StreamExt;
use netsim_model::ChipId;
use tokio::sync::mpsc::UnboundedSender;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{error, info};

use crate::wifi_actor::WifiActor;

#[derive(Clone, Debug)]
pub enum WifiTypedStream {
    ApDownlink(ApDownlinkFrame),
    Mdns(bytes::Bytes),
}

/// ID for the Slirp infrastructure stream
pub const SLIRP_ID: ChipId = ChipId(u32::MAX - 1);

/// Stream ID for AP downlink messages in the typed_stream map
const AP_SUBSCRIPTION_ID: usize = 0;

/// Stream ID for mDNS packets from host
const MDNS_SUBSCRIPTION_ID: usize = 1;

impl ActorLifecycle for WifiActor {
    async fn on_start(&mut self, ctx: &mut DynContext<Self>) {
        info!("WifiActor started");

        if let Some(ap_client) = &self.ap_client {
            // Uplink: Wifi -> AP (Wifi writes to tx, AP reads from rx)
            let (ap_uplink_tx, ap_uplink_rx) = create_channel_stream();

            // Downlink: AP -> Wifi (AP writes to tx, Wifi reads from rx)
            let (ap_downlink_tx, ap_downlink_rx) = create_channel_stream();

            ctx.add_typed_stream(
                AP_SUBSCRIPTION_ID,
                Box::pin(ap_downlink_rx.map(WifiTypedStream::ApDownlink)),
            );

            // Set initial beacon interval to 100ms
            if let Err(error) = ap_client
                .register(
                    Box::pin(ap_uplink_rx),
                    ap_downlink_tx,
                    self.shared_keys.clone(),
                    std::time::Duration::from_millis(100),
                )
                .await
            {
                error!(
                    code = crate::err::Code::LifecycleApClientRegisterFailed as u32,
                    %error,
                    "Failed to register with AP client"
                );
            }
            self.to_ap = Some(ap_uplink_tx);
        }
        #[cfg(any(test, feature = "testing"))]
        if let Some(socket) = self.test_mdns_socket.take() {
            start_mdns_stream(ctx, |tx| {
                crate::mdns_forwarder::run_mdns_forwarder_on_socket(socket, tx)
            });
        }
        if self.forward_host_mdns {
            start_mdns_stream(ctx, crate::mdns_forwarder::run_mdns_forwarder);
        }

        // Initialize Gateway
        self.gateway.on_start(ctx).await;
    }

    async fn on_shutdown(&mut self) {
        info!("WifiActor stopped");
    }

    async fn on_stream(
        &mut self,
        chip_id: Self::Id,
        packet: bytes::Bytes,
        _ctx: &mut DynContext<Self>,
    ) {
        if self.gateway.should_handle(chip_id) {
            let now = self.clock.now();
            self.gateway.handle_incoming(chip_id, packet, &mut self.medium, now);
            self.flush_medium_queues().await;
        } else {
            self.process_guest_packet(chip_id.0, packet).await;
        }
    }

    async fn on_stream_closed(&mut self, id: Self::Id, ctx: &mut DynContext<Self>) {
        info!("Stream closed for chip {id}");
        if self.gateway.should_handle(id) {
            return;
        }
        ctx.abort(id);
        if self.active_chips.contains_key(&id)
            && let Err(error) = self.handle_delete_impl(id, ctx).await
        {
            error!(
                code = crate::err::Code::LifecycleStreamClosedDeleteFailed as u32,
                %error,
                "Failed to delete chip {id} after stream closed"
            );
        }
    }

    async fn on_task_closed(&mut self, id: Self::Id, ctx: &mut DynContext<Self>) {
        info!("Sink task closed for chip {id}");
        ctx.remove_stream(id);
        if self.active_chips.contains_key(&id)
            && let Err(error) = self.handle_delete_impl(id, ctx).await
        {
            error!(
                code = crate::err::Code::LifecycleTaskClosedDeleteFailed as u32,
                %error,
                "Failed to delete chip {id} after sink task closed"
            );
        }
    }

    async fn on_typed_stream(
        &mut self,
        _id: usize,
        packet: WifiTypedStream,
        _ctx: &mut DynContext<Self>,
    ) {
        match packet {
            WifiTypedStream::ApDownlink(downlink) => {
                self.medium.handle_ap_frame(&downlink.frame, downlink.freq_mhz, self.clock.now());
                self.flush_medium_queues().await;
            }
            WifiTypedStream::Mdns(packet) => {
                let res = self.medium.process_ieee8023_response(&packet, self.clock.now());
                self.medium.wifi_stats.log_outcome(res, |_, ()| {});
                self.flush_medium_queues().await;
            }
        }
    }
}

/// Creates an unbounded channel and wraps the receiver in a pinned BoxStream.
fn create_channel_stream<T>() -> (UnboundedSender<T>, UnboundedReceiverStream<T>)
where
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (tx, UnboundedReceiverStream::new(rx))
}

fn start_mdns_stream<F, Fut>(ctx: &mut DynContext<WifiActor>, run: F)
where
    F: FnOnce(UnboundedSender<bytes::Bytes>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let (mdns_tx, mdns_rx) = create_channel_stream();
    ctx.add_typed_stream(MDNS_SUBSCRIPTION_ID, Box::pin(mdns_rx.map(WifiTypedStream::Mdns)));

    tokio::spawn(async move {
        if let Err(error) = run(mdns_tx).await {
            tracing::error!(
                code = crate::err::Code::LifecycleMdnsForwarderFailed as u32,
                %error,
                "mDNS Forwarder failed"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, sync::Arc};

    use actor_framework::ResourceActor;
    use ap_actor::{ApActor, ApClient, SharedKeyStore};
    use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
    use netsim_packets::{
        FrameControl, HwsimAttrSet, HwsimMsg, Ieee80211, MacAddr, MacAddress, MacHeader3Addr,
        SequenceControl, management_subtype,
    };
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;
    use zerocopy::IntoBytes;

    use super::*;
    use crate::{MockClock, test_support::NoopContext};

    const TEST_CHIP_ID: ChipId = ChipId(1);
    const TEST_STA_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x10];
    const MDNS_TEST_HOST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 50);
    const FC_SUBTYPE_SHIFT: u16 = 4;
    const AP_TEST_FREQ_MHZ: u32 = 2462;
    const SCAN_TEST_FREQ_MHZ: u32 = 5180;
    const AP_TEST_BSSID: [u8; 6] = [0x02, 0xAA, 0x00, 0x00, 0x00, 0x11];
    const MGMT_HEADER_LEN: usize = 24;
    const ASSOC_STATUS_SUCCESS: u16 = 0;
    const TEST_FREQ_MHZ: u32 = 2412;
    const DEAUTH_REASON_STA_LEAVING: [u8; 2] = [0x03, 0x00];
    const DISASSOC_REASON_STA_LEAVING: [u8; 2] = [0x08, 0x00];
    const OPEN_AUTH_SEQ1_BODY: [u8; 6] = [0x00, 0x00, 0x01, 0x00, 0x00, 0x00];
    const ASSOC_REQ_BODY: [u8; 4] = [0x11, 0x04, 0x0a, 0x00];

    fn build_mgmt_hwsim(
        stype: u8,
        sta_mac: MacAddress,
        hw_mac: MacAddress,
        bssid: MacAddress,
        body: &[u8],
    ) -> bytes::Bytes {
        let header = MacHeader3Addr::new(
            FrameControl::new(u16::from(stype) << FC_SUBTYPE_SHIFT),
            0,
            bssid,
            sta_mac,
            bssid,
            SequenceControl::new(0),
        );
        let raw = [header.as_bytes(), body].concat();
        let ieee = Ieee80211::decode(&raw).unwrap();
        let msg =
            wifi::create_hwsim_msg_from_frame(&ieee, &bssid, TEST_FREQ_MHZ, Some(&hw_mac)).unwrap();
        bytes::Bytes::from(msg.encode_to_vec().unwrap())
    }

    fn test_actor() -> (WifiActor, tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>) {
        let (_dev_runner, dev_base) = ResourceActor::<device_actor::DeviceActor>::new(1);
        let device_client = device_actor::DeviceClient::new(Box::new(dev_base));
        let mut actor = WifiActor::new(
            None,
            None,
            device_client,
            None,
            Arc::new(SharedKeyStore::new()),
            Arc::new(MockClock::new()),
            false,
        );
        actor.medium.insert_station_for_test(TEST_CHIP_ID.0, MacAddress::new(TEST_STA_MAC));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        actor.senders.insert(TEST_CHIP_ID, tx);
        (actor, rx)
    }

    #[tokio::test]
    async fn test_on_start_ap_client_register_failed_records_error_stat() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));

        let (ap_runner, ap_base) = ResourceActor::<ApActor>::new(1);
        drop(ap_runner);
        let ap_client = Arc::new(ApClient::new(ap_base));

        let (_dev_runner, dev_base) = ResourceActor::<device_actor::DeviceActor>::new(1);
        let device_client = device_actor::DeviceClient::new(Box::new(dev_base));

        let actor = WifiActor::new(
            Some(ap_client),
            None,
            device_client,
            None,
            Arc::new(SharedKeyStore::new()),
            Arc::new(MockClock::new()),
            false,
        );
        let (wifi_runner, wifi_client) = crate::new();
        tokio::spawn(tracing::instrument::WithSubscriber::with_subscriber(
            wifi_runner.run(actor),
            subscriber,
        ));

        let _ = wifi_client.get_global_stats_proto().await.unwrap();

        assert_eq!(
            table.snapshot(),
            vec![(crate::err::Code::LifecycleApClientRegisterFailed as u32, 1)]
        );
    }

    #[tokio::test]
    async fn test_on_typed_stream_mdns_without_ap_drops_cleanly() {
        let (mut actor, mut rx) = test_actor();
        let mdns_eth =
            crate::mdns_forwarder::create_mdns_frame(b"host-mdns-no-ap", MDNS_TEST_HOST_IP);

        let mut ctx = NoopContext;
        actor
            .on_typed_stream(
                MDNS_SUBSCRIPTION_ID,
                WifiTypedStream::Mdns(bytes::Bytes::from(mdns_eth)),
                &mut ctx,
            )
            .await;

        assert!(rx.try_recv().is_err(), "host mDNS must drop cleanly when no AP is active");
        let stats = crate::stats::to_proto(&actor.medium.wifi_stats).wifi_stats;
        assert_eq!(stats.hostapd_frames_rx(), 0);
        assert_eq!(stats.other_errors(), 0);
        assert_eq!(stats.mdns_count(), 0);
    }

    #[tokio::test]
    async fn test_on_typed_stream_mdns_malformed_packet_records_error_stat() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));
        let (mut actor, mut rx) = test_actor();

        let mut ctx = NoopContext;
        actor
            .on_typed_stream(
                MDNS_SUBSCRIPTION_ID,
                WifiTypedStream::Mdns(bytes::Bytes::from_static(&[0x01, 0x02, 0x03])),
                &mut ctx,
            )
            .with_subscriber(subscriber)
            .await;

        assert!(rx.try_recv().is_err(), "truncated mDNS packet must not deliver a frame");
        let stats = crate::stats::to_proto(&actor.medium.wifi_stats).wifi_stats;
        assert_eq!(stats.hostapd_frames_rx(), 0);
        assert_eq!(stats.other_errors(), 1);
        assert_eq!(table.snapshot(), vec![(wifi::err::Code::StatsInternalError as u32, 1)]);
    }

    #[tokio::test]
    async fn test_on_typed_stream_ap_downlink_forwards_carried_freq() {
        let (mut actor, mut rx) = test_actor();
        let sta_mac = MacAddress::new(TEST_STA_MAC);
        let scan_probe = MacHeader3Addr::new(
            FrameControl::new(u16::from(management_subtype::PROBE_REQUEST) << FC_SUBTYPE_SHIFT),
            0,
            MacAddr::BROADCAST,
            MacAddr::new(TEST_STA_MAC),
            MacAddr::BROADCAST,
            SequenceControl::new(0),
        );
        let scan_msg = wifi::create_hwsim_msg_from_frame(
            &Ieee80211::decode(scan_probe.as_bytes()).unwrap(),
            &sta_mac,
            SCAN_TEST_FREQ_MHZ,
            Some(&sta_mac),
        )
        .unwrap();
        actor
            .process_guest_packet(
                TEST_CHIP_ID.0,
                bytes::Bytes::from(scan_msg.encode_to_vec().unwrap()),
            )
            .await;
        while rx.try_recv().is_ok() {}

        let bssid = MacAddr::new(AP_TEST_BSSID);
        let beacon = MacHeader3Addr::new(
            FrameControl::new(u16::from(management_subtype::BEACON) << FC_SUBTYPE_SHIFT),
            0,
            MacAddr::BROADCAST,
            bssid,
            bssid,
            SequenceControl::new(0),
        );
        let downlink = ApDownlinkFrame::new(
            bytes::Bytes::copy_from_slice(beacon.as_bytes()),
            Some(AP_TEST_FREQ_MHZ),
        );
        let mut ctx = NoopContext;
        actor
            .on_typed_stream(AP_SUBSCRIPTION_ID, WifiTypedStream::ApDownlink(downlink), &mut ctx)
            .await;

        let delivered = rx.try_recv().unwrap();
        let hwsim = HwsimMsg::decode_full(&delivered).unwrap();
        assert_eq!(HwsimAttrSet::parse(&hwsim.attributes).unwrap().freq, Some(AP_TEST_FREQ_MHZ));
    }

    #[tokio::test]
    async fn test_pipelined_reset_before_assoc_promotes_hwsim_alias() {
        use std::time::Duration;

        use ap_actor::ApConfig;
        use netsim_packets::AssociationResponseFixedFields;
        use zerocopy::FromBytes;

        let bssid = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let sta_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x22]);
        let old_hw_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x21]);
        let hw_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x23]);
        let reassoc_body = [&ASSOC_REQ_BODY[..], &bssid.bytes[..]].concat();

        let cases = [
            (
                "deauth_then_assoc",
                management_subtype::DEAUTHENTICATION,
                &DEAUTH_REASON_STA_LEAVING[..],
                management_subtype::ASSOCIATION_REQUEST,
                &ASSOC_REQ_BODY[..],
                management_subtype::ASSOCIATION_RESPONSE,
            ),
            (
                "disassoc_then_assoc",
                management_subtype::DISASSOCIATION,
                &DISASSOC_REASON_STA_LEAVING[..],
                management_subtype::ASSOCIATION_REQUEST,
                &ASSOC_REQ_BODY[..],
                management_subtype::ASSOCIATION_RESPONSE,
            ),
            (
                "auth_seq1_then_assoc",
                management_subtype::AUTHENTICATION,
                &OPEN_AUTH_SEQ1_BODY[..],
                management_subtype::ASSOCIATION_REQUEST,
                &ASSOC_REQ_BODY[..],
                management_subtype::ASSOCIATION_RESPONSE,
            ),
            (
                "deauth_then_reassoc",
                management_subtype::DEAUTHENTICATION,
                &DEAUTH_REASON_STA_LEAVING[..],
                management_subtype::REASSOCIATION_REQUEST,
                &reassoc_body[..],
                management_subtype::REASSOCIATION_RESPONSE,
            ),
        ];

        for (label, reset_stype, reset_body, assoc_stype, assoc_body, resp_stype) in cases {
            let shared_keys = Arc::new(SharedKeyStore::new());
            let (ap_runner, ap_client) = ap_actor::new();
            let ap_handle = tokio::spawn(ap_runner.run(ApActor::new(Arc::clone(&shared_keys))));
            ap_client.create_ap(Some(1), ApConfig { bssid, ..ApConfig::default() }).await.unwrap();
            shared_keys.associate_station_for_bssid(sta_mac, bssid);
            shared_keys.set_hwsim_alias(old_hw_mac, sta_mac, bssid);

            let (_dev_runner, dev_base) = ResourceActor::<device_actor::DeviceActor>::new(1);
            let mut wifi_actor = WifiActor::new(
                None,
                None,
                device_actor::DeviceClient::new(Box::new(dev_base)),
                None,
                Arc::clone(&shared_keys),
                Arc::new(MockClock::new()),
                false,
            );
            let (ap_uplink_tx, ap_uplink_rx) = create_channel_stream();
            wifi_actor.medium.add(1);
            wifi_actor.to_ap = Some(ap_uplink_tx);

            // Queue both frames before registering the uplink stream with
            // ApActor so the reset frame cannot drain before Assoc/Reassoc.
            let reset_pkt = build_mgmt_hwsim(reset_stype, sta_mac, hw_mac, bssid, reset_body);
            let assoc_pkt = build_mgmt_hwsim(assoc_stype, sta_mac, hw_mac, bssid, assoc_body);
            wifi_actor.process_guest_packet(1, reset_pkt).await;
            wifi_actor.process_guest_packet(1, assoc_pkt).await;

            let (ap_downlink_tx, mut ap_downlink_rx) = tokio::sync::mpsc::unbounded_channel();
            ap_client
                .register(
                    Box::pin(ap_uplink_rx),
                    ap_downlink_tx,
                    Arc::clone(&shared_keys),
                    Duration::from_secs(10),
                )
                .await
                .unwrap();

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let downlink = tokio::time::timeout_at(deadline, ap_downlink_rx.recv())
                    .await
                    .expect("timed out waiting for assoc response")
                    .expect("ap downlink closed");
                let frame = Ieee80211::decode(&downlink.frame).unwrap();
                if frame.is_mgmt() && frame.stype() == resp_stype && frame.get_addr1() == sta_mac {
                    let body = downlink.frame.get(MGMT_HEADER_LEN..).unwrap();
                    let (fixed, _) =
                        AssociationResponseFixedFields::read_from_prefix(body).unwrap();
                    assert_eq!(fixed.status.get(), ASSOC_STATUS_SUCCESS, "{label}");
                    break;
                }
            }

            assert_eq!(shared_keys.resolve_hwsim_alias(&old_hw_mac), None, "{label}");
            assert_eq!(shared_keys.resolve_hwsim_alias(&hw_mac), Some(sta_mac), "{label}");
            assert_eq!(shared_keys.get_station_bssid(&hw_mac), Some(bssid), "{label}");

            ap_handle.abort();
            let _ = ap_handle.await;
        }
    }
}
