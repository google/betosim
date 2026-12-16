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

use std::time::Duration;

use actor_framework::DynContext;
use netsim_model::ChipId;
use netsim_packets::Ieee80211;
use slirp_actor::SlirpClient;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};
use wifi::{DownlinkEthernetOutcome, ETHERNET_HEADER_LEN};

use crate::{
    WifiMedium,
    gateway::GatewayTrait,
    lifecycle::SLIRP_ID,
    wifi_actor::{SlirpPendingRequest, WifiActor},
};

/// Gateway implementation for User-Mode Networking (Slirp).
///
/// This is the *default* gateway when no TAP interface is configured.
/// It routes traffic to the `SlirpActor`, which wraps `libslirp` to provide
/// network connectivity without requiring special privileges or kernel
/// interfaces.
#[derive(Debug)]
pub struct SlirpGateway {
    sender: UnboundedSender<bytes::Bytes>,
    pending_channels: Option<SlirpPendingRequest>,
    client: Option<SlirpClient>,
}

impl SlirpGateway {
    pub fn new(client: Option<SlirpClient>) -> Self {
        let (uplink_tx, uplink_rx) = tokio::sync::mpsc::unbounded_channel();
        let (downlink_tx, downlink_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            sender: uplink_tx,
            pending_channels: Some((uplink_rx, downlink_tx, downlink_rx)),
            client,
        }
    }
}

#[async_trait::async_trait]
impl GatewayTrait for SlirpGateway {
    async fn send_80211(
        &self,
        _chip_id: ChipId,
        ieee80211: &Ieee80211,
    ) -> Result<usize, crate::error::WifiError> {
        let Some(eth) = wifi::ieee80211_to_ethernet(ieee80211)? else {
            return Ok(0);
        };
        let payload_len = eth.len().saturating_sub(ETHERNET_HEADER_LEN);
        self.sender
            .send(bytes::Bytes::from(eth))
            .map(|()| payload_len)
            .map_err(|e| crate::error::WifiError::transmission(format!("Slirp send failed: {e}")))
    }

    fn should_handle(&self, chip_id: ChipId) -> bool {
        chip_id == crate::lifecycle::SLIRP_ID
    }

    fn handle_incoming(
        &self,
        _chip_id: ChipId,
        packet: bytes::Bytes,
        medium: &mut WifiMedium,
        now: Duration,
    ) {
        debug!("SLIRP_PKT: len {}", packet.len());
        if medium.handle_downlink_ethernet(&packet, now) == DownlinkEthernetOutcome::PacketTooShort
        {
            warn!(
                code = crate::err::Code::SlirpPktTooShort as u32,
                "SLIRP_PKT: packet too short ({} bytes)",
                packet.len()
            );
        }
    }

    async fn on_start(&mut self, ctx: &mut DynContext<WifiActor>) {
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let Some((uplink_rx, downlink_tx, downlink_rx)) = self.pending_channels.take() else {
            return;
        };
        debug!("Registering Slirp channels in on_start");
        // Register with SlirpActor
        let stream = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(uplink_rx));
        let sink: netsim_model::PacketSink =
            Box::pin(futures::sink::unfold(downlink_tx, |tx, bytes| async move {
                let _ = tx.send(bytes);
                Ok(tx)
            }));

        if let Err(error) = client.register(SLIRP_ID.0, stream, sink, None, false).await {
            warn!(
                code = crate::err::Code::SlirpRegisterFailed as u32,
                %error,
                "Failed to register with SlirpActor"
            );
        }

        // Add downlink stream to context
        ctx.add_stream(
            SLIRP_ID,
            Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(downlink_rx)),
        );
    }

    async fn on_chip_create(&mut self, _chip_id: ChipId, _ctx: &mut DynContext<WifiActor>) {
        // No-op for Slirp
    }

    async fn on_chip_remove(&mut self, _chip_id: ChipId, _ctx: &mut DynContext<WifiActor>) {}

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ap_actor::SharedKeyStore;
    use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
    use tracing_subscriber::layer::SubscriberExt;
    use wifi::{DebugArgs, Medium, WifiStats};

    use super::*;
    use crate::SharedKeyStoreAdapter;

    #[test]
    fn test_handle_incoming_packet_too_short_records_error_stat() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));

        let key_store = Arc::new(SharedKeyStore::new());
        let wifi_stats = WifiStats::new();
        let debug = Arc::new(DebugArgs::default());
        let mut medium =
            Medium::new(SharedKeyStoreAdapter(Arc::clone(&key_store)), wifi_stats, debug);
        let gateway = SlirpGateway::new(None);

        tracing::subscriber::with_default(subscriber, || {
            gateway.handle_incoming(
                SLIRP_ID,
                bytes::Bytes::from_static(&[0x01, 0x02, 0x03]),
                &mut medium,
                Duration::ZERO,
            );
        });

        assert_eq!(table.snapshot(), vec![(crate::err::Code::SlirpPktTooShort as u32, 1)]);
    }

    #[tokio::test]
    async fn test_on_start_register_failed_records_error_stat() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));

        let (slirp_runner, slirp_client) = slirp_actor::new();
        drop(slirp_runner);

        let mut gateway = SlirpGateway::new(Some(slirp_client));
        let mut ctx = crate::test_support::NoopContext;

        tracing::instrument::WithSubscriber::with_subscriber(
            gateway.on_start(&mut ctx),
            subscriber,
        )
        .await;

        assert_eq!(table.snapshot(), vec![(crate::err::Code::SlirpRegisterFailed as u32, 1)]);
    }
}
