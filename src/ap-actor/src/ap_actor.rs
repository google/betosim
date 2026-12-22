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

use std::{sync::Arc, time::Duration};

use actor_framework::{DynContext, TimerKey};
use ap::{ApDownlinkFrame, ApEngine, SharedKeyStore, TxFrameKind};
use bytes::Bytes;
use netsim_packets::MacAddr;
use tokio::time::Instant;
use tracing::{error, warn};

use crate::err::Code;

/// Shared Stream ID for the singleton packet stream (matching `SLIRP_ID` convention).
pub const WIFI_STREAM_ID: u32 = u32::MAX - 1;

pub enum ApReq {
    Register {
        stream: std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Bytes> + Sync + Send>>,
        sink: tokio::sync::mpsc::UnboundedSender<ApDownlinkFrame>,
        shared_keys: Arc<SharedKeyStore>,
        beacon_interval: Duration,
    },
    Disconnect {
        mac: MacAddr,
    },
    Reset,
}

impl std::fmt::Debug for ApReq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Register { .. } => write!(f, "ApReq::Register {{ ... }}"),
            Self::Disconnect { mac } => {
                f.debug_struct("ApReq::Disconnect").field("mac", mac).finish()
            }
            Self::Reset => write!(f, "ApReq::Reset"),
        }
    }
}

/// Responses from the `ApActor` (output of action).
#[derive(Debug, Clone)]
pub enum ApResponse {
    Ok,
}

#[derive(Debug)]
pub struct ApActor {
    pub(super) sink: Option<tokio::sync::mpsc::UnboundedSender<ApDownlinkFrame>>,
    pub(super) engine: ApEngine,
    epoch: Option<Instant>,
    timer: Option<(TimerKey, Duration)>,
}

impl ApActor {
    pub fn new(shared_keys: Arc<SharedKeyStore>) -> Self {
        Self { sink: None, engine: ApEngine::new(shared_keys), epoch: None, timer: None }
    }

    pub(super) fn now(&mut self) -> Duration {
        self.epoch.get_or_insert_with(Instant::now).elapsed()
    }

    fn on_engine_tick(&mut self, ctx: &mut DynContext<Self>) {
        self.timer = None;
        if self.sink.is_none() {
            return;
        }
        let now = self.now();
        self.engine.tick(now);
        self.flush_tx_frames(ctx);
        self.reschedule_tick(ctx);
    }

    pub(super) fn reschedule_tick(&mut self, ctx: &mut DynContext<Self>) {
        let next = if self.sink.is_some() { self.engine.next_deadline() } else { None };
        if self.timer.map(|(_, due)| due) == next {
            return;
        }
        if let Some((key, _)) = self.timer.take() {
            ctx.cancel_timer(key);
        }
        if let Some(deadline) = next {
            let delay = deadline.saturating_sub(self.now());
            let key = ctx.run_later(delay, Box::new(|actor, ctx| actor.on_engine_tick(ctx)));
            self.timer = Some((key, deadline));
        }
    }

    pub(super) fn flush_tx_frames(&mut self, ctx: &mut DynContext<Self>) {
        let Some(sink) = &self.sink else {
            self.engine.drain_tx_frames().for_each(drop);
            return;
        };
        let mut sink_closed = false;
        for frame in self.engine.drain_tx_frames() {
            if let Err(error) = sink.send(frame.downlink) {
                let (code, msg) = match frame.kind {
                    TxFrameKind::BroadcastResponse => continue,
                    TxFrameKind::Deauth => {
                        error!(
                            code = Code::DeauthSendFailed as u32,
                            %error,
                            "Failed to send Deauth frame"
                        );
                        continue;
                    }
                    TxFrameKind::Delayed => (
                        Code::DelayedFrameSinkClosed,
                        "Sink closed while transmitting delayed frame",
                    ),
                    TxFrameKind::Beacon => {
                        (Code::BeaconSinkClosed, "Sink closed, stopping ApActor")
                    }
                    TxFrameKind::UnicastResponse => {
                        (Code::UnicastResponseSinkClosed, "Sink closed, stopping ApActor")
                    }
                };
                warn!(code = code as u32, "{msg}");
                ctx.shutdown();
                sink_closed = true;
                break;
            }
        }
        if sink_closed {
            self.sink = None;
        }
    }
}
