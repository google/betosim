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
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::SystemTime,
};

use actor_framework::{ActorService, Context, DynContext};
use capture_api::CaptureSender;
use device_api::{
    DeviceAction, DeviceActionResult, DeviceAddChip, DeviceChipCreate, DeviceCreate, DeviceId,
    DeviceUpdate,
};
use link_api::LinkClient;
use netsim_model::{
    AvdMacSnapshot, Chip, ChipClient, ChipCreate, ChipId, ChipKind, ChipUpdate, PacketSink,
    PacketStream, Pose, PoseUpdate,
};
use netsim_proto::protobuf::Message;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, instrument::WithSubscriber, warn};

use crate::{
    device_actor::DeviceActor,
    err,
    error::DeviceError,
    utils::{StreamStats, create_capture_and_wrap_streams, to_proto_stats},
};

const CHIP_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);

fn is_chip_not_found(error: &netsim_model::ClientError) -> bool {
    matches!(error.as_chip_error(), Some(netsim_model::ChipError::ChipNotFound(_)))
}

fn validate_pose(pose: Pose) -> Result<(), DeviceError> {
    validate_pose_update(&PoseUpdate {
        position: Some(pose.position),
        orientation: Some(pose.orientation),
    })
}

fn validate_pose_update(pose: &PoseUpdate) -> Result<(), DeviceError> {
    if pose.position.is_some_and(|p| !p.is_finite()) {
        return Err(DeviceError::InvalidInput("Device position must be finite".to_string()));
    }
    if pose.orientation.is_some_and(|o| !o.is_finite()) {
        return Err(DeviceError::InvalidInput("Device orientation must be finite".to_string()));
    }
    Ok(())
}

/// Validates the 6-octet `XX:XX:XX:XX:XX:XX` format expected by
/// `rootcanal::Address::from_str` without coupling the radio-agnostic
/// `device-actor` crate to `rootcanal`.
fn is_valid_ble_address(addr: &str) -> bool {
    let mut parts = addr.split(':');
    for _ in 0..6 {
        let Some(part) = parts.next() else {
            return false;
        };
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    parts.next().is_none()
}

fn is_ble_address_in_use(
    addr: &str,
    existing_bt_addresses: &[String],
    device_chips: &[Chip],
) -> bool {
    addr != "00:00:00:00:00:00"
        && (existing_bt_addresses.iter().any(|a| a.eq_ignore_ascii_case(addr))
            || device_chips.iter().any(|c| {
                matches!(
                    &c.variant,
                    Some(netsim_model::ChipVariant::Bluetooth(existing_bt))
                        if existing_bt.address.eq_ignore_ascii_case(addr)
                )
            }))
}

#[derive(Debug, Clone, PartialEq)]
struct InitialChipMetadata {
    manufacturer: String,
    product_name: String,
    links: Vec<(ChipId, i8)>,
}

static NEXT_STATS_FETCH_GEN: AtomicU64 = AtomicU64::new(1);

type VersionedRadioStats = (u64, Vec<netsim_model::NetsimRadioStats>);

#[derive(Clone, Debug, Default)]
struct LastKnownChipStats(Arc<std::sync::Mutex<Option<VersionedRadioStats>>>);

impl LastKnownChipStats {
    fn get(&self) -> Option<Vec<netsim_model::NetsimRadioStats>> {
        let guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().map(|(_, stats)| stats.clone())
    }

    /// Stores `stats` unless a fetch that started later already stored newer stats, so a slow
    /// background save cannot overwrite counters from a later `GetRadioStats`.
    fn set(&self, generation: u64, stats: Vec<netsim_model::NetsimRadioStats>) {
        let mut guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.as_ref().is_none_or(|(stored_gen, _)| generation > *stored_gen) {
            *guard = Some((generation, stats));
        }
    }
}

struct ChipStatsSnapshot {
    device_id: u32,
    chip: Chip,
    stream_stats: Option<Arc<StreamStats>>,
    last_known: LastKnownChipStats,
}

struct FetchedChipRadioData {
    generation: u64,
    chip_stats_map: HashMap<ChipId, Vec<netsim_model::NetsimRadioStats>>,
    chip_state_map: HashMap<ChipId, Chip>,
}

impl FetchedChipRadioData {
    async fn fetch(
        chip_clients: &HashMap<ChipKind, Box<dyn ChipClient>>,
        state_chips: Vec<(ChipKind, u32)>,
    ) -> Self {
        let generation = NEXT_STATS_FETCH_GEN.fetch_add(1, Ordering::Relaxed);
        let stats_futures = chip_clients.values().map(|client| async move {
            tokio::time::timeout(CHIP_READ_TIMEOUT, client.read_statistics())
                .await
                .ok()
                .and_then(Result::ok)
        });
        let state_futures = state_chips.into_iter().filter_map(|(kind, id)| {
            let client = chip_clients.get(&kind)?;
            let id = ChipId(id);
            Some(async move {
                let res = tokio::time::timeout(CHIP_READ_TIMEOUT, client.read(id))
                    .await
                    .ok()
                    .and_then(Result::ok);
                (id, res)
            })
        });

        let (stats_results, state_results) = tokio::join!(
            futures::future::join_all(stats_futures),
            futures::future::join_all(state_futures),
        );

        let mut chip_stats_map: HashMap<ChipId, Vec<netsim_model::NetsimRadioStats>> =
            HashMap::new();
        for stats in stats_results.into_iter().flatten() {
            for stat in stats {
                chip_stats_map.entry(ChipId(stat.id)).or_default().push(stat);
            }
        }

        let chip_state_map: HashMap<ChipId, Chip> =
            state_results.into_iter().filter_map(|(id, res)| res.map(|chip| (id, chip))).collect();

        Self { generation, chip_stats_map, chip_state_map }
    }

    fn resolve_chip_stats(
        &self,
        device_id: u32,
        chip: &Chip,
        stream_stats: Option<&Arc<StreamStats>>,
        last_known: &LastKnownChipStats,
    ) -> Vec<netsim_model::NetsimRadioStats> {
        let chip_id = ChipId(chip.id);
        let duration_secs = stream_stats.map_or(0, |s| s.start_time.elapsed().as_secs());

        if let Some(client_stats) =
            self.chip_stats_map.get(&chip_id).filter(|stats| !stats.is_empty())
        {
            let mut chip_stats: Vec<netsim_model::NetsimRadioStats> = client_stats
                .iter()
                .map(|stat| {
                    let mut radio_stats = stat.clone();
                    radio_stats.id = device_id;
                    radio_stats.duration_secs = duration_secs;
                    radio_stats
                })
                .collect();

            last_known.set(self.generation, chip_stats.clone());
            if let Some(stream_stats) = stream_stats {
                crate::utils::distribute_stream_stats(&mut chip_stats, stream_stats);
            }
            return chip_stats;
        }

        if let Some(mut chip_stats) = last_known.get() {
            for stat in &mut chip_stats {
                stat.duration_secs = duration_secs;
            }
            if let Some(stream_stats) = stream_stats {
                crate::utils::distribute_stream_stats(&mut chip_stats, stream_stats);
            }
            return chip_stats;
        }

        if let Some(ss) = stream_stats {
            let radio_kind = if chip.kind == ChipKind::BLUETOOTH {
                let chip_state = self.chip_state_map.get(&chip_id).unwrap_or(chip);
                DeviceActor::resolve_bluetooth_kind(chip, Some(chip_state))
            } else {
                Some(netsim_model::chip_kind_to_radio_kind(chip.kind))
            };

            if let Some(kind) = radio_kind {
                return vec![crate::utils::stream_to_model_stats(
                    device_id,
                    kind,
                    duration_secs,
                    ss,
                )];
            }
        }

        Vec::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalDevice {
    device: device_api::Device,
    create_params: Option<DeviceCreate>,
    guid: Option<String>,
    #[serde(skip)]
    stream_backed_chips: HashSet<ChipId>,
    #[serde(skip)]
    chip_stats: HashMap<ChipId, Arc<StreamStats>>,
    #[serde(skip)]
    last_known_stats: HashMap<ChipId, LastKnownChipStats>,
    #[serde(skip)]
    initial_chips: HashMap<ChipId, InitialChipMetadata>,
}

impl InternalDevice {
    fn from_create_params(id: DeviceId, params: DeviceCreate) -> Result<Self, DeviceError> {
        Ok(InternalDevice {
            device: device_api::Device {
                id: id.0,
                name: params.device_config.name.clone(),
                visible: params.device_config.visible,
                pose: params.device_config.pose,
                builtin: params.device_config.builtin,
                chips: vec![],
                device_info: params.device_config.device_info.clone(),
            },
            create_params: Some(params),
            guid: None,
            stream_backed_chips: HashSet::new(),
            chip_stats: HashMap::new(),
            last_known_stats: HashMap::new(),
            initial_chips: HashMap::new(),
        })
    }
}

impl DeviceActor {
    fn record_modification(&self) {
        self.last_modified.send_replace(SystemTime::now());
    }

    fn has_active_clients(&self) -> bool {
        self.devices.values().any(|d| !d.device.builtin) || !self.keepalives.is_empty()
    }

    fn update_idle_state(&mut self, ctx: &mut DynContext<Self>) {
        let has_active_devices = self.has_active_clients();

        if has_active_devices {
            self.has_seen_device = true;
            if let Some(key) = self.startup_timer.take() {
                ctx.cancel_timer(key);
            }
            if let Some(key) = self.idle_timer.take() {
                ctx.cancel_timer(key);
            }
        } else if self.has_seen_device
            && self.idle_timer.is_none()
            && let Some(timeout) = self.idle_timeout
        {
            info!("DeviceActor: Scheduling idle shutdown in {:?}", timeout);
            let key = ctx.run_later(timeout, Box::new(Self::on_idle_timeout));
            self.idle_timer = Some(key);
        }
    }

    /// Snapshots actor-local stats state and schedules chip-stats collection
    /// and disk persistence on a background task so the actor event loop does
    /// not await chip RPCs or disk I/O.
    pub(crate) fn schedule_stats_save(&mut self) {
        let mut chip_snapshots = Vec::new();
        for device_entry in self.devices.values_mut() {
            let device_id = device_entry.device.id;
            for chip in &device_entry.device.chips {
                let chip_id = ChipId(chip.id);
                let last_known = device_entry.last_known_stats.entry(chip_id).or_default().clone();
                chip_snapshots.push(ChipStatsSnapshot {
                    device_id,
                    chip: chip.clone(),
                    stream_stats: device_entry.chip_stats.get(&chip_id).cloned(),
                    last_known,
                });
            }
        }

        let chip_clients = Arc::clone(&self.chip_clients);
        let stats_snapshot = self.stats.clone();
        let previous_task = self.stats_write_task.take();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let task_dispatch = dispatch.clone();

        // Spawn a background async task so the actor loop never awaits chip-stats
        // RPCs or disk I/O. Awaiting the previous task preserves write ordering
        // and bounds in-flight stats RPC batches to one at a time.
        let task = tokio::spawn(
            async move {
                if let Some(t) = previous_task
                    && let Err(error) = t.await
                {
                    warn!(
                        code = err::Code::StatsPreviousWriteFailed as u32,
                        %error,
                        "DeviceActor: Previous stats write failed"
                    );
                }

                let bt_state_chips = chip_snapshots
                    .iter()
                    .filter(|snap| snap.chip.kind == ChipKind::BLUETOOTH)
                    .map(|snap| (snap.chip.kind, snap.chip.id))
                    .collect();

                let (fetched, wifi_ipc_stats, uwb_api, nfc_ipc_stats, nfc_service_stats) = tokio::join!(
                    FetchedChipRadioData::fetch(&chip_clients, bt_state_chips),
                    Self::collect_chip_stats::<netsim_proto::stats::WifiIpcStats>(
                        &chip_clients,
                        ChipKind::WIFI,
                    ),
                    Self::collect_chip_stats::<netsim_proto::stats::UwbApiStats>(
                        &chip_clients,
                        ChipKind::UWB,
                    ),
                    Self::collect_chip_stats::<netsim_proto::stats::NfcIpcStats>(
                        &chip_clients,
                        ChipKind::NFC,
                    ),
                    Self::collect_nfc_service_stats_async(&chip_clients),
                );

                let active_proto_stats = chip_snapshots
                    .iter()
                    .flat_map(|snap| {
                        fetched.resolve_chip_stats(
                            snap.device_id,
                            &snap.chip,
                            snap.stream_stats.as_ref(),
                            &snap.last_known,
                        )
                    })
                    .map(to_proto_stats)
                    .collect();

                let (wifi_stats, wifi_api) = match wifi_ipc_stats {
                    Some(mut ipc) => (ipc.wifi_stats.take(), ipc.wifi_api_stats.take()),
                    None => (None, None),
                };
                let (nfc_stats, nfc_api) = match nfc_ipc_stats {
                    Some(mut ipc) => (ipc.nfc_stats.take(), ipc.nfc_api_stats.take()),
                    None => (None, None),
                };

                let (combined_stats, path) =
                    stats_snapshot.into_combined_stats(crate::stats::CombinedStatsInputs {
                        active_stats: active_proto_stats,
                        wifi_stats,
                        wifi_api,
                        uwb_api,
                        nfc_api,
                        nfc_stats,
                        nfc_service_stats,
                    });

                // Spawn blocking write for disk I/O
                let res = tokio::task::spawn_blocking(move || {
                    tracing::dispatcher::with_default(&dispatch, || {
                        // Failures are logged with error codes inside Stats::write_to_disk.
                        let _ = crate::stats::write_combined_stats(combined_stats, path);
                    });
                })
                .await;

                if let Err(error) = res {
                    error!(
                        code = err::Code::TaskPanicked as u32,
                        %error,
                        "DeviceActor: Stats write task panicked"
                    );
                }
            }
            .with_subscriber(task_dispatch),
        );

        self.stats_write_task = Some(task);
    }

    fn apply_chip_packet_counts(chip: &mut Chip, client_stats: &[netsim_model::NetsimRadioStats]) {
        for stat in client_stats {
            match (&mut chip.variant, stat.kind) {
                (Some(netsim_model::ChipVariant::Wifi(wifi)), netsim_model::RadioKind::Wifi) => {
                    wifi.radio.tx_count = stat.tx_count;
                    wifi.radio.rx_count = stat.rx_count;
                }
                (Some(netsim_model::ChipVariant::Uwb(uwb)), netsim_model::RadioKind::Uwb) => {
                    uwb.radio.tx_count = stat.tx_count;
                    uwb.radio.rx_count = stat.rx_count;
                }
                (
                    Some(netsim_model::ChipVariant::Bluetooth(bt)),
                    netsim_model::RadioKind::BluetoothLowEnergy,
                ) => {
                    bt.low_energy.tx_count = stat.tx_count;
                    bt.low_energy.rx_count = stat.rx_count;
                }
                (
                    Some(netsim_model::ChipVariant::Bluetooth(bt)),
                    netsim_model::RadioKind::BluetoothClassic,
                ) => {
                    bt.classic.tx_count = stat.tx_count;
                    bt.classic.rx_count = stat.rx_count;
                }
                (Some(netsim_model::ChipVariant::Nfc(nfc)), netsim_model::RadioKind::Nfc) => {
                    nfc.radio.tx_count = stat.tx_count;
                    nfc.radio.rx_count = stat.rx_count;
                }
                _ => {}
            }
        }
    }

    async fn collect_radio_stats_async(&mut self) -> Vec<netsim_model::NetsimRadioStats> {
        let mut state_chips = Vec::new();
        for device in self.devices.values() {
            for chip in &device.device.chips {
                if matches!(chip.kind, ChipKind::BLUETOOTH | ChipKind::CELLULAR) {
                    state_chips.push((chip.kind, chip.id));
                }
            }
        }

        let fetched = FetchedChipRadioData::fetch(&self.chip_clients, state_chips).await;

        let mut stats_list = Vec::new();
        let mut modified = false;
        for device_entry in self.devices.values_mut() {
            for chip in &mut device_entry.device.chips {
                let chip_id = ChipId(chip.id);
                if let Some(fresh_chip) = fetched.chip_state_map.get(&chip_id) {
                    if chip.kind == ChipKind::CELLULAR
                        && (chip.enabled != fresh_chip.enabled
                            || chip.variant != fresh_chip.variant)
                    {
                        chip.enabled = fresh_chip.enabled;
                        chip.variant.clone_from(&fresh_chip.variant);
                        modified = true;
                    } else if chip.kind == ChipKind::BLUETOOTH
                        && let (
                            Some(netsim_model::ChipVariant::Bluetooth(bt)),
                            Some(netsim_model::ChipVariant::Bluetooth(fresh_bt)),
                        ) = (&mut chip.variant, &fresh_chip.variant)
                        && matches!(bt.mode, netsim_model::BluetoothMode::Device(_))
                        && !fresh_bt.address.is_empty()
                        && bt.address != fresh_bt.address
                    {
                        bt.address.clone_from(&fresh_bt.address);
                        modified = true;
                    }
                }

                if let Some(client_stats) =
                    fetched.chip_stats_map.get(&chip_id).filter(|v| !v.is_empty())
                {
                    Self::apply_chip_packet_counts(chip, client_stats);
                }

                let stream_stats = device_entry.chip_stats.get(&chip_id);
                let last_known = device_entry.last_known_stats.entry(chip_id).or_default();
                stats_list.extend(fetched.resolve_chip_stats(
                    device_entry.device.id,
                    chip,
                    stream_stats,
                    last_known,
                ));
            }
        }
        if modified {
            self.record_modification();
        }
        stats_list
    }

    async fn collect_chip_stats<T: Message>(
        chip_clients: &HashMap<ChipKind, Box<dyn ChipClient>>,
        kind: netsim_model::ChipKind,
    ) -> Option<T> {
        let client = chip_clients.get(&kind)?;
        let stats_bytes = tokio::time::timeout(CHIP_READ_TIMEOUT, client.get_global_stats())
            .await
            .inspect_err(
                |error| debug!(%error, "DeviceActor: Timeout getting {:?} global stats", kind),
            )
            .ok()?
            .inspect_err(|error| {
                warn!(
                    code = err::Code::GlobalRadioStatsQueryFailed as u32,
                    %error,
                    "DeviceActor: Failed to get global stats for {:?}",
                    kind
                );
            })
            .ok()??;

        T::parse_from_bytes(&stats_bytes)
            .inspect_err(|error| {
                error!(
                    code = err::Code::RadioStatsParseFailed as u32,
                    %error,
                    "DeviceActor: Failed to parse {:?}Stats",
                    kind
                );
            })
            .ok()
    }

    async fn collect_nfc_service_stats_async(
        chip_clients: &HashMap<ChipKind, Box<dyn ChipClient>>,
    ) -> Option<netsim_proto::stats::NfcServiceStats> {
        let client = chip_clients.get(&netsim_model::ChipKind::NFC)?;
        match tokio::time::timeout(CHIP_READ_TIMEOUT, client.get_service_stats()).await {
            Ok(Ok(Some(stats_bytes))) => {
                match netsim_proto::stats::NfcServiceStats::parse_from_bytes(&stats_bytes) {
                    Ok(stats) => Some(stats),
                    Err(error) => {
                        error!(
                            code = err::Code::NfcServiceStatsParseFailed as u32,
                            %error,
                            "DeviceActor: Failed to parse NfcServiceStats"
                        );
                        None
                    }
                }
            }
            Ok(Ok(None)) => None,
            Ok(Err(error)) => {
                warn!(
                    code = err::Code::NfcServiceStatsQueryFailed as u32,
                    %error,
                    "DeviceActor: Failed to get NFC service stats"
                );
                None
            }
            Err(_) => {
                debug!("DeviceActor: Timeout getting NFC service stats");
                None
            }
        }
    }

    /// Resolves the specific RadioKind for a chip, handling ambiguous cases
    /// like Bluetooth. Fetches fresh chip state if necessary to distinguish
    /// between LE and Classic.
    async fn resolve_radio_kind(&self, chip: &Chip) -> Option<netsim_model::RadioKind> {
        if chip.kind != netsim_model::ChipKind::BLUETOOTH {
            return Some(netsim_model::chip_kind_to_radio_kind(chip.kind));
        }

        // Try to get fresh chip state
        let fresh_chip = if let Some(client) = self.chip_clients.get(&chip.kind) {
            tokio::time::timeout(CHIP_READ_TIMEOUT, client.read(ChipId(chip.id)))
                .await
                .ok()
                .and_then(Result::ok)
        } else {
            None
        };

        let chip = fresh_chip.as_ref().unwrap_or(chip);
        Self::resolve_bluetooth_kind(chip, Some(chip))
    }

    fn resolve_bluetooth_kind(
        chip: &Chip,
        state: Option<&Chip>,
    ) -> Option<netsim_model::RadioKind> {
        let chip_state = state.unwrap_or(chip);
        match (chip_state.is_le_enabled(), chip_state.is_classic_enabled()) {
            (true, false) => Some(netsim_model::RadioKind::BluetoothLowEnergy),
            (false, true) => Some(netsim_model::RadioKind::BluetoothClassic),
            _ => None, /* Ambiguous (Dual Mode) or Invalid -> Drop
                        * TODO: Requires HCI packet inspection to accurately distinguish traffic */
        }
    }

    async fn detach_capture(&self, chip_id: ChipId) {
        let Some(capture_client) = &self.capture_client else {
            return;
        };
        if let Err(error) = capture_client.detach_capture(chip_id).await {
            if is_chip_not_found(&error) {
                debug!(%error, "Capture for chip {chip_id} already removed; continuing");
            } else {
                warn!(
                    code = err::Code::CaptureDetachFailed as u32,
                    %error,
                    "Failed to detach capture for chip {chip_id}; continuing"
                );
            }
        }
    }

    async fn perform_device_deletion(
        &mut self,
        id: DeviceId,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), DeviceError> {
        let stats_to_archive = {
            let Some(internal_device) = self.devices.get(&id) else {
                return Err(DeviceError::DeviceNotFound(id.to_string()));
            };

            let chips = internal_device.device.chips.clone();
            let mut stats_to_archive = Vec::new();
            for chip in &chips {
                let chip_id = ChipId(chip.id);
                let stream_stats = internal_device.chip_stats.get(&chip_id).cloned();
                let cached_stats = internal_device
                    .last_known_stats
                    .get(&chip_id)
                    .and_then(LastKnownChipStats::get);
                stats_to_archive.push((chip.clone(), stream_stats, cached_stats));
            }
            stats_to_archive
        };

        for (chip, stream_stats, cached_stats) in stats_to_archive {
            let chip_id = ChipId(chip.id);
            self.archive_chip_stats(id, &chip, stream_stats, cached_stats.as_ref()).await;
            if let Some(chip_client) = self.chip_clients.get(&chip.kind)
                && let Err(error) = chip_client.delete(chip_id).await
            {
                if is_chip_not_found(&error) {
                    debug!(%error, "Chip {chip_id} of device {id} already removed; continuing");
                } else {
                    warn!(
                        code = err::Code::ChipDeleteFailed as u32,
                        %error,
                        "Failed to delete chip {chip_id} of device {id}; continuing"
                    );
                }
            }
            if let Err(error) = self.link_client.notify_chip_removed(chip_id).await {
                warn!(
                    code = err::Code::LinkNotifyOnDeviceDeleteFailed as u32,
                    %error,
                    "Failed to notify link actor about chip {chip_id} removal; continuing"
                );
            }
            self.detach_capture(chip_id).await;
        }

        if let Some(internal_device) = self.devices.remove(&id)
            && let Some(guid) = &internal_device.guid
        {
            self.guid_to_id.remove(guid);
        }
        self.record_modification();
        self.stats.update_device_count(self.devices.len(), false);
        self.update_idle_state(ctx);
        self.schedule_stats_save();
        Ok(())
    }

    async fn remove_and_archive_chip(&mut self, device_id: DeviceId, chip_id: ChipId) -> bool {
        let (chip, stream_stats, cached_stats) = {
            let Some(entity) = self.devices.get_mut(&device_id) else {
                return false;
            };
            let Some(pos) = entity.device.chips.iter().position(|c| c.id == chip_id.0) else {
                return false;
            };
            let chip = entity.device.chips.remove(pos);
            entity.stream_backed_chips.remove(&chip_id);
            let stream_stats = entity.chip_stats.remove(&chip_id);
            let cached_stats =
                entity.last_known_stats.remove(&chip_id).as_ref().and_then(LastKnownChipStats::get);
            entity.initial_chips.remove(&chip_id);
            (chip, stream_stats, cached_stats)
        };

        info!("DeviceActor: Removed chip {chip_id} (kind {}) from device {device_id}", chip.kind);
        self.archive_chip_stats(device_id, &chip, stream_stats, cached_stats.as_ref()).await;
        if let Some(chip_client) = self.chip_clients.get(&chip.kind) {
            let _ = chip_client.delete(chip_id).await;
        }
        if let Err(error) = self.link_client.notify_chip_removed(chip_id).await {
            warn!(
                code = err::Code::LinkNotifyOnChipRemoveFailed as u32,
                %error,
                "DeviceActor: Failed to notify LinkActor of chip remove"
            );
        }
        self.detach_capture(chip_id).await;
        true
    }

    async fn finish_chip_removal(
        &mut self,
        device_id: DeviceId,
        removed: bool,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), DeviceError> {
        let should_delete = self
            .devices
            .get(&device_id)
            .ok_or_else(|| DeviceError::DeviceNotFound(device_id.to_string()))?
            .device
            .chips
            .is_empty();

        if !removed && !should_delete {
            return Ok(());
        }

        if should_delete {
            info!("DeviceActor: Device {} is empty, auto-deleting", device_id);
            self.handle_delete(device_id, ctx).await?;
        } else {
            self.record_modification();
            // Save stats if we didn't delete the device (partial update)
            self.schedule_stats_save();
            info!("DeviceActor: Device {} is NOT empty after chip removal", device_id);
        }

        Ok(())
    }

    async fn perform_chip_removal(
        &mut self,
        device_id: DeviceId,
        chip_id: ChipId,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), DeviceError> {
        if !self.devices.contains_key(&device_id) {
            return Err(DeviceError::DeviceNotFound(device_id.to_string()));
        }
        let removed = self.remove_and_archive_chip(device_id, chip_id).await;
        self.finish_chip_removal(device_id, removed, ctx).await
    }

    async fn archive_chip_stats(
        &mut self,
        device_id: DeviceId,
        chip: &Chip,
        stream_stats: Option<Arc<StreamStats>>,
        cached_stats: Option<&Vec<netsim_model::NetsimRadioStats>>,
    ) {
        debug!("DeviceActor: Archiving stats for device {} chip {}", device_id, chip.id);

        let mut archive_stats = |mut chip_stats: Vec<netsim_model::NetsimRadioStats>| {
            if let Some(stream_stats) = &stream_stats {
                crate::utils::distribute_stream_stats(&mut chip_stats, stream_stats);
            }
            for radio_stats in chip_stats {
                self.stats.archive(to_proto_stats(radio_stats));
            }
        };

        if let Some(client) = self.chip_clients.get(&chip.kind)
            && let Ok(Ok(stats)) =
                tokio::time::timeout(CHIP_READ_TIMEOUT, client.read_statistics()).await
        {
            let chip_stats: Vec<_> = stats
                .into_vec()
                .into_iter()
                .filter(|s| s.id == chip.id)
                .map(|mut s| {
                    s.id = device_id.0;
                    s.duration_secs =
                        stream_stats.as_ref().map_or(0, |x| x.start_time.elapsed().as_secs());
                    s
                })
                .collect();

            if !chip_stats.is_empty() {
                archive_stats(chip_stats);
                return;
            }
        }

        if let Some(cached) = cached_stats {
            debug!("DeviceActor: Using cached LKG stats for chip {}", chip.id);
            archive_stats(cached.clone());
            return;
        }

        if let Some(stream_stats) = stream_stats {
            if let Some(kind) = self.resolve_radio_kind(chip).await {
                self.stats.archive(crate::utils::stream_to_proto_stats(
                    device_id.0,
                    kind,
                    stream_stats.start_time.elapsed().as_secs(),
                    &stream_stats,
                ));
            } else {
                debug!(
                    "DeviceActor: Dropping ambiguous stats for chip {} kind {:?}",
                    chip.id, chip.kind
                );
            }
        }
    }

    fn collect_bluetooth_addresses(&self) -> Vec<String> {
        self.devices
            .values()
            .flat_map(|d| &d.device.chips)
            .filter_map(|c| match &c.variant {
                Some(netsim_model::ChipVariant::Bluetooth(bt)) if !bt.address.is_empty() => {
                    Some(bt.address.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// Adds a chip to a device.
    #[allow(clippy::too_many_arguments)]
    async fn perform_add_chip(
        next_chip_id: &Arc<AtomicU32>,
        chip_clients: &HashMap<ChipKind, Box<dyn ChipClient>>,
        link_client: &dyn LinkClient,
        capture_client: Option<&Arc<dyn CaptureSender>>,
        existing_bt_addresses: &[String],
        entity: &mut InternalDevice,
        mut chip: netsim_model::Chip,
        packet_stream: Option<PacketStream>,
        packet_sink: Option<PacketSink>,
        avd_mac: Option<AvdMacSnapshot>,
    ) -> Result<ChipId, DeviceError> {
        if let Some(netsim_model::ChipVariant::Bluetooth(ref bt)) = chip.variant
            && let netsim_model::BluetoothMode::Beacon(ref beacon_params) = bt.mode
        {
            let explicit_addr = Some(bt.address.as_str()).filter(|s| !s.is_empty()).or_else(|| {
                Some(beacon_params.ble_beacon.address.as_str()).filter(|s| !s.is_empty())
            });
            if let Some(addr) = explicit_addr {
                if !is_valid_ble_address(addr) {
                    return Err(DeviceError::InvalidInput(format!("Invalid BLE address: {addr}")));
                }
                if is_ble_address_in_use(addr, existing_bt_addresses, &entity.device.chips) {
                    return Err(DeviceError::AlreadyExists(format!(
                        "BLE address already in use: {addr}"
                    )));
                }
            }
        }

        let chip_id = ChipId(next_chip_id.fetch_add(1, Ordering::SeqCst));
        let chip_kind = chip.kind;
        let chip_name = if chip.name.is_empty() {
            if matches!(
                chip.variant,
                Some(netsim_model::ChipVariant::Bluetooth(ref bt))
                    if matches!(bt.mode, netsim_model::BluetoothMode::Beacon(_))
            ) && entity.device.name.is_empty()
            {
                format!("Beacon-{}", chip_id.0)
            } else if !entity.device.name.is_empty()
                && !entity.device.chips.iter().any(|c| c.name == entity.device.name)
            {
                entity.device.name.clone()
            } else {
                format!("{}-{}", chip_kind, chip_id.0)
            }
        } else {
            chip.name.clone()
        };

        if entity.device.chips.iter().any(|c| c.kind == chip_kind && c.name == chip_name) {
            return Err(DeviceError::DuplicateChip { kind: chip_kind, name: chip_name });
        }

        if let Some(netsim_model::ChipVariant::Bluetooth(ref mut bt)) = chip.variant
            && let netsim_model::BluetoothMode::Beacon(ref mut beacon_params) = bt.mode
        {
            if entity.device.name.is_empty() {
                entity.device.name.clone_from(&chip_name);
            }
            let addr = if let Some(existing) =
                Some(bt.address.as_str()).filter(|s| !s.is_empty()).or_else(|| {
                    Some(beacon_params.ble_beacon.address.as_str()).filter(|s| !s.is_empty())
                }) {
                existing.to_owned()
            } else {
                let generated =
                    format!("00:00:00:00:{:02x}:{:02x}", (chip_id.0 >> 8) as u8, chip_id.0 as u8);
                if is_ble_address_in_use(&generated, existing_bt_addresses, &entity.device.chips) {
                    return Err(DeviceError::AlreadyExists(format!(
                        "BLE address already in use: {generated}"
                    )));
                }
                generated
            };
            bt.address.clone_from(&addr);
            beacon_params.ble_beacon.address = addr;
            bt.low_energy.state.get_or_insert(true);
            bt.classic.state.get_or_insert(false);
        }
        let manufacturer = if chip.manufacturer.is_empty() {
            entity
                .device
                .device_info
                .as_ref()
                .map_or_else(|| "Unknown".to_string(), |info| info.kind.clone())
        } else {
            chip.manufacturer.clone()
        };
        let product_name = if chip.product_name.is_empty() {
            entity.device.name.clone()
        } else {
            chip.product_name.clone()
        };

        if !chip_name.is_empty() && chip_name != entity.device.name {
            info!(
                "DeviceActor: AddChip {chip_id} (kind {chip_kind}, name \"{}\") to device {} ({})",
                chip_name, entity.device.id, entity.device.name
            );
        } else {
            info!(
                "DeviceActor: AddChip {chip_id} (kind {chip_kind}) to device {} ({})",
                entity.device.id, entity.device.name
            );
        }

        let chip_client = chip_clients.get(&chip_kind).ok_or_else(|| {
            DeviceError::ChipKindNotSupported(format!("No chip client for {chip_kind}"))
        })?;

        let has_packet_stream = packet_stream.is_some();
        let (packet_stream, packet_sink, stream_stats) = create_capture_and_wrap_streams(
            capture_client.cloned(),
            chip_id,
            chip_kind,
            entity.device.name.clone(),
            entity.device.adb_serial().unwrap_or_default().to_string(),
            packet_stream,
            packet_sink,
        )
        .await;

        chip.id = chip_id.0;
        chip.name = chip_name;
        chip.manufacturer = manufacturer;
        chip.product_name = product_name;
        chip.device_id = DeviceId(entity.device.id);
        chip.pose = entity.device.pose;

        let chip_create_params = ChipCreate {
            packet_stream,
            packet_sink,
            chip: chip.clone(),
            device_name: (!entity.device.name.is_empty()).then(|| entity.device.name.clone()),
            avd_mac,
        };

        if let Err(create_error) = chip_client.create(chip_id, chip_create_params).await {
            if let Some(client) = capture_client
                && let Err(error) = client.delete_capture(chip_id).await
                && !is_chip_not_found(&error)
            {
                warn!(
                    code = err::Code::CaptureDeleteFailed as u32,
                    %error,
                    "Failed to delete capture for chip {chip_id} after failed chip create"
                );
            }
            return Err(create_error.into());
        }
        if let Some(stats) = stream_stats {
            entity.chip_stats.insert(chip_id, stats);
        }
        if has_packet_stream {
            entity.stream_backed_chips.insert(chip_id);
        }
        entity.initial_chips.insert(
            chip_id,
            InitialChipMetadata {
                manufacturer: chip.manufacturer.clone(),
                product_name: chip.product_name.clone(),
                links: chip.links.clone(),
            },
        );
        if let Some(netsim_model::ChipVariant::Cell(cell)) = &mut chip.variant {
            cell.clear_provisioning();
        }
        entity.device.chips.push(chip);

        if let Err(error) = link_client.notify_chip_added(chip_id, chip_kind).await {
            warn!(
                code = err::Code::LinkNotifyOnChipAddFailed as u32,
                %error,
                "DeviceActor: Failed to notify LinkActor of chip add"
            );
        }

        Ok(chip_id)
    }

    async fn perform_create_device(
        &mut self,
        id: Option<DeviceId>,
        params: DeviceCreate,
        packet_stream: Option<PacketStream>,
        packet_sink: Option<PacketSink>,
        avd_mac: Option<AvdMacSnapshot>,
        ctx: &mut DynContext<Self>,
    ) -> Result<DeviceId, DeviceError> {
        validate_pose(params.device_config.pose)?;
        info!("DeviceActor: Create device {}", params.device_config.name);

        let is_auto_id = id.is_none();
        let id = id.unwrap_or(DeviceId(self.next_device_id));

        let existing_bt_addresses = self.collect_bluetooth_addresses();
        let mut entity = InternalDevice::from_create_params(id, params.clone())?;
        let chip: netsim_model::Chip = params.chip.into();
        Self::perform_add_chip(
            &self.next_chip_id,
            &self.chip_clients,
            self.link_client.as_ref(),
            self.capture_client.as_ref(),
            &existing_bt_addresses,
            &mut entity,
            chip,
            packet_stream,
            packet_sink,
            avd_mac,
        )
        .await?;

        if is_auto_id {
            self.next_device_id += 1;
        }
        self.devices.insert(id, entity);
        self.record_modification();
        self.stats.update_device_count(self.devices.len(), true);

        if let Some(device_info) = &params.device_config.device_info {
            self.stats.add_device_stats(crate::utils::to_proto_device_stats(id.0, device_info));
        }

        self.update_idle_state(ctx);
        Ok(id)
    }

    /// Adds a chip to a device by GUID, creating the device if necessary.
    async fn perform_add_chip_by_guid(
        &mut self,
        params: DeviceAddChip,
        ctx: &mut DynContext<Self>,
    ) -> Result<DeviceActionResult, DeviceError> {
        debug!("DeviceActor: AddChipByGuid {} for device {}", params.chip.kind, params.device_guid);

        if let Some(&id) = self.guid_to_id.get(&params.device_guid) {
            // Add Chip to Existing Device
            // Tear down matching stream-backed chips before perform_add_chip's DuplicateChip check;
            // finish_chip_removal rolls back empty devices if chip creation fails afterward.
            let mut superseded = false;
            if params.packet_stream.is_some() && !params.chip.name.is_empty() {
                let superseded_ids: Vec<ChipId> = {
                    let entity = self
                        .devices
                        .get(&id)
                        .ok_or_else(|| DeviceError::DeviceNotFound(id.to_string()))?;
                    entity
                        .device
                        .chips
                        .iter()
                        .filter(|c| {
                            entity.stream_backed_chips.contains(&ChipId(c.id))
                                && c.kind == params.chip.kind
                                && c.name == params.chip.name
                        })
                        .map(|c| ChipId(c.id))
                        .collect()
                };
                for old_id in superseded_ids {
                    superseded |= self.remove_and_archive_chip(id, old_id).await;
                }
            }

            let existing_bt_addresses = self.collect_bluetooth_addresses();
            let entity = self
                .devices
                .get_mut(&id)
                .ok_or_else(|| DeviceError::DeviceNotFound(id.to_string()))?;

            let chip_id = match Self::perform_add_chip(
                &self.next_chip_id,
                &self.chip_clients,
                self.link_client.as_ref(),
                self.capture_client.as_ref(),
                &existing_bt_addresses,
                entity,
                params.chip,
                params.packet_stream,
                params.packet_sink,
                params.avd_mac,
            )
            .await
            {
                Ok(chip_id) => chip_id,
                Err(err) => {
                    if superseded
                        && let Err(cleanup_err) = self.finish_chip_removal(id, true, ctx).await
                    {
                        warn!(
                            ?cleanup_err,
                            "DeviceActor: Failed cleanup after chip add error on {id}"
                        );
                    }
                    return Err(err);
                }
            };
            self.record_modification();

            // Trigger immediate save
            self.schedule_stats_save();

            Ok(DeviceActionResult::AddChipByGuidSuccess { device_id: id, chip_id })
        } else {
            // Create New Device
            let chip_create_params = DeviceChipCreate::try_from(params.chip)
                .map_err(|e| DeviceError::ChipKindNotSupported(e.to_string()))?;
            let create_params =
                DeviceCreate { device_config: params.device_config, chip: chip_create_params };

            let id = self
                .perform_create_device(
                    None,
                    create_params,
                    params.packet_stream,
                    params.packet_sink,
                    params.avd_mac,
                    ctx,
                )
                .await?;

            // Update GUID mapping
            if let Some(entity) = self.devices.get_mut(&id) {
                entity.guid = Some(params.device_guid.clone());
            }
            self.guid_to_id.insert(params.device_guid, id);

            // Get the chip id (it's the first one, as we just created the device)
            let chip_id = self
                .devices
                .get(&id)
                .ok_or_else(|| DeviceError::DeviceNotFound("Device created without chips".into()))?
                .device
                .chips
                .first()
                .ok_or_else(|| DeviceError::DeviceNotFound("Device created without chips".into()))?
                .id;

            // Trigger immediate save
            self.schedule_stats_save();

            Ok(DeviceActionResult::AddChipByGuidSuccess { device_id: id, chip_id: ChipId(chip_id) })
        }
    }

    /// Callback for startup timeout
    pub(crate) fn on_startup_timeout(&mut self, ctx: &mut dyn Context<Self>) {
        let has_active_devices = self.has_active_clients();
        if !self.has_seen_device && !has_active_devices {
            info!(
                "DeviceActor: Startup timeout reached (no devices connected), initiating shutdown"
            );
            self.trigger_shutdown(ctx);
        }
        self.startup_timer = None;
    }

    /// Callback for idle timeout
    pub(crate) fn on_idle_timeout(&mut self, ctx: &mut dyn Context<Self>) {
        let has_active_devices = self.has_active_clients();
        if !has_active_devices {
            info!("DeviceActor: Idle timeout reached, initiating shutdown");
            self.trigger_shutdown(ctx);
        }
        self.idle_timer = None;
    }

    /// Initiates graceful shutdown. Pending stats writes stay chained on
    /// `stats_write_task`, and `on_shutdown` drains them before the final save
    /// so later saves never run concurrently with an earlier write.
    fn trigger_shutdown(&mut self, ctx: &mut dyn Context<Self>) {
        self.shutting_down = true;
        if let Some(client) = self.self_client.clone() {
            tokio::spawn(
                async move {
                    if let Err(error) = client.shutdown().await {
                        if err::is_expected_shutdown_actor_error(
                            &error,
                            client.has_concurrent_shutdown(),
                        ) {
                            debug!(%error, "DeviceActor: Expected actor shutdown during teardown");
                        } else {
                            error!(
                                code = err::Code::ActorShutdownFailed as u32,
                                %error,
                                "DeviceActor: Failed to shutdown"
                            );
                        }
                    }
                }
                .with_current_subscriber(),
            );
        } else {
            warn!(
                code = err::Code::ShutdownWithoutSelfClient as u32,
                "DeviceActor: No self_client, forcing immediate shutdown"
            );
            ctx.shutdown();
        }
    }

    async fn perform_reset(
        &mut self,
        target_id: Option<DeviceId>,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), DeviceError> {
        let (devices_to_delete, devices_to_reset) = if let Some(target_id) = target_id {
            if !self.devices.contains_key(&target_id) {
                return Err(DeviceError::DeviceNotFound(target_id.to_string()));
            }
            (vec![], vec![target_id])
        } else {
            let mut to_delete = vec![];
            let mut to_reset = vec![];

            for (device_id, device) in &self.devices {
                if device.guid.is_some() || device.device.builtin {
                    to_reset.push(*device_id);
                } else {
                    to_delete.push(*device_id);
                }
            }
            (to_delete, to_reset)
        };

        let mut device_delete_errors = Vec::new();
        for device_id in devices_to_delete {
            info!("DeviceActor: Deleting internal device {}", device_id);
            if let Err(error) = self.perform_device_deletion(device_id, ctx).await {
                warn!(
                    code = err::Code::ChipDeviceResetFailed as u32,
                    %error,
                    "DeviceActor: Failed to reset chip device {}",
                    device_id
                );
                device_delete_errors.push((device_id, error));
            }
        }

        let mut chip_reset_errors = Vec::new();
        for device_id in devices_to_reset {
            let Some(device) = self.devices.get_mut(&device_id) else {
                continue;
            };
            info!("DeviceActor: Resetting device {}", device.device.name);

            let (original_pos, original_orient) = device
                .create_params
                .as_ref()
                .map(|p| (p.device_config.pose.position, p.device_config.pose.orientation))
                .unwrap_or_default();

            device.device.visible = true;
            device.device.pose.position = original_pos;
            device.device.pose.orientation = original_orient;

            for chip in &mut device.device.chips {
                chip.pose.position = original_pos;
                chip.pose.orientation = original_orient;

                if let Some(chip_client) = self.chip_clients.get(&chip.kind) {
                    match chip_client.reset(ChipId(chip.id)).await {
                        Ok(updated_chip) => {
                            if let Some(initial) = device.initial_chips.get(&ChipId(chip.id)) {
                                chip.manufacturer.clone_from(&initial.manufacturer);
                                chip.product_name.clone_from(&initial.product_name);
                                chip.links.clone_from(&initial.links);
                            }
                            chip.enabled = updated_chip.enabled;
                            chip.variant = updated_chip.variant;
                        }
                        Err(error) => {
                            if is_chip_not_found(&error) {
                                debug!(
                                    %error,
                                    "DeviceActor: Chip {} kind {:?} already removed during reset",
                                    chip.id,
                                    chip.kind
                                );
                            } else {
                                warn!(
                                    code = err::Code::ChipResetFailed as u32,
                                    %error,
                                    "DeviceActor: Failed to reset chip {} kind {:?}",
                                    chip.id,
                                    chip.kind
                                );
                            }
                            chip_reset_errors.push((chip.id, error));
                        }
                    }
                }
            }
        }

        let link_client_error = if target_id.is_none() {
            info!("DeviceActor: Resetting all links");
            if let Err(error) = self.link_client.reset().await {
                warn!(
                    code = err::Code::LinkResetFailed as u32,
                    %error,
                    "DeviceActor: Failed to reset links"
                );
                Some(error)
            } else {
                None
            }
        } else {
            None
        };
        if target_id.is_none()
            && let Some(capture_client) = &self.capture_client
            && let Err(error) = capture_client.prune_detached_captures().await
        {
            warn!(
                code = err::Code::CapturePruneFailed as u32,
                %error,
                "DeviceActor: Failed to prune detached captures"
            );
        }

        self.schedule_stats_save();
        self.record_modification();

        if chip_reset_errors.is_empty() {
            Ok(())
        } else {
            Err(DeviceError::ResetErrors {
                device_delete_errors,
                chip_reset_errors,
                link_client_error,
            })
        }
    }

    fn match_target_chip(
        chips: &[netsim_model::Chip],
        kind: Option<ChipKind>,
        name: &str,
        device_name: &str,
    ) -> Result<usize, DeviceError> {
        let is_empty = name.is_empty();
        let mut exact_matches = Vec::new();
        let mut substring_matches = Vec::new();

        for (idx, chip) in chips.iter().enumerate() {
            if kind.is_none_or(|k| chip.kind == k) && chip.name.contains(name) {
                if !is_empty && chip.name == name {
                    exact_matches.push(idx);
                } else {
                    substring_matches.push(idx);
                }
            }
        }

        if exact_matches.len() > 1 {
            return Err(DeviceError::AmbiguousMatch(name.to_string()));
        }
        if let Some(&target) = exact_matches.first() {
            return Ok(target);
        }

        if substring_matches.is_empty() {
            if !is_empty
                && let Some(expected_kind) = kind
                && let Some(wrong_kind_chip) = chips
                    .iter()
                    .find(|c| c.name == name)
                    .or_else(|| chips.iter().find(|c| c.name.contains(name)))
            {
                return Err(DeviceError::MismatchedChipKind {
                    expected: expected_kind,
                    actual: wrong_kind_chip.kind,
                });
            }
            return Err(DeviceError::ChipNotFound(name.to_string(), device_name.to_string()));
        }
        if substring_matches.len() > 1 {
            if is_empty {
                let ambiguous_kind = substring_matches
                    .first()
                    .and_then(|&idx| chips.get(idx))
                    .map(|c| c.kind)
                    .unwrap_or_default();
                return Err(DeviceError::AmbiguousEmptyMatch { kind: ambiguous_kind });
            }
            return Err(DeviceError::AmbiguousMatch(name.to_string()));
        }

        substring_matches
            .first()
            .copied()
            .ok_or_else(|| DeviceError::ChipNotFound(name.to_string(), device_name.to_string()))
    }
}

fn resolve_chip_updates(
    id: DeviceId,
    existing_device: &InternalDevice,
    devices: &HashMap<DeviceId, InternalDevice>,
    chips: Vec<ChipUpdate>,
) -> Result<HashMap<usize, Vec<ChipUpdate>>, DeviceError> {
    if chips.is_empty() {
        return Err(DeviceError::InvalidInput("chips list cannot be empty".to_string()));
    }
    let mut resolved_chip_updates: HashMap<usize, Vec<ChipUpdate>> = HashMap::new();
    for u in chips {
        let target_kind = u.target_kind();
        if let (Some(expected), Some(variant)) = (target_kind, &u.variant)
            && expected != variant.kind()
        {
            return Err(DeviceError::MismatchedChipKind { expected, actual: variant.kind() });
        }
        if u.id.is_none() && u.name.as_deref().unwrap_or("").is_empty() && target_kind.is_none() {
            return Err(DeviceError::InvalidInput(
                "ChipUpdate requires at least one selector (id, name, kind, or variant)"
                    .to_string(),
            ));
        }
        let target_idx = if let Some(chip_id) = u.id {
            let (idx, actual_kind) = existing_device
                .device
                .chips
                .iter()
                .enumerate()
                .find_map(|(i, c)| (ChipId(c.id) == chip_id).then_some((i, c.kind)))
                .ok_or_else(|| {
                    DeviceError::ChipNotFound(
                        chip_id.to_string(),
                        existing_device.device.name.clone(),
                    )
                })?;
            if let Some(expected_kind) = target_kind
                && actual_kind != expected_kind
            {
                return Err(DeviceError::MismatchedChipKind {
                    expected: expected_kind,
                    actual: actual_kind,
                });
            }
            idx
        } else {
            let name = u.name.as_deref().unwrap_or("");
            DeviceActor::match_target_chip(
                &existing_device.device.chips,
                target_kind,
                name,
                &existing_device.device.name,
            )?
        };

        if let Some(netsim_model::ChipVariantUpdate::Bluetooth(bt_upd)) = &u.variant
            && let Some(ble_beacon) = &bt_upd.ble_beacon
            && !ble_beacon.address.is_empty()
        {
            let addr = &ble_beacon.address;
            if !is_valid_ble_address(addr) {
                return Err(DeviceError::InvalidInput(format!("Invalid BLE address: {addr}")));
            }
            let target_chip_id = existing_device.device.chips.get(target_idx).map(|c| c.id);
            if addr != "00:00:00:00:00:00"
                && devices.values().any(|d| {
                    d.device.chips.iter().any(|c| {
                        !(d.device.id == id.0 && Some(c.id) == target_chip_id)
                            && matches!(
                                &c.variant,
                                Some(netsim_model::ChipVariant::Bluetooth(existing_bt))
                                    if existing_bt.address.eq_ignore_ascii_case(addr)
                            )
                    })
                })
            {
                return Err(DeviceError::AlreadyExists(format!(
                    "BLE address already in use: {addr}"
                )));
            }
        }
        resolved_chip_updates.entry(target_idx).or_default().push(u);
    }
    Ok(resolved_chip_updates)
}

impl ActorService for DeviceActor {
    type Id = DeviceId;
    type Create = DeviceCreate;
    type Update = DeviceUpdate;
    type Action = DeviceAction;
    type ActionResult = DeviceActionResult;
    type Error = DeviceError;
    type Entity = device_api::Device;
    type TypedStream = ();

    async fn handle_create(
        &mut self,
        id: Option<Self::Id>,
        params: Self::Create,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::Id, Self::Error> {
        let effective_name = if params.device_config.name.is_empty() {
            &params.chip.name
        } else {
            &params.device_config.name
        };
        if !effective_name.is_empty()
            && self.devices.values().any(|d| d.device.name == *effective_name)
        {
            return Err(DeviceError::AlreadyExists(effective_name.clone()));
        }
        self.perform_create_device(id, params, None, None, None, ctx).await
    }

    async fn handle_get(
        &self,
        id: Self::Id,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Option<Self::Entity>, Self::Error> {
        Ok(self.devices.get(&id).map(|e| e.device.clone()))
    }

    async fn handle_update(
        &mut self,
        id: Self::Id,
        mut update: Self::Update,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Self::Entity, Self::Error> {
        let Some(existing_device) = self.devices.get(&id) else {
            return Err(DeviceError::DeviceNotFound(id.to_string()));
        };
        validate_pose_update(&update.pose)?;
        let mut resolved_chip_updates = if let Some(chips) = update.chips.take() {
            resolve_chip_updates(id, existing_device, &self.devices, chips)?
        } else {
            HashMap::new()
        };

        // Update does not affect device count, so no timeout logic change needed.
        let Some(entity) = self.devices.get_mut(&id) else {
            return Err(DeviceError::DeviceNotFound(id.to_string()));
        };

        if update.pose.position.is_some()
            || update.pose.orientation.is_some()
            || update.name.is_some()
            || update.visible.is_some()
        {
            info!("DeviceActor: Updating device {id} with {:?}", update);
        }
        let before = entity.device.clone();
        update.apply(&mut entity.device);

        let mut chip_err = None;
        for (idx, chip) in entity.device.chips.iter_mut().enumerate() {
            let Some(chip_client) = self.chip_clients.get(&chip.kind) else {
                continue;
            };

            let mut chip_update = ChipUpdate { pose: update.pose.clone(), ..Default::default() };

            if let Some(updates) = resolved_chip_updates.remove(&idx) {
                for u in updates {
                    chip_update.merge(u);
                }
            }

            if chip_update != ChipUpdate::default() {
                info!(
                    "DeviceActor: Updating chip {} (kind {}) with {:?}",
                    chip.id, chip.kind, chip_update
                );
                match chip_client.update(ChipId(chip.id), chip_update.clone()).await {
                    Ok(updated_chip) => {
                        chip_update.apply(chip);
                        chip.enabled = updated_chip.enabled;
                        chip.variant = updated_chip.variant;
                    }
                    Err(e) => {
                        chip_err = Some(e);
                        break;
                    }
                }
            }
        }

        let modified = chip_err.is_none() || entity.device != before;
        let res = chip_err.map_or_else(|| Ok(entity.device.clone()), |e| Err(e.into()));
        if modified {
            self.record_modification();
        }
        res
    }

    async fn handle_delete(
        &mut self,
        id: Self::Id,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), Self::Error> {
        self.perform_device_deletion(id, ctx).await
    }

    async fn handle_action(
        &mut self,
        id: Option<Self::Id>,
        action: Self::Action,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::ActionResult, Self::Error> {
        // Handle actions that don't require looking up the entity first
        match action {
            DeviceAction::GetRadioStats => {
                let stats = self.collect_radio_stats_async().await;
                Ok(DeviceActionResult::Statistics(stats))
            }
            DeviceAction::GetLastModified => {
                Ok(DeviceActionResult::LastModified(*self.last_modified.borrow()))
            }
            DeviceAction::SubscribeEvents => {
                if self.shutting_down {
                    return Err(DeviceError::ShuttingDown);
                }
                Ok(DeviceActionResult::EventsSubscription(self.last_modified.subscribe()))
            }
            DeviceAction::SaveStats => {
                self.schedule_stats_save();
                Ok(DeviceActionResult::Success)
            }
            DeviceAction::Reset => {
                self.perform_reset(id, ctx).await?;
                Ok(DeviceActionResult::Success)
            }
            DeviceAction::AddChipByGuid { params } => {
                self.perform_add_chip_by_guid(*params, ctx).await
            }
            DeviceAction::NotifyChipRemoved(device_id, chip_id) => {
                // Verify ID match if provided
                if let Some(id) = id
                    && id != device_id
                {
                    return Err(DeviceError::NotFound(format!(
                        "Device ID mismatch: {id} vs {device_id}"
                    )));
                }

                self.perform_chip_removal(device_id, chip_id, ctx).await?;
                Ok(DeviceActionResult::Success)
            }
            DeviceAction::NotifyChipAddress(device_id, chip_id, address) => {
                if let Some(id) = id
                    && id != device_id
                {
                    return Err(DeviceError::NotFound(format!(
                        "Device ID mismatch: {id} vs {device_id}"
                    )));
                }
                let Some(entity) = self.devices.get_mut(&device_id) else {
                    return Err(DeviceError::DeviceNotFound(device_id.to_string()));
                };
                let mut modified = false;
                if !address.is_empty()
                    && let Some(chip) = entity.device.chips.iter_mut().find(|c| c.id == chip_id.0)
                    && let Some(netsim_model::ChipVariant::Bluetooth(bt)) = &mut chip.variant
                    && matches!(bt.mode, netsim_model::BluetoothMode::Device(_))
                {
                    if bt.address != address {
                        bt.address = address;
                        modified = true;
                    }
                } else {
                    debug!(
                        %device_id,
                        %chip_id,
                        %address,
                        "Ignoring NotifyChipAddress for empty address or missing/non-device Bluetooth chip"
                    );
                }
                if modified {
                    self.record_modification();
                }
                Ok(DeviceActionResult::Success)
            }

            DeviceAction::DeleteDevice(id) => {
                let Some(internal_device) = self.devices.get(&id) else {
                    return Err(DeviceError::NotFound(format!("Device not found: {id}")));
                };
                if internal_device.guid.is_some() {
                    return Err(DeviceError::NotFound("Cannot delete external device".to_string()));
                }
                self.perform_device_deletion(id, ctx).await?;
                Ok(DeviceActionResult::Success)
            }
            DeviceAction::DeleteChip(chip_id) => {
                let Some((device_id, is_external)) =
                    self.devices.iter().find_map(|(&dev_id, dev)| {
                        dev.device
                            .chips
                            .iter()
                            .any(|c| c.id == chip_id.0)
                            .then_some((dev_id, dev.guid.is_some()))
                    })
                else {
                    return Err(DeviceError::NotFound(format!("Chip not found: {chip_id}")));
                };
                if is_external {
                    return Err(DeviceError::NotFound("Cannot delete external device".to_string()));
                }
                self.perform_chip_removal(device_id, chip_id, ctx).await?;
                Ok(DeviceActionResult::Success)
            }
            DeviceAction::AddChip { chip_config, packet_stream, packet_sink } => {
                let Some(id) = id else {
                    return Err(DeviceError::NotFound("AddChip requires a device ID".into()));
                };
                let existing_bt_addresses = self.collect_bluetooth_addresses();
                let Some(entity) = self.devices.get_mut(&id) else {
                    return Err(DeviceError::DeviceNotFound(id.to_string()));
                };

                // Convert API DeviceChipCreate to Model Chip
                let chip: netsim_model::Chip = (*chip_config).into();
                let chip_id_res = Self::perform_add_chip(
                    &self.next_chip_id,
                    &self.chip_clients,
                    self.link_client.as_ref(),
                    self.capture_client.as_ref(),
                    &existing_bt_addresses,
                    entity,
                    chip,
                    packet_stream,
                    packet_sink,
                    None,
                )
                .await;
                match chip_id_res {
                    Ok(chip_id) => {
                        self.record_modification();
                        self.schedule_stats_save();
                        Ok(DeviceActionResult::ChipId(chip_id))
                    }
                    Err(e) => Err(e),
                }
            }
            DeviceAction::AcquireKeepalive => {
                if self.shutting_down {
                    return Err(DeviceError::ShuttingDown);
                }
                let id = self.next_keepalive_id;
                self.next_keepalive_id += 1;
                self.keepalives.insert(id);
                self.update_idle_state(ctx);
                Ok(DeviceActionResult::KeepaliveId(id))
            }
            DeviceAction::ReleaseKeepalive(id) => {
                if self.keepalives.remove(&id) {
                    self.update_idle_state(ctx);
                }
                Ok(DeviceActionResult::Success)
            }
        }
    }

    async fn handle_list(
        &mut self,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Vec<Self::Entity>, Self::Error> {
        Ok(self.devices.values().map(|e| e.device.clone()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_ble_address() {
        assert!(is_valid_ble_address("00:11:22:33:44:55"));
        assert!(is_valid_ble_address("aa:bb:cc:dd:ee:ff"));
        assert!(is_valid_ble_address("AA:BB:CC:DD:EE:FF"));
        assert!(!is_valid_ble_address(""));
        assert!(!is_valid_ble_address("00:11:22:33:44"));
        assert!(!is_valid_ble_address("00:11:22:33:44:55:66"));
        assert!(!is_valid_ble_address("0:11:22:33:44:55"));
        assert!(!is_valid_ble_address("gg:11:22:33:44:55"));
        assert!(!is_valid_ble_address("not-an-address"));
    }

    #[test]
    fn test_is_ble_address_in_use() {
        let existing = vec!["11:22:33:44:55:66".to_string()];
        let chip = Chip {
            kind: ChipKind::BLUETOOTH,
            variant: Some(netsim_model::ChipVariant::Bluetooth(Box::new(
                netsim_model::Bluetooth {
                    address: "aa:bb:cc:dd:ee:ff".to_string(),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        };
        let chips = vec![chip];

        assert!(!is_ble_address_in_use("00:00:00:00:00:00", &existing, &chips));
        assert!(is_ble_address_in_use("11:22:33:44:55:66", &existing, &chips));
        assert!(is_ble_address_in_use("AA:BB:CC:DD:EE:FF", &existing, &chips));
        assert!(!is_ble_address_in_use("00:11:22:33:44:55", &existing, &chips));
    }

    fn device_with_chips(
        chips: Vec<Chip>,
    ) -> (DeviceId, InternalDevice, HashMap<DeviceId, InternalDevice>) {
        let id = DeviceId(1);
        let internal_device = InternalDevice {
            device: device_api::Device {
                id: 1,
                name: "dev-1".to_string(),
                chips,
                ..Default::default()
            },
            create_params: None,
            guid: None,
            stream_backed_chips: HashSet::new(),
            chip_stats: HashMap::new(),
            last_known_stats: HashMap::new(),
            initial_chips: HashMap::new(),
        };
        let mut devices = HashMap::new();
        devices.insert(id, internal_device.clone());
        (id, internal_device, devices)
    }

    #[test]
    fn test_resolve_chip_updates_missing_variant_kind_returns_not_found() {
        let (id, internal_device, devices) = device_with_chips(vec![Chip {
            id: 10,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }]);

        let missing_wifi_update = vec![ChipUpdate {
            variant: Some(netsim_model::ChipVariantUpdate::Wifi(
                netsim_model::WifiUpdate::default(),
            )),
            ..Default::default()
        }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, missing_wifi_update).unwrap_err();
        assert!(matches!(
            &err,
            DeviceError::ChipNotFound(name, dev) if name.is_empty() && dev == "dev-1"
        ));

        let matching_bt_update = vec![ChipUpdate {
            variant: Some(netsim_model::ChipVariantUpdate::Bluetooth(
                netsim_model::BluetoothUpdate::default(),
            )),
            ..Default::default()
        }];
        assert!(resolve_chip_updates(id, &internal_device, &devices, matching_bt_update).is_ok());
    }

    #[test]
    fn test_resolve_chip_updates_rejects_selectorless_update() {
        let (id, internal_device, devices) = device_with_chips(vec![Chip {
            id: 10,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }]);

        let selectorless_update =
            vec![ChipUpdate { id: None, name: None, variant: None, ..Default::default() }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, selectorless_update).unwrap_err();
        assert!(matches!(
            &err,
            DeviceError::InvalidInput(msg)
                if msg == "ChipUpdate requires at least one selector (id, name, kind, or variant)"
        ));

        let empty_name_update = vec![ChipUpdate {
            id: None,
            name: Some(String::new()),
            variant: None,
            ..Default::default()
        }];
        let err2 =
            resolve_chip_updates(id, &internal_device, &devices, empty_name_update).unwrap_err();
        assert!(matches!(
            &err2,
            DeviceError::InvalidInput(msg)
                if msg == "ChipUpdate requires at least one selector (id, name, kind, or variant)"
        ));
    }

    #[test]
    fn test_resolve_chip_updates_rejects_mismatched_id_and_variant() {
        let (id, internal_device, devices) = device_with_chips(vec![Chip {
            id: 10,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }]);

        let mismatched_update = vec![ChipUpdate {
            id: Some(ChipId(10)),
            variant: Some(netsim_model::ChipVariantUpdate::Wifi(
                netsim_model::WifiUpdate::default(),
            )),
            ..Default::default()
        }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, mismatched_update).unwrap_err();
        assert!(matches!(
            &err,
            DeviceError::MismatchedChipKind {
                expected: ChipKind::WIFI,
                actual: ChipKind::BLUETOOTH,
            }
        ));
    }

    #[test]
    fn test_resolve_chip_updates_rejects_mismatched_name_and_variant() {
        let (id, internal_device, devices) = device_with_chips(vec![Chip {
            id: 10,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }]);

        let mismatched_update = vec![ChipUpdate {
            name: Some("bt-0".to_string()),
            variant: Some(netsim_model::ChipVariantUpdate::Wifi(
                netsim_model::WifiUpdate::default(),
            )),
            ..Default::default()
        }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, mismatched_update).unwrap_err();
        assert!(matches!(
            &err,
            DeviceError::MismatchedChipKind {
                expected: ChipKind::WIFI,
                actual: ChipKind::BLUETOOTH,
            }
        ));
    }

    #[test]
    fn test_resolve_chip_updates_rejects_ambiguous_name_and_variant() {
        let (id, internal_device, devices) = device_with_chips(vec![
            Chip { id: 10, name: "wlan-0".to_string(), kind: ChipKind::WIFI, ..Default::default() },
            Chip { id: 11, name: "wlan-0".to_string(), kind: ChipKind::WIFI, ..Default::default() },
        ]);

        let ambiguous_update = vec![ChipUpdate {
            name: Some("wlan-0".to_string()),
            variant: Some(netsim_model::ChipVariantUpdate::Wifi(
                netsim_model::WifiUpdate::default(),
            )),
            ..Default::default()
        }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, ambiguous_update).unwrap_err();
        assert!(matches!(&err, DeviceError::AmbiguousMatch(name) if name == "wlan-0"));
    }

    #[test]
    fn test_resolve_chip_updates_rejects_ambiguous_name_without_variant() {
        let (id, internal_device, devices) = device_with_chips(vec![
            Chip {
                id: 10,
                name: "cvd-1".to_string(),
                kind: ChipKind::BLUETOOTH,
                ..Default::default()
            },
            Chip { id: 11, name: "cvd-1".to_string(), kind: ChipKind::WIFI, ..Default::default() },
        ]);

        let ambiguous_update = vec![ChipUpdate {
            name: Some("cvd-1".to_string()),
            enabled: Some(true),
            ..Default::default()
        }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, ambiguous_update).unwrap_err();
        assert!(matches!(&err, DeviceError::AmbiguousMatch(name) if name == "cvd-1"));
    }

    #[test]
    fn test_resolve_chip_updates_disambiguates_shared_name_by_variant() {
        let (id, internal_device, devices) = device_with_chips(vec![
            Chip {
                id: 10,
                name: "cvd-1".to_string(),
                kind: ChipKind::BLUETOOTH,
                ..Default::default()
            },
            Chip { id: 11, name: "cvd-1".to_string(), kind: ChipKind::WIFI, ..Default::default() },
        ]);

        let disambiguated_update = vec![ChipUpdate {
            name: Some("cvd-1".to_string()),
            variant: Some(netsim_model::ChipVariantUpdate::Wifi(
                netsim_model::WifiUpdate::default(),
            )),
            ..Default::default()
        }];
        let resolved =
            resolve_chip_updates(id, &internal_device, &devices, disambiguated_update).unwrap();
        assert!(resolved.contains_key(&1));
        assert!(!resolved.contains_key(&0));
    }

    struct DummyContext;
    impl Context<DeviceActor> for DummyContext {
        fn set_interval(&mut self, _duration: std::time::Duration) {
            unimplemented!()
        }
        fn add_stream(&mut self, _id: DeviceId, _stream: actor_framework::BoxStream) {
            unimplemented!()
        }
        fn remove_stream(&mut self, _id: DeviceId) {
            unimplemented!()
        }
        fn add_typed_stream(&mut self, _id: usize, _stream: actor_framework::BoxTypedStream<()>) {
            unimplemented!()
        }
        fn remove_typed_stream(&mut self, _id: usize) {
            unimplemented!()
        }
        fn spawn(&mut self, _id: DeviceId, _task: futures::future::BoxFuture<'static, DeviceId>) {
            unimplemented!()
        }
        fn abort(&mut self, _id: DeviceId) {
            unimplemented!()
        }
        fn shutdown(&mut self) {}
        fn run_later(
            &mut self,
            _duration: std::time::Duration,
            _f: actor_framework::TimerCallback<DeviceActor>,
        ) -> actor_framework::TimerKey {
            unimplemented!()
        }
        fn cancel_timer(&mut self, _key: actor_framework::TimerKey) {
            unimplemented!()
        }
    }

    fn test_actor() -> DeviceActor {
        DeviceActor::new(
            HashMap::new(),
            Arc::new(AtomicU32::new(1)),
            None,
            Box::new(link_api::MockLinkClient::new()),
            None,
            None,
            "test".to_string(),
            None,
            None,
            Arc::new(netsim_model::FrontendStats::default()),
        )
    }

    #[tokio::test]
    async fn test_acquire_keepalive_rejected_when_shutting_down() {
        let mut actor = test_actor();
        let mut ctx = DummyContext;
        actor.on_startup_timeout(&mut ctx);

        let result = actor.handle_action(None, DeviceAction::AcquireKeepalive, &mut ctx).await;
        assert!(matches!(result, Err(DeviceError::ShuttingDown)));
    }

    #[tokio::test]
    async fn test_subscribe_events_rejected_when_shutting_down() {
        let mut actor = test_actor();
        let mut ctx = DummyContext;
        actor.on_startup_timeout(&mut ctx);
        let result = actor.handle_action(None, DeviceAction::SubscribeEvents, &mut ctx).await;
        assert!(matches!(result, Err(DeviceError::ShuttingDown)));
    }

    #[test]
    fn test_record_modification_advances_last_modified_with_zero_subscribers() {
        let mut actor = test_actor();
        actor.last_modified = tokio::sync::watch::channel(SystemTime::UNIX_EPOCH).0;
        actor.record_modification();
        assert!(*actor.last_modified.borrow() > SystemTime::UNIX_EPOCH);
    }

    #[tokio::test]
    async fn test_collect_radio_stats_notifies_only_when_cellular_state_changes() {
        use netsim_model::{
            Cell, CellCreate, ChipCreateVariant, ChipVariant, DeviceChipCreate,
            MODEM_STATE_RINGING, MockChipClient,
        };
        let fresh = Arc::new(std::sync::Mutex::new(Chip {
            kind: ChipKind::CELLULAR,
            variant: Some(ChipVariant::Cell(Cell::default())),
            ..Default::default()
        }));
        let reader = Arc::clone(&fresh);
        let mut client = MockChipClient::new();
        client.expect_create().returning(|_, p| {
            let Some(ChipVariant::Cell(c)) = &p.chip.variant else { panic!("expected Cell") };
            assert_eq!((c.sim_type, c.sim_profile.as_deref()), (Some(1), Some("<sim/>")));
            let extra = (c.phone_number.as_deref(), c.timezone_override.as_deref());
            assert_eq!(extra, (Some("+15550100"), Some("UTC")));
            Ok(())
        });
        client.expect_read_statistics().returning(|| Ok(Box::from([])));
        client.expect_read().returning(move |id| {
            let mut chip = reader.lock().unwrap().clone();
            chip.id = id.0;
            Ok(chip)
        });
        let mut link_client = link_api::MockLinkClient::new();
        link_client.expect_notify_chip_added().returning(|_, _| Ok(()));
        let mut actor = test_actor();
        let cell_client: Box<dyn ChipClient> = Box::new(client);
        actor.chip_clients = Arc::new(HashMap::from([(ChipKind::CELLULAR, cell_client)]));
        actor.link_client = Box::new(link_client);
        let cell = CellCreate {
            sim_type: Some(1),
            sim_profile: Some("<sim/>".into()),
            phone_number: Some("+15550100".into()),
            timezone_override: Some("UTC".into()),
            ..Default::default()
        };
        let chip = DeviceChipCreate { chip: ChipCreateVariant::Cell(cell), ..Default::default() };
        let req = DeviceCreate { chip, ..Default::default() };
        let device_id = actor.handle_create(None, req, &mut DummyContext).await.unwrap();
        let v = &actor.devices[&device_id].device.chips[0].variant;
        let Some(ChipVariant::Cell(c)) = v else { panic!("expected Cell") };
        assert_eq!(
            (c.sim_type, &c.sim_profile, &c.phone_number, &c.timezone_override),
            (None, &None, &None, &None),
        );
        let mut rx = actor.last_modified.subscribe();
        actor.collect_radio_stats_async().await;
        assert!(!rx.has_changed().unwrap());
        let ringing = Cell { state: MODEM_STATE_RINGING.into(), ..Default::default() };
        fresh.lock().unwrap().variant = Some(ChipVariant::Cell(ringing));
        actor.collect_radio_stats_async().await;
        assert!(rx.has_changed().unwrap());
        let v = &actor.devices[&device_id].device.chips[0].variant;
        let Some(ChipVariant::Cell(c)) = v else { panic!("expected Cell") };
        assert_eq!(c.state, MODEM_STATE_RINGING);
        let _ = rx.borrow_and_update();
        fresh.lock().unwrap().enabled = false;
        actor.collect_radio_stats_async().await;
        assert!(rx.has_changed().unwrap());
        assert!(!actor.devices[&device_id].device.chips[0].enabled);
    }

    #[test]
    fn test_resolve_chip_updates_matches_unique_chip_by_kind() {
        let (id, internal_device, devices) = device_with_chips(vec![
            Chip {
                id: 10,
                name: "bt-0".to_string(),
                kind: ChipKind::BLUETOOTH,
                ..Default::default()
            },
            Chip { id: 11, name: "wlan-0".to_string(), kind: ChipKind::WIFI, ..Default::default() },
        ]);

        let kind_only_update = vec![ChipUpdate {
            kind: Some(ChipKind::WIFI),
            manufacturer: Some("Updated".to_string()),
            ..Default::default()
        }];
        let resolved =
            resolve_chip_updates(id, &internal_device, &devices, kind_only_update).unwrap();
        assert!(resolved.contains_key(&1));
        assert!(!resolved.contains_key(&0));
    }

    #[test]
    fn test_resolve_chip_updates_disambiguates_shared_name_by_kind() {
        let (id, internal_device, devices) = device_with_chips(vec![
            Chip {
                id: 10,
                name: "cvd-1".to_string(),
                kind: ChipKind::BLUETOOTH,
                ..Default::default()
            },
            Chip { id: 11, name: "cvd-1".to_string(), kind: ChipKind::WIFI, ..Default::default() },
        ]);

        let disambiguated_update = vec![ChipUpdate {
            name: Some("cvd-1".to_string()),
            kind: Some(ChipKind::WIFI),
            manufacturer: Some("Updated".to_string()),
            ..Default::default()
        }];
        let resolved =
            resolve_chip_updates(id, &internal_device, &devices, disambiguated_update).unwrap();
        assert!(resolved.contains_key(&1));
        assert!(!resolved.contains_key(&0));
    }

    #[test]
    fn test_resolve_chip_updates_rejects_ambiguous_kind_without_name_or_id() {
        let (id, internal_device, devices) = device_with_chips(vec![
            Chip { id: 10, name: "wlan-0".to_string(), kind: ChipKind::WIFI, ..Default::default() },
            Chip { id: 11, name: "wlan-1".to_string(), kind: ChipKind::WIFI, ..Default::default() },
        ]);

        let ambiguous_update = vec![ChipUpdate {
            kind: Some(ChipKind::WIFI),
            manufacturer: Some("Updated".to_string()),
            ..Default::default()
        }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, ambiguous_update).unwrap_err();
        assert!(matches!(&err, DeviceError::AmbiguousEmptyMatch { kind: ChipKind::WIFI }));
    }

    #[test]
    fn test_resolve_chip_updates_rejects_mismatched_id_and_kind() {
        let (id, internal_device, devices) = device_with_chips(vec![Chip {
            id: 10,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }]);

        let mismatched_update = vec![ChipUpdate {
            id: Some(ChipId(10)),
            kind: Some(ChipKind::WIFI),
            ..Default::default()
        }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, mismatched_update).unwrap_err();
        assert!(matches!(
            &err,
            DeviceError::MismatchedChipKind {
                expected: ChipKind::WIFI,
                actual: ChipKind::BLUETOOTH,
            }
        ));
    }

    #[test]
    fn test_resolve_chip_updates_rejects_conflicting_kind_and_variant() {
        let (id, internal_device, devices) = device_with_chips(vec![
            Chip {
                id: 10,
                name: "bt-0".to_string(),
                kind: ChipKind::BLUETOOTH,
                ..Default::default()
            },
            Chip { id: 11, name: "wlan-0".to_string(), kind: ChipKind::WIFI, ..Default::default() },
        ]);

        let conflicting_update = vec![ChipUpdate {
            kind: Some(ChipKind::BLUETOOTH),
            variant: Some(netsim_model::ChipVariantUpdate::Wifi(
                netsim_model::WifiUpdate::default(),
            )),
            ..Default::default()
        }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, conflicting_update).unwrap_err();
        assert!(matches!(
            &err,
            DeviceError::MismatchedChipKind {
                expected: ChipKind::BLUETOOTH,
                actual: ChipKind::WIFI,
            }
        ));
    }

    #[test]
    fn test_resolve_chip_updates_rejects_unspecified_kind_without_other_selector() {
        let (id, internal_device, devices) = device_with_chips(vec![Chip {
            id: 10,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }]);

        let unspecified_update =
            vec![ChipUpdate { kind: Some(ChipKind::UNSPECIFIED), ..Default::default() }];
        let err =
            resolve_chip_updates(id, &internal_device, &devices, unspecified_update).unwrap_err();
        assert!(matches!(
            &err,
            DeviceError::InvalidInput(msg)
                if msg == "ChipUpdate requires at least one selector (id, name, kind, or variant)"
        ));
    }

    #[test]
    fn test_resolve_chip_updates_allows_unspecified_kind_with_variant() {
        let (id, internal_device, devices) = device_with_chips(vec![Chip {
            id: 10,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }]);

        let update = vec![ChipUpdate {
            kind: Some(ChipKind::UNSPECIFIED),
            variant: Some(netsim_model::ChipVariantUpdate::Bluetooth(
                netsim_model::BluetoothUpdate::default(),
            )),
            ..Default::default()
        }];
        let resolved = resolve_chip_updates(id, &internal_device, &devices, update).unwrap();
        assert!(resolved.contains_key(&0));
    }

    #[test]
    fn test_match_target_chip_substring_match_rejects_mismatched_kind() {
        const BT_CHIP_ID: u32 = 10;
        let chips = vec![Chip {
            id: BT_CHIP_ID,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }];

        let err = DeviceActor::match_target_chip(&chips, Some(ChipKind::WIFI), "bt", "dev-0")
            .unwrap_err();
        assert!(matches!(
            err,
            DeviceError::MismatchedChipKind {
                expected: ChipKind::WIFI,
                actual: ChipKind::BLUETOOTH,
            }
        ));
    }

    #[tokio::test]
    async fn test_notify_chip_removed_rejects_mismatched_actor_id() {
        const BT_CHIP_ID: u32 = 10;
        const MISMATCHED_DEVICE_ID: DeviceId = DeviceId(99);
        let (device_id, internal_device, _) = device_with_chips(vec![Chip {
            id: BT_CHIP_ID,
            name: "bt-0".to_string(),
            kind: ChipKind::BLUETOOTH,
            ..Default::default()
        }]);
        let mut actor = test_actor();
        actor.devices.insert(device_id, internal_device);
        let mut ctx = DummyContext;

        let res = actor
            .handle_action(
                Some(MISMATCHED_DEVICE_ID),
                DeviceAction::NotifyChipRemoved(device_id, ChipId(BT_CHIP_ID)),
                &mut ctx,
            )
            .await;
        assert!(matches!(
            &res,
            Err(DeviceError::NotFound(msg))
                if msg == &format!("Device ID mismatch: {MISMATCHED_DEVICE_ID} vs {device_id}")
        ));
        assert!(
            actor.devices.get(&device_id).is_some_and(|d| d
                .device
                .chips
                .iter()
                .any(|c| c.id == BT_CHIP_ID))
        );
    }

    #[tokio::test]
    async fn test_add_chip_action_rejects_missing_device_id() {
        let mut actor = test_actor();
        let mut ctx = DummyContext;

        let res = actor
            .handle_action(
                None,
                DeviceAction::AddChip {
                    chip_config: Box::new(device_api::DeviceChipCreate::default()),
                    packet_stream: None,
                    packet_sink: None,
                },
                &mut ctx,
            )
            .await;
        assert!(matches!(
            res,
            Err(DeviceError::NotFound(msg)) if msg == "AddChip requires a device ID"
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_trigger_shutdown_records_error_across_spawn() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let mut actor = test_actor();
        actor.set_self_client(crate::test_utils::closed_client_mock(None));
        actor.on_startup_timeout(&mut DummyContext);
        let snap = crate::test_utils::wait_for_error_stats(&table, |s| !s.is_empty()).await;
        assert_eq!(snap, vec![(err::Code::ActorShutdownFailed as u32, 1)]);
    }

    #[test]
    fn test_last_known_chip_stats_keeps_stats_from_later_fetch() {
        let stats_with_tx = |tx_bytes| {
            let mut stat = netsim_model::NetsimRadioStats::default();
            stat.tx_bytes = tx_bytes;
            vec![stat]
        };
        let last_known = LastKnownChipStats::default();

        last_known.set(2, stats_with_tx(200));
        last_known.set(1, stats_with_tx(100));
        assert_eq!(last_known.get().expect("stats stored")[0].tx_bytes, 200);

        last_known.set(3, stats_with_tx(300));
        assert_eq!(last_known.get().expect("updated stats")[0].tx_bytes, 300);
    }

    fn aborted_task() -> tokio::task::JoinHandle<()> {
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        task
    }

    async fn run_save_stats(path: std::path::PathBuf, abort_prev: bool) {
        let mut actor = test_actor();
        actor.stats.stats_path = path;
        actor.stats_write_task = abort_prev.then(aborted_task);
        actor.schedule_stats_save();
        if let Some(task) = actor.stats_write_task.take() {
            let _ = task.await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_save_stats_async_records_previous_write_failed() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let dir = tempfile::tempdir().expect("create temp dir");
        run_save_stats(dir.path().join("stats.json"), true).await;
        assert_eq!(table.snapshot(), vec![(err::Code::StatsPreviousWriteFailed as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_save_stats_async_records_stats_write_failed() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let dir = tempfile::tempdir().expect("create temp dir");
        let unwritable = dir.path().join("unwritable_file");
        std::fs::File::create(&unwritable).unwrap();
        run_save_stats(unwritable.join("nested").join("stats.json"), false).await;
        assert_eq!(table.snapshot(), vec![(err::Code::StatsWriteFailed as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_on_shutdown_records_shutdown_flush_failed() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let dir = tempfile::tempdir().expect("create temp dir");
        let mut actor = test_actor();
        actor.stats.stats_path = dir.path().join("stats.json");
        actor.stats_write_task = Some(aborted_task());
        actor_framework::ActorLifecycle::on_shutdown(&mut actor).await;
        assert_eq!(table.snapshot(), vec![(err::Code::StatsShutdownFlushFailed as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_trigger_shutdown_suppresses_actor_closed() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let client = crate::test_utils::closed_client_mock(None);
        let _ = client.shutdown().await;
        let mut actor = test_actor();
        actor.set_self_client(client.clone());
        actor.on_startup_timeout(&mut DummyContext);
        for _ in 0..16 {
            tokio::task::yield_now().await;
            if client.has_concurrent_shutdown() {
                break;
            }
        }
        assert!(client.has_concurrent_shutdown());
        tokio::task::yield_now().await;
        assert!(table.snapshot().is_empty());
    }

    fn ethernet_chip(id: u32, name: &str, enabled: bool) -> Chip {
        Chip {
            id,
            kind: ChipKind::ETHERNET,
            name: name.to_string(),
            enabled,
            variant: netsim_model::ChipVariant::try_from(ChipKind::ETHERNET).ok(),
            ..Default::default()
        }
    }

    fn soak_test_actor(stats_path: std::path::PathBuf) -> DeviceActor {
        let mut chip_client = netsim_model::MockChipClient::new();
        chip_client.expect_create().returning(|_, _| Ok(()));
        chip_client.expect_update().returning(|id, _| Ok(ethernet_chip(id.0, "", false)));
        chip_client.expect_reset().returning(|id| Ok(ethernet_chip(id.0, "", true)));
        chip_client.expect_delete().returning(|_| Ok(()));
        chip_client.expect_read_statistics().returning(|| Ok(Box::from([])));

        let mut link_client = link_api::MockLinkClient::new();
        link_client.expect_notify_chip_added().returning(|_, _| Ok(()));
        link_client.expect_notify_chip_removed().returning(|_| Ok(()));
        link_client.expect_reset().returning(|| Ok(()));

        let mut actor = test_actor();
        actor.chip_clients = Arc::new(HashMap::from([(
            ChipKind::ETHERNET,
            Box::new(chip_client) as Box<dyn ChipClient>,
        )]));
        actor.link_client = Box::new(link_client);
        actor.stats.stats_path = stats_path;
        actor
    }

    async fn add_stream_chip_by_guid(
        actor: &mut DeviceActor,
        ctx: &mut DummyContext,
        guid: &str,
        device_name: &str,
        chip_name: &str,
    ) -> (DeviceId, ChipId) {
        let (stream, _stream_tx) = netsim_testing::mock_stream();
        let (sink, _sink_rx) = netsim_testing::mock_sink();
        let params = DeviceAddChip {
            device_guid: guid.to_string(),
            packet_stream: Some(stream),
            packet_sink: Some(sink),
            device_config: device_api::DeviceConfig {
                name: device_name.to_string(),
                ..Default::default()
            },
            chip: ethernet_chip(0, chip_name, true),
            avd_mac: None,
        };
        let DeviceActionResult::AddChipByGuidSuccess { device_id, chip_id } = actor
            .handle_action(None, DeviceAction::AddChipByGuid { params: Box::new(params) }, ctx)
            .await
            .unwrap()
        else {
            panic!("expected AddChipByGuidSuccess for {chip_name}");
        };
        (device_id, chip_id)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_crud_and_global_reset_cycles_clear_maps_and_tasks() {
        const SOAK_CYCLES: u32 = 5;
        // Reuse constant GUID and names so later cycles exercise re-creation after teardown.
        const EXTERNAL_GUID: &str = "soak-device-guid";
        const EXTERNAL_NAME: &str = "soak-external";
        const INTERNAL_NAME: &str = "soak-internal";
        const PRIMARY_CHIP_NAME: &str = "eth-primary";
        const SECONDARY_CHIP_NAME: &str = "eth-secondary";
        const STATS_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        const MAX_DRAIN_YIELDS: usize = 16;

        let dir = tempfile::tempdir().expect("create temp dir");
        let mut actor = soak_test_actor(dir.path().join("stats.json"));
        let mut ctx = DummyContext;
        let metrics = tokio::runtime::Handle::current().metrics();
        let baseline_tasks = metrics.num_alive_tasks();

        for cycle in 1..=SOAK_CYCLES {
            let DeviceActionResult::KeepaliveId(keepalive_id) =
                actor.handle_action(None, DeviceAction::AcquireKeepalive, &mut ctx).await.unwrap()
            else {
                panic!("cycle {cycle}: expected KeepaliveId");
            };
            assert!(actor.keepalives.contains(&keepalive_id), "cycle {cycle}: missing keepalive");

            let internal_id = actor
                .handle_create(
                    None,
                    DeviceCreate {
                        device_config: device_api::DeviceConfig {
                            name: INTERNAL_NAME.to_string(),
                            ..Default::default()
                        },
                        chip: DeviceChipCreate::try_from(ethernet_chip(0, "eth-internal", true))
                            .unwrap(),
                    },
                    &mut ctx,
                )
                .await
                .unwrap();

            // Attach two stream-backed chips so removing the second keeps the device alive and
            // exposes any leftover entry in InternalDevice's per-chip collections.
            let (external_id, primary_chip_id) = add_stream_chip_by_guid(
                &mut actor,
                &mut ctx,
                EXTERNAL_GUID,
                EXTERNAL_NAME,
                PRIMARY_CHIP_NAME,
            )
            .await;
            let (second_device_id, secondary_chip_id) = add_stream_chip_by_guid(
                &mut actor,
                &mut ctx,
                EXTERNAL_GUID,
                EXTERNAL_NAME,
                SECONDARY_CHIP_NAME,
            )
            .await;
            assert_eq!(second_device_id, external_id, "cycle {cycle}: GUID should reuse device");

            let external = &actor.devices[&external_id];
            assert_eq!(external.stream_backed_chips.len(), 2, "cycle {cycle}: stream_backed_chips");
            assert_eq!(external.chip_stats.len(), 2, "cycle {cycle}: chip_stats");
            assert_eq!(external.last_known_stats.len(), 2, "cycle {cycle}: last_known_stats");
            assert_eq!(external.initial_chips.len(), 2, "cycle {cycle}: initial_chips");

            actor
                .handle_update(
                    external_id,
                    DeviceUpdate {
                        id: external_id.0,
                        visible: Some(false),
                        chips: Some(vec![ChipUpdate {
                            id: Some(primary_chip_id),
                            enabled: Some(false),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    },
                    &mut ctx,
                )
                .await
                .unwrap();

            actor.handle_action(None, DeviceAction::Reset, &mut ctx).await.unwrap();
            assert!(
                !actor.devices.contains_key(&internal_id),
                "cycle {cycle}: global reset should delete internal device"
            );
            assert_eq!(
                actor.guid_to_id.get(EXTERNAL_GUID),
                Some(&external_id),
                "cycle {cycle}: global reset should keep external GUID mapping"
            );
            assert!(
                actor.devices[&external_id].device.visible,
                "cycle {cycle}: global reset should restore visibility"
            );

            actor
                .handle_action(
                    None,
                    DeviceAction::NotifyChipRemoved(external_id, secondary_chip_id),
                    &mut ctx,
                )
                .await
                .unwrap();
            let surviving = &actor.devices[&external_id];
            assert_eq!(
                surviving.device.chips.len(),
                1,
                "cycle {cycle}: chips after partial remove"
            );
            assert!(
                !surviving.stream_backed_chips.contains(&secondary_chip_id),
                "cycle {cycle}: stream_backed_chips retained removed chip"
            );
            assert!(
                !surviving.chip_stats.contains_key(&secondary_chip_id),
                "cycle {cycle}: chip_stats retained removed chip"
            );
            assert!(
                !surviving.last_known_stats.contains_key(&secondary_chip_id),
                "cycle {cycle}: last_known_stats retained removed chip"
            );
            assert!(
                !surviving.initial_chips.contains_key(&secondary_chip_id),
                "cycle {cycle}: initial_chips retained removed chip"
            );

            actor
                .handle_action(
                    None,
                    DeviceAction::NotifyChipRemoved(external_id, primary_chip_id),
                    &mut ctx,
                )
                .await
                .unwrap();
            actor
                .handle_action(None, DeviceAction::ReleaseKeepalive(keepalive_id), &mut ctx)
                .await
                .unwrap();

            assert!(actor.devices.is_empty(), "cycle {cycle}: devices not empty");
            assert!(actor.guid_to_id.is_empty(), "cycle {cycle}: guid_to_id not empty");
            assert!(actor.keepalives.is_empty(), "cycle {cycle}: keepalives not empty");

            // Take and await the tail handle to drain the chained stats-write tasks and their
            // blocking disk writes without polling a JoinHandle twice on the next cycle.
            let stats_task =
                actor.stats_write_task.take().expect("expected scheduled stats write task");
            tokio::time::timeout(STATS_DRAIN_TIMEOUT, stats_task)
                .await
                .expect("stats write task timed out")
                .expect("stats write task panicked");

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
