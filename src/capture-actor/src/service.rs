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

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use actor_framework::{ActorService, DynContext};
use capture_api::{CaptureAction, CaptureActionResult, CaptureCreate, CaptureInfo};
use netsim_model::{ChipError, ChipId, ChipKind};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{info, warn};

use crate::{
    bt_pcap::BluetoothH4Writer,
    capture_actor::{self, CaptureActor},
    error::CaptureError,
    ethernet_pcap::EthernetPcapWriter,
    modem_pcap::ModemPcapWriter,
    nci_pcap::NciPcapWriter,
    uwb_pcap::UwbPcapWriter,
    wifi_pcap::WifiPcapWriter,
    writer::{CaptureWriter, DataLinkType, PcapWriter},
};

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
    pub has_warned_on_write: bool,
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
    fn from_create_params(id: ChipId, params: CaptureCreate) -> Result<Self, CaptureError> {
        let enabled = params.enabled_flag.load(Ordering::SeqCst);
        let (seconds, nanos) = if enabled { current_epoch_timestamp() } else { (0, 0) };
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
                seconds,
                nanos,
                filepath: None,
            },
            enabled_flag: params.enabled_flag,
            has_warned_on_write: false,
            sender: None,
        })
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

    async fn create_entity(
        &mut self,
        entity: &mut InternalCaptureInfo,
    ) -> Result<(), CaptureError> {
        entity.info.filepath = Some(self.get_filepath(
            entity.info.chip_id,
            &entity.info.device_name,
            entity.info.chip_kind,
        ));
        // If enabled by default (either via params or context), set up the writer
        if entity.info.enabled || self.default_capture_enabled {
            self.update_entity(entity, true).await?;
        }
        Ok(())
    }

    fn entity_snapshot(&self, entity: &InternalCaptureInfo) -> CaptureInfo {
        let mut info = entity.info.clone();
        if let Some(writer) = self.file_writers.get(&entity.info.chip_id) {
            (info.records_written, info.bytes_written) = writer.get_stats();
        }
        info
    }

    async fn update_entity(
        &mut self,
        entity: &mut InternalCaptureInfo,
        enabled: bool,
    ) -> Result<(), CaptureError> {
        let state_changed = entity.info.enabled != enabled;
        let mut result = Ok(());

        if enabled {
            if !self.file_writers.contains_key(&entity.info.chip_id) {
                match self.create_writer(entity).await {
                    Ok(writer) => {
                        self.file_writers.insert(entity.info.chip_id, writer);
                    }
                    Err(error) => {
                        entity.info.enabled = false;
                        result = Err(error);
                    }
                }
            }
            if result.is_ok() {
                entity.info.enabled = true;
                if state_changed || (entity.info.seconds == 0 && entity.info.nanos == 0) {
                    (entity.info.seconds, entity.info.nanos) = current_epoch_timestamp();
                }
            }
        } else {
            entity.info.enabled = false;
            capture_actor::close_file_writer(self, entity.info.chip_id).await;
        }
        let active = capture_actor::has_active_writers(self, entity.info.chip_id);
        entity.enabled_flag.store(active, Ordering::SeqCst);
        result
    }

    async fn close_writers_and_stream(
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
        capture_actor::close_file_writer(self, entity.info.chip_id).await;
    }

    async fn detach_entity(
        &mut self,
        id: ChipId,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), CaptureError> {
        if !self.entities.get(&id).ok_or(ChipError::ChipNotFound(id))?.info.valid {
            return Ok(());
        }
        let stats = self.file_writers.get(&id).map(|writer| writer.get_stats());
        let mut entity = self.entities.remove(&id).ok_or(ChipError::ChipNotFound(id))?;
        if let Some((records_written, bytes_written)) = stats {
            entity.info.records_written = records_written;
            entity.info.bytes_written = bytes_written;
        }
        self.close_writers_and_stream(&mut entity, ctx).await;
        entity.info.enabled = false;
        entity.info.valid = false;
        self.entities.insert(id, entity);
        Ok(())
    }

    async fn create_writer(
        &self,
        entity: &InternalCaptureInfo,
    ) -> Result<Box<dyn CaptureWriter>, CaptureError> {
        let filepath = entity.info.filepath.clone().unwrap_or_else(|| {
            self.get_filepath(entity.info.chip_id, &entity.info.device_name, entity.info.chip_kind)
        });
        Ok(Self::open_file_writer(entity.info.chip_kind, filepath).await?)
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

    fn list_entities(&self) -> Vec<CaptureInfo> {
        self.entities.values().map(|e| self.entity_snapshot(e)).collect()
    }

    async fn handle_api_action(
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
                self.detach_entity(id, ctx).await?;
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
    type Action = CaptureAction;
    type ActionResult = CaptureActionResult;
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
        self.create_entity(&mut entity).await?;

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
        let existing = self.entities.get(&id).ok_or(ChipError::ChipNotFound(id))?;
        if !existing.info.valid {
            if update {
                return Err(ChipError::InvalidArguments(Box::from(format!(
                    "cannot enable detached capture for chip {id}"
                )))
                .into());
            }
            return Ok(self.entity_snapshot(existing));
        }
        let mut entity = self.entities.remove(&id).ok_or(ChipError::ChipNotFound(id))?;
        let result = self.update_entity(&mut entity, update).await;
        let info = self.entity_snapshot(&entity);
        self.entities.insert(id, entity);
        result?;
        Ok(info)
    }

    async fn handle_delete(
        &mut self,
        id: Self::Id,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), Self::Error> {
        let mut entity = self.entities.remove(&id).ok_or(ChipError::ChipNotFound(id))?;
        self.close_writers_and_stream(&mut entity, ctx).await;
        Ok(())
    }

    async fn handle_action(
        &mut self,
        id: Option<Self::Id>,
        action: Self::Action,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::ActionResult, Self::Error> {
        self.handle_api_action(id, action, ctx).await
    }

    async fn handle_list(
        &mut self,
        _ctx: &mut DynContext<Self>,
    ) -> Result<Vec<Self::Entity>, Self::Error> {
        Ok(self.list_entities())
    }
}
