// Copyright 2025-2026 The Android Open Source Project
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

use actor_framework::{ActorLifecycle, DynContext};
use ap::{ApId, ApUplinkFrame};
use tracing::{info, warn};

use crate::{
    ap_actor::{ApActor, WIFI_STREAM_ID},
    err::Code,
};

impl ActorLifecycle for ApActor {
    async fn on_start(&mut self, _ctx: &mut DynContext<Self>) {
        info!("ApActor started");
    }

    async fn on_typed_stream(
        &mut self,
        stream_id: usize,
        msg: ApUplinkFrame,
        ctx: &mut DynContext<Self>,
    ) {
        if stream_id != WIFI_STREAM_ID {
            warn!(
                code = Code::StreamUnknownId as u32,
                "Received message on unknown stream_id: {stream_id}"
            );
            return;
        }
        if self.sink.is_none() {
            return;
        }
        let now = self.now();
        self.engine.handle_frame(&msg, now);
        self.flush_tx_frames(ctx);
        self.reschedule_tick(ctx);
    }

    async fn on_typed_stream_closed(&mut self, stream_id: usize, ctx: &mut DynContext<Self>) {
        if stream_id == WIFI_STREAM_ID {
            info!("WIFI_STREAM_ID closed, stopping ApActor");
            ctx.shutdown();
        }
    }

    async fn on_task_closed(&mut self, _id: ApId, _ctx: &mut DynContext<Self>) {}
}
