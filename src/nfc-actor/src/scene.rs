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
    future::pending,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use bytes::Bytes;
use casimir::{Casimir, Id, NciPacket, RfFilter, packets::rf};
use futures::StreamExt;
use netsim_model::Position;
use parking_lot::Mutex;
use pdl_runtime::Packet;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream},
    sync::{mpsc, oneshot},
    task::AbortHandle,
};
use tokio_util::codec::FramedRead;
use tracing::debug;

use crate::{service::NciCodec, stats::NfcStats};

const RF_LENGTH_HEADER_LEN: usize = size_of::<u16>();

/// Maximum physical proximity threshold (meters) for peer-to-peer NFC.
const PROXIMITY_THRESHOLD_METERS: f32 = 0.04;

type Controllers = Arc<Mutex<HashMap<Id, ControllerRfPolicy>>>;

/// Reads little-endian `u16` length-prefixed RF packets from an async stream.
pub struct RfReader<R> {
    socket: R,
}

impl<R: AsyncRead + Unpin> RfReader<R> {
    pub fn new(socket: R) -> Self {
        Self { socket }
    }

    pub async fn read(&mut self) -> io::Result<Vec<u8>> {
        let mut header_bytes = [0u8; RF_LENGTH_HEADER_LEN];
        self.socket.read_exact(&mut header_bytes).await?;
        let mut packet_bytes = vec![0u8; usize::from(u16::from_le_bytes(header_bytes))];
        self.socket.read_exact(&mut packet_bytes).await?;
        Ok(packet_bytes)
    }
}

/// Writes little-endian `u16` length-prefixed RF packets to an async stream.
pub struct RfWriter<W> {
    socket: W,
}

impl<W: AsyncWrite + Unpin> RfWriter<W> {
    pub fn new(socket: W) -> Self {
        Self { socket }
    }

    pub async fn write(&mut self, packet: &[u8]) -> io::Result<()> {
        let Ok(packet_length) = u16::try_from(packet.len()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("RF packet length {} exceeds {}", packet.len(), u16::MAX),
            ));
        };
        self.socket.write_all(&packet_length.to_le_bytes()).await?;
        self.socket.write_all(packet).await
    }
}

/// Per-controller RF enablement, position, and P2P counter handles.
pub struct ControllerRfPolicy {
    pub enabled: Arc<AtomicBool>,
    pub position: Position,
    pub p2p_tx_count: Arc<AtomicU64>,
    pub p2p_rx_count: Arc<AtomicU64>,
}

struct NetsimRfFilter {
    controllers: Controllers,
    nfc_stats: Arc<NfcStats>,
}

impl RfFilter for NetsimRfFilter {
    fn allow_tx(&self, sender: Id, _packet: &rf::RfPacket) -> bool {
        let controllers = self.controllers.lock();
        let Some(entry) = controllers.get(&sender) else {
            return true;
        };
        if !entry.enabled.load(Ordering::Acquire) {
            return false;
        }
        self.nfc_stats.incr_rf_taps_tx();
        entry.p2p_tx_count.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn allow_rx(&self, sender: Id, receiver: Id, _packet: &rf::RfPacket) -> bool {
        let controllers = self.controllers.lock();
        let Some(dst) = controllers.get(&receiver) else {
            return true;
        };
        if !dst.enabled.load(Ordering::Acquire) {
            return false;
        }
        let in_range = controllers
            .get(&sender)
            .is_none_or(|src| src.position.distance(&dst.position) <= PROXIMITY_THRESHOLD_METERS);
        if in_range {
            self.nfc_stats.incr_rf_taps_rx();
            dst.p2p_rx_count.fetch_add(1, Ordering::Relaxed);
        }
        in_range
    }
}

enum SceneCommand {
    AddController {
        stream: DuplexStream,
        policy: ControllerRfPolicy,
        resp: oneshot::Sender<anyhow::Result<Id>>,
    },
    AddRfStream {
        stream: DuplexStream,
        resp: oneshot::Sender<anyhow::Result<Id>>,
    },
    RemoveDevice {
        id: Id,
        resp: oneshot::Sender<anyhow::Result<()>>,
    },
}

/// Client to interact with the Netsim-wrapped Casimir scene.
#[derive(Clone)]
pub struct SceneClient {
    cmd_tx: mpsc::UnboundedSender<SceneCommand>,
    controllers: Controllers,
}

impl SceneClient {
    async fn request<T>(
        &self,
        name: &str,
        build: impl FnOnce(oneshot::Sender<anyhow::Result<T>>) -> SceneCommand,
    ) -> anyhow::Result<T> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(build(tx))
            .map_err(|err| anyhow::anyhow!("failed to send {name} command: {err}"))?;
        rx.await?
    }

    pub(crate) fn set_position(&self, id: Id, position: Position) {
        if let Some(entry) = self.controllers.lock().get_mut(&id) {
            entry.position = position;
        }
    }

    pub(crate) async fn add_controller(
        &self,
        stream: DuplexStream,
        policy: ControllerRfPolicy,
    ) -> anyhow::Result<Id> {
        self.request("AddController", |resp| SceneCommand::AddController { stream, policy, resp })
            .await
    }

    pub(crate) async fn add_rf_stream(&self, stream: DuplexStream) -> anyhow::Result<Id> {
        self.request("AddRfStream", |resp| SceneCommand::AddRfStream { stream, resp }).await
    }

    pub async fn remove_device(&self, id: Id) -> anyhow::Result<()> {
        self.request("RemoveDevice", |resp| SceneCommand::RemoveDevice { id, resp }).await
    }
}

enum InboundPacket {
    NciSegment(Bytes),
    RfBytes(Vec<u8>),
}

enum DeviceEvent {
    Packet(InboundPacket),
    Disconnected,
}

enum DeviceSink {
    Nci(mpsc::UnboundedSender<NciPacket>),
    Rf(mpsc::UnboundedSender<rf::RfPacket>),
}

struct DeviceConnection {
    sink: DeviceSink,
    reader: AbortHandle,
    writer: AbortHandle,
}

impl Drop for DeviceConnection {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

/// Async event loop driving a synchronous sans-I/O [`Casimir`] scene.
pub struct NetsimScene {
    casimir: Casimir,
    cmd_rx: mpsc::UnboundedReceiver<SceneCommand>,
    event_tx: mpsc::UnboundedSender<(Id, DeviceEvent)>,
    event_rx: mpsc::UnboundedReceiver<(Id, DeviceEvent)>,
    connections: HashMap<Id, DeviceConnection>,
    controllers: Controllers,
    nfc_stats: Arc<NfcStats>,
}

impl NetsimScene {
    pub fn new(nfc_stats: Arc<NfcStats>) -> (Self, SceneClient) {
        let controllers = Arc::new(Mutex::new(HashMap::new()));
        let filter =
            NetsimRfFilter { controllers: controllers.clone(), nfc_stats: nfc_stats.clone() };
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let scene = Self {
            casimir: Casimir::with_rf_filter(Box::new(filter)),
            cmd_rx,
            event_tx,
            event_rx,
            connections: HashMap::new(),
            controllers: controllers.clone(),
            nfc_stats,
        };
        (scene, SceneClient { cmd_tx, controllers })
    }

    pub async fn run(mut self) {
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break;
                    };
                    self.handle_command(cmd);
                }
                now = Self::wait_for_tick(self.casimir.next_deadline()) => {
                    self.casimir.tick(now);
                }
                Some((id, event)) = self.event_rx.recv() => {
                    self.handle_event(id, event);
                }
            }
            self.drain_outputs();
        }
    }

    fn now() -> Instant {
        tokio::time::Instant::now().into_std()
    }

    async fn wait_for_tick(deadline: Option<Instant>) -> Instant {
        match deadline {
            Some(deadline) => {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                Self::now().max(deadline)
            }
            None => pending().await,
        }
    }

    fn handle_command(&mut self, cmd: SceneCommand) {
        match cmd {
            SceneCommand::AddController { stream, policy, resp } => {
                let res = self.casimir.add_controller(Self::now());
                if let Ok(&id) = res.as_ref() {
                    self.controllers.lock().insert(id, policy);
                    self.attach_nci(id, stream);
                }
                let _ = resp.send(res.map_err(Into::into));
            }
            SceneCommand::AddRfStream { stream, resp } => {
                let res = self.casimir.add_rf_device();
                if let Ok(&id) = res.as_ref() {
                    self.attach_rf_stream(id, stream);
                }
                let _ = resp.send(res.map_err(Into::into));
            }
            SceneCommand::RemoveDevice { id, resp } => {
                self.remove_device(id, Self::now());
                let _ = resp.send(Ok(()));
            }
        }
    }

    fn attach_nci(&mut self, id: Id, stream: DuplexStream) {
        let (rx, mut tx) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<NciPacket>();

        let reader_tx = self.event_tx.clone();
        let reader = tokio::spawn(async move {
            let mut framed = FramedRead::new(rx, NciCodec);
            while let Some(Ok(seg)) = framed.next().await {
                if reader_tx
                    .send((id, DeviceEvent::Packet(InboundPacket::NciSegment(seg))))
                    .is_err()
                {
                    return;
                }
            }
            let _ = reader_tx.send((id, DeviceEvent::Disconnected));
        })
        .abort_handle();

        let writer_tx = self.event_tx.clone();
        let writer = tokio::spawn(async move {
            while let Some(segment) = out_rx.recv().await {
                if tx.write_all(&segment).await.is_err() {
                    let _ = writer_tx.send((id, DeviceEvent::Disconnected));
                    break;
                }
            }
        })
        .abort_handle();

        self.connections
            .insert(id, DeviceConnection { sink: DeviceSink::Nci(out_tx), reader, writer });
    }

    fn attach_rf_stream(&mut self, id: Id, stream: DuplexStream) {
        let (rx, tx) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<rf::RfPacket>();

        let reader_tx = self.event_tx.clone();
        let reader = tokio::spawn(async move {
            let mut reader = RfReader::new(rx);
            while let Ok(bytes) = reader.read().await {
                if reader_tx.send((id, DeviceEvent::Packet(InboundPacket::RfBytes(bytes)))).is_err()
                {
                    return;
                }
            }
            let _ = reader_tx.send((id, DeviceEvent::Disconnected));
        })
        .abort_handle();

        let writer_tx = self.event_tx.clone();
        let writer = tokio::spawn(async move {
            let mut writer = RfWriter::new(tx);
            while let Some(packet) = out_rx.recv().await {
                if let Ok(bytes) = packet.encode_to_vec()
                    && writer.write(&bytes).await.is_ok()
                {
                    continue;
                }
                let _ = writer_tx.send((id, DeviceEvent::Disconnected));
                break;
            }
        })
        .abort_handle();

        self.connections
            .insert(id, DeviceConnection { sink: DeviceSink::Rf(out_tx), reader, writer });
    }

    fn handle_event(&mut self, id: Id, event: DeviceEvent) {
        if !self.connections.contains_key(&id) {
            return;
        }
        let now = Self::now();
        let DeviceEvent::Packet(packet) = event else {
            debug!(id, "Dropping disconnected Casimir device");
            self.remove_device(id, now);
            return;
        };
        let (is_rf, result) = match packet {
            InboundPacket::NciSegment(seg) => (false, self.casimir.handle_nci(id, &seg, now)),
            InboundPacket::RfBytes(bytes) => (true, self.casimir.handle_rf_bytes(id, &bytes, now)),
        };
        if let Err(error) = result {
            debug!(id, %error, "Dropping Casimir device after packet error");
            if is_rf {
                self.nfc_stats.incr_rf_error();
            }
            self.remove_device(id, now);
        }
    }

    fn remove_device(&mut self, id: Id, now: Instant) {
        self.connections.remove(&id);
        self.controllers.lock().remove(&id);
        self.casimir.remove_device(id, now);
    }

    fn drain_outputs(&mut self) {
        for (id, segment) in self.casimir.drain_nci() {
            if let Some(DeviceConnection { sink: DeviceSink::Nci(tx), .. }) =
                self.connections.get(&id)
            {
                let _ = tx.send(segment);
            }
        }
        for (id, packet) in self.casimir.drain_rf() {
            if let Some(DeviceConnection { sink: DeviceSink::Rf(tx), .. }) =
                self.connections.get(&id)
                && tx.send(packet).is_err()
            {
                self.nfc_stats.incr_rf_error();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field_on_packet(sender: Id, receiver: Id) -> rf::RfPacket {
        rf::FieldInfo {
            sender,
            receiver,
            technology: rf::Technology::NfcA,
            protocol: rf::Protocol::Undetermined,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level: 10,
            field_status: rf::FieldStatus::FieldOn,
        }
        .try_into()
        .unwrap()
    }

    fn test_policy(x: f32) -> ControllerRfPolicy {
        ControllerRfPolicy {
            enabled: Arc::new(AtomicBool::new(true)),
            position: Position { x, y: 0.0, z: 0.0 },
            p2p_tx_count: Arc::new(AtomicU64::new(0)),
            p2p_rx_count: Arc::new(AtomicU64::new(0)),
        }
    }

    #[tokio::test]
    async fn rf_reader_writer_round_trip() {
        let (rx, tx) = tokio::io::duplex(64);
        let payload = [0x12u8, 0x34, 0x56, 0x78];
        RfWriter::new(tx).write(&payload).await.unwrap();
        let decoded = RfReader::new(rx).read().await.unwrap();
        assert_eq!(decoded, payload);
    }

    #[tokio::test]
    async fn rf_writer_rejects_payload_exceeding_u16_max() {
        let mut buf = Vec::new();
        let oversized = vec![0xAAu8; usize::from(u16::MAX) + 1];
        let err = RfWriter::new(io::Cursor::new(&mut buf)).write(&oversized).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(buf.as_slice(), []);
    }

    #[tokio::test]
    async fn rf_stream_drop_notifies_peer_with_link_loss() {
        let (scene, client) = NetsimScene::new(Arc::new(NfcStats::new()));
        let scene_task = tokio::spawn(scene.run());

        let (peer_a_io, scene_a_io) = tokio::io::duplex(256);
        let (peer_b_io, scene_b_io) = tokio::io::duplex(256);
        let peer_a_id = client.add_rf_stream(scene_a_io).await.unwrap();
        let peer_b_id = client.add_rf_stream(scene_b_io).await.unwrap();
        let (peer_a_rx, peer_a_tx) = tokio::io::split(peer_a_io);
        let (peer_b_rx, _peer_b_tx) = tokio::io::split(peer_b_io);
        let mut writer_a = RfWriter::new(peer_a_tx);
        let mut reader_b = RfReader::new(peer_b_rx);

        let raw = field_on_packet(peer_a_id, peer_b_id).encode_to_vec().unwrap();
        writer_a.write(&raw).await.unwrap();
        let received = rf::RfPacket::decode_full(&reader_b.read().await.unwrap()).unwrap();
        assert_eq!(received.sender(), peer_a_id);
        assert_eq!(received.packet_type(), rf::RfPacketType::FieldInfo);

        drop((peer_a_rx, writer_a));
        let link_loss = rf::RfPacket::decode_full(&reader_b.read().await.unwrap()).unwrap();
        let rf::RfPacketChild::DeactivateNotification(ntf) = link_loss.specialize().unwrap() else {
            panic!("expected DeactivateNotification, got {:?}", link_loss.packet_type());
        };
        assert_eq!(ntf.sender(), peer_a_id);
        assert_eq!(ntf.reason(), rf::DeactivateReason::RfLinkLoss);

        scene_task.abort();
    }

    fn new_filter(
        a: ControllerRfPolicy,
        b: ControllerRfPolicy,
    ) -> (SceneClient, NetsimRfFilter, Arc<NfcStats>) {
        let stats = Arc::new(NfcStats::new());
        let (_scene, client) = NetsimScene::new(stats.clone());
        client.controllers.lock().extend([(0, a), (1, b)]);
        let controllers = client.controllers.clone();
        (client, NetsimRfFilter { controllers, nfc_stats: stats.clone() }, stats)
    }

    #[test]
    fn allow_tx_counts_enabled_controller() {
        let p0 = test_policy(0.0);
        let tx0 = p0.p2p_tx_count.clone();
        let (_, filter, stats) = new_filter(p0, test_policy(0.0));
        assert!(filter.allow_tx(0, &field_on_packet(0, 1)));
        assert_eq!((tx0.load(Ordering::Relaxed), stats.to_proto().rf_taps_tx()), (1, 1));
    }

    #[test]
    fn allow_rx_rejects_out_of_range_until_position_update() {
        let p1 = test_policy(0.10);
        let rx1 = p1.p2p_rx_count.clone();
        let (client, filter, stats) = new_filter(test_policy(0.0), p1);
        let pkt = field_on_packet(0, 1);
        assert!(!filter.allow_rx(0, 1, &pkt));
        assert_eq!(rx1.load(Ordering::Relaxed), 0);
        client.set_position(1, Position { x: 0.02, y: 0.0, z: 0.0 });
        assert!(filter.allow_rx(0, 1, &pkt));
        assert_eq!((rx1.load(Ordering::Relaxed), stats.to_proto().rf_taps_rx()), (1, 1));
    }

    #[test]
    fn disabled_controller_blocks_tx_and_rx() {
        let (p0, p1) = (test_policy(0.0), test_policy(0.0));
        let (en0, en1) = (p0.enabled.clone(), p1.enabled.clone());
        let (_, filter, _) = new_filter(p0, p1);
        let pkt = field_on_packet(0, 1);
        en0.store(false, Ordering::Release);
        assert!(!filter.allow_tx(0, &pkt));
        en0.store(true, Ordering::Release);
        en1.store(false, Ordering::Release);
        assert!(!filter.allow_rx(0, 1, &pkt));
    }

    #[tokio::test]
    async fn remove_device_clears_controller_policy() {
        let stats = Arc::new(NfcStats::new());
        let (scene, client) = NetsimScene::new(stats.clone());
        let filter = NetsimRfFilter { controllers: client.controllers.clone(), nfc_stats: stats };
        let task = tokio::spawn(scene.run());
        let ((_a, sa), (_b, sb)) = (tokio::io::duplex(64), tokio::io::duplex(64));
        let a = client.add_controller(sa, test_policy(0.0)).await.unwrap();
        let b = client.add_controller(sb, test_policy(0.10)).await.unwrap();
        let pkt = field_on_packet(a, b);
        assert!(!filter.allow_rx(a, b, &pkt));
        client.remove_device(b).await.unwrap();
        assert!(filter.allow_rx(a, b, &pkt));
        task.abort();
    }

    #[tokio::test]
    async fn invalid_rf_bytes_increment_rf_errors() {
        let stats = Arc::new(NfcStats::new());
        let (scene, client) = NetsimScene::new(stats.clone());
        let task = tokio::spawn(scene.run());
        let (peer_io, scene_io) = tokio::io::duplex(64);
        let (_rx, tx) = tokio::io::split(peer_io);
        client.add_rf_stream(scene_io).await.unwrap();
        RfWriter::new(tx).write(&[0xff]).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while stats.to_proto().rf_errors() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(stats.to_proto().rf_errors(), 1);
        task.abort();
    }
}
