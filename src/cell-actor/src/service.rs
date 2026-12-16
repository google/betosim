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

use actor_framework::{ActorService, DynContext};
use futures::SinkExt;
use hayes::{ModemError, ModemSink};
use netsim_model::{
    Cell, CellNetworkConfig, Chip, ChipCreate, ChipError, ChipId, ChipKind, ChipUpdate,
    ChipVariant, ChipVariantUpdate, MODEM_STATE_DOWN, MODEM_STATE_IDLE, MODEM_STATE_RINGING,
    ModemAction, PacketSink, Radio,
};
use tracing::{debug, error, info};

use crate::{
    CellAction, CellActionResult,
    cell_actor::{CellActor, ChipState},
    error::CellError,
};

impl CellActor {
    fn lease_to_network_configs(lease: &slirp_actor::SlirpLease) -> Vec<CellNetworkConfig> {
        let mut network_configs = vec![CellNetworkConfig {
            ip_address: std::net::IpAddr::V4(lease.v4.ip_address),
            prefixlen: lease.v4.prefixlen,
            gateway: std::net::IpAddr::V4(lease.v4.gateway),
            dns: std::net::IpAddr::V4(lease.v4.dns),
        }];
        if let Some(v6) = lease.v6 {
            network_configs.push(CellNetworkConfig {
                ip_address: std::net::IpAddr::V6(v6.ip_address),
                prefixlen: v6.prefixlen,
                gateway: std::net::IpAddr::V6(v6.gateway),
                dns: std::net::IpAddr::V6(v6.dns),
            });
        }
        network_configs
    }

    fn get_chip_for_modem(&self, id: u32, enabled: bool) -> Option<Chip> {
        let info = self.controller.get_modem_info(id).ok()?;
        Some(Chip {
            kind: ChipKind::CELLULAR,
            id: info.id,
            name: format!("modem-{}", info.id),
            enabled,
            variant: Some(ChipVariant::Cell(Cell {
                radio: Radio { state: Some(enabled), ..Default::default() },
                state: if !enabled {
                    MODEM_STATE_DOWN.to_string()
                } else if info.ringing {
                    MODEM_STATE_RINGING.to_string()
                } else {
                    MODEM_STATE_IDLE.to_string()
                },
                sim_type: None,
                sim_profile: None,
                phone_number: None,
                timezone_override: None,
                quirks: info.quirks,
                sms_count: info.sms_count,
                rssi: info.rssi,
                ber: info.ber,
                voice_registration: info.voice_registration,
                data_registration: info.data_registration,
                active_calls: info.calls,
                network_configs: info.network_configs,
            })),
            ..Default::default()
        })
    }
}

impl ActorService for CellActor {
    type Id = ChipId;
    type Create = ChipCreate;
    type Update = ChipUpdate;
    type Action = CellAction;
    type ActionResult = CellActionResult;
    type Error = CellError;
    type Entity = Chip;
    type TypedStream = hayes::HostEvent;

    async fn handle_create(
        &mut self,
        id: Option<Self::Id>,
        mut params: Self::Create,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::Id, Self::Error> {
        let chip_id = id.ok_or_else(|| ChipError::InvalidArguments("missing chip id".into()))?;
        let device_id = params.chip.device_id;

        if self.active_chips.contains_key(&chip_id) {
            return Err(CellError::Chip(ChipError::ChipExists(chip_id.0)));
        }

        let (
            sim_type,
            sim_profile,
            phone_number,
            timezone_override,
            quirks,
            mut network_configs,
            radio_state,
        ) = match params.chip.variant.take() {
            Some(ChipVariant::Cell(cell)) => (
                cell.sim_type,
                cell.sim_profile,
                cell.phone_number,
                cell.timezone_override,
                cell.quirks,
                cell.network_configs,
                cell.radio.state,
            ),
            _ => Default::default(),
        };

        let sink = params.packet_sink.take().ok_or(CellError::MissingStreamSink)?;
        let stream = params.packet_stream.take().ok_or(CellError::MissingStreamSink)?;

        let mut slirp_allocated = false;
        if quirks.dynamic_slirp_lease && network_configs.is_empty() {
            match self.slirp_client.allocate_lease(chip_id).await {
                Ok(Some(lease)) => {
                    network_configs.extend(Self::lease_to_network_configs(&lease));
                    slirp_allocated = true;
                }
                Ok(None) => {
                    return Err(CellError::Chip(ChipError::Internal(
                        format!("Slirp static IP pool exhausted for chip {chip_id}").into(),
                    )));
                }
                Err(e) => {
                    return Err(CellError::Chip(ChipError::Internal(
                        format!("Slirp allocate_lease failed for chip {chip_id}: {e}").into(),
                    )));
                }
            }
        }

        // Bridge Async PacketSink to Sync ModemSink
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<bytes::Bytes>();
        let modem_sink = ModemSink::new(move |b| {
            let _ = tx.send(b);
            Ok(())
        });

        let initial_network_configs = network_configs.clone();

        // Register modem before spawning stream/forwarder so invalid options
        // cannot leak tasks (and SLIRP lease rollback stays clean).
        if let Err(e) = self.controller.add_modem_with_options(
            chip_id.0,
            modem_sink,
            hayes::modem_network::ModemOptions {
                sim_type,
                sim_profile,
                phone_number,
                timezone_override,
                quirks,
                network_configs,
            },
        ) {
            if slirp_allocated {
                let _ = self.slirp_client.release_lease(chip_id).await;
            }
            return Err(CellError::ModemError(e));
        }

        let enabled = radio_state.unwrap_or(params.chip.enabled);
        if !enabled {
            self.controller.set_host_radio_enabled(chip_id.0, false)?;
        }

        ctx.spawn(chip_id, Box::pin(forward_packets(chip_id, rx, sink)));

        ctx.add_stream(chip_id, Box::pin(stream));

        self.active_chips
            .insert(chip_id, ChipState { device_id, enabled, initial_network_configs });

        Ok(chip_id)
    }

    async fn handle_delete(
        &mut self,
        id: Self::Id,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), Self::Error> {
        // Remove from local state
        if let Some(state) = self.active_chips.remove(&id) {
            ctx.abort(id);
            ctx.remove_stream(id);
            info!("Deleting chip {}", id);
            let _ = self.slirp_client.release_lease(id).await;
            // Remove from controller
            if let Err(error) = self.controller.remove_modem(id.0) {
                error!(?error, "Failed to remove modem");
            }

            // Notify DeviceClient asynchronously
            let dc = self.device_client.clone();
            let device_id = state.device_id;
            tokio::spawn(async move {
                let _ = dc.notify_chip_removed(device_id, id).await;
            });
        }
        Ok(())
    }

    async fn handle_get(
        &self,
        id: Self::Id,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Option<Self::Entity>, Self::Error> {
        let enabled = self.active_chips.get(&id).is_none_or(|s| s.enabled);
        Ok(self.get_chip_for_modem(id.0, enabled))
    }

    async fn handle_update(
        &mut self,
        id: Self::Id,
        update: Self::Update,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::Entity, Self::Error> {
        let state = self
            .active_chips
            .get_mut(&id)
            .ok_or_else(|| CellError::Chip(ChipError::ChipNotFound(id)))?;

        let mut enabled = update.enabled;
        if let Some(ChipVariantUpdate::Cell(cell_update)) = &update.variant {
            if let Some(configs) = &cell_update.network_configs
                && let Err(error) = self.controller.update_network_configs(id.0, configs.clone())
            {
                error!(?error, "Failed to update network configs for chip {id}");
                return Err(CellError::ModemError(error));
            }
            enabled = cell_update.radio.state.or(enabled);
        }

        if let Some(enabled) = enabled
            && enabled != state.enabled
        {
            self.controller.set_host_radio_enabled(id.0, enabled)?;
            state.enabled = enabled;
        }

        self.handle_get(id, ctx)
            .await?
            .ok_or_else(|| CellError::Chip(netsim_model::ChipError::ChipNotFound(id)))
    }

    async fn handle_action(
        &mut self,
        id: Option<Self::Id>,
        action: Self::Action,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Self::ActionResult, Self::Error> {
        let chip_id = id.ok_or_else(|| {
            CellError::Chip(ChipError::InvalidArguments("missing chip id".into()))
        })?;

        let Some(state) = self.active_chips.get_mut(&chip_id) else {
            return Err(CellError::Chip(ChipError::ChipNotFound(chip_id)));
        };

        action.validate().map_err(CellError::Chip)?;

        let modem_action = match action {
            CellAction::Reset => {
                self.controller
                    .update_network_configs(chip_id.0, state.initial_network_configs.clone())?;
                self.controller.reset_modem(chip_id.0)?;
                state.enabled = true;
                return Ok(CellActionResult::Success);
            }
            CellAction::IncomingCall { number } => {
                ModemAction::IncomingCall { target_id: chip_id, number }
            }
            CellAction::UpdateCall => ModemAction::UpdatePhysicalChannelConfigs { id: chip_id },
            CellAction::EndCall => ModemAction::RemoteHangup { id: chip_id },
            CellAction::ReceiveSms { sender, text } => {
                ModemAction::IncomingSms { id: chip_id, sender, text }
            }
            CellAction::ReceivePdu { pdu } => ModemAction::IncomingPdu { id: chip_id, pdu },
            CellAction::InjectCellBroadcast { serial_number, message_id, dcs, text } => {
                ModemAction::InjectCellBroadcast {
                    id: chip_id,
                    serial_number,
                    message_id,
                    dcs,
                    text,
                }
            }
            CellAction::SetSignalStrength { rssi, ber } => {
                let rssi_u8 = u8::try_from(rssi).map_err(|e| {
                    CellError::Chip(ChipError::InvalidArguments(
                        format!("rssi out of range ({rssi}): {e}").into(),
                    ))
                })?;
                let ber_u8 = u8::try_from(ber).map_err(|e| {
                    CellError::Chip(ChipError::InvalidArguments(
                        format!("ber out of range ({ber}): {e}").into(),
                    ))
                })?;
                ModemAction::SetSignalStrength { id: chip_id, rssi: rssi_u8, ber: ber_u8 }
            }
            CellAction::SetVoiceRegistration { status } => {
                ModemAction::SetVoiceRegistration { id: chip_id, status }
            }
            CellAction::SetDataRegistration { status } => {
                ModemAction::SetDataRegistration { id: chip_id, status }
            }
            CellAction::RemoteAnswer => ModemAction::RemoteAnswer { id: chip_id },
            CellAction::RemoteHold { on_hold } => ModemAction::RemoteHold { id: chip_id, on_hold },
            CellAction::SetSimStatus { present } => {
                ModemAction::SetSimStatus { id: chip_id, present }
            }
            CellAction::SetNetworkTechnology { tech } => {
                ModemAction::SetNetworkTechnology { id: chip_id, tech }
            }
            CellAction::SetOperator { operator } => {
                ModemAction::SetOperator { id: chip_id, operator }
            }
            CellAction::SetPhoneNumber { number } => {
                ModemAction::SetPhoneNumber { id: chip_id, number }
            }
            CellAction::SetNetworkTimezone { timezone } => {
                ModemAction::SetNetworkTimezone { id: chip_id, timezone }
            }
        };

        self.controller.perform_action(modem_action).map_err(|error| match error {
            ModemError::InvalidConfig(msg) => {
                CellError::Chip(ChipError::InvalidArguments(msg.into()))
            }
            other => CellError::ModemError(other),
        })?;

        Ok(CellActionResult::Success)
    }

    async fn handle_list(
        &mut self,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Vec<Self::Entity>, Self::Error> {
        Ok(self
            .active_chips
            .iter()
            .filter_map(|(id, state)| self.get_chip_for_modem(id.0, state.enabled))
            .collect())
    }
}

async fn forward_packets(
    chip_id: ChipId,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
    mut sink: PacketSink,
) -> ChipId {
    while let Some(packet) = rx.recv().await {
        debug!(
            "CellActor forwarder: raw packet for chip {}: {:?}",
            chip_id,
            std::str::from_utf8(&packet)
        );
        if let Err(error) = sink.send(packet).await {
            error!(%error, "PacketSink send error");
            // Exit on first send error: SinkMapErr panics if a later send returns a second error.
            break;
        }
    }
    chip_id
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, time::Duration};

    use actor_framework::{BoxStream, BoxTypedStream, Context, TimerCallback, TimerKey};
    use bytes::Bytes;
    use futures::future::BoxFuture;

    use super::*;

    struct TestContext {
        spawned: Option<BoxFuture<'static, ChipId>>,
    }

    impl Context<CellActor> for TestContext {
        fn set_interval(&mut self, _duration: Duration) {}

        fn add_stream(&mut self, _id: ChipId, _stream: BoxStream) {}

        fn remove_stream(&mut self, _id: ChipId) {}

        fn add_typed_stream(&mut self, _id: usize, _stream: BoxTypedStream<hayes::HostEvent>) {}

        fn remove_typed_stream(&mut self, _id: usize) {}

        fn spawn(&mut self, _id: ChipId, task: BoxFuture<'static, ChipId>) {
            self.spawned = Some(task);
        }

        fn abort(&mut self, _id: ChipId) {}

        fn shutdown(&mut self) {}

        fn run_later(&mut self, _duration: Duration, _f: TimerCallback<CellActor>) -> TimerKey {
            unreachable!("timer not used in test")
        }

        fn cancel_timer(&mut self, _key: TimerKey) {}
    }

    fn test_chip_create(
        id: ChipId,
        sink: PacketSink,
    ) -> (ChipCreate, futures::channel::mpsc::Sender<Bytes>) {
        let (stream_tx, stream_rx) = futures::channel::mpsc::channel::<Bytes>(8);
        let params = ChipCreate {
            packet_stream: Some(Box::new(stream_rx)),
            packet_sink: Some(sink),
            chip: Chip {
                kind: ChipKind::CELLULAR,
                id: id.0,
                name: format!("cell-{}", id.0),
                enabled: true,
                ..Default::default()
            },
            device_name: None,
            avd_mac: None,
        };
        (params, stream_tx)
    }

    #[tokio::test]
    async fn test_forward_packets_broken_pipe_map_err_exits_on_first_error() {
        let chip_id = ChipId(42);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Bytes::from_static(b"OK\r\n")).expect("queue packet 1");
        tx.send(Bytes::from_static(b"RING\r\n")).expect("queue packet 2");

        let returned = tokio::time::timeout(
            Duration::from_secs(5),
            forward_packets(chip_id, rx, netsim_testing::mock_broken_sink()),
        )
        .await
        .expect("forward_packets should exit on first send error without hanging");

        assert_eq!(returned, chip_id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_modem_sink_send_after_forwarder_exit_emits_no_sink_error() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let chip_id = ChipId(1);
            let (_, device_client) = device_actor::new();
            let (_, slirp_client) = slirp_actor::new();
            let (event_tx, mut event_rx) =
                tokio::sync::mpsc::unbounded_channel::<hayes::HostEvent>();
            let controller = Box::new(hayes::ModemNetworkSimulator::new(event_tx));
            let mut actor = CellActor {
                device_client,
                slirp_client,
                controller,
                active_chips: HashMap::new(),
                event_receiver: None,
            };
            let mut ctx = TestContext { spawned: None };

            let (bad_sink_params, _bad_stream_tx) =
                test_chip_create(chip_id, netsim_testing::mock_broken_sink());
            actor
                .handle_create(Some(chip_id), bad_sink_params, &mut ctx)
                .await
                .expect("create chip with broken sink");

            actor.controller.send_data(chip_id.0, b"AT\r").expect("send first AT command");
            let forwarder = ctx.spawned.take().expect("forward_packets task spawned");
            forwarder.await;

            actor
                .controller
                .send_data(chip_id.0, b"AT\r")
                .expect("send AT command after forwarder exit");

            while let Ok(ev) = event_rx.try_recv() {
                assert!(
                    !matches!(ev, hayes::HostEvent::SinkError(_)),
                    "unexpected HostEvent::SinkError after forwarder exit"
                );
            }
        })
        .await
        .expect("test should not time out");
    }
}
