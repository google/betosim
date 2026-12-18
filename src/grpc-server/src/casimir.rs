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

use std::{collections::HashMap, sync::Arc, time::Duration};

use grpcio::{RpcContext, RpcStatus, RpcStatusCode, UnarySink};
use netsim_proto::{
    casimir_control::{
        PowerLevel, RadioState, SendApduReply, SendApduRequest, SendBroadcastRequest,
        SendBroadcastResponse, SenderId, Void,
    },
    casimir_control_grpc::CasimirControlService,
};
use nfc_actor::{NfcClient, RfReader, RfWriter, casimir::packets::rf};
use pdl_runtime::Packet;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Mutex, mpsc, oneshot},
};
use tracing::{error, info, warn};

use crate::err::Code;

fn internal_error(message: impl Into<String>) -> RpcStatus {
    RpcStatus::with_message(RpcStatusCode::INTERNAL, message.into())
}

fn invalid_argument(message: impl Into<String>) -> RpcStatus {
    RpcStatus::with_message(RpcStatusCode::INVALID_ARGUMENT, message.into())
}

// Hex helpers using the hex crate
fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let clean_s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    hex::decode(clean_s).map_err(|e| e.to_string())
}

fn hex_encode(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

// CRC helpers (copied from Casimir crc.rs to avoid dependency modification)
fn crc16(data: &[u8], initial: u16, invert: bool) -> (u8, u8) {
    let mut w_crc: u16 = initial;
    for &byte in data {
        let mut temp: u16 = u16::from(byte) ^ (w_crc & 0x00FF);
        temp = (temp ^ (temp << 4)) & 0xFF;
        w_crc = (w_crc >> 8) ^ (temp << 8) ^ (temp << 3) ^ (temp >> 4);
    }
    if invert {
        w_crc = !w_crc;
    }
    ((w_crc & 0xFF) as u8, ((w_crc >> 8) & 0xFF) as u8)
}

fn crc16a(data: &[u8]) -> (u8, u8) {
    crc16(data, 0x6363, false)
}

fn crc16b(data: &[u8]) -> (u8, u8) {
    crc16(data, 0xFFFF, true)
}

fn with_crc16a(mut data: Vec<u8>) -> Vec<u8> {
    let (lo, hi) = crc16a(&data);
    data.push(lo);
    data.push(hi);
    data
}

fn with_crc16b(mut data: Vec<u8>) -> Vec<u8> {
    let (lo, hi) = crc16b(&data);
    data.push(lo);
    data.push(hi);
    data
}

// Central reader task to dispatch incoming RF packets.
async fn run_reader<R: AsyncRead + Unpin>(
    mut reader: RfReader<R>,
    state: Arc<Mutex<ServiceState>>,
    pending: PendingResponders,
) {
    loop {
        match reader.read().await {
            Ok(bytes) => {
                if let Ok(packet) = rf::RfPacket::decode_full(&bytes).inspect_err(|e| {
                    warn!(code = Code::CasimirRfDecode as u32, %e, "Failed to decode RF");
                }) {
                    let mut slots = pending.lock();
                    // If we are waiting for ANY packet (for broadcast timeout), resolve it
                    if let Some((_, responder)) = slots.any.take() {
                        let _ = responder.send(());
                    }
                    match packet.specialize() {
                        Ok(rf::RfPacketChild::Data(data)) => {
                            let sender = data.sender();
                            if let Some((_, responder)) = slots.apdus.remove(&sender) {
                                let _ = responder.send(data);
                            } else {
                                info!("Received unexpected RF Data from {}", sender);
                            }
                        }
                        Ok(rf::RfPacketChild::NfcAPollResponse(poll_resp)) => {
                            let sender = poll_resp.sender();
                            if let Some((_, responder)) = slots.poll_a.take() {
                                let _ = responder.send(sender);
                            } else {
                                info!("Received unexpected NfcAPollResponse from {}", sender);
                            }
                        }
                        Ok(rf::RfPacketChild::IsoDepT4ATSelectResponse(select_resp)) => {
                            let sender = select_resp.sender();
                            if let Some((_, responder)) = slots.select.take() {
                                let _ = responder.send(());
                            } else {
                                info!(
                                    "Received unexpected IsoDepT4ATSelectResponse from {}",
                                    sender
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => {
                info!("RF Reader connection closed: {}", e);
                break;
            }
        }
    }
    // Cleanup state on exit
    let mut state = state.lock().await;
    state.tx = None;
    pending.clear();
}

fn is_expected_rf_write_close(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, NotConnected};
    matches!(error.kind(), BrokenPipe | ConnectionReset | ConnectionAborted | NotConnected)
}

// Central writer task to send RF packets.
async fn run_writer<W: AsyncWrite + Unpin>(
    mut writer: RfWriter<W>,
    mut rx: mpsc::UnboundedReceiver<rf::RfPacket>,
) {
    while let Some(packet) = rx.recv().await {
        if let Ok(bytes) = packet.encode_to_vec().inspect_err(|e| {
            error!(code = Code::CasimirRfEncode as u32, %e, "Failed to encode RF packet");
        }) && let Err(error) = writer.write(&bytes).await
        {
            if is_expected_rf_write_close(&error) {
                info!(%error, "RF Writer connection closed");
            } else {
                error!(code = Code::CasimirRfWrite as u32, %error, "RF Writer error");
            }
            break;
        }
    }
}

#[derive(Clone, Copy)]
enum PendingSlot {
    Apdu(u16),
    PollA,
    Select,
    Any,
}

#[derive(Default)]
struct PendingSlots {
    next_token: u64,
    // Single responder per receiver assumes sequential SendApdu calls.
    apdus: HashMap<u16, (u64, oneshot::Sender<rf::Data>)>,
    poll_a: Option<(u64, oneshot::Sender<u16>)>,
    select: Option<(u64, oneshot::Sender<()>)>,
    any: Option<(u64, oneshot::Sender<()>)>,
}

impl PendingSlots {
    fn alloc_token(&mut self) -> u64 {
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
        token
    }

    fn clear_if_token(&mut self, slot: PendingSlot, token: u64) {
        match slot {
            PendingSlot::Apdu(receiver_id) => {
                if self.apdus.get(&receiver_id).is_some_and(|(stored, _)| *stored == token) {
                    self.apdus.remove(&receiver_id);
                }
            }
            PendingSlot::PollA => clear_option_if_token(&mut self.poll_a, token),
            PendingSlot::Select => clear_option_if_token(&mut self.select, token),
            PendingSlot::Any => clear_option_if_token(&mut self.any, token),
        }
    }
}

fn clear_option_if_token<T>(slot: &mut Option<(u64, oneshot::Sender<T>)>, token: u64) {
    if slot.as_ref().is_some_and(|(stored, _)| *stored == token) {
        *slot = None;
    }
}

// Uses std::sync::Mutex instead of ServiceState's async Mutex because
// PendingRequest::drop cannot await; tokens prevent stale drops from
// clearing a newer caller's entry.
#[derive(Clone, Default)]
struct PendingResponders {
    slots: Arc<std::sync::Mutex<PendingSlots>>,
}

impl PendingResponders {
    fn lock(&self) -> std::sync::MutexGuard<'_, PendingSlots> {
        self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register<T>(
        &self,
        slot: PendingSlot,
        insert: impl FnOnce(&mut PendingSlots, u64, oneshot::Sender<T>),
    ) -> PendingRequest<T> {
        let (tx, rx) = oneshot::channel();
        let token = {
            let mut slots = self.lock();
            let token = slots.alloc_token();
            insert(&mut slots, token, tx);
            token
        };
        PendingRequest { rx, pending: self.clone(), slot, token, disarmed: false }
    }

    fn register_apdu(&self, receiver_id: u16) -> PendingRequest<rf::Data> {
        self.register(PendingSlot::Apdu(receiver_id), |slots, token, tx| {
            slots.apdus.insert(receiver_id, (token, tx));
        })
    }

    fn register_poll_a(&self) -> PendingRequest<u16> {
        self.register(PendingSlot::PollA, |slots, token, tx| {
            slots.poll_a = Some((token, tx));
        })
    }

    fn register_select(&self) -> PendingRequest<()> {
        self.register(PendingSlot::Select, |slots, token, tx| {
            slots.select = Some((token, tx));
        })
    }

    fn register_any(&self) -> PendingRequest<()> {
        self.register(PendingSlot::Any, |slots, token, tx| {
            slots.any = Some((token, tx));
        })
    }

    fn clear(&self) {
        let mut slots = self.lock();
        // Leave next_token untouched so stale guards cannot clear new entries.
        slots.apdus.clear();
        slots.poll_a = None;
        slots.select = None;
        slots.any = None;
    }
}

struct PendingRequest<T> {
    rx: oneshot::Receiver<T>,
    pending: PendingResponders,
    slot: PendingSlot,
    token: u64,
    disarmed: bool,
}

impl<T> PendingRequest<T> {
    async fn recv_timeout(
        mut self,
        duration: Duration,
    ) -> Result<Result<T, oneshot::error::RecvError>, tokio::time::error::Elapsed> {
        let result = tokio::time::timeout(duration, &mut self.rx).await;
        if result.is_ok() {
            // Ok(v) and Err(RecvError) both mean the sender is already gone.
            self.disarmed = true;
        }
        result
    }
}

impl<T> Drop for PendingRequest<T> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.pending.lock().clear_if_token(self.slot, self.token);
        }
    }
}

struct ServiceState {
    tx: Option<mpsc::UnboundedSender<rf::RfPacket>>,
    device_id: u16, // Store the assigned device ID from the scene
    power_level: u8,
    reader_task: Option<tokio::task::JoinHandle<()>>,
    writer_task: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Clone)]
pub struct CasimirControlServiceImpl {
    nfc_client: NfcClient,
    state: Arc<Mutex<ServiceState>>,
    pending: PendingResponders,
    tokio_handle: tokio::runtime::Handle,
}

impl CasimirControlServiceImpl {
    pub fn new(nfc_client: NfcClient) -> Self {
        Self {
            nfc_client,
            state: Arc::new(Mutex::new(ServiceState {
                tx: None,
                device_id: 0,    // Default to 0, will be overwritten on init()
                power_level: 10, // Default power level
                reader_task: None,
                writer_task: None,
            })),
            pending: PendingResponders::default(),
            tokio_handle: tokio::runtime::Handle::current(),
        }
    }

    fn spawn_connected<T, F, Fut>(&self, sink: UnarySink<T>, handler: F)
    where
        T: Send + 'static,
        F: FnOnce(Self, mpsc::UnboundedSender<rf::RfPacket>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, RpcStatus>> + Send + 'static,
    {
        let svc = self.clone();
        self.tokio_handle.spawn(async move {
            let res = match svc.get_or_create_connection().await {
                Ok(tx) => handler(svc, tx).await,
                Err(e) => Err(internal_error(e)),
            };
            match res {
                Ok(reply) => {
                    let _ = sink.success(reply).await;
                }
                Err(status) => {
                    let _ = sink.fail(status).await;
                }
            }
        });
    }

    async fn get_or_create_connection(
        &self,
    ) -> Result<mpsc::UnboundedSender<rf::RfPacket>, String> {
        let mut state = self.state.lock().await;
        if let Some(ref tx) = state.tx {
            return Ok(tx.clone());
        }

        info!("Establishing connection to in-process Casimir...");
        let (stream, device_id) = self
            .nfc_client
            .create_control_channel()
            .await
            .map_err(|e| format!("Failed to create control channel: {e}"))?;

        state.device_id = device_id;
        info!("Assigned Casimir Device ID: {}", device_id);

        let (reader_half, writer_half) = tokio::io::split(stream);
        let reader = RfReader::new(reader_half);
        let writer = RfWriter::new(writer_half);

        let (tx, rx) = mpsc::unbounded_channel();
        state.tx = Some(tx.clone());

        let state_clone = self.state.clone();
        let pending_clone = self.pending.clone();
        let reader_handle = tokio::spawn(run_reader(reader, state_clone, pending_clone));
        let writer_handle = tokio::spawn(run_writer(writer, rx));
        state.reader_task = Some(reader_handle);
        state.writer_task = Some(writer_handle);

        Ok(tx)
    }

    // Internal poll helper (returns 0-based sender_id)
    async fn poll_internal(&self, tx: &mpsc::UnboundedSender<rf::RfPacket>) -> Result<u16, String> {
        let (power_level, sender_id) = {
            let state = self.state.lock().await;
            (state.power_level, state.device_id)
        };

        // 1. Send PollCommand (WUPA)
        let poll_cmd = rf::PollCommand {
            sender: sender_id, // Use assigned device ID!
            receiver: u16::MAX,
            technology: rf::Technology::NfcA,
            protocol: rf::Protocol::Undetermined,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level,
            format: rf::PollingFrameFormat::Short,
            payload: vec![0x52], // WUPA
        };

        let rf_packet =
            poll_cmd.try_into().map_err(|e| format!("Failed to serialize poll command: {e}"))?;
        let pending_poll = self.pending.register_poll_a();

        tx.send(rf_packet).map_err(|e| format!("Failed to send poll command: {e}"))?;

        let remote_id = match pending_poll.recv_timeout(Duration::from_secs(10)).await {
            Ok(Ok(id)) => id,
            Ok(Err(_)) => return Err("Poll-A channel closed".to_string()),
            Err(_) => return Err("Poll-A timeout".to_string()),
        };

        // 2. Send IsoDepT4ATSelectCommand
        let sender_id_val = self.state.lock().await.device_id;

        let select_cmd = rf::IsoDepT4ATSelectCommand {
            sender: sender_id_val, // Use assigned device ID!
            receiver: remote_id,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level,
            param: 0x80, // FSD=256
        };

        let rf_packet = select_cmd
            .try_into()
            .map_err(|e| format!("Failed to serialize select command: {e}"))?;
        let pending_select = self.pending.register_select();

        tx.send(rf_packet).map_err(|e| format!("Failed to send select command: {e}"))?;

        match pending_select.recv_timeout(Duration::from_secs(1)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err("T4AT Select channel closed".to_string()),
            Err(_) => return Err("T4AT Select timeout".to_string()),
        }

        Ok(remote_id)
    }

    async fn send_apdu_packet(
        &self,
        tx: &mpsc::UnboundedSender<rf::RfPacket>,
        receiver_id: u16,
        apdu: Vec<u8>,
    ) -> Result<rf::Data, RpcStatus> {
        let (power_level, sender_id) = {
            let state = self.state.lock().await;
            (state.power_level, state.device_id)
        };

        let data_packet = rf::Data {
            sender: sender_id,
            receiver: receiver_id,
            technology: rf::Technology::NfcA,
            protocol: rf::Protocol::IsoDep,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level,
            data: apdu,
        };

        let rf_packet = data_packet
            .try_into()
            .map_err(|e| internal_error(format!("Failed to serialize data packet: {e}")))?;
        let pending_apdu = self.pending.register_apdu(receiver_id);
        tx.send(rf_packet).map_err(|e| internal_error(e.to_string()))?;

        let Ok(Ok(response_packet)) = pending_apdu.recv_timeout(Duration::from_secs(3)).await
        else {
            return Err(RpcStatus::with_message(
                RpcStatusCode::DEADLINE_EXCEEDED,
                "APDU response timeout".into(),
            ));
        };
        Ok(response_packet)
    }

    async fn send_broadcast_packet(
        &self,
        tx: &mpsc::UnboundedSender<rf::RfPacket>,
        rf_packet: rf::RfPacket,
        timeout_us: u32,
    ) -> Result<(), RpcStatus> {
        let pending_any = (timeout_us != 0).then(|| self.pending.register_any());
        tx.send(rf_packet).map_err(|e| internal_error(e.to_string()))?;
        if let Some(pending_any) = pending_any {
            let _ = pending_any.recv_timeout(Duration::from_micros(u64::from(timeout_us))).await;
        }
        Ok(())
    }
}

impl CasimirControlService for CasimirControlServiceImpl {
    fn send_apdu(
        &mut self,
        _ctx: RpcContext,
        req: SendApduRequest,
        sink: UnarySink<SendApduReply>,
    ) {
        self.spawn_connected(sink, move |svc, tx| async move {
            // Parse input APDUs from hex strings
            let apdu_bytes = req
                .apdu_hex_strings
                .iter()
                .map(|apdu_hex| {
                    hex_decode(apdu_hex).map_err(|e| {
                        invalid_argument(format!("Failed to parse input APDU hex: {e}"))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;

            // Determine target ID (1-based in proto, 0-based internally)
            let target_id: u16 = if let Some(sender_id) = req.sender_id {
                if sender_id == 0 || sender_id > u32::from(u16::MAX) + 1 {
                    return Err(invalid_argument(format!(
                        "Invalid sender_id: {sender_id}. Must be between 1 and {}",
                        u32::from(u16::MAX) + 1
                    )));
                }
                (sender_id - 1) as u16
            } else {
                // Auto-poll if sender_id is not provided
                svc.poll_internal(&tx)
                    .await
                    .map_err(|e| internal_error(format!("Auto-poll failed: {e}")))?
            };

            let receiver_id = target_id;
            let mut response_hex_strings = Vec::new();

            for apdu in apdu_bytes {
                let response_packet = svc.send_apdu_packet(&tx, receiver_id, apdu).await?;
                response_hex_strings.push(hex_encode(&response_packet.data));
            }

            let mut reply = SendApduReply::new();
            reply.response_hex_strings = response_hex_strings;
            Ok(reply)
        });
    }

    fn poll_a(&mut self, _ctx: RpcContext, _req: Void, sink: UnarySink<SenderId>) {
        self.spawn_connected(sink, |svc, tx| async move {
            let sender_id = svc.poll_internal(&tx).await.map_err(internal_error)?;
            let mut reply = SenderId::new();
            // Workaround: 1-based ID
            reply.sender_id = u32::from(sender_id) + 1;
            Ok(reply)
        });
    }

    fn set_radio_state(&mut self, _ctx: RpcContext, req: RadioState, sink: UnarySink<Void>) {
        self.spawn_connected(sink, move |svc, tx| async move {
            let (power_level, sender_id) = {
                let state = svc.state.lock().await;
                (state.power_level, state.device_id)
            };

            let field_status =
                if req.radio_on { rf::FieldStatus::FieldOn } else { rf::FieldStatus::FieldOff };

            let field_info = rf::FieldInfo {
                sender: sender_id, // Use assigned device ID!
                receiver: u16::MAX,
                technology: rf::Technology::Raw,
                protocol: rf::Protocol::Undetermined,
                bitrate: rf::BitRate::BitRate106KbitS,
                power_level,
                field_status,
            };

            let rf_packet = field_info
                .try_into()
                .map_err(|e| internal_error(format!("Failed to serialize field info: {e}")))?;

            tx.send(rf_packet).map_err(|e| internal_error(e.to_string()))?;
            Ok(Void::new())
        });
    }

    fn set_power_level(&mut self, _ctx: RpcContext, req: PowerLevel, sink: UnarySink<Void>) {
        let self_clone = self.clone();
        let handle = self_clone.tokio_handle.clone();
        handle.spawn(async move {
            {
                let mut state = self_clone.state.lock().await;
                state.power_level = ((req.power_level as f32) * 12.0 / 100.0).round() as u8;
            }
            let _ = sink.success(Void::new()).await;
        });
    }

    fn send_broadcast(
        &mut self,
        _ctx: RpcContext,
        req: SendBroadcastRequest,
        sink: UnarySink<SendBroadcastResponse>,
    ) {
        self.spawn_connected(sink, move |svc, tx| async move {
            // Default configuration
            let mut req_type = "A".to_string();
            let mut req_crc = true;
            let mut req_bits = 8;
            let mut req_bitrate = 106;
            let mut req_timeout = 0;
            let mut req_power = 100.0;

            // Overwrite defaults if configuration is present
            if let Some(config) = req.configuration.as_ref() {
                if let Some(t) = config.type_.as_ref() {
                    req_type = t.clone();
                }
                if let Some(c) = config.crc {
                    req_crc = c;
                }
                if let Some(b) = config.bits {
                    req_bits = b;
                }
                if let Some(br) = config.bitrate {
                    req_bitrate = br;
                }
                if let Some(to) = config.timeout {
                    req_timeout = to;
                }
                if let Some(p) = config.power {
                    req_power = p;
                }
            }

            let technology = match req_type.as_str() {
                "A" => rf::Technology::NfcA,
                "B" => rf::Technology::NfcB,
                "F" => rf::Technology::NfcF,
                "V" => rf::Technology::NfcV,
                _ => rf::Technology::Raw,
            };

            let bitrate = match req_bitrate {
                106 => rf::BitRate::BitRate106KbitS,
                212 => rf::BitRate::BitRate212KbitS,
                424 => rf::BitRate::BitRate424KbitS,
                848 => rf::BitRate::BitRate848KbitS,
                1695 => rf::BitRate::BitRate1695KbitS,
                3390 => rf::BitRate::BitRate3390KbitS,
                6780 => rf::BitRate::BitRate6780KbitS,
                26 => rf::BitRate::BitRate26KbitS,
                _ => return Err(invalid_argument("Invalid bitrate")),
            };

            let format = if req_bits == 8 {
                rf::PollingFrameFormat::Long
            } else {
                rf::PollingFrameFormat::Short
            };

            // Adjust range of values from 0-100 to 0-12
            let power_level = (req_power * 12.0 / 100.0).round() as u8;

            // Decode data from hex
            let mut payload = hex_decode(&req.data)
                .map_err(|e| invalid_argument(format!("Failed to parse input data hex: {e}")))?;

            // CRC calculation
            if req_crc {
                match technology {
                    rf::Technology::NfcA => payload = with_crc16a(payload),
                    rf::Technology::NfcB => payload = with_crc16b(payload),
                    _ => {}
                }
            }

            let sender_id = {
                let state = svc.state.lock().await;
                state.device_id
            };

            let poll_cmd = rf::PollCommand {
                sender: sender_id, // Use assigned device ID!
                receiver: u16::MAX,
                technology,
                protocol: rf::Protocol::Undetermined,
                bitrate,
                power_level,
                format,
                payload,
            };

            let rf_packet = poll_cmd
                .try_into()
                .map_err(|e| internal_error(format!("Failed to serialize poll command: {e}")))?;

            svc.send_broadcast_packet(&tx, rf_packet, req_timeout).await?;

            Ok(SendBroadcastResponse::new())
        });
    }

    fn init(&mut self, _ctx: RpcContext, _req: Void, sink: UnarySink<Void>) {
        self.spawn_connected(sink, |_svc, _tx| async { Ok(Void::new()) });
    }

    fn close(&mut self, _ctx: RpcContext, _req: Void, sink: UnarySink<Void>) {
        let self_clone = self.clone();
        let handle = self_clone.tokio_handle.clone();
        handle.spawn(async move {
            let mut state = self_clone.state.lock().await;
            if let Some(task) = state.reader_task.take() {
                task.abort();
            }
            if let Some(task) = state.writer_task.take() {
                task.abort();
            }
            state.tx = None; // Drop tx, which will close the writer channel and exit tasks
            self_clone.pending.clear();
            let _ = sink.success(Void::new()).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::err::{check_isolated_error_stats, closed_resource_client};

    #[test]
    fn test_run_reader_decode_failure_records_error_stats() {
        check_isolated_error_stats(Some(Code::CasimirRfDecode), async {
            let (rh, wh) = tokio::io::duplex(1024);
            RfWriter::new(wh).write(&[0xFF]).await.expect("write invalid packet");
            let svc = CasimirControlServiceImpl::new(NfcClient::new(closed_resource_client()));
            run_reader(RfReader::new(rh), svc.state, svc.pending).await;
        });
    }

    fn poll_packet_rx() -> mpsc::UnboundedReceiver<rf::RfPacket> {
        let (tx, rx) = mpsc::unbounded_channel();
        let pkt = rf::FieldInfo {
            sender: 0,
            receiver: u16::MAX,
            technology: rf::Technology::Raw,
            protocol: rf::Protocol::Undetermined,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level: 1,
            field_status: rf::FieldStatus::FieldOff,
        };
        tx.send(pkt.try_into().expect("valid packet")).unwrap();
        rx
    }

    #[test]
    fn test_run_writer_peer_drop_records_no_error_stats() {
        check_isolated_error_stats(None, async {
            let (rh, wh) = tokio::io::duplex(64);
            drop(rh);
            run_writer(RfWriter::new(wh), poll_packet_rx()).await;
        });
    }

    #[test]
    fn test_run_writer_io_failure_records_error_stats() {
        let w = RfWriter::new(std::io::Cursor::new(Box::new([0u8; 0]) as Box<[u8]>));
        check_isolated_error_stats(Some(Code::CasimirRfWrite), run_writer(w, poll_packet_rx()));
    }

    fn test_service() -> CasimirControlServiceImpl {
        CasimirControlServiceImpl::new(NfcClient::new(closed_resource_client()))
    }

    fn sample_broadcast_packet() -> rf::RfPacket {
        rf::PollCommand {
            sender: 0,
            receiver: u16::MAX,
            technology: rf::Technology::NfcA,
            protocol: rf::Protocol::Undetermined,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level: 12,
            format: rf::PollingFrameFormat::Long,
            payload: vec![0x00, 0x11, 0x22, 0x33],
        }
        .try_into()
        .unwrap()
    }

    fn sample_apdu_response(sender: u16, data: Vec<u8>) -> rf::Data {
        rf::Data {
            sender,
            receiver: 0,
            technology: rf::Technology::NfcA,
            protocol: rf::Protocol::IsoDep,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level: 10,
            data,
        }
    }

    async fn drive_until_tx<F: Future + Unpin>(
        fut: &mut F,
        rx: &mut mpsc::UnboundedReceiver<rf::RfPacket>,
    ) where
        F::Output: std::fmt::Debug,
    {
        tokio::select! {
            biased;
            pkt = rx.recv() => assert!(pkt.is_some(), "RF writer channel closed unexpectedly"),
            res = fut => panic!("RPC future completed before outbound RF packet: {res:?}"),
        }
    }

    #[tokio::test]
    async fn test_poll_internal_clears_pending_poll_a_on_send_error() {
        let svc = test_service();
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);

        let err = svc.poll_internal(&tx).await.unwrap_err();
        assert!(err.contains("Failed to send poll command"), "unexpected err: {err}");
        assert!(svc.pending.lock().poll_a.is_none());
    }

    #[tokio::test]
    async fn test_poll_internal_clears_pending_select_on_send_error() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fut = Box::pin(svc.poll_internal(&tx));

        drive_until_tx(&mut fut, &mut rx).await;
        drop(rx);
        let (_, responder) = svc.pending.lock().poll_a.take().unwrap();
        responder.send(7).unwrap();

        let err = fut.await.unwrap_err();
        assert!(err.contains("Failed to send select command"), "unexpected err: {err}");
        assert!(svc.pending.lock().select.is_none());
    }

    #[tokio::test]
    async fn test_send_apdu_clears_pending_responder_on_send_error() {
        let svc = test_service();
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);

        let err = svc.send_apdu_packet(&tx, 3, vec![0x00, 0xA4]).await.unwrap_err();
        assert_eq!(err.code(), RpcStatusCode::INTERNAL);
        assert!(svc.pending.lock().apdus.is_empty());
    }

    #[tokio::test]
    async fn test_send_broadcast_clears_pending_any_on_send_error() {
        let svc = test_service();
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);

        let err = svc.send_broadcast_packet(&tx, sample_broadcast_packet(), 500).await.unwrap_err();
        assert_eq!(err.code(), RpcStatusCode::INTERNAL);
        assert!(svc.pending.lock().any.is_none());
    }

    #[tokio::test]
    async fn test_send_broadcast_clears_pending_any_on_timeout() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let res = svc.send_broadcast_packet(&tx, sample_broadcast_packet(), 1).await;
        assert!(res.is_ok());
        assert!(rx.try_recv().is_ok());
        assert!(svc.pending.lock().any.is_none());
    }

    #[tokio::test]
    async fn test_canceled_poll_internal_clears_pending_poll_a() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fut = Box::pin(svc.poll_internal(&tx));

        drive_until_tx(&mut fut, &mut rx).await;
        drop(fut);

        assert!(svc.pending.lock().poll_a.is_none());
    }

    #[tokio::test]
    async fn test_canceled_poll_internal_clears_pending_select() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fut = Box::pin(svc.poll_internal(&tx));

        drive_until_tx(&mut fut, &mut rx).await;
        let (_, responder) = svc.pending.lock().poll_a.take().unwrap();
        responder.send(7).unwrap();
        drive_until_tx(&mut fut, &mut rx).await;
        assert!(svc.pending.lock().select.is_some());
        drop(fut);

        assert!(svc.pending.lock().select.is_none());
    }

    #[tokio::test]
    async fn test_canceled_send_apdu_clears_pending_responder() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fut = Box::pin(svc.send_apdu_packet(&tx, 3, vec![0x00, 0xA4]));

        drive_until_tx(&mut fut, &mut rx).await;
        drop(fut);

        assert!(svc.pending.lock().apdus.is_empty());
    }

    #[tokio::test]
    async fn test_canceled_send_broadcast_clears_pending_any() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fut =
            Box::pin(svc.send_broadcast_packet(&tx, sample_broadcast_packet(), 10_000_000));

        drive_until_tx(&mut fut, &mut rx).await;
        assert!(svc.pending.lock().any.is_some());
        drop(fut);

        assert!(svc.pending.lock().any.is_none());
    }

    #[tokio::test]
    async fn test_canceled_superseded_apdu_preserves_newer_responder() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let mut call1 = Box::pin(svc.send_apdu_packet(&tx, 3, vec![0x00, 0xA4]));
        drive_until_tx(&mut call1, &mut rx).await;

        let mut call2 = Box::pin(svc.send_apdu_packet(&tx, 3, vec![0x00, 0xB0]));
        drive_until_tx(&mut call2, &mut rx).await;

        // Dropping call1 exercises Drop cleanup with a stale token.
        drop(call1);
        let (_, responder) = svc.pending.lock().apdus.remove(&3).unwrap();
        responder.send(sample_apdu_response(3, vec![0x90, 0x00])).unwrap();

        let reply = call2.await.unwrap();
        assert_eq!(reply.data, vec![0x90, 0x00]);
    }

    #[tokio::test]
    async fn test_superseded_apdu_completion_preserves_newer_responder() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let mut call1 = Box::pin(svc.send_apdu_packet(&tx, 3, vec![0x00, 0xA4]));
        drive_until_tx(&mut call1, &mut rx).await;

        let mut call2 = Box::pin(svc.send_apdu_packet(&tx, 3, vec![0x00, 0xB0]));
        drive_until_tx(&mut call2, &mut rx).await;

        let err = call1.await.unwrap_err();
        assert_eq!(err.code(), RpcStatusCode::DEADLINE_EXCEEDED);
        let (_, responder) = svc.pending.lock().apdus.remove(&3).unwrap();
        responder.send(sample_apdu_response(3, vec![0x90, 0x00])).unwrap();

        let reply = call2.await.unwrap();
        assert_eq!(reply.data, vec![0x90, 0x00]);
    }

    #[tokio::test]
    async fn test_canceled_superseded_poll_preserves_newer_responder() {
        let svc = test_service();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let mut call1 = Box::pin(svc.poll_internal(&tx));
        drive_until_tx(&mut call1, &mut rx).await;

        let mut call2 = Box::pin(svc.poll_internal(&tx));
        drive_until_tx(&mut call2, &mut rx).await;

        drop(call1);
        assert!(svc.pending.lock().poll_a.is_some());
    }
}
