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

use std::{collections::HashMap, path::PathBuf, sync::atomic::Ordering};

use netsim_model::ChipId;
use tracing::warn;

use crate::writer::CaptureWriter;

/// The context for the Capture actor.
///
/// This struct holds the shared state required by the actor, including per-chip
/// file writers and live stream writers.
pub struct CaptureActor {
    /// Active file writers keyed by chip ID (at most one per chip).
    pub(crate) file_writers: HashMap<ChipId, Box<dyn CaptureWriter>>,
    /// Active live stream writers keyed by chip ID.
    pub(crate) stream_writers: HashMap<ChipId, Vec<Box<dyn CaptureWriter>>>,
    /// Default capture state for new captures.
    pub(crate) default_capture_enabled: bool,
    /// Default capture directory.
    pub(crate) capture_dir: Option<PathBuf>,
    /// Map of active Capture Entities.
    pub(crate) entities: HashMap<ChipId, crate::service::InternalCaptureInfo>,
}

impl CaptureActor {
    pub fn new(default_capture_enabled: bool, capture_dir: Option<PathBuf>) -> Self {
        Self {
            file_writers: HashMap::new(),
            stream_writers: HashMap::new(),
            default_capture_enabled,
            capture_dir,
            entities: HashMap::new(),
        }
    }
}

pub fn has_active_writers(actor: &CaptureActor, chip_id: ChipId) -> bool {
    actor.file_writers.contains_key(&chip_id)
        || actor.stream_writers.get(&chip_id).is_some_and(|ws| !ws.is_empty())
}

/// Removes and flushes the chip's active file writer, if any.
pub async fn close_file_writer(actor: &mut CaptureActor, chip_id: ChipId) {
    if let Some(mut writer) = actor.file_writers.remove(&chip_id)
        && let Err(error) = writer.flush().await
    {
        warn!(%error, "Failed to flush writer for chip {chip_id}");
    }
}

/// Prunes closed stream writers, resets the chip's fast-path packet-forwarding
/// flag when no writers remain, and flushes all active file writers.
pub async fn flush_writers(actor: &mut CaptureActor) {
    let entities = &actor.entities;
    let file_writers = &actor.file_writers;
    actor.stream_writers.retain(|chip_id, chip_writers| {
        chip_writers.retain(|w| !w.is_closed());
        let has_streams = !chip_writers.is_empty();
        if !has_streams
            && !file_writers.contains_key(chip_id)
            && let Some(entity) = entities.get(chip_id)
        {
            // `enabled_flag` is the fast-path atomic gate checked by radio streams
            // (`true` whenever file capture or any stream subscriber is active),
            // whereas `entity.info.enabled` is the persistent file capture state.
            entity.enabled_flag.store(entity.info.enabled, Ordering::SeqCst);
        }
        has_streams
    });
    for (chip_id, writer) in &mut actor.file_writers {
        if let Err(error) = writer.flush().await {
            warn!(%error, "Failed to flush writer for chip {chip_id}");
        }
    }
}

/// Flushes and clears all file and stream writers on actor shutdown.
pub async fn shutdown_writers(actor: &mut CaptureActor) {
    flush_writers(actor).await;
    actor.file_writers.clear();
    actor.stream_writers.clear();
}
