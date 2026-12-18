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

use std::time::Duration;

use actor_framework::{ActorLifecycle, DynContext};
use netsim_model::ChipId;
use tracing::{debug, error};

use crate::capture_actor::{self, CaptureActor};

/// Periodically flush writers, ensuring packet captures are _roughly live_
/// and any truncation from a crash is minimal.
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);

impl ActorLifecycle for CaptureActor {
    async fn on_start(&mut self, ctx: &mut DynContext<Self>) {
        ctx.set_interval(FLUSH_INTERVAL);
    }

    async fn on_tick(&mut self, _ctx: &mut DynContext<Self>) {
        capture_actor::flush_writers(self).await;
    }

    async fn on_typed_stream(
        &mut self,
        id: usize,
        msg: Self::TypedStream,
        _ctx: &mut DynContext<Self>,
    ) {
        let chip_id = ChipId(id as u32);
        let (timestamp, direction, bytes) = msg;
        let Some(entity) = self.entities.get_mut(&chip_id) else {
            return;
        };

        let writers = self
            .file_writers
            .get_mut(&chip_id)
            .into_iter()
            .chain(self.stream_writers.get_mut(&chip_id).into_iter().flatten());

        for writer in writers {
            if let Err(error) = writer.write_packet(timestamp, direction, &bytes).await
                && !entity.has_warned_on_write
            {
                entity.has_warned_on_write = true;
                error!(
                    %error,
                    "Packet capture write failed for chip {chip_id}. Further errors for this chip will be suppressed."
                );
            }
        }
    }

    async fn on_typed_stream_closed(&mut self, id: usize, _ctx: &mut DynContext<Self>) {
        debug!("Typed stream closed for capture: {}", id);
    }

    async fn on_shutdown(&mut self) {
        capture_actor::shutdown_writers(self).await;
    }
}
