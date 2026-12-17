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
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use actor_framework::{ActorService, DynContext};
use common::util::bluetooth_mac::{AvdMacContext, is_valid_mac_address, normalize_mac_address};
use device_actor::DeviceClient;
use netsim_model::{
    BluetoothMode, Chip, ChipCreate, ChipId, ChipUpdate, ChipVariant, DeviceId, InvalidPacket,
    NetsimRadioStats, RadioKind,
};
use parking_lot::Mutex;
use tracing::{info, instrument::WithSubscriber, warn};

use crate::{
    BluetoothEvent,
    actions::{BluetoothAction, BluetoothActionResult},
    bluetooth_actor::BluetoothActor,
    error::BluetoothError,
    hci_callbacks::HciCallbacks,
    utils::ToChipError,
};

const SINK_CHANNEL_CAPACITY: usize = 100;

impl ActorService for BluetoothActor {
    type Id = ChipId;
    type Create = ChipCreate;
    type Update = ChipUpdate;
    type Action = BluetoothAction;
    type ActionResult = BluetoothActionResult;
    type Error = BluetoothError;
    type Entity = Chip;
    type TypedStream = BluetoothEvent;

    async fn handle_create(
        &mut self,
        id: Option<Self::Id>,
        params: Self::Create,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::Id, Self::Error> {
        let chip_id = id.ok_or_else(|| BluetoothError::invalid_arg("missing chip id"))?;

        let variant = params
            .chip
            .variant
            .as_ref()
            .ok_or_else(|| BluetoothError::invalid_arg("Missing chip variant"))?;
        let ChipVariant::Bluetooth(bluetooth) = variant else {
            return Err(BluetoothError::invalid_arg("Expected Bluetooth variant"));
        };

        // Validate Scanner/Sniffer constraints: no PacketStream, must have PacketSink.
        let kind = match &bluetooth.mode {
            BluetoothMode::Scanner(_) => Some("Scanner"),
            BluetoothMode::Sniffer(_) => Some("Sniffer"),
            _ => None,
        };
        if let Some(kind) = kind {
            if params.packet_stream.is_some() {
                return Err(BluetoothError::invalid_arg(format!(
                    "{kind} chip cannot have a packet stream"
                )));
            }
            if params.packet_sink.is_none() {
                return Err(BluetoothError::invalid_arg(format!(
                    "{kind} chip must have a packet sink"
                )));
            }
        }

        // Reject duplicate ChipId before side effects (sync_device_name, allocator, streams/tasks).
        if self.chips.read().contains_key(&chip_id) {
            return Err(BluetoothError::Chip(netsim_model::ChipError::ChipExists(chip_id.0)));
        }

        let name =
            if params.chip.name.is_empty() && matches!(bluetooth.mode, BluetoothMode::Beacon(_)) {
                let name = crate::beacon_utils::generate_default_name(chip_id.0);
                self.sync_device_name(params.chip.device_id, name.clone());
                name
            } else {
                params.chip.name.clone()
            };

        let input_address = bluetooth.address.as_str();
        let has_packet_stream = params.packet_stream.is_some();
        let device_key = params.device_name.as_deref().unwrap_or("");
        let active_macs: HashSet<String> = self
            .chips
            .read()
            .values()
            .filter_map(|c| match &c.variant {
                Some(ChipVariant::Bluetooth(bt)) if !bt.address.is_empty() => {
                    Some(normalize_mac_address(&bt.address))
                }
                _ => None,
            })
            .collect();
        let mut staged_allocator = None;
        let mut pending_persist = None;
        let raw_address = match &bluetooth.mode {
            BluetoothMode::Device(_) if has_packet_stream => {
                if !input_address.is_empty() {
                    validate_mac_address(input_address)?;
                }
                let avd_ctx = params.avd_mac.map(|s| AvdMacContext {
                    avd_dir: s.avd_dir,
                    persisted_mac: s.persisted_mac,
                    sibling_macs: s.sibling_macs,
                });
                let mut next_allocator = self.mac_allocator.clone();
                let allocated = next_allocator.allocate(
                    device_key,
                    input_address,
                    &active_macs,
                    avd_ctx.as_ref(),
                );
                staged_allocator = Some(next_allocator);
                match allocated {
                    Some(allocation) => {
                        pending_persist = allocation.persist;
                        allocation.address
                    }
                    None => crate::beacon_utils::generate_legacy_address(chip_id.into()),
                }
            }
            BluetoothMode::Beacon(bp)
                if input_address.is_empty() && !bp.ble_beacon.address.is_empty() =>
            {
                bp.ble_beacon.address.clone()
            }
            _ if !input_address.is_empty() => input_address.to_string(),
            _ => crate::beacon_utils::generate_legacy_address(chip_id.into()),
        };

        let address: rootcanal::Address = raw_address.parse().map_err(|e| {
            BluetoothError::Chip(netsim_model::ChipError::InvalidAddress(Box::new(e)))
        })?;
        let assigned_address = address.to_string();
        if self.disable_address_reuse
            && active_macs.contains(&normalize_mac_address(&assigned_address))
        {
            Err(rootcanal::error::Error::AddressInUse(address)).to_chip_error()?;
        }
        let address_changed = assigned_address != input_address;

        let mut mode = bluetooth.mode.clone();
        if let BluetoothMode::Beacon(ref mut beacon_params) = mode
            && beacon_params.ble_beacon.address.is_empty()
        {
            beacon_params.ble_beacon.address = raw_address;
        }

        // Construct the Protobuf configuration for Rootcanal
        let is_device = matches!(&mode, BluetoothMode::Device(_));
        let config_bytes = bluetooth
            .bt_properties
            .config
            .serialize_config(is_device)
            .map_err(BluetoothError::invalid_arg)?;

        let mut chip = params.chip;
        chip.id = chip_id.0;
        chip.name = name;

        // Ensure radio states are enabled by default for initial state
        if let Some(netsim_model::ChipVariant::Bluetooth(ref mut bluetooth)) = chip.variant {
            bluetooth.address.clone_from(&assigned_address);
            bluetooth.low_energy.state.get_or_insert(true);
            // Beacons are BLE-only and must not respond to classic BR/EDR inquiries
            let is_beacon = matches!(bluetooth.mode, BluetoothMode::Beacon(_));
            bluetooth.classic.state.get_or_insert(!is_beacon);
        }

        // 1. Register Stream
        if let Some(stream) = params.packet_stream {
            ctx.add_stream(chip_id, Box::pin(stream));
        }

        // 2. Setup Sink and Callbacks
        let invalid_packets = Arc::new(Mutex::new(VecDeque::new()));

        let callback = if let Some(sink) = params.packet_sink {
            // Bounded to SINK_CHANNEL_CAPACITY packets (~100ms of lag absorption at 2Mbps) to:
            // - Tolerate transient guest lag.
            // - Protect netsimd from OOM crashes if the client becomes unresponsive.
            let (tx, rx) = tokio::sync::mpsc::channel(SINK_CHANNEL_CAPACITY);

            // Spawn the sink task which forwards packets from the channel to the sink.
            let sink_id = chip_id;
            let device_client = self.device_client.clone();
            ctx.spawn(
                sink_id,
                Box::pin(
                    crate::hci_callbacks::sink_loop(sink, rx, sink_id, device_client)
                        .with_current_subscriber(),
                ),
            );

            if let BluetoothMode::Sniffer(_) = &mode {
                HciCallbacks::with_ll(chip_id, tx)
            } else {
                HciCallbacks::with_hci(chip_id, tx)
            }
        } else {
            HciCallbacks::new(chip_id)
        }
        .with_invalid_packets(invalid_packets.clone());

        let mut cleanup = CreateCleanup { rootcanal: None, ctx, chip_id, armed: true };
        // 3. Create Rootcanal Controller
        self.rootcanal
            .new_controller(chip_id.0, address, Box::new(callback), Some(&config_bytes))
            .to_chip_error()?;
        cleanup.rootcanal = Some(self.rootcanal.clone());

        // 4. Create Chip Info in Context
        match &mode {
            BluetoothMode::Beacon(params) => {
                if let Some(handle) = crate::beacon::create(
                    &self.rootcanal,
                    chip_id,
                    params,
                    beacon_device_name(&chip),
                )? {
                    self.beacon_timeouts.insert(chip_id, handle);
                }
            }
            BluetoothMode::Device(params) => {
                crate::device::create(&self.rootcanal, chip_id, params)?;
            }
            BluetoothMode::Scanner(params) => {
                crate::scanner::create(&self.rootcanal, chip_id, params)?;
            }
            BluetoothMode::Sniffer(params) => {
                crate::sniffer::create(&self.rootcanal, chip_id, params)?;
            }
        }
        cleanup.armed = false;
        drop(cleanup);
        if let Some(netsim_model::ChipVariant::Bluetooth(ref mut bluetooth)) = chip.variant {
            bluetooth.mode = mode;
        }
        let device_id = chip.device_id;
        if let Some(allocator) = staged_allocator {
            self.mac_allocator = allocator;
        }
        self.chips.write().insert(chip_id, chip.clone());
        self.initial_chips.insert(chip_id, chip);
        self.invalid_packets.insert(chip_id, invalid_packets);
        if let Some(avd_dir) = pending_persist
            && let Some(tx) = &self.mac_persist_tx
            && let Err(error) = tx.send((avd_dir, assigned_address.clone()))
        {
            warn!(
                code = crate::err::Code::MacPersistFailed as u32,
                %error,
                "Dropped off-actor Bluetooth MAC persistence write because worker closed"
            );
        }
        if is_device && address_changed && device_id.0 != 0 {
            let dc = self.device_client.clone();
            tokio::spawn(
                sync_chip_address_once(dc, device_id, chip_id, assigned_address)
                    .with_current_subscriber(),
            );
        }
        Ok(chip_id)
    }

    async fn handle_get(
        &self,
        id: Self::Id,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Option<Self::Entity>, Self::Error> {
        Ok(self.chips.read().get(&id).cloned())
    }

    // TODO: Implement radio state enforcement (stopping HCI/transmission when
    // disabled).
    async fn handle_update(
        &mut self,
        id: Self::Id,
        update: Self::Update,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Self::Entity, Self::Error> {
        let should_update_properties = matches!(
            &update.variant,
            Some(netsim_model::ChipVariantUpdate::Bluetooth(bt_update))
                if bt_update.preset.is_some() || bt_update.bt_properties.is_some()
        );
        let has_beacon_update = matches!(
            &update.variant,
            Some(netsim_model::ChipVariantUpdate::Bluetooth(netsim_model::BluetoothUpdate {
                ble_beacon: Some(_),
                ..
            }))
        );

        let mut chip = {
            let chips = self.chips.read();
            chips.get(&id).cloned().ok_or(BluetoothError::not_found(id))?
        };
        update.apply(&mut chip);

        if should_update_properties {
            self.apply_chip_properties(id, &chip)?;
        }

        if has_beacon_update {
            self.refresh_beacon(id, &chip)?;
        }

        self.chips.write().insert(id, chip.clone());
        Ok(chip)
    }

    async fn handle_delete(
        &mut self,
        id: Self::Id,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), Self::Error> {
        let chip = self.chips.write().remove(&id).ok_or_else(|| BluetoothError::not_found(id))?;
        ctx.abort(id);
        ctx.remove_stream(id);

        let chip_id = ChipId(chip.id);
        let device_id = chip.device_id;

        if let Some(handle) = self.beacon_timeouts.remove(&chip_id) {
            handle.abort();
        }

        info!("Deleting chip {chip_id}");
        self.rootcanal.remove_controller(chip_id.0).to_chip_error()?;
        self.initial_chips.remove(&id);
        self.invalid_packets.remove(&id);

        if device_id.0 != 0 {
            let dc = self.device_client.clone();
            tokio::spawn(async move {
                let _ = dc.notify_chip_removed(device_id, chip_id).await;
            });
        }
        Ok(())
    }

    async fn handle_action(
        &mut self,
        _id: Option<Self::Id>,
        action: Self::Action,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Self::ActionResult, Self::Error> {
        match action {
            BluetoothAction::Reset { id } => {
                info!("Resetting Bluetooth chip {id}");
                let _ = self.rootcanal.clear_stats(id.0);
                if let Some(invalid_packets) = self.invalid_packets.get(&id) {
                    invalid_packets.lock().clear();
                }

                if let Some(handle) = self.beacon_timeouts.remove(&id) {
                    handle.abort();
                }

                let initial_chip =
                    self.initial_chips.get(&id).ok_or(BluetoothError::not_found(id))?;

                self.apply_chip_properties(id, initial_chip)?;

                let chip = {
                    let mut chips = self.chips.write();
                    let chip = chips.get_mut(&id).ok_or(BluetoothError::not_found(id))?;
                    *chip = initial_chip.clone();
                    chip.clone()
                };
                self.refresh_beacon(id, &chip)?;
                Ok(BluetoothActionResult::Chip(Box::new(chip)))
            }
            BluetoothAction::GetStatistics => {
                let chips_info: Vec<(ChipId, String)> = self
                    .chips
                    .read()
                    .values()
                    .map(|chip| (ChipId(chip.id), chip.name.clone()))
                    .collect();
                let stats_list: Box<[NetsimRadioStats]> = chips_info
                    .into_iter()
                    .filter_map(|(id, name)| {
                        let stats = self.rootcanal.get_stats(id.0).ok()?;
                        let invalid_packets = self
                            .invalid_packets
                            .get(&id)
                            .map_or_else(VecDeque::new, |lock| lock.lock().clone());
                        Some(build_chip_radio_stats(id, name, &stats, invalid_packets))
                    })
                    .flatten()
                    .collect();
                Ok(BluetoothActionResult::Statistics(stats_list))
            }
        }
    }

    async fn handle_list(
        &mut self,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Vec<Self::Entity>, Self::Error> {
        Ok(self.chips.read().values().cloned().collect())
    }
}

struct CreateCleanup<'a> {
    rootcanal: Option<Arc<rootcanal::Rootcanal>>,
    ctx: &'a mut DynContext<BluetoothActor>,
    chip_id: ChipId,
    armed: bool,
}

impl Drop for CreateCleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.ctx.abort(self.chip_id);
            self.ctx.remove_stream(self.chip_id);
            if let Some(rc) = &self.rootcanal
                && let Err(error) = rc.remove_controller(self.chip_id.0)
            {
                warn!(
                    ?error,
                    chip_id = %self.chip_id,
                    "Failed to remove RootCanal controller during create cleanup"
                );
            }
        }
    }
}

fn validate_mac_address(raw: &str) -> Result<(), BluetoothError> {
    if !is_valid_mac_address(raw) {
        return Err(BluetoothError::Chip(netsim_model::ChipError::InvalidAddress(
            format!("invalid Bluetooth MAC address: {raw}").into(),
        )));
    }
    Ok(())
}

fn beacon_device_name(chip: &Chip) -> &str {
    if chip.product_name.is_empty() { &chip.name } else { &chip.product_name }
}

fn build_chip_radio_stats(
    id: ChipId,
    name: String,
    stats: &rootcanal::Stats,
    invalid_packets: VecDeque<InvalidPacket>,
) -> [NetsimRadioStats; 2] {
    let mut base = NetsimRadioStats::default();
    base.id = id.0;
    base.name = name;
    for pkt in invalid_packets {
        base.push_invalid_packet(pkt);
    }

    let mut ble = base.clone();
    ble.kind = RadioKind::BluetoothLowEnergy;
    ble.tx_count = stats.ll_packets_out_ble;
    ble.rx_count = stats.ll_packets_in_ble;
    ble.p2p_tx_count = stats.ble_p2p_tx_count;
    ble.p2p_rx_count = stats.ble_p2p_rx_count;

    let mut classic = base;
    classic.kind = RadioKind::BluetoothClassic;
    classic.tx_count = stats.ll_packets_out_classic;
    classic.rx_count = stats.ll_packets_in_classic;
    classic.p2p_tx_count = stats.classic_p2p_tx_count;
    classic.p2p_rx_count = stats.classic_p2p_rx_count;

    [ble, classic]
}

async fn sync_device_name_once(dc: DeviceClient, device_id: DeviceId, name: String) {
    let update = netsim_model::DeviceUpdate { name: Some(name), ..Default::default() };
    if let Err(error) = dc.update(device_id, update).await
        && !dc.is_expected_teardown_error(&error)
    {
        warn!(
            ?error,
            code = crate::err::Code::SyncDeviceNameFailed as u32,
            "Failed to sync device name for device {device_id}"
        );
    }
}

async fn sync_chip_address_once(
    dc: DeviceClient,
    device_id: DeviceId,
    chip_id: ChipId,
    address: String,
) {
    if let Err(error) = dc.notify_chip_address(device_id, chip_id, address).await
        && !dc.is_expected_teardown_error(&error)
    {
        warn!(
            ?error,
            code = crate::err::Code::SyncChipAddressFailed as u32,
            "Failed to sync Bluetooth address for device {device_id} chip {chip_id}"
        );
    }
}

impl BluetoothActor {
    /// Asynchronously synchronize the device name to match the chip name.
    fn sync_device_name(&self, device_id: DeviceId, name: String) {
        let dc = self.device_client.clone();
        tokio::spawn(sync_device_name_once(dc, device_id, name).with_current_subscriber());
    }

    /// Serializes the chip's Bluetooth controller properties and applies them to RootCanal.
    fn apply_chip_properties(&self, id: ChipId, chip: &Chip) -> Result<(), BluetoothError> {
        if let Some(ChipVariant::Bluetooth(bt)) = &chip.variant {
            let is_device = matches!(&bt.mode, BluetoothMode::Device(_));
            let bytes = bt
                .bt_properties
                .config
                .serialize_config(is_device)
                .map_err(BluetoothError::invalid_arg)?;
            self.rootcanal
                .set_properties(id.0, &bytes)
                .map_err(|e| BluetoothError::Rootcanal(Box::new(e)))?;
        }
        Ok(())
    }

    fn refresh_beacon(&mut self, id: ChipId, chip: &Chip) -> Result<(), BluetoothError> {
        if let Some(ChipVariant::Bluetooth(bt)) = &chip.variant
            && let BluetoothMode::Beacon(params) = &bt.mode
        {
            let new_handle =
                crate::beacon::update(&self.rootcanal, id, params, beacon_device_name(chip))?;
            if let Some(old_handle) = self.beacon_timeouts.remove(&id) {
                old_handle.abort();
            }
            if let Some(handle) = new_handle {
                self.beacon_timeouts.insert(id, handle);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use actor_framework::{
        BoxStream, BoxTypedStream, Context, ResourceClient, ResourceRequest, TimerCallback,
        TimerKey,
    };
    use common::util::netsim_logger::isolated_error_stats;
    use device_actor::DeviceError;
    use netsim_model::{
        AdvertiseData, AdvertiseSettings, AdvertiseSettingsUpdate, BeaconParams, BleBeacon,
        BleBeaconUpdate, Bluetooth, BluetoothUpdate, ChipClient, ChipCreate, ChipError, ChipUpdate,
        ChipVariantUpdate, Radio, ScannerParams, SnifferParams, TxPower,
    };
    use tokio::sync::mpsc;

    use super::*;
    use crate::{err::Code, utils::NoopContext};

    fn test_actor() -> BluetoothActor {
        let (device_tx, _device_rx) = mpsc::channel(10);
        let device_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        BluetoothActor::new(device_client, false)
    }

    fn bt_chip(id: ChipId, name: &str, bt: Bluetooth) -> Chip {
        let mut chip = Chip::new_test_ble(name);
        chip.id = id.0;
        chip.device_id = DeviceId(1);
        chip.variant = Some(ChipVariant::Bluetooth(Box::new(bt)));
        chip
    }

    async fn assert_invalid_create_arg(
        actor: &mut BluetoothActor,
        ctx: &mut NoopContext,
        params: ChipCreate,
        expected_msg: &str,
    ) {
        let err = actor
            .handle_create(Some(ChipId(1)), params, ctx)
            .await
            .expect_err("expected InvalidArguments");
        let BluetoothError::Chip(ChipError::InvalidArguments(source)) = err else {
            panic!("expected InvalidArguments for '{expected_msg}', got {err:?}");
        };
        assert_eq!(source.to_string(), expected_msg);
    }

    async fn create_and_read_bt(
        actor: &mut BluetoothActor,
        ctx: &mut NoopContext,
        id: ChipId,
        bt: Bluetooth,
    ) -> Bluetooth {
        let params = ChipCreate {
            packet_stream: None,
            packet_sink: None,
            chip: bt_chip(id, &format!("bt-{}", id.0), bt),
            device_name: None,
            avd_mac: None,
        };
        let created = actor.handle_create(Some(id), params, ctx).await.expect("create chip");
        assert_eq!(created, id);
        let stored = actor.handle_get(id, ctx).await.expect("get chip").expect("stored chip");
        let Some(ChipVariant::Bluetooth(bt)) = stored.variant else {
            panic!("expected Bluetooth variant for {id}");
        };
        *bt
    }

    #[tokio::test]
    async fn test_beacon_lifecycle_update_reset_delete() {
        let (device_tx, _device_rx) = mpsc::channel(10);
        let device_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        let (actor, client) = crate::new();
        tokio::spawn(async move {
            actor.run(BluetoothActor::new(device_client, false)).await;
        });

        let id = ChipId(1);
        let mut chip = Chip::new_test_ble("test-beacon");
        chip.id = id.0;
        chip.device_id = DeviceId(1);
        chip.product_name = "BeaconProduct".to_string();
        chip.variant = Some(ChipVariant::Bluetooth(Box::new(netsim_model::Bluetooth {
            address: "11:22:33:44:55:66".to_string(),
            mode: BluetoothMode::Beacon(Box::new(BeaconParams {
                ble_beacon: BleBeacon {
                    address: "11:22:33:44:55:66".to_string(),
                    settings: Some(AdvertiseSettings {
                        tx_power: Some(TxPower::Dbm(-5)),
                        scannable: true,
                        timeout: 5000,
                        ..Default::default()
                    }),
                    adv_data: Some(AdvertiseData {
                        include_device_name: true,
                        include_tx_power_level: true,
                        ..Default::default()
                    }),
                    scan_response: Some(AdvertiseData {
                        include_device_name: true,
                        ..Default::default()
                    }),
                },
            })),
            ..Default::default()
        })));
        let params = ChipCreate {
            packet_stream: None,
            packet_sink: None,
            chip,
            device_name: None,
            avd_mac: None,
        };

        let created = client.0.create_with_id(id, params).await.expect("create beacon");
        assert_eq!(created, id);

        let update = ChipUpdate {
            variant: Some(ChipVariantUpdate::Bluetooth(BluetoothUpdate {
                ble_beacon: Some(BleBeaconUpdate {
                    address: "11:22:33:44:55:77".to_string(),
                    settings: Some(AdvertiseSettingsUpdate {
                        tx_power: Some(TxPower::Dbm(1)),
                        timeout: Some(50),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        let updated = client.update(id, update).await.expect("update beacon");
        assert!(matches!(&updated.variant, Some(ChipVariant::Bluetooth(_))));
        if let Some(ChipVariant::Bluetooth(bt)) = &updated.variant {
            assert_eq!(bt.address, "11:22:33:44:55:77");
        }

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        client.reset(id).await.expect("reset beacon");
        client.delete(id).await.expect("delete beacon");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_sync_device_name_failed_records_error_stat() {
        let (table, _guard) = isolated_error_stats();
        let (device_tx, device_rx) = mpsc::channel(1);
        drop(device_rx);
        let device_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));

        sync_device_name_once(device_client, DeviceId(1), "Beacon-1".to_string()).await;

        assert_eq!(table.snapshot(), vec![(Code::SyncDeviceNameFailed as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_sync_device_name_device_not_found_suppressed() {
        let (table, _guard) = isolated_error_stats();
        let (device_tx, mut device_rx) = mpsc::channel(1);
        let device_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        tokio::spawn(async move {
            if let Some(ResourceRequest::Update { respond_to, .. }) = device_rx.recv().await {
                let _ = respond_to.send(Err(DeviceError::DeviceNotFound("1".to_string())));
            }
        });

        sync_device_name_once(device_client, DeviceId(1), "Beacon-1".to_string()).await;

        assert_eq!(table.snapshot(), vec![]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_sync_device_name_shutdown_actor_closed_suppressed() {
        let (table, _guard) = isolated_error_stats();
        let (device_tx, device_rx) = mpsc::channel(1);
        drop(device_rx);
        let device_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        let _ = device_client.shutdown().await;

        sync_device_name_once(device_client, DeviceId(1), "Beacon-1".to_string()).await;

        assert_eq!(table.snapshot(), vec![]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_sync_device_name_shutdown_actor_dropped_suppressed() {
        let (table, _guard) = isolated_error_stats();
        let (device_tx, mut device_rx) = mpsc::channel(1);
        let device_client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        tokio::spawn(async move {
            while let Some(req) = device_rx.recv().await {
                match req {
                    ResourceRequest::Shutdown { respond_to } => {
                        let _ = respond_to.send(Ok(()));
                    }
                    ResourceRequest::Update { .. } => break,
                    _ => {}
                }
            }
        });
        let _ = device_client.shutdown().await;

        sync_device_name_once(device_client, DeviceId(1), "Beacon-1".to_string()).await;

        assert_eq!(table.snapshot(), vec![]);
    }

    // Scenario: Failed NotifyChipAddress sync records SyncChipAddressFailed error stat
    #[tokio::test(flavor = "current_thread")]
    async fn test_sync_chip_address_failed_records_error_stat() {
        // Given a DeviceClient whose actor channel is closed without shutdown
        let ((table, _guard), (tx, rx)) = (isolated_error_stats(), mpsc::channel(1));
        drop(rx);
        let c = DeviceClient::new(Box::new(ResourceClient::new(tx)));
        // When syncing an assigned Bluetooth address back to DeviceActor
        sync_chip_address_once(c, DeviceId(1), ChipId(2), "BB:BB:BB:00:00:01".into()).await;
        // Then SyncChipAddressFailed is recorded once
        assert_eq!(table.snapshot(), vec![(Code::SyncChipAddressFailed as u32, 1)]);
    }

    // Scenario: NotifyChipAddress DeviceNotFound teardown race records no error stat
    #[tokio::test(flavor = "current_thread")]
    async fn test_sync_chip_address_device_not_found_suppressed() {
        // Given a DeviceClient whose actor responds with DeviceNotFound
        let ((table, _guard), (tx, mut rx)) = (isolated_error_stats(), mpsc::channel(1));
        tokio::spawn(async move {
            if let Some(ResourceRequest::Action { respond_to, .. }) = rx.recv().await {
                let _ = respond_to.send(Err(DeviceError::DeviceNotFound("1".into())));
            }
        });
        let c = DeviceClient::new(Box::new(ResourceClient::new(tx)));
        // When syncing an assigned Bluetooth address for the already-removed device
        sync_chip_address_once(c, DeviceId(1), ChipId(2), "BB:BB:BB:00:00:01".into()).await;
        // Then no error stat is recorded
        assert_eq!(table.snapshot(), vec![]);
    }

    #[derive(Default)]
    struct RecordingContext {
        add_streams: usize,
        remove_streams: usize,
        spawns: usize,
        aborts: usize,
    }

    impl Context<BluetoothActor> for RecordingContext {
        fn set_interval(&mut self, _: std::time::Duration) {}
        fn add_stream(&mut self, _: ChipId, _: BoxStream) {
            self.add_streams += 1;
        }
        fn remove_stream(&mut self, _: ChipId) {
            self.remove_streams += 1;
        }
        fn add_typed_stream(&mut self, _: usize, _: BoxTypedStream<BluetoothEvent>) {}
        fn remove_typed_stream(&mut self, _: usize) {}
        fn spawn(&mut self, _: ChipId, _: futures::future::BoxFuture<'static, ChipId>) {
            self.spawns += 1;
        }
        fn abort(&mut self, _: ChipId) {
            self.aborts += 1;
        }
        fn shutdown(&mut self) {}
        fn run_later(
            &mut self,
            _: std::time::Duration,
            _: TimerCallback<BluetoothActor>,
        ) -> TimerKey {
            unreachable!("run_later is unused in bluetooth-actor unit tests")
        }
        fn cancel_timer(&mut self, _: TimerKey) {}
    }

    fn io_create(
        id: ChipId,
        name: &str,
        bt: Bluetooth,
        device_name: Option<&str>,
    ) -> (ChipCreate, impl Sized) {
        let ((stream, tx), (sink, rx)) =
            (netsim_testing::mock_stream(), netsim_testing::mock_sink());
        let chip = bt_chip(id, name, bt);
        (
            ChipCreate {
                packet_stream: Some(stream),
                packet_sink: Some(sink),
                chip,
                device_name: device_name.map(str::to_string),
                avd_mac: None,
            },
            (tx, rx),
        )
    }

    // Scenario: Duplicate ChipId is rejected before registering streams or spawning sink tasks
    #[tokio::test(flavor = "current_thread")]
    async fn test_duplicate_chip_id_rejected_before_stream_or_task_setup() {
        // Given a BluetoothActor with ChipId(1) already created
        let (mut actor, mut noop_ctx) = (test_actor(), NoopContext);
        let _ =
            create_and_read_bt(&mut actor, &mut noop_ctx, ChipId(1), Bluetooth::default()).await;
        let dup_bt = Bluetooth { address: "11:22:33:44:55:66".into(), ..Default::default() };
        let (dup_req, _io) = io_create(ChipId(1), "avd", dup_bt, Some("Pixel_9"));
        let mut rec_ctx = RecordingContext::default();
        // When another create arrives with the same ChipId(1)
        let failed = actor.handle_create(Some(ChipId(1)), dup_req, &mut rec_ctx).await;
        // Then it fails with ChipExists and registers no stream or sink task
        assert!(matches!(
            failed,
            Err(BluetoothError::Chip(netsim_model::ChipError::ChipExists(1)))
        ));
        assert_eq!(
            (rec_ctx.add_streams, rec_ctx.spawns, rec_ctx.remove_streams, rec_ctx.aborts),
            (0, 0, 0, 0)
        );
    }

    // Scenario: Legacy chip-ID fallback collision is rejected before stream/task setup when reuse is disabled
    #[tokio::test(flavor = "current_thread")]
    async fn test_generated_legacy_mac_collision_rejected_before_io() {
        // Given an actor with address reuse disabled and an active chip holding 00:00:00:00:00:0a
        let (tx, _rx) = mpsc::channel(10);
        let mut actor =
            BluetoothActor::new(DeviceClient::new(Box::new(ResourceClient::new(tx))), true);
        let first = Bluetooth { address: "00:00:00:00:00:0a".into(), ..Default::default() };
        let _ = create_and_read_bt(&mut actor, &mut NoopContext, ChipId(1), first).await;
        let mut rec_ctx = RecordingContext::default();
        let empty_bt = Bluetooth { address: String::new(), ..Default::default() };
        let (req, _io) = io_create(ChipId(10), "legacy-dup", empty_bt, None);
        // When unnamed ChipId(10) falls back to legacy address 00:00:00:00:00:0a
        let err = actor.handle_create(Some(ChipId(10)), req, &mut rec_ctx).await;
        // Then creation fails with AlreadyExists before adding streams or spawning sink tasks
        assert!(
            matches!(err, Err(BluetoothError::Chip(ChipError::Io(ref e))) if e.kind() == std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!((rec_ctx.add_streams, rec_ctx.spawns), (0, 0));
    }

    // Scenario: Step-4 beacon setup failure cleans up the RootCanal controller, stream, and sink task
    #[tokio::test(flavor = "current_thread")]
    async fn test_step4_beacon_error_cleans_up_controller_stream_and_task() {
        // Given a BluetoothActor and a beacon request with an oversized 40-byte scan response
        let (mut actor, mut rec_ctx) = (test_actor(), RecordingContext::default());
        let mut bad_beacon = Bluetooth::default();
        bad_beacon.mode = BluetoothMode::Beacon(Box::new(BeaconParams {
            ble_beacon: BleBeacon {
                scan_response: Some(AdvertiseData {
                    manufacturer_data: vec![0u8; 40],
                    ..Default::default()
                }),
                ..Default::default()
            },
        }));
        let (req, _io) = io_create(ChipId(1), "bad-beacon", bad_beacon, None);
        // When handle_create fails in step 4 after controller, stream, and sink setup
        let res = actor.handle_create(Some(ChipId(1)), req, &mut rec_ctx).await;
        // Then InvalidArguments is returned, stream/task are torn down, and ChipId(1) is reusable
        assert!(matches!(res, Err(BluetoothError::Chip(ChipError::InvalidArguments(_)))));
        assert_eq!((rec_ctx.remove_streams, rec_ctx.aborts), (1, 1));
        let _ =
            create_and_read_bt(&mut actor, &mut NoopContext, ChipId(1), Bluetooth::default()).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_scanner_and_sniffer_reject_packet_stream() {
        let mut actor = test_actor();
        let mut ctx = NoopContext;
        for (mode, expected) in [
            (
                BluetoothMode::Scanner(ScannerParams::default()),
                "Scanner chip cannot have a packet stream",
            ),
            (
                BluetoothMode::Sniffer(SnifferParams::default()),
                "Sniffer chip cannot have a packet stream",
            ),
        ] {
            let (stream, _stream_tx) = netsim_testing::mock_stream();
            let (sink, _sink_rx) = netsim_testing::mock_sink();
            let params = ChipCreate {
                packet_stream: Some(stream),
                packet_sink: Some(sink),
                chip: bt_chip(ChipId(1), "rx-chip", Bluetooth { mode, ..Default::default() }),
                device_name: None,
                avd_mac: None,
            };
            assert_invalid_create_arg(&mut actor, &mut ctx, params, expected).await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_scanner_and_sniffer_require_packet_sink() {
        let mut actor = test_actor();
        let mut ctx = NoopContext;
        for (mode, expected) in [
            (
                BluetoothMode::Scanner(ScannerParams::default()),
                "Scanner chip must have a packet sink",
            ),
            (
                BluetoothMode::Sniffer(SnifferParams::default()),
                "Sniffer chip must have a packet sink",
            ),
        ] {
            let params = ChipCreate {
                packet_stream: None,
                packet_sink: None,
                chip: bt_chip(ChipId(1), "rx-chip", Bluetooth { mode, ..Default::default() }),
                device_name: None,
                avd_mac: None,
            };
            assert_invalid_create_arg(&mut actor, &mut ctx, params, expected).await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_create_device_defaults_both_radios_enabled() {
        let mut actor = test_actor();
        let mut ctx = NoopContext;

        let device =
            create_and_read_bt(&mut actor, &mut ctx, ChipId(1), Bluetooth::default()).await;

        assert_eq!(device.low_energy.state, Some(true));
        assert_eq!(device.classic.state, Some(true));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_create_beacon_defaults_le_and_preserves_explicit_classic() {
        let mut actor = test_actor();
        let mut ctx = NoopContext;

        let beacon = create_and_read_bt(
            &mut actor,
            &mut ctx,
            ChipId(2),
            Bluetooth {
                mode: BluetoothMode::Beacon(Box::default()),
                classic: Radio { state: Some(true), ..Default::default() },
                ..Default::default()
            },
        )
        .await;

        assert_eq!(beacon.low_energy.state, Some(true));
        assert_eq!(beacon.classic.state, Some(true));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_create_preserves_explicit_radio_states() {
        let mut actor = test_actor();
        let mut ctx = NoopContext;

        let explicit = create_and_read_bt(
            &mut actor,
            &mut ctx,
            ChipId(3),
            Bluetooth {
                low_energy: Radio { state: Some(false), ..Default::default() },
                classic: Radio { state: Some(false), ..Default::default() },
                ..Default::default()
            },
        )
        .await;

        assert_eq!(explicit.low_energy.state, Some(false));
        assert_eq!(explicit.classic.state, Some(false));
    }

    #[test]
    fn test_beacon_device_name_prefers_product_name() {
        let mut chip = Chip::new_test_ble("chip-name");
        chip.product_name = "BeaconProduct".to_string();

        assert_eq!(beacon_device_name(&chip), "BeaconProduct");
    }

    #[test]
    fn test_beacon_device_name_falls_back_to_chip_name_when_product_name_empty() {
        let mut chip = Chip::new_test_ble("chip-fallback");
        chip.product_name.clear();

        assert_eq!(beacon_device_name(&chip), "chip-fallback");
    }

    #[test]
    fn test_build_chip_radio_stats_populates_ble_and_classic_entries() {
        let stats = rootcanal::Stats {
            ll_packets_out_ble: 11,
            ll_packets_in_ble: 13,
            ble_p2p_tx_count: 17,
            ble_p2p_rx_count: 19,
            ll_packets_out_classic: 23,
            ll_packets_in_classic: 29,
            classic_p2p_tx_count: 31,
            classic_p2p_rx_count: 37,
            ..Default::default()
        };
        let invalid = VecDeque::from([
            InvalidPacket {
                reason: netsim_model::InvalidPacketReason::ParseError,
                description: "bad-crc".to_string(),
            },
            InvalidPacket {
                reason: netsim_model::InvalidPacketReason::Unsupported,
                description: "unknown-opcode".to_string(),
            },
        ]);

        let [ble, classic] =
            build_chip_radio_stats(ChipId(7), "bt-radio".to_string(), &stats, invalid.clone());

        assert_eq!(ble.id, 7);
        assert_eq!(ble.name, "bt-radio");
        assert_eq!(ble.kind, RadioKind::BluetoothLowEnergy);
        assert_eq!(
            (ble.tx_count, ble.rx_count, ble.p2p_tx_count, ble.p2p_rx_count),
            (11, 13, 17, 19)
        );
        assert_eq!(ble.invalid_packets(), &invalid);

        assert_eq!(classic.id, 7);
        assert_eq!(classic.name, "bt-radio");
        assert_eq!(classic.kind, RadioKind::BluetoothClassic);
        assert_eq!(
            (classic.tx_count, classic.rx_count, classic.p2p_tx_count, classic.p2p_rx_count),
            (23, 29, 31, 37)
        );
        assert_eq!(classic.invalid_packets(), &invalid);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_get_statistics_returns_ble_and_classic_entries_with_invalid_packets() {
        let mut actor = test_actor();
        let mut ctx = NoopContext;
        let id = ChipId(5);
        let params = ChipCreate {
            packet_stream: None,
            packet_sink: None,
            chip: bt_chip(id, "bt-stats", Bluetooth::default()),
            device_name: None,
            avd_mac: None,
        };
        actor.handle_create(Some(id), params, &mut ctx).await.unwrap();
        let pkt = InvalidPacket {
            reason: netsim_model::InvalidPacketReason::ParseError,
            description: "truncated-hci".to_string(),
        };
        actor.invalid_packets.get(&id).unwrap().lock().push_back(pkt.clone());

        let result = actor
            .handle_action(None, BluetoothAction::GetStatistics, &mut ctx)
            .await
            .expect("get statistics");
        let BluetoothActionResult::Statistics(entries) = result else {
            panic!("expected Statistics result, got {result:?}");
        };

        let expected_invalid = VecDeque::from([pkt]);
        let [ble, classic] = entries.as_ref() else {
            panic!("expected 2 radio stats entries, got {}", entries.len());
        };
        assert_eq!(
            (ble.id, ble.name.as_str(), ble.kind),
            (id.0, "bt-stats", RadioKind::BluetoothLowEnergy)
        );
        assert_eq!(ble.invalid_packets(), &expected_invalid);
        assert_eq!(
            (classic.id, classic.name.as_str(), classic.kind),
            (id.0, "bt-stats", RadioKind::BluetoothClassic)
        );
        assert_eq!(classic.invalid_packets(), &expected_invalid);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_handle_delete_absent_chip_returns_not_found() {
        let mut actor = test_actor();
        let mut ctx = RecordingContext::default();

        let err = actor.handle_delete(ChipId(99), &mut ctx).await.unwrap_err();

        assert!(matches!(err, BluetoothError::Chip(ChipError::ChipNotFound(ChipId(99)))));
        assert_eq!((ctx.remove_streams, ctx.aborts), (0, 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_beacon_crud_and_reset_cycles_clear_maps_and_tasks() {
        const SOAK_CYCLES: u32 = 5;
        // Reuse one ID and address so later cycles exercise same-ID RootCanal re-creation.
        const CHIP_ID: ChipId = ChipId(11);
        const BEACON_ADDRESS: &str = "11:22:33:44:55:01";
        const INITIAL_TIMEOUT_MS: u64 = 60_000;
        const UPDATED_TIMEOUT_MS: u64 = 120_000;
        const MAX_DRAIN_YIELDS: usize = 16;

        let mut actor = test_actor();
        let mut ctx = NoopContext;
        let metrics = tokio::runtime::Handle::current().metrics();
        let baseline_tasks = metrics.num_alive_tasks();

        for cycle in 1..=SOAK_CYCLES {
            let bt = Bluetooth {
                address: BEACON_ADDRESS.to_string(),
                mode: BluetoothMode::Beacon(Box::new(BeaconParams {
                    ble_beacon: BleBeacon {
                        address: BEACON_ADDRESS.to_string(),
                        settings: Some(AdvertiseSettings {
                            timeout: INITIAL_TIMEOUT_MS,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                })),
                ..Default::default()
            };
            let _ = create_and_read_bt(&mut actor, &mut ctx, CHIP_ID, bt).await;
            assert!(actor.beacon_timeouts.contains_key(&CHIP_ID), "cycle {cycle}: missing timeout");
            assert!(
                metrics.num_alive_tasks() > baseline_tasks,
                "cycle {cycle}: expected beacon timeout task to be alive"
            );

            let update = ChipUpdate {
                variant: Some(ChipVariantUpdate::Bluetooth(BluetoothUpdate {
                    ble_beacon: Some(BleBeaconUpdate {
                        settings: Some(AdvertiseSettingsUpdate {
                            timeout: Some(UPDATED_TIMEOUT_MS),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
                ..Default::default()
            };
            actor.handle_update(CHIP_ID, update, &mut ctx).await.unwrap();

            actor.invalid_packets.get(&CHIP_ID).unwrap().lock().push_back(InvalidPacket {
                reason: netsim_model::InvalidPacketReason::ParseError,
                description: "truncated-hci".to_string(),
            });
            actor
                .handle_action(None, BluetoothAction::Reset { id: CHIP_ID }, &mut ctx)
                .await
                .unwrap();
            assert!(
                actor.invalid_packets.get(&CHIP_ID).unwrap().lock().is_empty(),
                "cycle {cycle}: reset should clear buffered invalid packets"
            );
            assert_eq!(
                actor.beacon_timeouts.len(),
                1,
                "cycle {cycle}: expected one timeout handle"
            );

            actor.handle_delete(CHIP_ID, &mut ctx).await.unwrap();
            assert!(actor.chips.read().is_empty(), "cycle {cycle}: chips not empty");
            assert!(actor.initial_chips.is_empty(), "cycle {cycle}: initial_chips not empty");
            assert!(actor.beacon_timeouts.is_empty(), "cycle {cycle}: beacon_timeouts not empty");
            assert!(actor.invalid_packets.is_empty(), "cycle {cycle}: invalid_packets not empty");
            assert!(actor.rootcanal.is_empty(), "cycle {cycle}: rootcanal controllers not empty");

            // Yield on the current-thread runtime so aborted timers and notify_chip_removed finish.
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
