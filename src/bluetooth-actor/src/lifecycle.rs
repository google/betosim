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

use actor_framework::{ActorLifecycle, ActorService, DynContext};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{error, info, instrument::WithSubscriber, warn};

use crate::{BluetoothEvent, bluetooth_actor::BluetoothActor};

const ROOTCANAL_TICK_INTERVAL: Duration = Duration::from_millis(10);
const INTERNAL_EVENT_STREAM_ID: usize = 0;
// Bound shutdown drain below NetsimDaemon's 5s ACTOR_TEARDOWN_TIMEOUT.
const MAC_PERSIST_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

impl ActorLifecycle for BluetoothActor {
    async fn on_start(&mut self, runtime: &mut DynContext<Self>) {
        runtime.set_interval(ROOTCANAL_TICK_INTERVAL);

        // Register internal event stream
        let rx = self.event_rx.lock().take();
        if let Some(rx) = rx {
            runtime.add_typed_stream(
                INTERNAL_EVENT_STREAM_ID,
                Box::pin(UnboundedReceiverStream::new(rx)),
            );
        }

        if let Some(mut persist_rx) = self.mac_persist_rx.take() {
            self.mac_persist_task = Some(tokio::spawn(
                async move {
                    while let Some((avd_dir, address)) = persist_rx.recv().await {
                        let _ =
                            common::util::bluetooth_mac::persist_netsim_mac(avd_dir, address).await;
                    }
                }
                .with_current_subscriber(),
            ));
        }
    }

    async fn on_shutdown(&mut self) {
        self.mac_persist_tx.take();
        let Some(handle) = self.mac_persist_task.as_mut() else { return };
        match tokio::time::timeout(MAC_PERSIST_SHUTDOWN_TIMEOUT, handle).await {
            Ok(Ok(())) => self.mac_persist_task = None,
            Ok(Err(error)) => {
                self.mac_persist_task = None;
                warn!(
                    %error,
                    code = crate::err::Code::MacPersistFailed as u32,
                    "Background Bluetooth MAC persistence worker failed on shutdown"
                );
            }
            Err(_) => {
                if let Some(handle) = self.mac_persist_task.take() {
                    handle.abort();
                }
                warn!(
                    code = crate::err::Code::MacPersistFailed as u32,
                    "Timed out draining background Bluetooth MAC persistence writes on shutdown"
                );
            }
        }
    }

    async fn on_tick(&mut self, _runtime: &mut DynContext<Self>) {
        self.rootcanal.tick();
    }

    async fn on_stream(
        &mut self,
        id: netsim_model::ChipId,
        message: bytes::Bytes,
        _ctx: &mut DynContext<Self>,
    ) {
        if let Err(error) = self.rootcanal.receive_hci(id.0, message) {
            error!(
                %error,
                code = crate::err::Code::ReceiveHciError as u32,
                "Receive HCI error for chip {id}"
            );
        }
    }

    async fn on_stream_closed(&mut self, id: netsim_model::ChipId, ctx: &mut DynContext<Self>) {
        info!("Stream closed for chip {id}");
        // If the stream closes, we should also ensure the sink task is aborted.
        ctx.abort(id);
        if !self.chips.read().contains_key(&id) {
            return;
        }
        if let Err(error) = self.handle_delete(id, ctx).await {
            error!(
                %error,
                code = crate::err::Code::StreamClosedChipDeleteFailed as u32,
                "Failed to delete chip {id} after stream closed"
            );
        }
    }

    async fn on_task_closed(&mut self, id: netsim_model::ChipId, ctx: &mut DynContext<Self>) {
        info!("Sink task closed for chip {id}");
        // If the sink task closes, we should also ensure the stream is removed.
        ctx.remove_stream(id);
        if !self.chips.read().contains_key(&id) {
            return;
        }
        if let Err(error) = self.handle_delete(id, ctx).await {
            error!(
                %error,
                code = crate::err::Code::SinkClosedChipDeleteFailed as u32,
                "Failed to delete chip {id} after sink task closed"
            );
        }
    }

    async fn on_typed_stream(
        &mut self,
        _id: usize,
        item: Self::TypedStream,
        _ctx: &mut DynContext<Self>,
    ) {
        match item {
            BluetoothEvent::DeliverPacket { receiver_id, packet, phy, rssi } => {
                self.rootcanal.deliver_packet(receiver_id.0, &packet, phy, rssi);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use actor_framework::ResourceClient;
    use bytes::Bytes;
    use common::util::netsim_logger::isolated_error_stats;
    use device_actor::client::DeviceClient;
    use netsim_model::{Chip, ChipId};
    use tokio::sync::mpsc;

    use super::*;
    use crate::{err::Code, utils::NoopContext};

    const HCI_RESET_CMD: [u8; 4] = [0x01, 0x03, 0x0c, 0x00];

    fn given_actor_with_unbacked_chip(id: ChipId) -> BluetoothActor {
        let (device_tx, _device_rx) = mpsc::channel(1);
        let device_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        let actor = BluetoothActor::new(device_client, false);
        let mut chip = Chip::new_test_ble("unbacked-chip");
        chip.id = id.0;
        actor.chips.write().insert(id, chip);
        actor
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_on_stream_unknown_controller_records_receive_hci_error_stat() {
        let (table, _guard) = isolated_error_stats();
        let id = ChipId(1);
        let mut actor = given_actor_with_unbacked_chip(id);
        let mut ctx = NoopContext;

        ActorLifecycle::on_stream(&mut actor, id, Bytes::from_static(&HCI_RESET_CMD), &mut ctx)
            .await;

        assert_eq!(table.snapshot(), vec![(Code::ReceiveHciError as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_on_stream_closed_delete_failed_records_error_stat() {
        let (table, _guard) = isolated_error_stats();
        let id = ChipId(1);
        let mut actor = given_actor_with_unbacked_chip(id);
        let mut ctx = NoopContext;

        ActorLifecycle::on_stream_closed(&mut actor, id, &mut ctx).await;

        assert_eq!(table.snapshot(), vec![(Code::StreamClosedChipDeleteFailed as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_on_task_closed_delete_failed_records_error_stat() {
        let (table, _guard) = isolated_error_stats();
        let id = ChipId(1);
        let mut actor = given_actor_with_unbacked_chip(id);
        let mut ctx = NoopContext;

        ActorLifecycle::on_task_closed(&mut actor, id, &mut ctx).await;

        assert_eq!(table.snapshot(), vec![(Code::SinkClosedChipDeleteFailed as u32, 1)]);
    }
}
