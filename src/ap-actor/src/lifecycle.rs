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
use netsim_model::ChipId;
use netsim_packets::{Ieee80211, management_subtype};
use tracing::{debug, info, warn};

use crate::{
    ap_actor::{ApActor, ApDownlinkFrame, ApId, WIFI_STREAM_ID},
    service::channel_to_freq,
};

impl ActorLifecycle for ApActor {
    async fn on_start(&mut self, _ctx: &mut DynContext<Self>) {
        info!("ApActor started");
    }

    async fn on_tick(&mut self, ctx: &mut DynContext<Self>) {
        if let Some(sink) = &self.sink {
            let interval = self.beacon_interval.unwrap_or(200);
            let now = std::time::Instant::now();
            for ap in self.aps.values_mut() {
                if !ap.enabled {
                    continue;
                }

                // Process asynchronous delayed queues initially
                while let Some((time, _)) = ap.delayed_frames.front() {
                    if now >= *time {
                        if let Some((_, frame)) = ap.delayed_frames.pop_front()
                            && sink.send(frame).is_err()
                        {
                            warn!(
                                code = crate::err::Code::DelayedFrameSinkClosed as u32,
                                "Sink closed while transmitting delayed frame"
                            );
                            ctx.shutdown();
                            self.sink = None;
                            return;
                        }
                    } else {
                        break;
                    }
                }

                // Beacon generation logic
                if let Ok(frames) = self.manager.generate_beacon(ap, interval) {
                    let channel = ap.config.channel;
                    for frame in frames {
                        if sink.send(ApDownlinkFrame::from_channel(frame, channel)).is_err() {
                            warn!(
                                code = crate::err::Code::BeaconSinkClosed as u32,
                                "Sink closed, stopping ApActor"
                            );
                            ctx.shutdown();
                            self.sink = None;
                            return;
                        }
                    }
                }
            }
        }
    }

    // We expect stream messages (Mgmt frames or Data frames if bridged)
    async fn on_stream(&mut self, stream_id: ApId, msg: bytes::Bytes, ctx: &mut DynContext<Self>) {
        if stream_id.0 != WIFI_STREAM_ID {
            warn!(
                code = crate::err::Code::StreamUnknownId as u32,
                "Received message on unknown stream_id: {}", stream_id
            );
            return;
        }
        let source_id = ChipId(0); // Placeholder until we lookup by MAC

        // Parse frame to get Destination Address (Addr1)
        let Ok(ieee_frame) = Ieee80211::decode(&msg) else {
            warn!(
                code = crate::err::Code::StreamFrameParseFailed as u32,
                "Failed to parse IEEE 802.11 frame"
            );
            return;
        };

        let dest = ieee_frame.get_addr1();

        // If broadcast, send to all APs
        if dest.is_broadcast() {
            if let Some(sink) = &self.sink {
                let interval = self.beacon_interval.unwrap_or(200);
                for ap in self.aps.values_mut() {
                    if let Ok(frames) = self.manager.handle_frame(
                        ap,
                        &msg,
                        &self.shared_keys,
                        interval,
                        source_id,
                        ctx,
                    ) {
                        for frame in frames {
                            let _ =
                                sink.send(ApDownlinkFrame::from_channel(frame, ap.config.channel));
                        }
                    }
                }
            }
        } else {
            // Unicast - find matching AP by BSSID
            let is_assoc_or_reassoc_req = ieee_frame.is_mgmt()
                && matches!(
                    ieee_frame.stype(),
                    management_subtype::ASSOCIATION_REQUEST
                        | management_subtype::REASSOCIATION_REQUEST
                );
            let src = ieee_frame.get_source();
            let mut frames_to_send = Vec::new();
            let mut response_freq_mhz = None;
            let mut clear_other_aps = false;
            let mut handled = false;
            if self.sink.is_some() {
                let interval = self.beacon_interval.unwrap_or(200);
                for ap in self.aps.values_mut() {
                    if ap.config.bssid == dest {
                        if let Ok(frames) = self.manager.handle_frame(
                            ap,
                            &msg,
                            &self.shared_keys,
                            interval,
                            source_id,
                            ctx,
                        ) {
                            // Infer AssocReq/ReassocReq acceptance from post-state; rejected
                            // requests leave target AP associations and SharedKeyStore binding
                            // unchanged.
                            clear_other_aps = is_assoc_or_reassoc_req
                                && ap.associations.contains(&src)
                                && self.shared_keys.get_station_bssid(&src) == Some(dest);
                            response_freq_mhz = channel_to_freq(ap.config.channel);
                            frames_to_send = frames;
                        }
                        handled = true;
                        break;
                    }
                }
            }

            if clear_other_aps {
                for ap in self.aps.values_mut() {
                    if ap.config.bssid != dest {
                        ap.clear_station_state(&src);
                    }
                }
            }

            if let Some(sink) = &self.sink {
                for frame in frames_to_send {
                    if sink.send(ApDownlinkFrame::new(frame, response_freq_mhz)).is_err() {
                        warn!(
                            code = crate::err::Code::UnicastResponseSinkClosed as u32,
                            "Sink closed, stopping ApActor"
                        );
                        ctx.shutdown();
                        self.sink = None;
                        return;
                    }
                }
            }

            if !handled {
                debug!("No AP found for unicast frame dest: {}", dest);
            }
        }
    }

    async fn on_stream_closed(&mut self, stream_id: ApId, ctx: &mut DynContext<Self>) {
        if stream_id.0 == WIFI_STREAM_ID {
            info!("WIFI_STREAM_ID closed, stopping ApActor");
            ctx.shutdown();
        }
    }
    async fn on_task_closed(&mut self, _id: ApId, _ctx: &mut DynContext<Self>) {}
}
