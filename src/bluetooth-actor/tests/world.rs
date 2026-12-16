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

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use actor_framework::{Context, FrameworkError, ResourceClient, ResourceRequest};
use bluetooth_actor::{BluetoothActor, BluetoothClient, BluetoothError};
use bytes::Bytes;
use common::util::{
    netsim_logger::ErrorStatsTable,
    scanner_util::{ScanResult, parse_hci_scan_report},
};
use device_actor::{DeviceAction, DeviceActionResult, DeviceActor, client::DeviceClient};
use netsim_model::{
    AdvertiseData, AdvertiseDataUpdate, AdvertiseSettings, AdvertiseSettingsUpdate,
    AdvertiseTxPower, AvdMacSnapshot, BeaconParams, BleBeacon, BleBeaconUpdate, BluetoothMode,
    BluetoothUpdate, Chip, ChipClient, ChipCreate, ChipId, ChipUpdate, ChipVariant,
    ChipVariantUpdate, DeviceId, DeviceParams, Interval, PacketSink, PacketStream, ScannerParams,
    TxPower,
};
use netsim_proto::{hci_packet::hcipacket::PacketType, protobuf::Enum};
use tokio::{sync::mpsc, task::JoinHandle};
use tracing::{info, warn};
use zerocopy::{Immutable, IntoBytes, KnownLayout};

/// Records stream removals and task aborts requested by lifecycle hooks.
#[derive(Default)]
pub(crate) struct RecordingContext {
    pub(crate) removed_streams: Vec<ChipId>,
    pub(crate) aborted_tasks: Vec<ChipId>,
}

impl Context<BluetoothActor> for RecordingContext {
    fn set_interval(&mut self, _: std::time::Duration) {
        unimplemented!()
    }

    fn add_stream(&mut self, _: ChipId, _: actor_framework::BoxStream) {
        unimplemented!()
    }

    fn remove_stream(&mut self, id: ChipId) {
        self.removed_streams.push(id);
    }

    fn add_typed_stream(
        &mut self,
        _: usize,
        _: actor_framework::BoxTypedStream<bluetooth_actor::BluetoothEvent>,
    ) {
        unimplemented!()
    }

    fn remove_typed_stream(&mut self, _: usize) {
        unimplemented!()
    }

    fn spawn(&mut self, _: ChipId, _: futures::future::BoxFuture<'static, ChipId>) {
        unimplemented!()
    }

    fn abort(&mut self, id: ChipId) {
        self.aborted_tasks.push(id);
    }

    fn shutdown(&mut self) {
        unimplemented!()
    }

    fn run_later(
        &mut self,
        _: std::time::Duration,
        _: actor_framework::TimerCallback<BluetoothActor>,
    ) -> actor_framework::TimerKey {
        unimplemented!()
    }

    fn cancel_timer(&mut self, _: actor_framework::TimerKey) {
        unimplemented!()
    }
}

/// Creates a standalone `BluetoothActor` with no registered chips.
pub(crate) fn given_actor_without_chips() -> BluetoothActor {
    let (device_tx, _device_rx) = mpsc::channel(10);
    let device_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
    BluetoothActor::new(device_client, false)
}

/// Wraps a `PacketSink` and records whether `close()` was called on it.
struct CloseTrackingSink {
    inner: PacketSink,
    closed: Arc<AtomicBool>,
}

impl futures::Sink<bytes::Bytes> for CloseTrackingSink {
    type Error = std::io::Error;

    fn poll_ready(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        self.inner.as_mut().poll_ready(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, item: bytes::Bytes) -> Result<(), Self::Error> {
        self.inner.as_mut().start_send(item)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        self.inner.as_mut().poll_flush(cx)
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        self.closed.store(true, Ordering::SeqCst);
        self.inner.as_mut().poll_close(cx)
    }
}

/// The BDD World for Bluetooth Actor tests.
pub struct World {
    /// The Bluetooth Client under test.
    pub client: BluetoothClient,
    /// The mocked or real DeviceClient for interactions.
    pub _device_client: DeviceClient,
    /// The background task running the actor (dropped on World drop).
    pub actor_task: JoinHandle<()>,
    /// Counter for generating unique ChipIds in tests.
    pub chip_id_counter: u32,
    /// The ID of the simulated device.
    pub device_id: DeviceId,
    /// Map of chip names to their IDs.
    pub chips: HashMap<String, ChipId>,
    /// Map of chip names to their stream senders (to inject packets).
    pub streams: HashMap<String, mpsc::Sender<bytes::Bytes>>,
    /// Map of chip names to their sink receivers (to capture packets).
    pub sinks: HashMap<String, mpsc::Receiver<Vec<u8>>>,
    /// Map of chip names to flags recording whether their packet sink was closed.
    sink_closed: HashMap<String, Arc<AtomicBool>>,
    /// Optional receiver capturing async back-update requests sent to `DeviceActor`.
    device_rx: Option<mpsc::Receiver<ResourceRequest<DeviceActor>>>,
    /// Keeps mock stream senders alive for stream-backed device chip tests.
    mock_stream_txs: Vec<mpsc::Sender<Bytes>>,
}

impl World {
    /// Creates a new World instance.
    pub fn new() -> Self {
        Self::new_configured(true, false)
    }

    pub fn new_with_device_actions(allow_address_reuse: bool) -> Self {
        Self::new_configured(allow_address_reuse, true)
    }

    fn new_configured(allow_address_reuse: bool, capture_device_actions: bool) -> Self {
        netsim_testing::setup(None);
        let (device_tx, device_rx) = mpsc::channel(32);
        // Use real DeviceClient for integration testing.
        let resource_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        let (actor, client) = bluetooth_actor::new();
        let resource_client_clone = resource_client.clone();
        let _client_clone = client.clone();

        let actor_task = tokio::spawn(async move {
            actor
                .with_stall_threshold(std::time::Duration::from_secs(60))
                .run(BluetoothActor::new(resource_client_clone, !allow_address_reuse))
                .await;
        });

        World {
            client,
            _device_client: resource_client,
            actor_task,
            chip_id_counter: 0,
            device_id: DeviceId(1),
            chips: HashMap::new(),
            streams: HashMap::new(),
            sinks: HashMap::new(),
            sink_closed: HashMap::new(),
            device_rx: capture_device_actions.then_some(device_rx),
            mock_stream_txs: Vec::new(),
        }
    }

    async fn create_device_chip_on(
        client: &BluetoothClient,
        id: ChipId,
        address: &str,
        device_name: Option<&str>,
        packet_stream: Option<PacketStream>,
        avd_mac: Option<AvdMacSnapshot>,
    ) -> Result<String, FrameworkError<BluetoothError>> {
        let mut chip = Chip::new_test_ble(format!("dev-{}", id.0));
        (chip.id, chip.device_id) = (id.0, DeviceId(id.0));
        let mut bt = netsim_model::Bluetooth { address: address.into(), ..Default::default() };
        bt.mode = BluetoothMode::Device(DeviceParams {});
        chip.variant = Some(ChipVariant::Bluetooth(Box::new(bt)));
        let req = ChipCreate {
            packet_stream,
            packet_sink: None,
            chip,
            device_name: device_name.map(str::to_string),
            avd_mac,
        };
        client.0.create_with_id(id, req).await?;
        match client.0.get(id).await?.and_then(|c| c.variant) {
            Some(ChipVariant::Bluetooth(bt)) => Ok(bt.address),
            other => panic!("expected Bluetooth variant, got {other:?}"),
        }
    }

    pub async fn when_create_device_chip(
        &mut self,
        address: &str,
        device_name: Option<&str>,
    ) -> Result<(ChipId, String), FrameworkError<BluetoothError>> {
        let id = self.next_chip_id();
        let addr =
            Self::create_device_chip_on(&self.client, id, address, device_name, None, None).await?;
        Ok((id, addr))
    }

    pub async fn when_create_stream_device_chip(
        &mut self,
        address: &str,
        device_name: Option<&str>,
    ) -> Result<(ChipId, String), FrameworkError<BluetoothError>> {
        self.when_create_stream_device_chip_with_avd(None, address, device_name, None).await
    }

    pub async fn when_create_stream_device_chip_with_avd(
        &mut self,
        id: Option<ChipId>,
        address: &str,
        device_name: Option<&str>,
        avd_mac: Option<AvdMacSnapshot>,
    ) -> Result<(ChipId, String), FrameworkError<BluetoothError>> {
        let id = id.unwrap_or_else(|| self.next_chip_id());
        let (stream, tx) = netsim_testing::mock_stream();
        self.mock_stream_txs.push(tx);
        Self::create_device_chip_on(&self.client, id, address, device_name, Some(stream), avd_mac)
            .await
            .map(|addr| (id, addr))
    }

    pub async fn when_shutdown_actor(self) {
        self.client.shutdown().await.expect("shutdown BluetoothActor");
        tokio::time::timeout(std::time::Duration::from_secs(5), self.actor_task)
            .await
            .expect("BluetoothActor shutdown timeout")
            .expect("BluetoothActor task panicked");
    }

    pub async fn then_device_receives_chip_address(&mut self) -> (DeviceId, ChipId, String) {
        let rx = self.device_rx.as_mut().expect("device_rx not enabled");
        let req = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for NotifyChipAddress")
            .expect("device_rx closed");
        match req {
            ResourceRequest::Action {
                action: DeviceAction::NotifyChipAddress(d, c, a),
                respond_to,
                ..
            } => {
                let _ = respond_to.send(Ok(DeviceActionResult::Success));
                (d, c, a)
            }
            other => panic!("expected NotifyChipAddress, got {other:?}"),
        }
    }

    /// Helper to get a fresh Chip ID.
    pub fn next_chip_id(&mut self) -> ChipId {
        self.chip_id_counter += 1;
        ChipId(self.chip_id_counter)
    }

    /// Internal helper to create and register a chip
    async fn create_chip_with_properties(
        &mut self,
        name: &str,
        mode: BluetoothMode,
        bt_properties: netsim_model::BtControllerProperties,
        packet_stream: Option<PacketStream>,
        packet_sink: Option<PacketSink>,
        device_id: DeviceId,
    ) -> ChipId {
        let id = self.next_chip_id();
        // Use two octets for the chip ID to support up to 65535 chips.
        let address = format!("60:70:80:90:{:02X}:{:02X}", (id.0 >> 8) & 0xFF, id.0 & 0xFF);

        let mut chip = Chip::new_test_ble(name);
        chip.id = id.0;
        chip.device_id = device_id;
        chip.product_name = name.to_string();
        let preset = bt_properties.preset.clone();
        chip.variant = Some(ChipVariant::Bluetooth(Box::new(netsim_model::Bluetooth {
            low_energy: Default::default(),
            classic: Default::default(),
            address,
            bt_properties: netsim_model::Controller::from(bt_properties),
            preset,
            mode,
        })));

        let params =
            ChipCreate { packet_stream, packet_sink, chip, device_name: None, avd_mac: None };

        if let Err(e) = self.client.0.create_with_id(id, params).await {
            panic!("Failed to create chip {name}: {e:?}");
        }

        self.chips.insert(name.to_string(), id);
        id
    }

    /// Internal helper to create and register a chip with default controller properties
    async fn create_chip(
        &mut self,
        name: &str,
        mode: BluetoothMode,
        packet_stream: Option<PacketStream>,
        packet_sink: Option<PacketSink>,
        device_id: DeviceId,
    ) -> ChipId {
        self.create_chip_with_properties(
            name,
            mode,
            netsim_model::BtControllerProperties::default(),
            packet_stream,
            packet_sink,
            device_id,
        )
        .await
    }

    // --- Given Steps ---

    /// Creates a Bluetooth chip in Device mode with a given name.
    /// The stream and sink are automatically created and managed by the World.
    pub async fn given_device(&mut self, name: &str) {
        self.given_created_device_chip_with_properties(
            name,
            netsim_model::BtControllerProperties::default(),
        )
        .await;
    }

    async fn create_device_chip_with_sink(
        &mut self,
        name: &str,
        bt_properties: netsim_model::BtControllerProperties,
        sink: PacketSink,
    ) {
        if self.chips.contains_key(name) {
            panic!("Chip with name '{name}' already exists");
        }

        let (stream, stream_tx) = crate::test_utils::mock_stream();

        self.create_chip_with_properties(
            name,
            BluetoothMode::Device(DeviceParams {}),
            bt_properties,
            Some(stream),
            Some(sink),
            self.device_id,
        )
        .await;

        self.streams.insert(name.to_string(), stream_tx);
    }

    /// Creates a Bluetooth chip in Device mode with custom controller properties.
    pub async fn given_created_device_chip_with_properties(
        &mut self,
        name: &str,
        bt_properties: netsim_model::BtControllerProperties,
    ) {
        let (sink, sink_rx) = crate::test_utils::mock_sink();
        let closed = Arc::new(AtomicBool::new(false));
        let sink: PacketSink =
            Box::pin(CloseTrackingSink { inner: sink, closed: Arc::clone(&closed) });
        self.create_device_chip_with_sink(name, bt_properties, sink).await;
        self.sinks.insert(name.to_string(), sink_rx);
        self.sink_closed.insert(name.to_string(), closed);
    }

    /// Creates a Bluetooth chip in Device mode backed by a SinkMapErr-wrapped broken sink.
    pub async fn given_device_with_broken_sink(&mut self, name: &str) {
        self.create_device_chip_with_sink(
            name,
            netsim_model::BtControllerProperties::default(),
            netsim_testing::mock_broken_sink(),
        )
        .await;
    }

    pub async fn given_slow_device(&mut self, name: &str, delay: tokio::time::Duration) {
        let (sink, mut sink_rx) = crate::test_utils::mock_sink();

        // Spawn a background task to slow down the reading from the packet sink.
        let (slow_tx, slow_rx) = tokio::sync::mpsc::channel(100);
        tokio::spawn(async move {
            while let Some(packet) = sink_rx.recv().await {
                tokio::time::sleep(delay).await; // 👈 Continuous slow consumer!
                let _ = slow_tx.send(packet).await;
            }
        });

        self.create_device_chip_with_sink(
            name,
            netsim_model::BtControllerProperties::default(),
            sink,
        )
        .await;
        self.sinks.insert(name.to_string(), slow_rx);
    }

    /// Internal helper to wait for actor state to settle and drain pending
    /// packets from all sinks.
    async fn settle_and_drain_sinks(&mut self) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        for sink in self.sinks.values_mut() {
            while sink.try_recv().is_ok() {}
        }
    }

    /// Internal helper to receive the next scan report matching beacon name
    /// and optional event type.
    async fn receive_beacon_report_matching(
        &mut self,
        scanner_name: &str,
        beacon_name: &str,
        expected_event_type: Option<u8>,
    ) -> ScanResult {
        let beacon_id = *self
            .chips
            .get(beacon_name)
            .unwrap_or_else(|| panic!("Beacon '{beacon_name}' not found"));
        let expected_byte_4 = ((beacon_id.0 >> 8) & 0xFF) as u8;
        let expected_byte_5 = (beacon_id.0 & 0xFF) as u8;

        let timeout = std::time::Duration::from_secs(3);
        tokio::time::timeout(timeout, async {
            loop {
                let packet = self.receive_packet(scanner_name).await;
                if let Ok(reports) = parse_hci_scan_report(&packet)
                    && let Some(report) = reports.into_iter().find(|r| {
                        r.mac[4] == expected_byte_4
                            && r.mac[5] == expected_byte_5
                            && expected_event_type.is_none_or(|et| r.event_type == et)
                    })
                {
                    return report;
                }
            }
        })
        .await
        .unwrap_or_else(|_err| {
            panic!(
                "Timed out waiting for report from '{beacon_name}' on scanner '{scanner_name}' \
                 (event_type: {expected_event_type:?})"
            )
        })
    }

    /// Internal helper to create a beacon chip
    async fn create_beacon_chip(
        &mut self,
        name: &str,
        address: Option<String>,
        tx_power: Option<AdvertiseTxPower>,
    ) {
        let id_val = self.chip_id_counter + 1;
        // Use two octets for the ID_VAL to support more than 255 beacons.
        let address = address.unwrap_or_else(|| {
            format!("00:00:00:00:{:02x}:{:02x}", (id_val >> 8) & 0xFF, id_val & 0xFF)
        });

        let settings = Some(AdvertiseSettings {
            tx_power: tx_power.map(TxPower::TxPowerLevel),
            scannable: true,
            ..Default::default()
        });

        let mode = BluetoothMode::Beacon(Box::new(BeaconParams {
            ble_beacon: BleBeacon { address, settings, ..Default::default() },
        }));

        // Use self.device_id for consistency (unless specific overridden device is
        // needed) If separation is needed, tests should explicitly set up
        // different World or device. For now, defaulting to self.device_id (1)
        // as used in other beacons.
        self.create_chip(name, mode, None, None, self.device_id).await;
    }

    /// Creates a Bluetooth chip in Beacon mode.
    pub async fn given_beacon(&mut self, name: &str) {
        self.create_beacon_chip(name, None, None).await;
    }

    /// Creates a Bluetooth chip in Beacon mode with default name and address.
    pub async fn when_create_beacon_with_defaults(&mut self) -> ChipId {
        let id = self.next_chip_id();
        let mode = BluetoothMode::Beacon(Box::new(BeaconParams {
            ble_beacon: BleBeacon {
                address: String::new(),
                settings: Some(AdvertiseSettings { scannable: true, ..Default::default() }),
                ..Default::default()
            },
        }));

        let mut chip = Chip::new_test_ble("");
        chip.id = id.0;
        chip.device_id = self.device_id;
        chip.variant = Some(ChipVariant::Bluetooth(Box::new(netsim_model::Bluetooth {
            low_energy: Default::default(),
            classic: Default::default(),
            address: String::new(),
            bt_properties: Default::default(),
            mode,
            ..Default::default()
        })));

        let params = ChipCreate {
            packet_stream: None,
            packet_sink: None,
            chip,
            device_name: None,
            avd_mac: None,
        };

        if let Err(e) = self.client.0.create_with_id(id, params).await {
            panic!("Failed to create default beacon: {e:?}");
        }
        id
    }

    /// Creates a Bluetooth chip in Beacon mode with a specific interval.
    pub async fn given_beacon_with_interval(&mut self, name: &str, interval: Interval) {
        let id_val = self.chip_id_counter + 1;
        let address = format!("00:00:00:00:{:02x}:{:02x}", (id_val >> 8) & 0xFF, id_val & 0xFF);
        let settings = Some(AdvertiseSettings {
            interval: Some(interval),
            scannable: true,
            ..Default::default()
        });
        let mode = BluetoothMode::Beacon(Box::new(BeaconParams {
            ble_beacon: BleBeacon { address, settings, ..Default::default() },
        }));
        self.create_chip(name, mode, None, None, self.device_id).await;
    }

    /// Creates a Bluetooth chip in Beacon mode with specified Tx Power.
    pub async fn given_beacon_with_tx_power(&mut self, name: &str, tx_power: &str) {
        let power_level = match tx_power {
            "UltraLow" => AdvertiseTxPower::UltraLow,
            "Low" => AdvertiseTxPower::Low,
            "Medium" => AdvertiseTxPower::Medium,
            "High" => AdvertiseTxPower::High,
            _ => panic!("Unknown Tx Power level: {tx_power}"),
        };

        self.create_beacon_chip(name, None, Some(power_level)).await;
    }

    pub async fn given_scanner(&mut self, name: &str) {
        if self.chips.contains_key(name) {
            panic!("Chip with name '{name}' already exists");
        }

        let (sink, sink_rx) = crate::test_utils::mock_sink();

        self.create_chip(
            name,
            BluetoothMode::Scanner(ScannerParams::default()),
            None,
            Some(sink),
            self.device_id,
        )
        .await;

        self.sinks.insert(name.to_string(), sink_rx);
    }

    pub async fn given_active_scanner(&mut self, name: &str) {
        if self.chips.contains_key(name) {
            panic!("Chip with name '{name}' already exists");
        }

        let (sink, sink_rx) = crate::test_utils::mock_sink();

        self.create_chip(
            name,
            BluetoothMode::Scanner(ScannerParams { active: true }),
            None,
            Some(sink),
            self.device_id,
        )
        .await;

        self.sinks.insert(name.to_string(), sink_rx);
    }

    /// Creates a beacon with 50ms interval at a specific initial position.
    pub async fn given_beacon_at(&mut self, name: &str, position: netsim_model::Position) {
        self.given_beacon_with_interval(name, Interval::Milliseconds(50)).await;
        self.when_update_chip_position(name, position).await;
        self.settle_and_drain_sinks().await;
    }

    /// Creates a non-scannable beacon at a specific initial position and
    /// tx_power.
    pub async fn given_non_scannable_beacon_at(
        &mut self,
        name: &str,
        position: netsim_model::Position,
        tx_power: TxPower,
    ) {
        let id = self.next_chip_id();
        let address = format!("60:70:80:90:{:02X}:{:02X}", (id.0 >> 8) & 0xFF, id.0 & 0xFF);

        let mut chip = Chip::new_test_ble(name);
        chip.id = id.0;
        chip.device_id = self.device_id;
        chip.pose.position = position;
        chip.variant = Some(ChipVariant::Bluetooth(Box::new(netsim_model::Bluetooth {
            address: address.clone(),
            mode: BluetoothMode::Beacon(Box::new(BeaconParams {
                ble_beacon: BleBeacon {
                    address,
                    settings: Some(AdvertiseSettings {
                        tx_power: Some(tx_power),
                        scannable: false,
                        interval: Some(Interval::Milliseconds(50)),
                        ..Default::default()
                    }),
                    adv_data: Some(AdvertiseData {
                        include_device_name: true,
                        ..Default::default()
                    }),
                    scan_response: None,
                },
            })),
            ..Default::default()
        })));

        self.client
            .0
            .create_with_id(
                id,
                ChipCreate {
                    packet_stream: None,
                    packet_sink: None,
                    chip,
                    device_name: None,
                    avd_mac: None,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("Failed to create non-scannable beacon '{name}': {e:?}"));

        self.chips.insert(name.to_string(), id);
        self.settle_and_drain_sinks().await;
    }

    // --- When Steps ---

    pub async fn when_delete_chip(
        &self,
        name: &str,
    ) -> Result<(), actor_framework::FrameworkError<BluetoothError>> {
        let id = *self.chips.get(name).expect("Chip not found");
        self.client.0.delete(id).await
    }

    /// Drops the stream sender for the given chip, simulating a stream closure.
    pub fn when_stream_dropped(&mut self, name: &str) {
        self.streams.remove(name).expect("Stream not found for chip");
    }

    /// Drives the actor loop with `yield_now()` plus actor round trips so any
    /// queued stream-close or task-close events finish running.
    pub(crate) async fn when_stream_drop_settles(&self) {
        for _ in 0..4 {
            tokio::task::yield_now().await;
            self.client.read_count_for_testing().await.expect("actor round trip");
        }
    }

    /// Drops the sink receiver for the given chip, simulating a sink closure.
    pub fn when_sink_dropped(&mut self, name: &str) {
        self.sinks.remove(name).expect("Sink not found for chip");
    }

    pub async fn when_update_chip_position(&self, name: &str, position: netsim_model::Position) {
        let id = *self.chips.get(name).expect("Chip not found");
        let update = ChipUpdate {
            pose: netsim_model::PoseUpdate { position: Some(position), orientation: None },
            ..Default::default()
        };
        self.client.0.update(id, update).await.expect("Failed to update chip");
    }

    /// Moves a beacon to a new position, settling Rootcanal and draining sinks.
    pub async fn when_beacon_moves_to(&mut self, name: &str, position: netsim_model::Position) {
        self.when_update_chip_position(name, position).await;
        self.settle_and_drain_sinks().await;
    }

    /// Reconfigures a beacon's tx_power and enables TX power level
    /// inclusion in AD data.
    pub async fn when_update_beacon_tx_power(&mut self, name: &str, tx_power: TxPower) {
        let id = *self.chips.get(name).unwrap_or_else(|| panic!("Beacon '{name}' not found"));
        let mut update = ChipUpdate::default();
        update.id = Some(id);
        update.variant = Some(ChipVariantUpdate::Bluetooth(BluetoothUpdate {
            ble_beacon: Some(BleBeaconUpdate {
                settings: Some(AdvertiseSettingsUpdate {
                    tx_power: Some(tx_power),
                    scannable: Some(true),
                    interval: Some(Interval::Milliseconds(50)),
                    ..Default::default()
                }),
                adv_data: Some(AdvertiseDataUpdate {
                    include_tx_power_level: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }));
        self.client
            .0
            .update(id, update)
            .await
            .unwrap_or_else(|e| panic!("Failed to update beacon '{name}' tx_power: {e:?}"));

        self.settle_and_drain_sinks().await;
    }

    /// Updates a non-scannable beacon's tx_power (keeping scannable = false).
    pub async fn when_update_non_scannable_beacon_tx_power(
        &mut self,
        name: &str,
        tx_power: TxPower,
    ) {
        let id = *self.chips.get(name).unwrap_or_else(|| panic!("Beacon '{name}' not found"));
        let mut update = ChipUpdate::default();
        update.id = Some(id);
        update.variant = Some(ChipVariantUpdate::Bluetooth(BluetoothUpdate {
            ble_beacon: Some(BleBeaconUpdate {
                settings: Some(AdvertiseSettingsUpdate {
                    tx_power: Some(tx_power),
                    scannable: Some(false),
                    interval: Some(Interval::Milliseconds(50)),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }));
        self.client.0.update(id, update).await.unwrap_or_else(|e| {
            panic!("Failed to update non-scannable beacon '{name}' tx_power: {e:?}")
        });

        self.settle_and_drain_sinks().await;
    }

    /// Transitions a non-scannable beacon to scannable with custom scan
    /// response data.
    pub async fn when_transition_beacon_to_scannable(
        &mut self,
        name: &str,
        tx_power: TxPower,
        scan_response_mfr_data: Vec<u8>,
    ) {
        let id = *self.chips.get(name).unwrap_or_else(|| panic!("Beacon '{name}' not found"));
        let mut update = ChipUpdate::default();
        update.id = Some(id);
        update.variant = Some(ChipVariantUpdate::Bluetooth(BluetoothUpdate {
            ble_beacon: Some(BleBeaconUpdate {
                settings: Some(AdvertiseSettingsUpdate {
                    tx_power: Some(tx_power),
                    scannable: Some(true),
                    interval: Some(Interval::Milliseconds(50)),
                    ..Default::default()
                }),
                scan_response: Some(AdvertiseDataUpdate {
                    manufacturer_data: Some(scan_response_mfr_data),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }));
        self.client
            .0
            .update(id, update)
            .await
            .unwrap_or_else(|e| panic!("Failed to transition beacon '{name}' to scannable: {e:?}"));

        self.settle_and_drain_sinks().await;
    }

    // --- Then Steps ---

    /// Asserts that `table` recorded `expected` error-code counts.
    #[track_caller]
    pub(crate) fn then_error_stats_are(table: &ErrorStatsTable, expected: &[(u32, u32)]) {
        assert_eq!(table.snapshot().as_slice(), expected, "unexpected error stats");
    }

    /// Asserts that the packet stream sender for `name` observes a closed receiver.
    #[track_caller]
    pub(crate) fn then_stream_is_closed(&self, name: &str) {
        assert!(
            self.streams.get(name).expect("Stream not found for chip").is_closed(),
            "packet stream for chip {name} should be closed"
        );
    }

    /// Asserts that the packet sink for `name` was never closed, i.e. its sink
    /// task was aborted rather than reaching the clean-EOF `close()` path.
    #[track_caller]
    pub(crate) fn then_sink_is_not_closed(&self, name: &str) {
        let closed = self.sink_closed.get(name).expect("Close flag not found for chip");
        assert!(!closed.load(Ordering::SeqCst), "packet sink for chip {name} should not be closed");
    }

    pub async fn then_chip_position_is(&self, name: &str, expected: netsim_model::Position) {
        let id = *self.chips.get(name).expect("Chip not found");
        let chip =
            self.client.0.get(id).await.expect("Failed to get chip").expect("Chip should exist");
        assert_eq!(chip.pose.position, expected, "Chip position matches");
    }

    pub async fn then_chip_count_is(&self, expected: usize) {
        let count = self.client.0.list().await.expect("Failed to list chips").len();
        assert_eq!(count, expected, "Chip count should be {expected}");
    }

    pub async fn then_chip_name_is(&self, id: ChipId, expected: &str) {
        let chip = self.client.0.get(id).await.expect("Failed to get chip").expect("Chip missing");
        assert_eq!(chip.name, expected, "Chip name match");
    }

    pub async fn when_packet_sent(&mut self, name: &str, packet: bytes::Bytes) {
        let tx = self.streams.get_mut(name).expect("Stream not found for chip");
        tx.send(packet).await.expect("Failed to send packet");
    }

    /// Encodes and sends an HCI command with the packet type prefix.
    pub async fn when_command_sent<
        T: netsim_packets::HciCommand + IntoBytes + Immutable + KnownLayout,
    >(
        &mut self,
        name: &str,
        payload: T,
    ) {
        let header = netsim_packets::HciCommandHeader {
            op_code: T::OP_CODE,
            parameter_total_length: payload.as_bytes().len() as u8,
        };
        let h4_packet = std::iter::once(PacketType::COMMAND.value() as u8)
            .chain(header.as_bytes().iter().copied())
            .chain(payload.as_bytes().iter().copied())
            .collect();
        self.when_packet_sent(name, h4_packet).await;
    }

    pub async fn then_packet_received(&mut self, name: &str, expected: &[u8]) {
        let actual = self.receive_packet(name).await;
        assert_eq!(actual, expected, "Packet received by {name} does not match expected");
    }

    pub async fn receive_packet(&mut self, name: &str) -> Vec<u8> {
        let rx = self.sinks.get_mut(name).expect("Sink not found for chip");
        tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("Timed out waiting for packet")
            .expect("Packet stream closed unexpectedly")
    }

    pub async fn receive_scan_report(
        &mut self,
        name: &str,
    ) -> Vec<common::util::scanner_util::ScanResult> {
        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(5);
        loop {
            if start.elapsed() > timeout {
                panic!("Timed out waiting for scan report from {name}");
            }
            let packet = self.receive_packet(name).await;
            match parse_hci_scan_report(&packet) {
                Ok(reports) => return reports,
                Err(error) => {
                    warn!(%error, "Ignored packet from {}: {:?}", name, packet);
                }
            }
        }
    }

    pub async fn then_scanner_sees_any_adv(&mut self, name: &str) {
        let reports = self.receive_scan_report(name).await;
        for report in reports {
            info!("Received Scan Report: {:?}", report.mac);
        }
    }

    pub async fn then_scanner_sees_adv_type(
        &mut self,
        scanner_name: &str,
        expected_event_type: u8,
    ) {
        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(5);
        // Outer loop skips over unrelated ambient traffic in multi-device tests.
        while start.elapsed() < timeout {
            let reports = self.receive_scan_report(scanner_name).await;
            for report in reports {
                if report.event_type == expected_event_type {
                    return;
                }
            }
        }
        panic!(
            "Scanner '{scanner_name}' did not see adv with event type {expected_event_type} within timeout",
        );
    }

    /// Verifies that the scanner receives an advertisement from the specified
    /// beacon using BDD style.
    pub async fn then_scanner_sees_adv_from(&mut self, scanner_name: &str, beacon_name: &str) {
        let beacon_id = *self
            .chips
            .get(beacon_name)
            .unwrap_or_else(|| panic!("Beacon '{beacon_name}' not found"));
        // Beacons created by World advertise with address 60:70:80:90:HI:LO;
        // `parse_hci_scan_report` returns human-readable MSB-first bytes.
        let expected_byte_5 = (beacon_id.0 & 0xFF) as u8;
        let expected_byte_4 = ((beacon_id.0 >> 8) & 0xFF) as u8;

        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(5);

        while start.elapsed() < timeout {
            let reports = self.receive_scan_report(scanner_name).await;
            for report in reports {
                if report.mac[5] == expected_byte_5 && report.mac[4] == expected_byte_4 {
                    return;
                }
            }
        }
        panic!(
            "Scanner '{}' did not see beacon '{}' (ID {}) within timeout",
            scanner_name, beacon_name, beacon_id.0
        );
    }

    /// Asserts every scan report's RSSI equals the TX power for
    /// `expected_power`. Assumes co-located devices: distance clamps
    /// to 0.01 m, where path loss rounds to 0 dB.
    pub async fn then_scanner_sees_adv_with_rssi(&mut self, name: &str, expected_power: &str) {
        let expected_rssi = match expected_power {
            "UltraLow" => -21,
            "Low" => -15,
            "Medium" => -7,
            "High" => 1,
            _ => panic!("Unknown Tx Power level: {expected_power}"),
        };
        let reports = self.receive_scan_report(name).await;
        assert!(!reports.is_empty(), "no scan reports for {name}");
        for report in reports {
            assert_eq!(report.rssi, expected_rssi);
        }
    }

    pub async fn then_chip_eventually_removed(&self, name: &str) {
        let id = *self.chips.get(name).expect("Chip name tracked in World");
        let duration = std::time::Duration::from_millis(100);
        for _ in 0..50 {
            // ~5 seconds max
            if self.client.0.get(id).await.expect("Failed to get").is_none() {
                return; // Success, chip is gone
            }
            tokio::time::sleep(duration).await;
        }
        panic!("Chip {name} was not removed after timeout");
    }

    /// Verifies that the scanner receives advertisements from the specified
    /// beacon at the expected interval by comparing relative packet counts over
    /// a fixed time window, avoiding fragile wall-clock interval
    /// assertions.
    pub async fn then_scanner_measures_interval_from(
        &mut self,
        scanner_name: &str,
        beacon_name: &str,
        expected_ms: u64,
    ) {
        let beacon_id = *self
            .chips
            .get(beacon_name)
            .unwrap_or_else(|| panic!("Beacon '{beacon_name}' not found"));
        let expected_byte_5 = (beacon_id.0 & 0xFF) as u8;
        let expected_byte_4 = ((beacon_id.0 >> 8) & 0xFF) as u8;

        let window_ms = (expected_ms * 6).clamp(3000, 6000);
        let mut timestamps: Vec<std::time::Instant> = Vec::new();
        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_millis(window_ms);

        while start.elapsed() < timeout {
            let reports = self.receive_scan_report(scanner_name).await;
            let now = std::time::Instant::now();
            for report in reports {
                if report.mac[5] == expected_byte_5
                    && report.mac[4] == expected_byte_4
                    && (timestamps.is_empty()
                        || now.duration_since(*timestamps.last().unwrap())
                            > std::time::Duration::from_millis((expected_ms / 2).min(50)))
                {
                    timestamps.push(now);
                }
            }
        }

        let count = timestamps.len();
        let actual_ms = start.elapsed().as_millis() as f64;
        let expected_count = (actual_ms / (expected_ms.max(1) as f64)).round() as usize;
        let min_count = (expected_count / 2).max(2);
        let max_count = expected_count * 2;

        let avg_interval: u64 = if count >= 2 {
            (timestamps.last().unwrap().duration_since(*timestamps.first().unwrap())).as_millis()
                as u64
                / (count - 1) as u64
        } else {
            0
        };

        info!(
            "Beacon '{}': received {} advertisements over {}ms (expected ~{} at {}ms interval, avg gap: {}ms)",
            beacon_name, count, window_ms, expected_count, expected_ms, avg_interval
        );

        assert!(
            count >= min_count && count <= max_count,
            "Beacon '{beacon_name}' advertisement count {count} out of bounds [{min_count}..{max_count}] over {window_ms}ms (expected interval {expected_ms}ms, measured avg interval {avg_interval}ms). Timestamps: {timestamps:?}",
        );
    }

    /// Asserts that the scanner receives an advertisement from the beacon
    /// with RSSI lower than `previous_rssi`, returning the newly observed
    /// RSSI for subsequent chaining.
    pub async fn then_scanner_sees_adv_with_rssi_lower_than(
        &mut self,
        scanner_name: &str,
        beacon_name: &str,
        previous_rssi: i8,
    ) -> i8 {
        let report = self.receive_beacon_report_matching(scanner_name, beacon_name, None).await;
        assert!(
            report.rssi < previous_rssi,
            "Observed RSSI {} should be lower than previous RSSI {}",
            report.rssi,
            previous_rssi
        );
        report.rssi
    }

    /// Asserts that the scanner receives an advertisement with the specified
    /// event_type and RSSI.
    pub async fn then_scanner_sees_adv_type_and_rssi(
        &mut self,
        scanner_name: &str,
        beacon_name: &str,
        expected_event_type: u8,
        expected_rssi: i8,
    ) {
        let report = self
            .receive_beacon_report_matching(scanner_name, beacon_name, Some(expected_event_type))
            .await;
        assert_eq!(
            report.event_type, expected_event_type,
            "Report event type mismatch on '{scanner_name}'"
        );
        assert_eq!(
            report.rssi, expected_rssi,
            "Received RSSI {} on '{scanner_name}' does not match expected {}",
            report.rssi, expected_rssi
        );
    }

    /// Asserts that the scanner receives ADV_SCAN_IND (0x02) with expected
    /// TX Power Level AD element and RSSI.
    pub async fn then_scanner_sees_adv_with_tx_power_and_rssi(
        &mut self,
        scanner_name: &str,
        beacon_name: &str,
        expected_ad_tx_power: i8,
        expected_rssi: i8,
    ) {
        let report =
            self.receive_beacon_report_matching(scanner_name, beacon_name, Some(0x02)).await;
        assert_eq!(report.event_type, 0x02, "Scannable beacon should emit ADV_SCAN_IND (0x02)");
        assert_eq!(
            report.rssi, expected_rssi,
            "Received RSSI {} does not match expected {}",
            report.rssi, expected_rssi
        );
        assert!(
            report.payload.ends_with(&[0x02, 0x0A, expected_ad_tx_power as u8]),
            "Payload {:?} should end with TX Power Level AD [0x02, 0x0A, {:#04X}]",
            report.payload,
            expected_ad_tx_power as u8
        );
    }

    /// Asserts that the scanner receives SCAN_RSP (0x04) with the expected
    /// RSSI.
    pub async fn then_scanner_sees_scan_response_with_rssi(
        &mut self,
        scanner_name: &str,
        beacon_name: &str,
        expected_rssi: i8,
    ) {
        let report =
            self.receive_beacon_report_matching(scanner_name, beacon_name, Some(0x04)).await;
        assert_eq!(
            report.event_type, 0x04,
            "Scan response report should have event type SCAN_RSP (0x04)"
        );
        assert_eq!(
            report.rssi, expected_rssi,
            "Scan response received RSSI {} does not match expected {}",
            report.rssi, expected_rssi
        );
    }

    pub async fn then_classic_state_is(&self, id: ChipId, expected: Option<bool>) {
        let chip = self.client.read(id).await.unwrap();
        let Some(netsim_model::ChipVariant::Bluetooth(bt)) = &chip.variant else {
            panic!("Expected Bluetooth chip variant");
        };
        assert_eq!(bt.classic.state, expected);
    }
}
