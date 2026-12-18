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
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use actor_framework::{ActorService, DynContext};
use bytes::Bytes;
use futures::{FutureExt, SinkExt};
use netsim_model::{
    Chip, ChipCreate, ChipError, ChipId, ChipUpdate, ChipVariant, PacketSink, UwbMode,
};
use pdl_runtime::Packet;
use pica::{Handle, MacAddress, packets::uci};
use tokio::{sync::mpsc, time::Instant as TokioInstant};
use tracing::{instrument::WithSubscriber, warn};

use crate::{
    UwbAction, UwbActionResult,
    error::UwbError,
    uwb_actor::{MAX_UNICAST_SHORT_MAC, UwbActor, UwbChipState},
};

const BROADCAST_SHORT_MAC: u16 = u16::MAX;

fn current_instant() -> Instant {
    TokioInstant::now().into_std()
}

async fn run_packet_sink(
    chip_id: ChipId,
    mut sink: PacketSink,
    mut sink_rx: mpsc::UnboundedReceiver<Bytes>,
    device_client: device_actor::DeviceClient,
) -> ChipId {
    while let Some(packet) = sink_rx.recv().await {
        if let Err(error) = sink.send(packet).await {
            if device_client.should_record_sink_error(&error) {
                warn!(
                    %error,
                    code = crate::err::Code::PacketSinkSendFailed as u32,
                    %chip_id,
                    "Failed to send packet to UWB guest sink"
                );
            }
            return chip_id;
        }
    }
    let _ = sink.close().await;
    chip_id
}

impl UwbActor {
    fn allocate_anchor_mac(&mut self) -> Result<(Handle, MacAddress), ChipError> {
        for _ in 0..=MAX_UNICAST_SHORT_MAC {
            let candidate = self.next_anchor_mac;
            self.next_anchor_mac = candidate.checked_sub(1).unwrap_or(MAX_UNICAST_SHORT_MAC);
            let mac = MacAddress::Short(candidate.to_be_bytes());
            if let Ok(handle) = self.pica.create_anchor(mac) {
                return Ok((handle, mac));
            }
        }
        Err(ChipError::InvalidArguments("No available UWB short MAC addresses".into()))
    }

    fn create_anchor(&mut self, address: &str) -> Result<(Handle, MacAddress), UwbError> {
        if address.is_empty() {
            return Ok(self.allocate_anchor_mac()?);
        }
        let mac = match MacAddress::try_from(address.to_owned()) {
            Ok(mac @ MacAddress::Short(bytes)) => {
                if bytes == BROADCAST_SHORT_MAC.to_be_bytes() {
                    return Err(ChipError::InvalidArguments(
                        "Broadcast address 0xFFFF cannot be used as anchor MAC".into(),
                    )
                    .into());
                }
                mac
            }
            _ => {
                return Err(ChipError::InvalidArguments(
                    format!("Invalid UWB short anchor address '{address}'").into(),
                )
                .into());
            }
        };

        let handle = self.pica.create_anchor(mac).map_err(|_err| {
            ChipError::InvalidArguments(format!("MAC address '{address}' is already in use").into())
        })?;
        Ok((handle, mac))
    }

    pub(crate) fn inject_uci(&mut self, handle: Handle, packet: &[u8], ctx: &mut DynContext<Self>) {
        self.pica.handle_packet(handle, packet, current_instant());
        self.drain_packets();
        self.reschedule_tick(ctx);
    }

    fn inject_uci_packet(
        &mut self,
        handle: Handle,
        packet: impl Packet,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), UwbError> {
        let bytes = packet.encode_to_vec().map_err(|error| {
            UwbError::Internal(Box::from(format!("failed to encode UCI packet: {error}")))
        })?;
        self.inject_uci(handle, &bytes, ctx);
        Ok(())
    }

    fn on_ranging_tick(&mut self, ctx: &mut DynContext<Self>) {
        self.ranging_timer = None;
        self.pica.tick(current_instant());
        self.drain_packets();
        self.reschedule_tick(ctx);
    }

    fn reschedule_tick(&mut self, ctx: &mut DynContext<Self>) {
        if let Some(key) = self.ranging_timer.take() {
            ctx.cancel_timer(key);
        }
        if let Some(deadline) = self.pica.next_deadline() {
            let delay = deadline.saturating_duration_since(current_instant());
            self.ranging_timer =
                Some(ctx.run_later(delay, Box::new(|actor, ctx| actor.on_ranging_tick(ctx))));
        }
    }

    fn drain_packets(&mut self) {
        let chip_states = self.chip_states.read();
        for (handle, packet) in self.pica.drain_packets() {
            if let Some(state) = chip_states.get(&handle) {
                state.rx_count.fetch_add(1, Ordering::Relaxed);
                if let Some(count) = count_p2p_ranging_measurements(&packet)
                    && count > 0
                {
                    // A single ranging cycle involves multiple packets transmitted and
                    // received. Incrementing both TX and RX by the same cycle count is
                    // an approximation of P2P activity.
                    state.p2p_tx_count.fetch_add(count, Ordering::Relaxed);
                    state.p2p_rx_count.fetch_add(count, Ordering::Relaxed);
                }
                parse_and_count_uci_data_receive(&packet, &self.uwb_stats);
                if let Some(tx) = &state.packet_tx {
                    let _ = tx.send(Bytes::from(packet));
                }
            }
        }
    }

    #[cfg(any(test, feature = "testing"))]
    fn check_not_anchor(&self, handle: Handle) -> Result<(), UwbError> {
        if self.chip_states.read().get(&handle).is_some_and(UwbChipState::is_anchor) {
            return Err(ChipError::Unsupported.into());
        }
        Ok(())
    }
}

impl ActorService for UwbActor {
    type Id = ChipId;
    type Create = ChipCreate;
    type Update = ChipUpdate;
    type Action = UwbAction;
    type ActionResult = UwbActionResult;
    type Error = UwbError;
    type Entity = Chip;
    type TypedStream = ();

    async fn handle_create(
        &mut self,
        id: Option<Self::Id>,
        params: Self::Create,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::Id, Self::Error> {
        let chip_id = id.ok_or(ChipError::InvalidArguments(Box::from("missing chip id")))?;
        if self.chip_to_handle.contains_key(&chip_id) {
            return Err(ChipError::ChipExists(chip_id.0).into());
        }

        let ChipCreate { mut chip, packet_stream, packet_sink, .. } = params;
        chip.id = chip_id.0;

        let Some(ChipVariant::Uwb(ref mut uwb)) = chip.variant else {
            return Err(ChipError::InvalidArguments("Missing UWB chip variant".into()).into());
        };

        let (handle, packet_tx) = match uwb.mode {
            UwbMode::Anchor => {
                if packet_stream.is_some() || packet_sink.is_some() {
                    return Err(ChipError::InvalidArguments(
                        "Anchors cannot have packet stream or sink".into(),
                    )
                    .into());
                }
                let (handle, mac) = self.create_anchor(&uwb.address)?;
                uwb.address = mac.to_string();
                (handle, None)
            }
            UwbMode::Device => {
                let stream = packet_stream.ok_or(UwbError::PacketStreamMissing)?;
                let sink = packet_sink.ok_or(UwbError::PacketSinkMissing)?;
                let handle = self.pica.add_device();
                let (sink_tx, sink_rx) = mpsc::unbounded_channel::<Bytes>();

                ctx.add_stream(chip_id, Box::pin(stream));
                ctx.spawn(
                    chip_id,
                    run_packet_sink(chip_id, sink, sink_rx, self.device_client.clone())
                        .with_current_subscriber()
                        .boxed(),
                );

                (handle, Some(sink_tx))
            }
        };

        self.chip_states.write().insert(
            handle,
            UwbChipState {
                chip: chip.clone(),
                tx_count: AtomicU64::new(0),
                rx_count: AtomicU64::new(0),
                p2p_tx_count: AtomicU64::new(0),
                p2p_rx_count: AtomicU64::new(0),
                packet_tx,
            },
        );
        self.initial_chips.insert(chip_id, chip);
        self.chip_to_handle.insert(chip_id, handle);

        self.drain_packets();
        self.reschedule_tick(ctx);

        Ok(chip_id)
    }

    async fn handle_get(
        &self,
        id: Self::Id,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Option<Self::Entity>, Self::Error> {
        let handle = self.chip_to_handle.get(&id).ok_or(ChipError::ChipNotFound(id))?;
        Ok(self.chip_states.read().get(handle).map(|state| state.chip.clone()))
    }

    async fn handle_update(
        &mut self,
        id: Self::Id,
        update: Self::Update,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Self::Entity, Self::Error> {
        let handle = self.chip_to_handle.get(&id).ok_or(ChipError::ChipNotFound(id))?;
        let mut chips = self.chip_states.write();
        let state = chips.get_mut(handle).ok_or(ChipError::ChipNotFound(id))?;

        update.apply(&mut state.chip);

        Ok(state.chip.clone())
    }

    async fn handle_delete(
        &mut self,
        id: Self::Id,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), Self::Error> {
        let handle = self.chip_to_handle.remove(&id).ok_or(ChipError::ChipNotFound(id))?;
        self.initial_chips.remove(&id);
        let state = self.chip_states.write().remove(&handle).ok_or(ChipError::ChipNotFound(id))?;

        if state.is_anchor() {
            self.pica.destroy_anchor(handle);
        } else {
            self.pica.remove_device(handle);
        }
        ctx.remove_stream(id);
        ctx.abort(id);

        let device_client = self.device_client.clone();
        let device_id = state.chip.device_id;
        tokio::spawn(
            async move {
                if let Err(err) = device_client.notify_chip_removed(device_id, id).await
                    && !device_client.is_expected_teardown_error(&err)
                {
                    warn!(
                        %err,
                        code = crate::err::Code::DeviceNotifyChipRemovedFailed as u32,
                        %device_id,
                        chip_id = %id,
                        "Failed to notify DeviceActor of UWB chip removal"
                    );
                }
            }
            .with_current_subscriber(),
        );

        self.drain_packets();
        self.reschedule_tick(ctx);

        Ok(())
    }

    async fn handle_action(
        &mut self,
        _id: Option<Self::Id>,
        action: Self::Action,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::ActionResult, Self::Error> {
        match action {
            UwbAction::Reset { id } => {
                let &handle = self.chip_to_handle.get(&id).ok_or(ChipError::ChipNotFound(id))?;
                let initial_chip =
                    self.initial_chips.get(&id).ok_or(ChipError::ChipNotFound(id))?;
                let (chip, is_anchor) = {
                    let mut chips = self.chip_states.write();
                    let state = chips.get_mut(&handle).ok_or(ChipError::ChipNotFound(id))?;
                    state.chip = initial_chip.clone();
                    state.tx_count.store(0, Ordering::Relaxed);
                    state.rx_count.store(0, Ordering::Relaxed);
                    state.p2p_tx_count.store(0, Ordering::Relaxed);
                    state.p2p_rx_count.store(0, Ordering::Relaxed);
                    (state.chip.clone(), state.is_anchor())
                };
                if !is_anchor {
                    self.inject_uci_packet(
                        handle,
                        uci::CoreDeviceResetCmd { reset_config: uci::ResetConfig::UwbsReset },
                        ctx,
                    )?;
                }

                Ok(UwbActionResult::Chip(Box::new(chip)))
            }
            UwbAction::GetStatistics => {
                let stats = self
                    .chip_states
                    .read()
                    .values()
                    .map(|state| {
                        let mut radio_stats = netsim_model::NetsimRadioStats::default();
                        radio_stats.id = state.chip.id;
                        radio_stats.name.clone_from(&state.chip.name);
                        radio_stats.kind = netsim_model::RadioKind::Uwb;
                        radio_stats.tx_count = state.tx_count.load(Ordering::Relaxed);
                        radio_stats.rx_count = state.rx_count.load(Ordering::Relaxed);
                        radio_stats.p2p_tx_count = state.p2p_tx_count.load(Ordering::Relaxed);
                        radio_stats.p2p_rx_count = state.p2p_rx_count.load(Ordering::Relaxed);
                        radio_stats
                    })
                    .collect();
                Ok(UwbActionResult::Statistics(stats))
            }
            #[cfg(any(test, feature = "testing"))]
            UwbAction::StartRanging { id, session_id } => {
                let &handle = self.chip_to_handle.get(&id).ok_or(ChipError::ChipNotFound(id))?;
                self.check_not_anchor(handle)?;
                self.inject_uci_packet(handle, uci::SessionStartCmd { session_id }, ctx)?;
                Ok(UwbActionResult::Success)
            }
            #[cfg(any(test, feature = "testing"))]
            UwbAction::StopRanging { id, session_id } => {
                let &handle = self.chip_to_handle.get(&id).ok_or(ChipError::ChipNotFound(id))?;
                self.check_not_anchor(handle)?;
                self.inject_uci_packet(handle, uci::SessionStopCmd { session_id }, ctx)?;
                Ok(UwbActionResult::Success)
            }
            UwbAction::GetGlobalStats => {
                use netsim_proto::protobuf::Message;
                let proto = self.uwb_stats.to_proto();
                let bytes = proto.write_to_bytes().map_err(|e| {
                    UwbError::Internal(Box::from(format!("Failed to serialize UwbStats: {e}")))
                })?;
                Ok(UwbActionResult::GlobalStats(bytes))
            }
        }
    }

    async fn handle_list(
        &mut self,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Vec<Self::Entity>, Self::Error> {
        Ok(self.chip_states.read().values().map(|state| state.chip.clone()).collect())
    }
}

fn count_p2p_ranging_measurements(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < uci::HEADER_SIZE {
        return None;
    }
    use pica::packets::uci::{
        ControlPacket, ControlPacketChild, SessionControlPacketChild, SessionInfoNtfChild,
    };

    let (packet, _) = ControlPacket::decode(bytes).ok()?;
    let ControlPacketChild::SessionControlPacket(ntf) = packet.specialize().ok()? else {
        return None;
    };
    let SessionControlPacketChild::SessionInfoNtf(info) = ntf.specialize().ok()? else {
        return None;
    };

    let count = match info.specialize().ok()? {
        SessionInfoNtfChild::ShortMacTwoWaySessionInfoNtf(m) => {
            m.two_way_ranging_measurements.len()
        }
        SessionInfoNtfChild::ExtendedMacTwoWaySessionInfoNtf(m) => {
            m.two_way_ranging_measurements.len()
        }
        SessionInfoNtfChild::ShortMacOwrAoaSessionInfoNtf(m) => {
            m.owr_aoa_ranging_measurements.len()
        }
        SessionInfoNtfChild::ExtendedMacOwrAoaSessionInfoNtf(m) => {
            m.owr_aoa_ranging_measurements.len()
        }
        SessionInfoNtfChild::ShortMacDlTDoASessionInfoNtf(m) => m.dl_tdoa_measurements.len(),
        SessionInfoNtfChild::ExtendedMacDlTDoASessionInfoNtf(m) => m.dl_tdoa_measurements.len(),
        SessionInfoNtfChild::None => return None,
    };
    u64::try_from(count).ok()
}

fn classify_uci_command(bytes: &[u8]) -> Option<crate::stats::UwbApi> {
    use pica::packets::uci::{
        CommonPacketHeader, ControlPacket, ControlPacketChild, DataPacket, DataPacketChild,
        MessageType, SessionConfigPacketChild, SessionControlPacketChild,
        UpdateMulticastListAction,
    };

    use crate::stats::UwbApi;

    let (header, _) = CommonPacketHeader::decode(bytes).ok()?;
    match header.mt {
        MessageType::Command => {
            let (packet, _) = ControlPacket::decode(bytes).ok()?;
            match packet.specialize().ok()? {
                ControlPacketChild::SessionConfigPacket(cfg_pkt) => {
                    match cfg_pkt.specialize().ok()? {
                        SessionConfigPacketChild::SessionInitCmd(_) => Some(UwbApi::Open),
                        SessionConfigPacketChild::SessionDeinitCmd(_) => Some(UwbApi::Close),
                        SessionConfigPacketChild::SessionSetAppConfigCmd(_) => {
                            Some(UwbApi::Reconfigure)
                        }
                        SessionConfigPacketChild::SessionGetAppConfigCmd(_) => {
                            Some(UwbApi::SessionGetAppConfig)
                        }
                        SessionConfigPacketChild::SessionUpdateControllerMulticastListCmd(cmd) => {
                            match cmd.action {
                                UpdateMulticastListAction::AddControlee
                                | UpdateMulticastListAction::AddControleeWithShortSubSessionKey
                                | UpdateMulticastListAction::AddControleeWithExtendedSubSessionKey => {
                                    Some(UwbApi::AddControlee)
                                }
                                UpdateMulticastListAction::RemoveControlee => {
                                    Some(UwbApi::RemoveControlee)
                                }
                            }
                        }
                        _ => None,
                    }
                }
                ControlPacketChild::SessionControlPacket(ctrl_pkt) => {
                    match ctrl_pkt.specialize().ok()? {
                        SessionControlPacketChild::SessionStartCmd(_) => Some(UwbApi::Start),
                        SessionControlPacketChild::SessionStopCmd(_) => Some(UwbApi::Stop),
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        MessageType::Data => {
            let (packet, _) = DataPacket::decode(bytes).ok()?;
            let DataPacketChild::DataMessageSnd(_) = packet.specialize().ok()? else {
                return None;
            };
            Some(UwbApi::SendData)
        }
        _ => None,
    }
}

pub fn parse_and_count_uci_command(bytes: &[u8], stats: &crate::stats::UwbStats) {
    if let Some(api) = classify_uci_command(bytes) {
        stats.incr(api);
    }
}

fn parse_and_count_uci_data_receive(bytes: &[u8], stats: &crate::stats::UwbStats) {
    use pica::packets::uci::{CommonPacketHeader, DataPacket, DataPacketChild, MessageType};

    let Ok((CommonPacketHeader { mt: MessageType::Data, .. }, _)) =
        CommonPacketHeader::decode(bytes)
    else {
        return;
    };
    if let Ok((packet, _)) = DataPacket::decode(bytes)
        && let Ok(DataPacketChild::DataMessageRcv(_)) = packet.specialize()
    {
        stats.incr(crate::stats::UwbApi::OnDataReceived);
    }
}

#[cfg(test)]
mod tests {
    use pica::packets::uci::{
        ControlPacket, SessionControlPacket, SessionInfoNtf, SessionInitCmd, SessionType,
        ShortAddressTwoWayRangingMeasurement, ShortMacTwoWaySessionInfoNtf, Status,
    };

    use super::*;
    use crate::stats::{UwbApi, UwbStats};

    #[tokio::test]
    async fn test_allocate_anchor_mac_wraps_after_zero() {
        let (_device_actor, device_client) = device_actor::new();
        let mut actor = UwbActor::new(device_client);
        actor.next_anchor_mac = 0;
        assert_eq!(actor.allocate_anchor_mac().unwrap().1, MacAddress::Short([0x00, 0x00]));
        assert_eq!(actor.allocate_anchor_mac().unwrap().1, MacAddress::Short([0xFF, 0xFE]));
    }

    #[test]
    fn test_parsing_empty() {
        assert_eq!(count_p2p_ranging_measurements(&[]), None);
        assert_eq!(count_p2p_ranging_measurements(&[1, 2]), None);
        assert_eq!(count_p2p_ranging_measurements(&[1, 2, 3]), None);
        assert_eq!(count_p2p_ranging_measurements(&[0; 10]), None);
    }

    #[test]
    fn test_parsing_valid_packet() {
        let ntf = ShortMacTwoWaySessionInfoNtf {
            sequence_number: 0,
            session_token: 0,
            rcr_indicator: 0,
            current_ranging_interval: 0,
            two_way_ranging_measurements: vec![
                ShortAddressTwoWayRangingMeasurement {
                    mac_address: 0,
                    status: Status::Ok,
                    nlos: 0,
                    distance: 0,
                    aoa_azimuth: 0,
                    aoa_azimuth_fom: 0,
                    aoa_elevation: 0,
                    aoa_elevation_fom: 0,
                    aoa_destination_azimuth: 0,
                    aoa_destination_azimuth_fom: 0,
                    aoa_destination_elevation: 0,
                    aoa_destination_elevation_fom: 0,
                    slot_index: 0,
                    rssi: 0,
                },
                ShortAddressTwoWayRangingMeasurement {
                    mac_address: 1,
                    status: Status::Ok,
                    nlos: 0,
                    distance: 10,
                    aoa_azimuth: 0,
                    aoa_azimuth_fom: 0,
                    aoa_elevation: 0,
                    aoa_elevation_fom: 0,
                    aoa_destination_azimuth: 0,
                    aoa_destination_azimuth_fom: 0,
                    aoa_destination_elevation: 0,
                    aoa_destination_elevation_fom: 0,
                    slot_index: 1,
                    rssi: 0,
                },
            ],
            vendor_data: vec![],
        };

        let parent: SessionInfoNtf = ntf.try_into().unwrap();
        let root: SessionControlPacket = parent.try_into().unwrap();
        let final_pkt: ControlPacket = root.try_into().unwrap();

        let mut bytes = Vec::new();
        final_pkt.encode(&mut bytes).unwrap();

        assert_eq!(count_p2p_ranging_measurements(&bytes), Some(2));
    }

    #[test]
    fn test_parsing_invalid_packet() {
        // Construct a SessionInitCmd (valid ControlPacket, but not a SessionInfoNtf)
        let cmd = SessionInitCmd { session_id: 1, session_type: SessionType::FiraRangingSession };
        let final_pkt: ControlPacket = cmd.try_into().unwrap();

        let mut bytes = Vec::new();
        final_pkt.encode(&mut bytes).unwrap();

        assert_eq!(count_p2p_ranging_measurements(&bytes), None);
    }

    fn mock_dl_tdoa_measurement() -> uci::DlTdoaRangingMeasurement {
        uci::DlTdoaRangingMeasurement {
            tx_timestamp_40: Some(0),
            rx_timestamp_40: Some(0),
            ..Default::default()
        }
    }

    #[test]
    fn test_parsing_dl_tdoa_short_mac() {
        let ntf = uci::ShortMacDlTDoASessionInfoNtf {
            sequence_number: 0,
            session_token: 0,
            rcr_indicator: 0,
            current_ranging_interval: 0,
            dl_tdoa_measurements: vec![
                uci::ShortAddressDlTdoaRangingMeasurement {
                    mac_address: 0,
                    measurement: mock_dl_tdoa_measurement(),
                },
                uci::ShortAddressDlTdoaRangingMeasurement {
                    mac_address: 1,
                    measurement: mock_dl_tdoa_measurement(),
                },
            ],
        };
        let parent: SessionInfoNtf = ntf.try_into().unwrap();
        let root: SessionControlPacket = parent.try_into().unwrap();
        let final_pkt: ControlPacket = root.try_into().unwrap();

        let mut bytes = Vec::new();
        final_pkt.encode(&mut bytes).unwrap();

        assert_eq!(count_p2p_ranging_measurements(&bytes), Some(2));
    }

    #[test]
    fn test_parsing_dl_tdoa_extended_mac() {
        let ntf = uci::ExtendedMacDlTDoASessionInfoNtf {
            sequence_number: 0,
            session_token: 0,
            rcr_indicator: 0,
            current_ranging_interval: 0,
            dl_tdoa_measurements: vec![
                uci::ExtendedAddressDlTdoaRangingMeasurement {
                    mac_address: 0,
                    measurement: mock_dl_tdoa_measurement(),
                },
                uci::ExtendedAddressDlTdoaRangingMeasurement {
                    mac_address: 1,
                    measurement: mock_dl_tdoa_measurement(),
                },
                uci::ExtendedAddressDlTdoaRangingMeasurement {
                    mac_address: 2,
                    measurement: mock_dl_tdoa_measurement(),
                },
            ],
        };
        let parent: SessionInfoNtf = ntf.try_into().unwrap();
        let root: SessionControlPacket = parent.try_into().unwrap();
        let final_pkt: ControlPacket = root.try_into().unwrap();

        let mut bytes = Vec::new();
        final_pkt.encode(&mut bytes).unwrap();

        assert_eq!(count_p2p_ranging_measurements(&bytes), Some(3));
    }

    #[test]
    fn test_parsing_two_way_extended_and_owr_aoa_measurements() {
        let two_way_ext = uci::ExtendedMacTwoWaySessionInfoNtf {
            sequence_number: 0,
            session_token: 0,
            rcr_indicator: 0,
            current_ranging_interval: 0,
            two_way_ranging_measurements: vec![
                uci::ExtendedAddressTwoWayRangingMeasurement {
                    mac_address: 1,
                    status: Status::Ok,
                    ..Default::default()
                },
                uci::ExtendedAddressTwoWayRangingMeasurement {
                    mac_address: 2,
                    status: Status::Ok,
                    ..Default::default()
                },
            ],
            vendor_data: vec![],
        };
        let owr_short = uci::ShortMacOwrAoaSessionInfoNtf {
            sequence_number: 0,
            session_token: 0,
            rcr_indicator: 0,
            current_ranging_interval: 0,
            owr_aoa_ranging_measurements: vec![uci::ShortAddressOwrAoaRangingMeasurement {
                mac_address: 3,
                status: Status::Ok,
                ..Default::default()
            }],
            vendor_data: vec![],
        };
        let owr_ext = uci::ExtendedMacOwrAoaSessionInfoNtf {
            sequence_number: 0,
            session_token: 0,
            rcr_indicator: 0,
            current_ranging_interval: 0,
            owr_aoa_ranging_measurements: vec![
                uci::ExtendedAddressOwrAoaRangingMeasurement {
                    mac_address: 4,
                    status: Status::Ok,
                    ..Default::default()
                },
                uci::ExtendedAddressOwrAoaRangingMeasurement {
                    mac_address: 5,
                    status: Status::Ok,
                    ..Default::default()
                },
            ],
            vendor_data: vec![],
        };

        for (bytes, expected) in [
            (two_way_ext.encode_to_vec().unwrap(), 2),
            (owr_short.encode_to_vec().unwrap(), 1),
            (owr_ext.encode_to_vec().unwrap(), 2),
        ] {
            assert_eq!(count_p2p_ranging_measurements(&bytes), Some(expected));
        }
    }

    #[test]
    fn test_parse_and_count_uci_data_message_snd() {
        let stats = UwbStats::new();
        parse_and_count_uci_command(&[], &stats);
        assert_eq!(stats.get(UwbApi::SendData), 0);

        let snd_bytes = uci::DataMessageSnd {
            pbf: uci::PacketBoundaryFlag::Complete,
            session_handle: 7,
            destination_address: 0x0001,
            data_sequence_number: 1,
            application_data: vec![0xAA, 0xBB],
        }
        .encode_to_vec()
        .unwrap();
        parse_and_count_uci_command(&snd_bytes, &stats);
        parse_and_count_uci_data_receive(&snd_bytes, &stats);
        assert_eq!(stats.get(UwbApi::SendData), 1);
        assert_eq!(stats.get(UwbApi::OnDataReceived), 0);
    }

    #[test]
    fn test_parse_and_count_uci_data_message_rcv() {
        let stats = UwbStats::new();
        parse_and_count_uci_data_receive(&[], &stats);
        assert_eq!(stats.get(UwbApi::OnDataReceived), 0);

        let rcv_bytes = uci::DataMessageRcv {
            pbf: uci::PacketBoundaryFlag::Complete,
            session_handle: 8,
            status: uci::DataRcvStatusCode::UciStatusSuccess,
            source_address: 0x0002,
            data_sequence_number: 3,
            application_data: vec![0xCC, 0xDD, 0xEE],
        }
        .encode_to_vec()
        .unwrap();
        parse_and_count_uci_command(&rcv_bytes, &stats);
        parse_and_count_uci_data_receive(&rcv_bytes, &stats);
        assert_eq!(stats.get(UwbApi::SendData), 0);
        assert_eq!(stats.get(UwbApi::OnDataReceived), 1);
    }

    #[derive(Default)]
    struct RecordingContext {
        streams: std::collections::HashSet<ChipId>,
        tasks: std::collections::HashMap<ChipId, tokio::task::AbortHandle>,
    }

    impl actor_framework::Context<UwbActor> for RecordingContext {
        fn set_interval(&mut self, _: std::time::Duration) {}

        fn add_stream(&mut self, id: ChipId, _: actor_framework::BoxStream) {
            self.streams.insert(id);
        }

        fn remove_stream(&mut self, id: ChipId) {
            self.streams.remove(&id);
        }

        fn add_typed_stream(&mut self, _: usize, _: actor_framework::BoxTypedStream<()>) {}

        fn remove_typed_stream(&mut self, _: usize) {}

        fn spawn(&mut self, id: ChipId, task: futures::future::BoxFuture<'static, ChipId>) {
            let handle = tokio::spawn(task).abort_handle();
            if let Some(prev) = self.tasks.insert(id, handle) {
                prev.abort();
            }
        }

        fn abort(&mut self, id: ChipId) {
            if let Some(handle) = self.tasks.remove(&id) {
                handle.abort();
            }
        }

        fn shutdown(&mut self) {}

        fn run_later(
            &mut self,
            _: std::time::Duration,
            _: actor_framework::TimerCallback<UwbActor>,
        ) -> actor_framework::TimerKey {
            unreachable!("run_later is unused without an active ranging session")
        }

        fn cancel_timer(&mut self, _: actor_framework::TimerKey) {}
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_uwb_crud_and_reset_cycles_clear_state_and_tasks() {
        const SOAK_CYCLES: u32 = 5;
        // Reuse constant IDs and anchor MAC so later cycles exercise same-ID and same-MAC reuse.
        const DEVICE_CHIP_ID: ChipId = ChipId(11);
        const ANCHOR_CHIP_ID: ChipId = ChipId(12);
        const DEVICE_ID: netsim_model::DeviceId = netsim_model::DeviceId(7);
        const ANCHOR_MAC: &str = "12:34";
        const MAX_DRAIN_YIELDS: usize = 16;

        // Drop the runner so spawned notify_chip_removed calls resolve instead of hanging.
        let (_, device_client) = device_actor::new();
        let mut actor = UwbActor::new(device_client);
        let mut ctx = RecordingContext::default();
        let metrics = tokio::runtime::Handle::current().metrics();
        let baseline_tasks = metrics.num_alive_tasks();

        for cycle in 1..=SOAK_CYCLES {
            let (stream, _stream_tx) = netsim_testing::mock_stream();
            let (sink, _sink_rx) = netsim_testing::mock_sink();
            let mut device_chip = Chip::new_test_uwb("uwb-soak-device");
            device_chip.device_id = DEVICE_ID;
            actor
                .handle_create(
                    Some(DEVICE_CHIP_ID),
                    ChipCreate {
                        packet_stream: Some(stream),
                        packet_sink: Some(sink),
                        chip: device_chip,
                        device_name: None,
                        avd_mac: None,
                    },
                    &mut ctx,
                )
                .await
                .unwrap();

            let mut anchor_chip =
                Chip::new_test_uwb_anchor("uwb-soak-anchor", Some(ANCHOR_MAC.to_string()));
            anchor_chip.device_id = DEVICE_ID;
            actor
                .handle_create(
                    Some(ANCHOR_CHIP_ID),
                    ChipCreate {
                        packet_stream: None,
                        packet_sink: None,
                        chip: anchor_chip,
                        device_name: None,
                        avd_mac: None,
                    },
                    &mut ctx,
                )
                .await
                .unwrap();

            assert_eq!(actor.chip_to_handle.len(), 2, "cycle {cycle}: expected 2 chip handles");
            assert_eq!(actor.initial_chips.len(), 2, "cycle {cycle}: expected 2 initial chips");
            assert_eq!(actor.chip_states.read().len(), 2, "cycle {cycle}: expected 2 chip states");
            assert_eq!(actor.pica.devices().count(), 1, "cycle {cycle}: expected 1 Pica device");
            assert_eq!(actor.pica.anchors().count(), 1, "cycle {cycle}: expected 1 Pica anchor");
            assert!(ctx.streams.contains(&DEVICE_CHIP_ID), "cycle {cycle}: missing device stream");
            assert!(ctx.tasks.contains_key(&DEVICE_CHIP_ID), "cycle {cycle}: missing sink task");

            for chip_id in [DEVICE_CHIP_ID, ANCHOR_CHIP_ID] {
                let updated = actor
                    .handle_update(
                        chip_id,
                        ChipUpdate { enabled: Some(false), ..Default::default() },
                        &mut ctx,
                    )
                    .await
                    .unwrap();
                assert!(!updated.enabled, "cycle {cycle}: chip {chip_id} should be disabled");

                let UwbActionResult::Chip(reset_chip) = actor
                    .handle_action(None, UwbAction::Reset { id: chip_id }, &mut ctx)
                    .await
                    .unwrap()
                else {
                    panic!("cycle {cycle}: expected Chip result from reset of {chip_id}");
                };
                assert!(reset_chip.enabled, "cycle {cycle}: reset should re-enable chip {chip_id}");
            }

            for chip_id in [DEVICE_CHIP_ID, ANCHOR_CHIP_ID] {
                actor.handle_delete(chip_id, &mut ctx).await.unwrap();
            }

            assert!(actor.chip_to_handle.is_empty(), "cycle {cycle}: chip_to_handle not empty");
            assert!(actor.initial_chips.is_empty(), "cycle {cycle}: initial_chips not empty");
            assert!(actor.chip_states.read().is_empty(), "cycle {cycle}: chip_states not empty");
            assert!(actor.pica.devices().next().is_none(), "cycle {cycle}: Pica devices not empty");
            assert!(actor.pica.anchors().next().is_none(), "cycle {cycle}: Pica anchors not empty");
            assert!(actor.ranging_timer.is_none(), "cycle {cycle}: ranging_timer still set");
            assert!(ctx.streams.is_empty(), "cycle {cycle}: streams not empty");
            assert!(ctx.tasks.is_empty(), "cycle {cycle}: tasks not empty");

            // Yield so aborted sink and notify_chip_removed tasks finish on this runtime.
            for _ in 0..MAX_DRAIN_YIELDS {
                if metrics.num_alive_tasks() == baseline_tasks {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(
                metrics.num_alive_tasks(),
                baseline_tasks,
                "cycle {cycle}: alive task count did not return to baseline"
            );
        }
    }
}
