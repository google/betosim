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

use std::time::{SystemTime, UNIX_EPOCH};

use actor_framework::{ActorService, DynContext};
use ap::{ApConfig, ApId, ApPatch, ApState, ApUplinkFrame};
use tracing::info;

use crate::{
    ap_actor::{ApActor, ApReq, ApResponse, WIFI_STREAM_ID},
    error::ApError,
};

fn initial_tx_sequence() -> u16 {
    (SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_micros() % 4096) as u16
}

impl ActorService for ApActor {
    type Id = ApId;
    type Create = ApConfig;
    type Update = ApPatch;
    type Action = ApReq;
    type ActionResult = ApResponse;

    type Error = ApError;
    type Entity = ApState;
    type TypedStream = ApUplinkFrame;

    async fn handle_create(
        &mut self,
        id: Option<Self::Id>,
        params: Self::Create,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::Id, Self::Error> {
        let now = self.now();
        let created = self.engine.create_ap(id, params, now, initial_tx_sequence())?;
        self.reschedule_tick(ctx);
        Ok(created)
    }

    async fn handle_get(
        &self,
        id: Self::Id,
        _: &mut DynContext<Self>,
    ) -> Result<Option<Self::Entity>, Self::Error> {
        Ok(self.engine.get_ap(id).cloned())
    }

    async fn handle_update(
        &mut self,
        id: Self::Id,
        patch: Self::Update,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::Entity, Self::Error> {
        let now = self.now();
        let state = self.engine.update_ap(id, patch, now)?;
        self.flush_tx_frames(ctx);
        self.reschedule_tick(ctx);
        Ok(state)
    }

    async fn handle_delete(
        &mut self,
        id: Self::Id,
        ctx: &mut DynContext<Self>,
    ) -> Result<(), Self::Error> {
        self.engine.delete_ap(id);
        self.flush_tx_frames(ctx);
        self.reschedule_tick(ctx);
        Ok(())
    }

    async fn handle_list(
        &mut self,
        _: &mut DynContext<Self>,
    ) -> Result<Vec<Self::Entity>, Self::Error> {
        Ok(self.engine.list_aps())
    }

    async fn handle_action(
        &mut self,
        id: Option<Self::Id>,
        action: Self::Action,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::ActionResult, Self::Error> {
        match action {
            ApReq::Register { stream, sink, shared_keys, beacon_interval } => {
                if self.sink.is_some() {
                    return Err(ApError::Internal(
                        "ApActor: Register called more than once!".into(),
                    ));
                }
                info!("Registering AP singleton stream/sink with interval: {beacon_interval:?}");
                self.sink = Some(sink);
                self.engine.set_shared_keys(shared_keys);
                let now = self.now();
                self.engine.set_beacon_interval(beacon_interval, now);
                ctx.add_typed_stream(WIFI_STREAM_ID, stream);
                self.reschedule_tick(ctx);
                Ok(ApResponse::Ok)
            }
            ApReq::Disconnect { mac } => {
                let id = id.ok_or_else(|| {
                    ApError::Internal("ApActor: Disconnect requires an ID".into())
                })?;
                self.engine.disconnect_station(id, mac)?;
                self.flush_tx_frames(ctx);
                self.reschedule_tick(ctx);
                Ok(ApResponse::Ok)
            }
            ApReq::Reset => {
                let now = self.now();
                self.engine.reset(now, initial_tx_sequence());
                self.reschedule_tick(ctx);
                Ok(ApResponse::Ok)
            }
        }
    }
}
