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
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use actor_framework::{ActorService, DynContext};
use capture_api::{CaptureAction, CaptureActionResult, CaptureCreate, CaptureInfo};
use netsim_model::{ChipError, ChipId, ChipKind};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{info, warn};

use crate::{
    bt_pcap::BluetoothH4Writer,
    capture_actor::CaptureActor,
    error::CaptureError,
    ethernet_pcap::EthernetPcapWriter,
    file_writer::{
        BackgroundFileWriter, FILE_WRITER_QUEUE_CAPACITY, OpenResult, OpenWatch, WriterStats,
    },
    modem_pcap::ModemPcapWriter,
    nci_pcap::NciPcapWriter,
    uwb_pcap::UwbPcapWriter,
    wifi_pcap::WifiPcapWriter,
    writer::{CaptureWriter, DataLinkType, PcapWriter},
};

/// Internal action envelope for off-loop file-writer waits without changing `capture-api`.
#[derive(Debug)]
pub enum CaptureActorAction {
    Api(CaptureAction),
    GetWhenReady,
    UpdateAndWatch(bool),
    FileCloseHandle,
}

#[derive(Debug)]
pub enum CaptureActorActionResult {
    Api(CaptureActionResult),
    GetReady(Option<CaptureInfo>),
    UpdatedEnabling {
        info: CaptureInfo,
        wait_open: OpenWatch,
        prior_confirmed_timestamp: (i64, i32),
        prior_pending_opens: Vec<((i64, i32), OpenWatch)>,
    },
    UpdatedDisabling {
        info: CaptureInfo,
        wait_close: Option<watch::Receiver<bool>>,
        confirmed_timestamp: (i64, i32),
        pending_opens: Vec<((i64, i32), OpenWatch)>,
        detached_stats: Option<WriterStats>,
    },
    WaitOpen(OpenWatch),
    WaitClose(Option<watch::Receiver<bool>>),
}

/// Entity representing a packet capture for a specific chip.
///
/// This entity manages the state of a single packet capture session,
/// including whether it is enabled and the associated metadata.
/// It does not hold the actual writer, which is stored in the context
/// to allow shared access.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalCaptureInfo {
    pub info: CaptureInfo,
    /// Flag to be updated when capture status changes.
    /// This is used by the stream wrappers to check if capture is enabled
    /// without locking the actor.
    #[serde(skip)]
    pub enabled_flag: Arc<AtomicBool>,
    /// Used to determine whether further error logs while writing captures
    /// should be suppressed.
    #[serde(skip)]
    pub has_warned_on_write: Arc<AtomicBool>,
    #[serde(skip)]
    confirmed_timestamp: (i64, i32),
    #[serde(skip)]
    pub pending_opens: VecDeque<((i64, i32), OpenWatch)>,
    #[serde(skip)]
    detached_stats: Option<WriterStats>,
    #[serde(skip)]
    sender: Option<
        mpsc::UnboundedSender<(std::time::SystemTime, capture_api::Direction, bytes::Bytes)>,
    >,
}

fn current_epoch_timestamp() -> (i64, i32) {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (
        i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        i32::try_from(d.subsec_nanos()).expect("subsec_nanos is always < 1_000_000_000"),
    )
}

impl InternalCaptureInfo {
    pub fn from_create_params(id: ChipId, params: CaptureCreate) -> Result<Self, CaptureError> {
        let enabled = params.enabled_flag.load(Ordering::SeqCst);
        Ok(Self {
            info: CaptureInfo {
                chip_id: id,
                chip_kind: params.chip_kind,
                device_name: params.device_name,
                adb_serial: params.adb_serial,
                enabled,
                valid: true,
                records_written: 0,
                bytes_written: 0,
                seconds: 0,
                nanos: 0,
                filepath: None,
            },
            enabled_flag: params.enabled_flag,
            has_warned_on_write: Arc::new(AtomicBool::new(false)),
            confirmed_timestamp: (0, 0),
            pending_opens: VecDeque::new(),
            detached_stats: None,
            sender: None,
        })
    }

    pub fn resolve_timestamp<'a>(
        confirmed: (i64, i32),
        pending: impl DoubleEndedIterator<Item = &'a ((i64, i32), OpenWatch)>,
    ) -> (i64, i32) {
        pending
            .rev()
            .find_map(|(ts, w)| {
                matches!(w.state(), OpenResult::Pending | OpenResult::Opened).then_some(*ts)
            })
            .unwrap_or(confirmed)
    }

    fn effective_timestamp(&self) -> (i64, i32) {
        Self::resolve_timestamp(self.confirmed_timestamp, self.pending_opens.iter())
    }

    pub fn settle_timestamps(&mut self) {
        self.pending_opens
            .retain(|(_, w)| matches!(w.state(), OpenResult::Pending | OpenResult::Opened));
        while self.pending_opens.front().is_some_and(|(_, w)| w.state() == OpenResult::Opened) {
            if let Some((ts, _)) = self.pending_opens.pop_front() {
                self.confirmed_timestamp = ts;
            }
        }
        (self.info.seconds, self.info.nanos) = self.effective_timestamp();
    }
}

impl CaptureActor {
    fn get_filepath(
        &self,
        id: ChipId,
        device_name: &str,
        chip_kind: ChipKind,
    ) -> std::path::PathBuf {
        let safe_device_name: String = device_name
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let filename = format!("netsim-{}-{safe_device_name}-{chip_kind:?}.pcap", id.0);
        if let Some(dir) = self.capture_dir.as_ref() {
            dir.join(filename)
        } else {
            let mut path = common::system::netsimd_temp_dir();
            path.push("pcaps");
            path.join(filename)
        }
    }

    fn create_entity(&mut self, entity: &mut InternalCaptureInfo) {
        entity.info.filepath = Some(self.get_filepath(
            entity.info.chip_id,
            &entity.info.device_name,
            entity.info.chip_kind,
        ));
        // If enabled by default (either via params or context), set up the writer
        if entity.info.enabled || self.default_capture_enabled {
            self.update_entity(entity, true);
        }
    }

    fn entity_snapshot(&self, entity: &InternalCaptureInfo) -> CaptureInfo {
        let mut info = entity.info.clone();
        (info.seconds, info.nanos) = entity.effective_timestamp();
        if let Some(writer) = self.file_writers.get(&entity.info.chip_id) {
            if writer.is_closed() {
                info.enabled = false;
            }
            (info.records_written, info.bytes_written) = writer.stats().get();
        } else if let Some(stats) = &entity.detached_stats {
            (info.records_written, info.bytes_written) = stats.get();
        }
        info
    }

    fn update_entity(&mut self, entity: &mut InternalCaptureInfo, enabled: bool) {
        let id = entity.info.chip_id;
        entity.settle_timestamps();
        entity.info.enabled = enabled;
        if self.file_writers.get(&id).is_some_and(BackgroundFileWriter::is_closed) {
            self.detach_file_writer(id);
        }
        if enabled && !self.file_writers.contains_key(&id) {
            let ts = current_epoch_timestamp();
            let writer = self.create_writer(entity);
            entity.pending_opens.push_back((ts, writer.open_watch.clone()));
            (entity.info.seconds, entity.info.nanos) = ts;
            self.file_writers.insert(id, writer);
        } else if !enabled {
            self.detach_file_writer_for_entity(entity);
        }
        entity.enabled_flag.store(self.has_active_writers(id), Ordering::SeqCst);
    }

    fn detach_file_writer_for_entity(&mut self, entity: &mut InternalCaptureInfo) {
        if self.detach_file_writer(entity.info.chip_id) {
            entity.pending_opens.pop_back();
            (entity.info.seconds, entity.info.nanos) = entity.effective_timestamp();
        }
    }

    fn close_writers_and_stream(
        &mut self,
        entity: &mut InternalCaptureInfo,
        ctx: &mut DynContext<Self>,
    ) {
        // Removing stream writers closes every subscriber's channel; flushing
        // and dropping the file writer closes the capture file cleanly.
        entity.enabled_flag.store(false, Ordering::SeqCst);
        entity.sender = None;
        ctx.remove_typed_stream(entity.info.chip_id.0 as usize);
        self.stream_writers.remove(&entity.info.chip_id);
        self.detach_file_writer_for_entity(entity);
    }

    fn detach_entity(
        &mut self,
        id: ChipId,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), CaptureError> {
        if !self.entities.get(&id).ok_or(ChipError::ChipNotFound(id))?.info.valid {
            return Ok(());
        }
        let mut entity = self.entities.remove(&id).ok_or(ChipError::ChipNotFound(id))?;
        entity.settle_timestamps();
        if let Some(writer) = self.file_writers.get(&id) {
            entity.detached_stats = Some(writer.stats().clone());
        }
        self.close_writers_and_stream(&mut entity, ctx);
        entity.info.enabled = false;
        entity.info.valid = false;
        self.entities.insert(id, entity);
        Ok(())
    }

    fn create_writer(&mut self, entity: &InternalCaptureInfo) -> BackgroundFileWriter {
        let id = entity.info.chip_id;
        let (cap, warned) = (FILE_WRITER_QUEUE_CAPACITY, Arc::clone(&entity.has_warned_on_write));
        let prev = self.latest_closing_watch(id);
        #[cfg(test)]
        if let Some(fut) = self.test_openers.get_mut().unwrap().pop_front() {
            return BackgroundFileWriter::spawn_with_capacity(id, cap, warned, prev, fut);
        }
        let filepath = entity.info.filepath.clone().unwrap_or_else(|| {
            self.get_filepath(id, &entity.info.device_name, entity.info.chip_kind)
        });
        let opener = Self::open_file_writer(entity.info.chip_kind, filepath);
        BackgroundFileWriter::spawn_with_capacity(id, cap, warned, prev, opener)
    }

    async fn open_file_writer(
        chip_kind: ChipKind,
        filepath: std::path::PathBuf,
    ) -> std::io::Result<Box<dyn CaptureWriter>> {
        if let Some(pcap_dir) = filepath.parent()
            && !pcap_dir.as_os_str().is_empty()
            && let Err(error) = tokio::fs::create_dir_all(pcap_dir).await
        {
            warn!(%error, "Failed to create pcap directory {}", pcap_dir.display());
        }
        info!("Creating capture file: {}", filepath.display());
        let writer: Box<dyn CaptureWriter> = match chip_kind {
            ChipKind::BLUETOOTH => BluetoothH4Writer::new(&filepath).await?,
            ChipKind::UWB => UwbPcapWriter::new(&filepath).await?,
            ChipKind::WIFI => WifiPcapWriter::new(&filepath).await?,
            ChipKind::ETHERNET | ChipKind::CELLULAR_DATA => {
                EthernetPcapWriter::new(&filepath).await?
            }
            ChipKind::NFC => NciPcapWriter::new(&filepath).await?,
            ChipKind::CELLULAR => ModemPcapWriter::new(&filepath).await?,
            // Fallback for custom/unregistered protocols (use DataLinkType::User0)
            ChipKind::UNSPECIFIED => {
                Box::new(PcapWriter::new(&filepath, DataLinkType::User0).await?)
            }
        };
        Ok(writer)
    }

    /// Adds a live stream writer for the chip to the writer multimap.
    fn subscribe(&mut self, entity: &InternalCaptureInfo) -> mpsc::Receiver<bytes::Bytes> {
        let (writer, receiver): (Box<dyn CaptureWriter>, _) = match entity.info.chip_kind {
            ChipKind::BLUETOOTH => BluetoothH4Writer::new_stream(),
            ChipKind::UWB => UwbPcapWriter::new_stream(),
            ChipKind::WIFI => WifiPcapWriter::new_stream(),
            ChipKind::ETHERNET | ChipKind::CELLULAR_DATA => EthernetPcapWriter::new_stream(),
            ChipKind::NFC => NciPcapWriter::new_stream(),
            ChipKind::CELLULAR => ModemPcapWriter::new_stream(),
            ChipKind::UNSPECIFIED => {
                let (pcap, rx) = PcapWriter::new_stream(DataLinkType::User0);
                (Box::new(pcap), rx)
            }
        };
        self.stream_writers.entry(entity.info.chip_id).or_default().push(writer);
        entity.enabled_flag.store(true, Ordering::SeqCst);
        receiver
    }

    fn update_and_watch(
        &mut self,
        id: ChipId,
        enabled: bool,
    ) -> Result<CaptureActorActionResult, CaptureError> {
        let existing = self.entities.get(&id).ok_or(ChipError::ChipNotFound(id))?;
        if !existing.info.valid {
            if enabled {
                return Err(ChipError::InvalidArguments(Box::from(format!(
                    "cannot enable detached capture for chip {id}"
                )))
                .into());
            }
            let wait_close = self.latest_closing_watch(id);
            let info = self.entity_snapshot(existing);
            return Ok(CaptureActorActionResult::UpdatedDisabling {
                info,
                wait_close,
                confirmed_timestamp: existing.confirmed_timestamp,
                pending_opens: existing.pending_opens.iter().cloned().collect(),
                detached_stats: existing.detached_stats.clone(),
            });
        }
        let mut entity = self.entities.remove(&id).ok_or(ChipError::ChipNotFound(id))?;
        self.update_entity(&mut entity, enabled);
        let wait_close = (!enabled).then(|| self.latest_closing_watch(id)).flatten();
        let info = self.entity_snapshot(&entity);
        let confirmed_timestamp = entity.confirmed_timestamp;
        let mut pending_opens: Vec<_> = entity.pending_opens.iter().cloned().collect();
        let detached_stats = entity.detached_stats.clone();
        self.entities.insert(id, entity);
        if enabled {
            let wait_open = self
                .file_writers
                .get(&id)
                .map(|w| w.open_watch.clone())
                .ok_or(ChipError::ChipNotFound(id))?;
            if pending_opens.last().is_some_and(|(_, w)| w.same_channel(&wait_open)) {
                pending_opens.pop();
            }
            Ok(CaptureActorActionResult::UpdatedEnabling {
                info,
                wait_open,
                prior_confirmed_timestamp: confirmed_timestamp,
                prior_pending_opens: pending_opens,
            })
        } else {
            Ok(CaptureActorActionResult::UpdatedDisabling {
                info,
                wait_close,
                confirmed_timestamp,
                pending_opens,
                detached_stats,
            })
        }
    }

    fn list_entities(&self) -> Vec<CaptureInfo> {
        self.entities.values().map(|e| self.entity_snapshot(e)).collect()
    }

    fn handle_api_action(
        &mut self,
        id: Option<ChipId>,
        action: CaptureAction,
        ctx: &mut DynContext<Self>,
    ) -> Result<CaptureActionResult, CaptureError> {
        match action {
            CaptureAction::SetCaptureDirectory { path } => {
                self.capture_dir = Some(path);
                Ok(CaptureActionResult::Success)
            }
            CaptureAction::GetPacketSender => {
                let Some(id) = id else {
                    return Ok(CaptureActionResult::Success);
                };
                let Some(entity) = self.entities.get_mut(&id).filter(|e| e.info.valid) else {
                    return Ok(CaptureActionResult::Success);
                };
                let sender = entity
                    .sender
                    .get_or_insert_with(|| {
                        let (tx, rx) = mpsc::unbounded_channel();

                        ctx.add_typed_stream(
                            entity.info.chip_id.0 as usize,
                            Box::pin(UnboundedReceiverStream::new(rx)),
                        );

                        tx
                    })
                    .clone();
                Ok(CaptureActionResult::PacketSender(sender))
            }
            CaptureAction::Subscribe => {
                let Some(id) = id else {
                    return Ok(CaptureActionResult::Success);
                };
                if !self.entities.get(&id).is_some_and(|e| e.info.valid) {
                    return Err(ChipError::ChipNotFound(id).into());
                }
                let Some(entity) = self.entities.remove(&id) else {
                    return Err(ChipError::ChipNotFound(id).into());
                };
                let stream = self.subscribe(&entity);
                self.entities.insert(id, entity);
                Ok(CaptureActionResult::Stream(stream))
            }
            CaptureAction::Detach => {
                let id =
                    id.ok_or_else(|| ChipError::InvalidArguments(Box::from("chip id required")))?;
                self.detach_entity(id, ctx)?;
                Ok(CaptureActionResult::Success)
            }
            CaptureAction::PruneDetached => {
                self.entities.retain(|_, entity| entity.info.valid);
                Ok(CaptureActionResult::Success)
            }
        }
    }
}

impl ActorService for CaptureActor {
    type Id = ChipId;
    type Create = CaptureCreate;
    type Update = bool; // Enabled status
    type Action = CaptureActorAction;
    type ActionResult = CaptureActorActionResult;
    type Error = CaptureError;
    type Entity = CaptureInfo;
    type TypedStream = (std::time::SystemTime, capture_api::Direction, bytes::Bytes);

    async fn handle_create(
        &mut self,
        id: Option<Self::Id>,
        params: Self::Create,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Self::Id, Self::Error> {
        let id = id.ok_or_else(|| ChipError::InvalidArguments(Box::from("chip id required")))?;
        let mut entity = InternalCaptureInfo::from_create_params(id, params)?;
        self.create_entity(&mut entity);

        self.entities.insert(id, entity);
        Ok(id)
    }

    async fn handle_get(
        &self,
        id: Self::Id,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Option<Self::Entity>, Self::Error> {
        Ok(self.entities.get(&id).map(|entity| self.entity_snapshot(entity)))
    }

    async fn handle_update(
        &mut self,
        id: Self::Id,
        update: Self::Update,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Self::Entity, Self::Error> {
        match self.update_and_watch(id, update)? {
            CaptureActorActionResult::UpdatedEnabling { info, .. }
            | CaptureActorActionResult::UpdatedDisabling { info, .. } => Ok(info),
            _ => Err(ChipError::ChipNotFound(id).into()),
        }
    }

    async fn handle_delete(
        &mut self,
        id: Self::Id,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), Self::Error> {
        let mut entity = self.entities.remove(&id).ok_or(ChipError::ChipNotFound(id))?;
        self.close_writers_and_stream(&mut entity, ctx);
        Ok(())
    }

    async fn handle_action(
        &mut self,
        id: Option<Self::Id>,
        action: Self::Action,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::ActionResult, Self::Error> {
        use CaptureActorAction as Act;
        use CaptureActorActionResult as Res;
        match action {
            Act::GetWhenReady => {
                let Some(entity) = id.and_then(|id| self.entities.get(&id)) else {
                    return Ok(Res::GetReady(None));
                };
                if let Some(w) = self.file_writers.get(&entity.info.chip_id)
                    && w.open_watch.is_pending()
                {
                    return Ok(Res::WaitOpen(w.open_watch.clone()));
                }
                if let Some(rx) = self
                    .latest_closing_watch(entity.info.chip_id)
                    .filter(|rx| !*rx.borrow() && rx.has_changed().is_ok())
                {
                    return Ok(Res::WaitClose(Some(rx)));
                }
                Ok(Res::GetReady(Some(self.entity_snapshot(entity))))
            }
            Act::UpdateAndWatch(enabled) => {
                let id =
                    id.ok_or_else(|| ChipError::InvalidArguments(Box::from("chip id required")))?;
                self.update_and_watch(id, enabled)
            }
            Act::FileCloseHandle => {
                Ok(Res::WaitClose(id.and_then(|id| self.latest_closing_watch(id))))
            }
            Act::Api(action) => self.handle_api_action(id, action, ctx).map(Res::Api),
        }
    }

    async fn handle_list(
        &mut self,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Vec<Self::Entity>, Self::Error> {
        Ok(self.list_entities())
    }
}
