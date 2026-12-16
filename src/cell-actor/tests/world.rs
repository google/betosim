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
    collections::HashMap,
    io::Error as IoError,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::Pin,
    time::Duration,
};

use actor_framework::{ResourceClient, ResourceRequest, Response};
use bytes::Bytes;
use cell_actor::{CellAction, CellClient};
use device_actor::{DeviceActor, DeviceClient, DeviceError};
use device_api::{DeviceAction, DeviceActionResult};
use futures::{StreamExt, channel::mpsc as fmpsc, sink::SinkExt};
use netsim_model::{
    Call, CallDirection, CallState, Cell, CellNetworkConfig, CellUpdate, Chip, ChipClient,
    ChipCreate, ChipError as NetsimChipError, ChipId, ChipUpdate, ChipVariant, ChipVariantUpdate,
    ClientError, DeviceId, PacketSink, PacketStream, Quirks, RadioTechnology, RadioUpdate,
    RegistrationStatus,
};
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};

const DEVICE_ID: DeviceId = DeviceId(1);
const RECV_TIMEOUT: Duration = Duration::from_secs(2);
const NO_PACKET_TIMEOUT: Duration = Duration::from_millis(50);
pub(crate) const SLIRP_FIRST_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 32);
pub(crate) const SLIRP_SECOND_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 33);
pub(crate) const SLIRP_FIRST_V6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x20);
pub(crate) const AT_CMEE_NUMERIC_CMD: &str = "AT+CMEE=1\r\n";
pub(crate) const AT_CREG_ENABLE_CMD: &str = "AT+CREG=1\r\n";
pub(crate) const OK_RESP: &str = "OK\r\n";
pub(crate) const CREG_DETACH_URC: &str = "+CREG: 0\r\n";
/// Prefix of the attach URCs sent to the guest on network attach with `AT+CREG=1`.
pub(crate) const ATTACH_URC_PREFIX: &str = "+CREG: 1\r\n+CSQ:";

type TestSink = (PacketSink, Option<fmpsc::Receiver<Bytes>>);

struct GuestChannel {
    stream_tx: fmpsc::Sender<Bytes>,
    sink_rx: Option<fmpsc::Receiver<Bytes>>,
}

pub(crate) struct World {
    client: CellClient,
    slirp_client: slirp_actor::SlirpClient,
    device_server_rx: mpsc::Receiver<ResourceRequest<DeviceActor>>,
    pending_device_reply: Option<Response<DeviceActionResult, DeviceError>>,
    pending_delete: Option<JoinHandle<Result<(), ClientError>>>,
    guests: HashMap<ChipId, GuestChannel>,
    event_tx: mpsc::UnboundedSender<hayes::HostEvent>,
    server_handle: JoinHandle<()>,
    slirp_handle: JoinHandle<()>,
    last_error: Option<ClientError>,
    last_create_stream_closed: Option<bool>,
    last_reset_chip: Option<Chip>,
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(handle) = &self.pending_delete {
            handle.abort();
        }
        self.server_handle.abort();
        self.slirp_handle.abort();
    }
}

impl World {
    pub(crate) async fn new() -> Self {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let (device_server_tx, device_server_rx) = mpsc::channel(100);
        let resource_client = ResourceClient::new(device_server_tx);
        let device_client = DeviceClient::new(Box::new(resource_client));
        let (slirp_runner, slirp_client) = slirp_actor::new();
        let slirp_actor = slirp_actor::SlirpActor::new(Default::default(), None, None).await;
        let slirp_handle = tokio::spawn(slirp_runner.run(slirp_actor));

        let (event_tx, event_rx) = mpsc::unbounded_channel::<hayes::HostEvent>();
        let controller = Box::new(hayes::ModemNetworkSimulator::new(event_tx.clone()));
        let (actor, client) = cell_actor::new();
        let service = cell_actor::CellActor {
            device_client,
            slirp_client: slirp_client.clone(),
            controller,
            active_chips: HashMap::new(),
            event_receiver: Some(event_rx),
        };
        let server_handle = tokio::spawn(actor.run(service));

        Self {
            client,
            slirp_client,
            device_server_rx,
            pending_device_reply: None,
            pending_delete: None,
            guests: HashMap::new(),
            event_tx,
            server_handle,
            slirp_handle,
            last_error: None,
            last_create_stream_closed: None,
            last_reset_chip: None,
        }
    }

    async fn read_cell(&self, id: u32) -> Cell {
        let chip = self.client.read(ChipId(id)).await.expect("read cell chip");
        extract_cell(chip)
    }

    async fn perform_cell_action(&self, id: u32, action: CellAction) {
        self.client.perform_action(ChipId(id), action).await.expect("perform cell action");
    }

    async fn try_perform_cell_action(&mut self, id: u32, action: CellAction) {
        self.last_error = self.client.perform_action(ChipId(id), action).await.err();
    }

    async fn recv_guest_packet(&mut self, id: u32) -> Bytes {
        let guest = self.guests.get_mut(&ChipId(id)).expect("guest not found");
        let sink_rx = guest.sink_rx.as_mut().expect("guest has no mock sink receiver");
        timeout(RECV_TIMEOUT, sink_rx.next())
            .await
            .expect("timeout waiting for guest packet")
            .expect("guest sink channel closed")
    }

    fn ack_pending_device_reply(&mut self) {
        let respond_to = self.pending_device_reply.take().expect("no pending device reply to ack");
        let _ = respond_to.send(Ok(DeviceActionResult::Success));
    }

    pub(crate) async fn given_cell_chip(&mut self, id: u32) {
        self.given_cell_chip_with_quirks(id, Quirks::default(), Vec::new()).await;
    }

    pub(crate) async fn given_cell_chip_with_configs(
        &mut self,
        id: u32,
        configs: Vec<CellNetworkConfig>,
    ) {
        self.given_cell_chip_with_quirks(id, Quirks::default(), configs).await;
    }

    async fn try_create_chip(
        &mut self,
        id: u32,
        with_stream: bool,
        sink: Option<TestSink>,
        quirks: Quirks,
        configs: Vec<CellNetworkConfig>,
        phone_number: Option<&str>,
    ) -> Result<(), ClientError> {
        self.last_create_stream_closed = None;
        let chip_id = ChipId(id);
        let (stream_tx, stream_rx) = fmpsc::channel::<Bytes>(64);
        let stream: PacketStream = Box::new(stream_rx);
        let (packet_sink, sink_rx) = match sink {
            Some((packet_sink, sink_rx)) => (Some(packet_sink), sink_rx),
            None => (None, None),
        };
        let mut params =
            create_params(chip_id, with_stream.then_some(stream), packet_sink, quirks, configs);
        if let Some(ChipVariant::Cell(ref mut cell)) = params.chip.variant {
            cell.phone_number = phone_number.map(ToString::to_string);
        }
        match self.client.create(chip_id, params).await {
            Ok(()) => {
                self.guests.insert(chip_id, GuestChannel { stream_tx, sink_rx });
                Ok(())
            }
            Err(e) => {
                self.last_create_stream_closed = Some(stream_tx.is_closed());
                Err(e)
            }
        }
    }

    pub(crate) async fn given_cell_chip_with_quirks(
        &mut self,
        id: u32,
        quirks: Quirks,
        configs: Vec<CellNetworkConfig>,
    ) {
        self.try_create_chip(id, true, Some(create_dummy_sink()), quirks, configs, None)
            .await
            .expect("given_cell_chip create");
    }

    pub(crate) async fn given_cell_chip_with_phone_number(
        &mut self,
        id: u32,
        phone_number: Option<&str>,
    ) {
        self.try_create_chip(
            id,
            true,
            Some(create_dummy_sink()),
            Quirks::default(),
            Vec::new(),
            phone_number,
        )
        .await
        .expect("given_cell_chip_with_phone_number create");
    }

    pub(crate) async fn given_cell_chip_with_broken_sink(&mut self, id: u32) {
        self.try_create_chip(
            id,
            true,
            Some((netsim_testing::mock_broken_sink(), None)),
            Quirks::default(),
            Vec::new(),
            None,
        )
        .await
        .expect("given_cell_chip_with_broken_sink create");
    }

    pub(crate) async fn given_cell_chip_with_enabled_and_radio_state(
        &mut self,
        id: u32,
        enabled: bool,
        radio_state: bool,
    ) {
        let chip_id = ChipId(id);
        let (stream, sink, stream_tx, sink_rx) = create_dummy_stream_sink();
        let mut params =
            create_params(chip_id, Some(stream), Some(sink), Quirks::default(), Vec::new());
        params.chip.enabled = enabled;
        if let Some(ChipVariant::Cell(ref mut cell)) = params.chip.variant {
            cell.radio.state = Some(radio_state);
        }
        self.client
            .create(chip_id, params)
            .await
            .expect("given_cell_chip_with_enabled_and_radio_state create");
        self.guests.insert(chip_id, GuestChannel { stream_tx, sink_rx: Some(sink_rx) });
    }

    pub(crate) async fn given_disabled_cell_chip(&mut self, id: u32) {
        let chip_id = ChipId(id);
        let (stream, sink, stream_tx, sink_rx) = create_dummy_stream_sink();
        let mut params =
            create_params(chip_id, Some(stream), Some(sink), Quirks::default(), Vec::new());
        params.chip.enabled = false;
        self.client.create(chip_id, params).await.expect("given_disabled_cell_chip create");
        self.guests.insert(chip_id, GuestChannel { stream_tx, sink_rx: Some(sink_rx) });
    }

    pub(crate) async fn given_guest_cme_errors_numeric(&mut self, id: u32) {
        self.when_guest_sends(id, AT_CMEE_NUMERIC_CMD).await;
        self.then_guest_receives_exact_packet(id, OK_RESP).await;
    }

    pub(crate) async fn given_guest_registered(&mut self, id: u32) {
        self.when_guest_sends(id, AT_CREG_ENABLE_CMD).await;
        self.then_guest_receives_exact_packet(id, OK_RESP).await;
        self.then_guest_receives_packet_starting_with(id, ATTACH_URC_PREFIX).await;
    }

    pub(crate) async fn given_registered_chip_disabled(&mut self, id: u32) {
        self.given_guest_registered(id).await;
        self.when_set_chip_enabled(id, false).await;
        self.then_guest_receives_exact_packet(id, CREG_DETACH_URC).await;
    }

    pub(crate) async fn given_voice_registered_home(&self, id: u32) {
        self.perform_cell_action(
            id,
            CellAction::SetVoiceRegistration { status: RegistrationStatus::RegisteredHome },
        )
        .await;
    }

    pub(crate) async fn when_guest_sends_packet(&mut self, id: u32, data: &[u8]) {
        let guest = self.guests.get_mut(&ChipId(id)).expect("guest not found");
        guest.stream_tx.send(Bytes::copy_from_slice(data)).await.expect("send guest packet");
    }

    pub(crate) async fn when_delete_chip(&self, id: u32) {
        timeout(RECV_TIMEOUT, self.client.delete(ChipId(id)))
            .await
            .expect("delete chip timeout")
            .expect("delete chip");
    }

    pub(crate) fn when_start_delete_chip(&mut self, id: u32) {
        let client = self.client.clone();
        self.pending_delete = Some(tokio::spawn(async move { client.delete(ChipId(id)).await }));
    }

    pub(crate) fn when_device_acks_chip_removed(&mut self) {
        self.ack_pending_device_reply();
    }

    pub(crate) fn when_guest_stream_closes(&mut self, id: u32) {
        let guest = self.guests.get_mut(&ChipId(id)).expect("guest not found");
        guest.stream_tx.close_channel();
    }

    pub(crate) fn when_host_emits_sink_error(&self, id: u32) {
        self.event_tx.send(hayes::HostEvent::SinkError(id)).expect("send HostEvent::SinkError");
    }

    pub(crate) async fn when_set_signal_strength(&self, id: u32, rssi: u32, ber: u32) {
        self.perform_cell_action(id, CellAction::SetSignalStrength { rssi, ber }).await;
    }

    pub(crate) async fn when_try_set_signal_strength(&mut self, id: u32, rssi: u32, ber: u32) {
        self.try_perform_cell_action(id, CellAction::SetSignalStrength { rssi, ber }).await;
    }

    pub(crate) async fn when_set_registrations(
        &self,
        id: u32,
        voice: RegistrationStatus,
        data: RegistrationStatus,
    ) {
        self.perform_cell_action(id, CellAction::SetVoiceRegistration { status: voice }).await;
        self.perform_cell_action(id, CellAction::SetDataRegistration { status: data }).await;
    }

    pub(crate) async fn when_receive_pdu(&self, id: u32, pdu: &str) {
        self.perform_cell_action(id, CellAction::ReceivePdu { pdu: pdu.to_string() }).await;
    }

    pub(crate) async fn when_try_receive_pdu(&mut self, id: u32, pdu: &str) {
        self.try_perform_cell_action(id, CellAction::ReceivePdu { pdu: pdu.to_string() }).await;
    }

    pub(crate) async fn when_receive_sms(&self, id: u32, sender: &str, text: &str) {
        self.perform_cell_action(
            id,
            CellAction::ReceiveSms { sender: sender.to_string(), text: text.to_string() },
        )
        .await;
    }

    pub(crate) async fn when_try_receive_sms(&mut self, id: u32, sender: &str, text: &str) {
        self.try_perform_cell_action(
            id,
            CellAction::ReceiveSms { sender: sender.to_string(), text: text.to_string() },
        )
        .await;
    }

    pub(crate) async fn when_incoming_call(&self, id: u32, number: &str) {
        self.perform_cell_action(id, CellAction::IncomingCall { number: number.to_string() }).await;
    }

    pub(crate) async fn when_try_incoming_call(&mut self, id: u32, number: &str) {
        self.try_perform_cell_action(id, CellAction::IncomingCall { number: number.to_string() })
            .await;
    }

    pub(crate) async fn when_remote_answer(&self, id: u32) {
        self.perform_cell_action(id, CellAction::RemoteAnswer).await;
    }

    pub(crate) async fn when_remote_hold(&self, id: u32, on_hold: bool) {
        self.perform_cell_action(id, CellAction::RemoteHold { on_hold }).await;
    }

    pub(crate) async fn when_update_call(&self, id: u32) {
        self.perform_cell_action(id, CellAction::UpdateCall).await;
    }

    pub(crate) async fn when_end_call(&self, id: u32) {
        self.perform_cell_action(id, CellAction::EndCall).await;
    }

    pub(crate) async fn when_inject_cell_broadcast(
        &self,
        id: u32,
        serial_number: u16,
        message_id: u16,
        dcs: u8,
        text: &str,
    ) {
        self.perform_cell_action(
            id,
            CellAction::InjectCellBroadcast {
                serial_number,
                message_id,
                dcs,
                text: text.to_string(),
            },
        )
        .await;
    }

    pub(crate) async fn when_set_operator(&self, id: u32, operator: &str) {
        self.perform_cell_action(id, CellAction::SetOperator { operator: operator.to_string() })
            .await;
    }

    pub(crate) async fn when_set_network_technology(&self, id: u32, tech: RadioTechnology) {
        self.perform_cell_action(id, CellAction::SetNetworkTechnology { tech }).await;
    }

    pub(crate) async fn when_set_sim_status(&self, id: u32, present: bool) {
        self.perform_cell_action(id, CellAction::SetSimStatus { present }).await;
    }

    pub(crate) async fn when_set_phone_number(&self, id: u32, number: &str) {
        self.perform_cell_action(id, CellAction::SetPhoneNumber { number: number.to_string() })
            .await;
    }

    pub(crate) async fn when_guest_dials(&mut self, id: u32, number: &str) {
        self.when_guest_sends(id, &format!("ATD{number};\r\n")).await;
    }

    pub(crate) async fn when_set_network_timezone(&self, id: u32, timezone: &str) {
        self.perform_cell_action(
            id,
            CellAction::SetNetworkTimezone { timezone: timezone.to_string() },
        )
        .await;
    }

    pub(crate) async fn when_set_chip_enabled(&self, id: u32, enabled: bool) {
        let update = ChipUpdate { enabled: Some(enabled), ..Default::default() };
        self.client.update(ChipId(id), update).await.expect("update chip enabled");
    }

    pub(crate) async fn when_set_cell_state(&self, id: u32, state: &str) {
        let update = ChipUpdate {
            variant: Some(ChipVariantUpdate::Cell(CellUpdate {
                state: Some(state.to_string()),
                ..Default::default()
            })),
            ..Default::default()
        };
        self.client.update(ChipId(id), update).await.expect("update cell state");
    }

    pub(crate) async fn when_set_cell_radio_state(&self, id: u32, enabled: bool) {
        let update = ChipUpdate {
            variant: Some(ChipVariantUpdate::Cell(CellUpdate {
                radio: RadioUpdate { state: Some(enabled) },
                ..Default::default()
            })),
            ..Default::default()
        };
        self.client.update(ChipId(id), update).await.expect("update cell radio state");
    }

    pub(crate) async fn when_set_chip_enabled_and_cell_radio_state(
        &self,
        id: u32,
        enabled: bool,
        radio_state: bool,
    ) {
        let update = ChipUpdate {
            enabled: Some(enabled),
            variant: Some(ChipVariantUpdate::Cell(CellUpdate {
                radio: RadioUpdate { state: Some(radio_state) },
                ..Default::default()
            })),
            ..Default::default()
        };
        self.client
            .update(ChipId(id), update)
            .await
            .expect("update chip enabled and cell radio state");
    }

    pub(crate) async fn when_reset_chip(&mut self, id: u32) {
        self.last_error = None;
        self.last_reset_chip = Some(self.client.reset(ChipId(id)).await.expect("reset chip"));
    }

    pub(crate) async fn when_try_reset_chip(&mut self, id: u32) {
        self.last_reset_chip = None;
        self.last_error = self.client.reset(ChipId(id)).await.err();
    }

    pub(crate) async fn when_guest_sends(&mut self, id: u32, command: &str) {
        self.when_guest_sends_packet(id, command.as_bytes()).await;
    }

    pub(crate) async fn when_update_network_configs(
        &self,
        id: u32,
        configs: Vec<CellNetworkConfig>,
    ) {
        let update = ChipUpdate {
            variant: Some(ChipVariantUpdate::Cell(CellUpdate {
                network_configs: Some(configs),
                ..Default::default()
            })),
            ..Default::default()
        };
        self.client.update(ChipId(id), update).await.expect("update network configs");
    }

    pub(crate) async fn when_try_create_chip(
        &mut self,
        id: u32,
        with_stream: bool,
        with_sink: bool,
    ) {
        self.last_error = self
            .try_create_chip(
                id,
                with_stream,
                with_sink.then(create_dummy_sink),
                Quirks::default(),
                Vec::new(),
                None,
            )
            .await
            .err();
    }

    pub(crate) async fn when_try_create_chip_with_phone_number(
        &mut self,
        id: u32,
        quirks: Quirks,
        phone_number: &str,
    ) {
        self.last_error = self
            .try_create_chip(
                id,
                true,
                Some(create_dummy_sink()),
                quirks,
                Vec::new(),
                Some(phone_number),
            )
            .await
            .err();
    }

    pub(crate) async fn when_try_action_on_chip(&mut self, id: u32, action: CellAction) {
        self.try_perform_cell_action(id, action).await;
    }

    pub(crate) async fn when_try_update_chip_enabled(&mut self, id: u32, enabled: bool) {
        let update = ChipUpdate { enabled: Some(enabled), ..Default::default() };
        self.last_error = self.client.update(ChipId(id), update).await.err();
    }

    pub(crate) fn then_last_error_contains(&self, substr: &str) {
        let err = self.last_error.as_ref().expect("expected error, got Ok");
        let msg = err.to_string();
        assert!(msg.contains(substr), "expected error containing '{substr}', got '{msg}'");
    }

    pub(crate) fn then_last_error_is_chip_not_found(&self, expected_id: u32) {
        let err = self.last_error.as_ref().expect("expected error, got Ok");
        let Some(NetsimChipError::ChipNotFound(actual_id)) = err.as_chip_error() else {
            panic!("expected ChipNotFound({expected_id}), got {err:?}");
        };
        assert_eq!(*actual_id, ChipId(expected_id));
    }

    pub(crate) fn then_last_error_is_invalid_arguments(&self) {
        let err = self.last_error.as_ref().expect("expected error, got Ok");
        match err.as_chip_error() {
            Some(NetsimChipError::InvalidArguments(_)) => {}
            other => panic!("expected InvalidArguments, got {other:?}"),
        }
    }

    pub(crate) fn then_last_error_is_invalid_config(&self) {
        let err = self.last_error.as_ref().expect("expected error, got Ok");
        let Some(modem_err) =
            std::iter::successors(Some(err as &(dyn std::error::Error + 'static)), |e| e.source())
                .find_map(|e| e.downcast_ref::<hayes::ModemError>())
        else {
            panic!("could not find hayes::ModemError in error chain: {err:?}");
        };
        assert!(
            matches!(modem_err, hayes::ModemError::InvalidConfig(_)),
            "expected InvalidConfig, got {err:?}"
        );
    }

    pub(crate) fn then_failed_create_closed_guest_stream(&self) {
        assert_eq!(
            self.last_create_stream_closed,
            Some(true),
            "stream_tx should be closed after failed create"
        );
    }

    pub(crate) async fn then_device_notified_chip_removed(&mut self, expected_id: u32) {
        self.then_device_receives_chip_removed_unacked(expected_id).await;
        self.ack_pending_device_reply();
    }

    pub(crate) async fn then_device_receives_chip_removed_unacked(&mut self, expected_id: u32) {
        let msg = timeout(RECV_TIMEOUT, self.device_server_rx.recv())
            .await
            .expect("timed out waiting for device message")
            .expect("device channel closed");
        let ResourceRequest::Action {
            action: DeviceAction::NotifyChipRemoved(device_id, id),
            respond_to,
            ..
        } = msg
        else {
            panic!("unexpected device message: {msg:?}");
        };
        assert_eq!(device_id, DEVICE_ID);
        assert_eq!(id, ChipId(expected_id));
        self.pending_device_reply = Some(respond_to);
    }

    pub(crate) async fn then_read_does_not_block(&self, id: u32) {
        let read_res = timeout(RECV_TIMEOUT, self.client.read(ChipId(id))).await;
        assert!(read_res.is_ok(), "read call was blocked by pending delete notification!");
    }

    pub(crate) async fn then_pending_delete_succeeds(&mut self) {
        let handle = self.pending_delete.take().expect("no pending delete task");
        timeout(RECV_TIMEOUT, handle)
            .await
            .expect("timed out waiting for delete task")
            .expect("delete task panicked")
            .expect("delete chip should succeed");
    }

    pub(crate) async fn then_chip_not_found(&self, expected_id: u32) {
        let res = self.client.read(ChipId(expected_id)).await;
        match res {
            Err(ClientError::Chip(NetsimChipError::ChipNotFound(id))) => {
                assert_eq!(id, ChipId(expected_id));
            }
            other => panic!("expected ChipNotFound({expected_id}), got {other:?}"),
        }
    }

    pub(crate) async fn then_cell_state_is(&self, id: u32, expected_state: &str) {
        assert_eq!(self.read_cell(id).await.state, expected_state);
    }

    pub(crate) async fn then_chip_count_is(&self, expected: usize) {
        let count = self.client.read_count_for_testing().await.expect("read chip count");
        assert_eq!(count, expected);
    }

    pub(crate) async fn then_reset_chip_returns_state(&self, id: u32, expected_state: &str) {
        let chip = self.client.reset(ChipId(id)).await.expect("reset cell chip");
        assert_eq!(extract_cell(chip).state, expected_state);
    }

    pub(crate) async fn then_listed_cell_states_are(&self, expected: &[(u32, bool, &str)]) {
        let mut chips = self.client.list().await.expect("list cell chips");
        chips.sort_by_key(|chip| chip.id);
        let actual: Vec<(u32, bool, String)> = chips
            .into_iter()
            .map(|chip| {
                let id = chip.id;
                let enabled = chip.enabled;
                let cell = extract_cell(chip);
                assert_eq!(cell.radio.state, Some(enabled));
                (id, enabled, cell.state)
            })
            .collect();
        let expected_vec: Vec<(u32, bool, String)> = expected
            .iter()
            .map(|(id, enabled, state)| (*id, *enabled, (*state).to_string()))
            .collect();
        assert_eq!(actual, expected_vec);
    }

    pub(crate) async fn then_active_calls_are(&self, id: u32, expected: &[Call]) {
        assert_eq!(self.read_cell(id).await.active_calls, expected);
    }

    pub(crate) async fn then_mt_call_state_is(&self, id: u32, number: &str, state: CallState) {
        let expected = [Call {
            number: number.to_string(),
            state,
            direction: CallDirection::MobileTerminated,
        }];
        self.then_active_calls_are(id, &expected).await;
    }

    pub(crate) async fn then_mo_call_state_is(&self, id: u32, number: &str, state: CallState) {
        let expected = [Call {
            number: number.to_string(),
            state,
            direction: CallDirection::MobileOriginated,
        }];
        self.then_active_calls_are(id, &expected).await;
    }

    pub(crate) async fn then_cell_registrations_are(
        &self,
        id: u32,
        voice: RegistrationStatus,
        data: RegistrationStatus,
    ) {
        let cell = self.read_cell(id).await;
        assert_eq!((cell.voice_registration, cell.data_registration), (voice, data));
    }

    pub(crate) async fn then_cell_sms_count_is(&self, id: u32, expected: u32) {
        assert_eq!(self.read_cell(id).await.sms_count, expected);
    }

    pub(crate) async fn then_cell_status_is(
        &self,
        id: u32,
        rssi: u32,
        ber: u32,
        voice: RegistrationStatus,
        data: RegistrationStatus,
    ) {
        let cell = self.read_cell(id).await;
        assert_eq!(cell.rssi, rssi);
        assert_eq!(cell.ber, ber);
        assert_eq!(cell.voice_registration, voice);
        assert_eq!(cell.data_registration, data);
    }

    pub(crate) async fn then_guest_receives_exact_packet(&mut self, id: u32, expected: &str) {
        let packet = self.recv_guest_packet(id).await;
        assert_eq!(packet.as_ref(), expected.as_bytes());
    }

    pub(crate) async fn then_guest_receives_packet_starting_with(&mut self, id: u32, prefix: &str) {
        self.then_guest_receives_packet_starting_and_ending_with(id, prefix, "").await;
    }

    pub(crate) async fn then_guest_receives_packet_starting_and_ending_with(
        &mut self,
        id: u32,
        prefix: &str,
        suffix: &str,
    ) {
        let packet = self.recv_guest_packet(id).await;
        let packet_str = std::str::from_utf8(&packet).expect("utf8 decode");
        assert!(
            packet_str.starts_with(prefix),
            "packet '{packet_str}' does not start with '{prefix}'"
        );
        assert!(packet_str.ends_with(suffix), "packet '{packet_str}' does not end with '{suffix}'");
    }

    pub(crate) async fn then_guest_receives_cell_broadcast(
        &mut self,
        id: u32,
        serial_number: u16,
        message_id: u16,
        dcs: u8,
        text: &str,
    ) {
        const CBS_PDU_BYTE_LEN: usize = 88;
        const CBS_SINGLE_PAGE_PARAM: u8 = 0x11; // Page 1 of 1 (3GPP TS 23.041)

        let packet = self.recv_guest_packet(id).await;
        let packet_str = std::str::from_utf8(&packet).expect("utf8 decode");
        let cbm_prefix = format!("+CBM: {CBS_PDU_BYTE_LEN}\r\n");
        let expected_header = format!(
            "{cbm_prefix}{serial_number:04X}{message_id:04X}{dcs:02X}{CBS_SINGLE_PAGE_PARAM:02X}"
        );
        assert!(
            packet_str.starts_with(&expected_header),
            "CBS URC '{packet_str}' does not start with '{expected_header}'"
        );
        let hex_pdu = packet_str
            .strip_prefix(&cbm_prefix)
            .and_then(|rest| rest.strip_suffix("\r\n"))
            .expect("valid +CBM framing");
        let parsed = hayes::CbsPdu::parse(hex_pdu).expect("parse CBS hex PDU");
        assert_eq!(parsed.decode_content().expect("decode CBS content"), text);
    }

    pub(crate) async fn then_guest_receives_no_packet(&mut self, id: u32) {
        let guest = self.guests.get_mut(&ChipId(id)).expect("guest not found");
        let sink_rx = guest.sink_rx.as_mut().expect("guest has no mock sink receiver");
        match timeout(NO_PACKET_TIMEOUT, sink_rx.next()).await {
            Err(_) => {}
            Ok(Some(packet)) => {
                panic!(
                    "expected no packet for chip {id}, got {:?}",
                    String::from_utf8_lossy(&packet)
                );
            }
            Ok(None) => panic!("guest sink channel closed for chip {id}"),
        }
    }

    pub(crate) async fn then_guest_receives_lowercase_packet_framing(
        &mut self,
        id: u32,
        prefix: &str,
        suffix: &str,
    ) {
        let packet = self.recv_guest_packet(id).await;
        let packet_str = std::str::from_utf8(&packet).expect("utf8 decode").to_lowercase();
        assert!(
            packet_str.starts_with(prefix),
            "packet '{packet_str}' does not start with '{prefix}'"
        );
        assert!(packet_str.ends_with(suffix), "packet '{packet_str}' does not end with '{suffix}'");
    }

    pub(crate) async fn then_cell_network_configs_are(
        &self,
        id: u32,
        expected: &[CellNetworkConfig],
    ) {
        assert_eq!(self.read_cell(id).await.network_configs, expected);
    }

    pub(crate) fn then_reset_chip_is(&self, id: u32, expected_enabled: bool, expected_state: &str) {
        let chip = self.last_reset_chip.as_ref().expect("expected reset chip");
        assert_eq!(chip.id, id);
        assert_eq!(chip.enabled, expected_enabled);
        let cell = extract_cell_ref(chip);
        assert_eq!(cell.radio.state, Some(expected_enabled));
        assert_eq!(cell.state, expected_state);
    }

    pub(crate) fn then_reset_chip_network_configs_are(
        &self,
        id: u32,
        expected: &[CellNetworkConfig],
    ) {
        let chip = self.last_reset_chip.as_ref().expect("expected reset chip");
        assert_eq!(chip.id, id);
        assert_eq!(extract_cell_ref(chip).network_configs, expected);
    }

    pub(crate) fn then_reset_chip_has_dual_stack_lease(
        &self,
        id: u32,
        expected_v4: Ipv4Addr,
        expected_v6: Ipv6Addr,
    ) {
        let chip = self.last_reset_chip.as_ref().expect("expected reset chip");
        assert_eq!(chip.id, id);
        assert_dual_stack_lease(extract_cell_ref(chip), expected_v4, expected_v6);
    }

    pub(crate) async fn then_cell_has_dual_stack_lease(
        &self,
        id: u32,
        expected_v4: Ipv4Addr,
        expected_v6: Ipv6Addr,
    ) {
        let cell = self.read_cell(id).await;
        assert_dual_stack_lease(&cell, expected_v4, expected_v6);
    }

    pub(crate) async fn then_slirp_allocates_ipv4_lease(&self, id: u32, expected_v4: Ipv4Addr) {
        let lease = self
            .slirp_client
            .allocate_lease(ChipId(id))
            .await
            .expect("allocate lease")
            .expect("lease returned");
        assert_eq!(lease.v4.ip_address, expected_v4);
    }
}

fn assert_dual_stack_lease(cell: &Cell, expected_v4: Ipv4Addr, expected_v6: Ipv6Addr) {
    assert_eq!(cell.network_configs.len(), 2, "must allocate dual-stack v4 and v6 configs");
    assert_eq!(cell.network_configs[0].ip_address, IpAddr::V4(expected_v4));
    assert_eq!(cell.network_configs[1].ip_address, IpAddr::V6(expected_v6));
}

fn extract_cell_ref(chip: &Chip) -> &Cell {
    match &chip.variant {
        Some(ChipVariant::Cell(cell_chip)) => cell_chip,
        other => panic!("expected Cell variant for chip {}, got {other:?}", chip.id),
    }
}

fn extract_cell(chip: Chip) -> Cell {
    let id = chip.id;
    match chip.variant {
        Some(ChipVariant::Cell(cell_chip)) => cell_chip,
        other => panic!("expected Cell variant for chip {id}, got {other:?}"),
    }
}

fn create_dummy_sink() -> TestSink {
    let (sink_tx, sink_rx) = fmpsc::channel::<Bytes>(64);
    let sink: PacketSink = Pin::from(Box::new(sink_tx.sink_map_err(IoError::other)));
    (sink, Some(sink_rx))
}

fn create_dummy_stream_sink()
-> (PacketStream, PacketSink, fmpsc::Sender<Bytes>, fmpsc::Receiver<Bytes>) {
    let (stream_tx, stream_rx) = fmpsc::channel::<Bytes>(64);
    let (sink, sink_rx) = create_dummy_sink();

    (Box::new(stream_rx), sink, stream_tx, sink_rx.expect("dummy sink receiver"))
}

fn create_params(
    chip_id: ChipId,
    stream: Option<PacketStream>,
    sink: Option<PacketSink>,
    quirks: Quirks,
    network_configs: Vec<CellNetworkConfig>,
) -> ChipCreate {
    let mut chip = Chip::new_test_cell(format!("cell-{chip_id}"));
    chip.id = chip_id.0;
    chip.device_id = DEVICE_ID;
    chip.variant = Some(ChipVariant::Cell(Cell { quirks, network_configs, ..Default::default() }));

    ChipCreate { packet_stream: stream, packet_sink: sink, chip, device_name: None, avd_mac: None }
}
