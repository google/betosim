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

use std::{collections::HashMap, sync::Arc};

use actor_framework::DynContext;
use ap_actor::{ApClient, SharedKeyStore};
use netsim_model::{Chip, ChipError, ChipId, NetsimRadioStats};
use netsim_packets::{HwsimCmd, HwsimFrame, HwsimMsg, HwsimMsgHdr, Ieee80211, NlMsgHdr};
use netsim_proto::stats::WifiIpcStats as ProtoWifiIpcStats;
use slirp_actor::SlirpClient;
use tokio::sync::mpsc::UnboundedSender;
#[cfg(not(target_os = "linux"))]
use tracing::warn;
use tracing::{debug, trace};

#[cfg(target_os = "linux")]
use crate::tap_gateway::TapGateway;
use crate::{
    error::WifiError,
    gateway::GatewayTrait,
    medium::{Medium, tx_packet_state::InfraTarget},
    slirp_gateway::SlirpGateway,
};

#[derive(Debug)]
pub enum WifiReq {
    GetStatistics,
    GetGlobalStats,
    #[cfg(any(test, feature = "testing"))]
    IsHostMdnsForwardingEnabled,
    Reset {
        id: ChipId,
    },
    #[cfg(any(test, feature = "testing"))]
    ListStations,
    #[cfg(any(test, feature = "testing"))]
    SetPosition {
        mac: netsim_packets::MacAddress,
        position: netsim_model::Position,
    },
    #[cfg(any(test, feature = "testing"))]
    SetTxPower {
        mac: netsim_packets::MacAddress,
        tx_power_dbm: i32,
    },
    #[cfg(any(test, feature = "testing"))]
    SetSnr {
        mac1: netsim_packets::MacAddress,
        mac2: netsim_packets::MacAddress,
        snr: i32,
    },
}

/// Responses from the WifiActor (Output).
#[derive(Debug, Clone)]
pub enum WifiResponse {
    Ok,
    Statistics(Box<[NetsimRadioStats]>),
    GlobalStats(Box<ProtoWifiIpcStats>),
    #[cfg(any(test, feature = "testing"))]
    HostMdnsForwardingEnabled(bool),
    Chip(Box<netsim_model::Chip>),
    #[cfg(any(test, feature = "testing"))]
    Stations(Box<[crate::medium::types::Station]>),
}

pub(crate) type SlirpPendingRequest = (
    tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
    tokio::sync::mpsc::UnboundedSender<bytes::Bytes>,
    tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
);

#[derive(Debug)]
pub struct WifiActor {
    pub(crate) ap_client: Option<Arc<ApClient>>,
    pub(crate) medium: Medium,
    pub(super) clock: Arc<dyn crate::actor_stats::Clock>,
    pub(crate) active_chips: HashMap<ChipId, Chip>,
    pub(crate) initial_chips: HashMap<ChipId, Chip>,
    pub(crate) senders: HashMap<ChipId, UnboundedSender<bytes::Bytes>>,
    pub(crate) shared_keys: Arc<SharedKeyStore>,
    // Output buffer for Medium to avoid allocations
    pub(crate) out_queue: Vec<(u32, bytes::Bytes)>,
    pub(crate) device_client: device_actor::DeviceClient,
    // Channel to send frames TO the AP Actor (registered via ApClient)
    pub(crate) to_ap: Option<tokio::sync::mpsc::UnboundedSender<bytes::Bytes>>,
    // Gateway for Infra packets (Tap or Slirp)
    pub(crate) gateway: Box<dyn GatewayTrait>,
    pub(crate) forward_host_mdns: bool,
    #[cfg(any(test, feature = "testing"))]
    pub(crate) test_mdns_socket: Option<tokio::net::UdpSocket>,
}

impl WifiActor {
    pub fn new(
        ap_client: Option<Arc<ApClient>>,
        slirp_client: Option<SlirpClient>,
        device_client: device_actor::DeviceClient,
        wifi_tap: Option<String>,
        shared_keys: Arc<SharedKeyStore>,
        clock: Arc<dyn crate::actor_stats::Clock>,
        forward_host_mdns: bool,
    ) -> Self {
        // Fixup pending channels if we just created a SlirpGateway
        let gateway = if let Some(if_name) = wifi_tap {
            #[cfg(target_os = "linux")]
            {
                Box::new(TapGateway::new(if_name)) as Box<dyn GatewayTrait>
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = if_name;
                warn!(
                    code = crate::err::Code::TapNotSupportedFallback as u32,
                    "TAP Configured but not supported on this OS. Falling back to Slirp."
                );
                Box::new(SlirpGateway::new(slirp_client)) as Box<dyn GatewayTrait>
            }
        } else {
            // Default to SlirpGateway
            Box::new(SlirpGateway::new(slirp_client)) as Box<dyn GatewayTrait>
        };
        Self::new_with_gateway(
            ap_client,
            gateway,
            device_client,
            shared_keys,
            clock,
            forward_host_mdns,
        )
    }

    pub fn new_with_gateway(
        ap_client: Option<Arc<ApClient>>,
        gateway: Box<dyn GatewayTrait>,
        device_client: device_actor::DeviceClient,
        shared_keys: Arc<SharedKeyStore>,
        clock: Arc<dyn crate::actor_stats::Clock>,
        forward_host_mdns: bool,
    ) -> Self {
        let medium = Medium::new(
            shared_keys.clone(),
            crate::stats::WifiStats::new(),
            Arc::new(crate::DebugArgs::default()),
        );

        Self {
            ap_client,
            medium,
            clock,
            active_chips: HashMap::new(),
            initial_chips: HashMap::new(),
            senders: HashMap::new(),
            shared_keys,
            out_queue: Vec::new(),
            device_client,
            to_ap: None,
            gateway,
            forward_host_mdns,
            #[cfg(any(test, feature = "testing"))]
            test_mdns_socket: None,
        }
    }

    /// Uses a caller-provided UDP socket for host mDNS forwarding instead of
    /// binding the default multicast socket.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_host_mdns_socket(mut self, socket: tokio::net::UdpSocket) -> Self {
        self.forward_host_mdns = false;
        self.test_mdns_socket = Some(socket);
        self
    }

    pub(crate) async fn handle_delete_impl(
        &mut self,
        id: ChipId,
        ctx: &mut DynContext<WifiActor>,
    ) -> Result<(), WifiError> {
        if let Some(chip) = self.active_chips.remove(&id) {
            ctx.abort(id);
            ctx.remove_stream(id);
            self.senders.remove(&id);
            self.medium.remove(id.0);

            // Notify Gateway
            self.gateway.on_chip_remove(id, ctx).await;

            // Notify DeviceService
            let dc = self.device_client.clone();
            let device_id = chip.device_id;
            // Notify DeviceService asynchronously
            tokio::spawn(async move {
                let _ = dc.notify_chip_removed(device_id, id).await;
            });

            Ok(())
        } else {
            Err(WifiError::Chip(ChipError::ChipNotFound(id)))
        }
    }

    pub(crate) fn flush_out_queue(&mut self) {
        for (chip_id, packet) in self.out_queue.drain(..) {
            if let Some(sender) = self.senders.get(&ChipId(chip_id)) {
                let _ = sender.send(packet);
            }
        }
    }

    fn ack_and_flush_ftm(
        &mut self,
        chip_id: u32,
        frame: &HwsimFrame,
        acked: bool,
        responses: Vec<bytes::Bytes>,
    ) {
        let res = self.medium.ack_frame(chip_id, frame, acked, &mut self.out_queue);
        self.medium.wifi_stats.log_outcome(res, |_, ()| {});
        if acked {
            for resp in responses {
                let res =
                    self.medium.transmit_from_infra(&resp, &mut self.out_queue, self.clock.now());
                self.medium.wifi_stats.log_outcome(res, |_, ()| {});
            }
        }
        self.flush_out_queue();
    }

    async fn try_intercept_ap_ftm(
        &mut self,
        chip_id: u32,
        tx_state: &crate::medium::tx_packet_state::TxPacketState,
        acked: bool,
    ) -> bool {
        let frame = tx_state.get_ieee80211();
        if !crate::ftm::is_ftm_action_frame(frame) {
            return false;
        }

        let da = frame.get_destination();
        if da.is_multicast() {
            debug!("Ignoring multicast FTM request from chip {chip_id}");
            self.ack_and_flush_ftm(chip_id, &tx_state.frame, acked, Vec::new());
            return true;
        }
        let Some(ap_client) = &self.ap_client else {
            return false;
        };
        let aps = match ap_client.list_aps().await {
            Ok(aps) => aps,
            Err(error) => {
                debug!(%error, "Failed to list APs for FTM interception");
                return false;
            }
        };
        let Some((_, ap_state)) = aps.into_iter().find(|(_, ap)| ap.config.bssid == da) else {
            return false;
        };

        if !acked || !ap_state.is_enabled() {
            self.ack_and_flush_ftm(chip_id, &tx_state.frame, false, Vec::new());
            return true;
        }

        let src = frame.get_source();
        if self.medium.get_station_chip_id(&src) != Some(chip_id) {
            debug!(
                "FTM request source {src} is not owned by chip {chip_id}; suppressing AP FTM response"
            );
            self.ack_and_flush_ftm(chip_id, &tx_state.frame, false, Vec::new());
            return true;
        }

        if !ap_state.config.ftm_responder_enabled {
            self.ack_and_flush_ftm(chip_id, &tx_state.frame, true, Vec::new());
            return true;
        }

        let Some(initiator) = self.active_chips.get(&ChipId(chip_id)) else {
            debug!("Unknown initiator chip {chip_id} for FTM; sending ACK only");
            self.ack_and_flush_ftm(chip_id, &tx_state.frame, true, Vec::new());
            return true;
        };

        let Some(responses) = crate::ftm::handle_ftm_request(
            frame,
            &to_wifi_position(&initiator.pose.position),
            &to_wifi_position(&ap_state.config.position),
        ) else {
            debug!("Truncated FTM request for {:?}; sending ACK only", ap_state.config.bssid);
            self.ack_and_flush_ftm(chip_id, &tx_state.frame, true, Vec::new());
            return true;
        };

        debug!(
            "Simulated {} AP FTM Response(s) from {:?} to {chip_id}",
            responses.len(),
            ap_state.config.bssid,
        );
        self.ack_and_flush_ftm(chip_id, &tx_state.frame, true, responses);
        true
    }

    pub(crate) async fn process_guest_packet(&mut self, chip_id: u32, packet: bytes::Bytes) {
        trace!("WifiActor: Packet from Guest (Chip {}) len {}", chip_id, packet.len());

        // Fast path: parse only HwsimMsgHdr to dispatch control commands without
        // copying attributes on standard data frames.
        if let Some((hwsim_hdr, attrs)) = packet
            .get(NlMsgHdr::SIZE..)
            .and_then(|rest| HwsimMsgHdr::parse(rest).zip(rest.get(HwsimMsgHdr::SIZE..)))
        {
            match hwsim_hdr.hwsim_cmd {
                HwsimCmd::StartPmsr => {
                    if let Ok(hwsim_msg) = HwsimMsg::decode_full(&packet) {
                        if let Some(resp) = crate::pmsr::handle_start_pmsr(
                            &hwsim_msg,
                            chip_id,
                            |id| {
                                self.active_chips.get(&ChipId(id)).map(|c| {
                                    crate::pmsr::PmsrTarget {
                                        position: to_wifi_position(&c.pose.position),
                                        enabled: c.enabled,
                                    }
                                })
                            },
                            &self.medium.stations,
                        ) {
                            self.out_queue.push((chip_id, resp));
                        }
                        self.flush_out_queue();
                        return;
                    }
                }
                HwsimCmd::AbortPmsr => return,
                HwsimCmd::AddMacAddr => {
                    if let Err(e) = self.medium.add_mac_addr(chip_id, attrs) {
                        self.medium.wifi_stats.log_and_incr_err_count(&e);
                    }
                    return;
                }
                HwsimCmd::DelMacAddr => {
                    if let Err(e) = self.medium.del_mac_addr(chip_id, attrs) {
                        self.medium.wifi_stats.log_and_incr_err_count(&e);
                    }
                    return;
                }
                _ => {}
            }
        }

        let now = self.clock.now();
        match self.medium.resolve_tx_packet(chip_id, &packet, now) {
            Ok(tx_state) => {
                let ack_pos = self.out_queue.len();
                let mut acked = self.medium.enabled(chip_id).unwrap_or(false)
                    && (!matches!(tx_state.infra_target, InfraTarget::None)
                        || tx_state.is_hosted_ap_nullfunc);
                // 1. Infra (AP/Slirp) routing
                match tx_state.infra_target {
                    InfraTarget::Ap => {
                        debug!("ROUTING: Guest -> AP");
                        if self.try_intercept_ap_ftm(chip_id, &tx_state, acked).await {
                            return;
                        }

                        if let Some(to_ap) = &self.to_ap {
                            crate::actor_stats::log_outcome(
                                &mut self.medium.wifi_stats,
                                to_ap.send(tx_state.get_ieee80211_bytes()).map_err(|e| {
                                    WifiError::hostapd(format!("Failed to send to AP: {e}"))
                                }),
                                |stats, ()| stats.incr_hostapd_frames_tx(),
                            );
                        }
                    }
                    InfraTarget::Slirp => {
                        self.route_to_infra(chip_id, tx_state.get_ieee80211()).await;
                    }
                    InfraTarget::None => {
                        let frame = tx_state.get_ieee80211();
                        if tx_state.stations
                            && crate::ftm::parse_ftm_request(frame).is_some()
                            && let Some(peer_id) =
                                self.medium.get_station_chip_id(&frame.get_destination())
                            && let (Some(initiator), Some(responder)) = (
                                self.active_chips.get(&ChipId(chip_id)),
                                self.active_chips.get(&ChipId(peer_id)),
                            )
                        {
                            let acked = self.medium.enabled(chip_id).unwrap_or(false)
                                && self.medium.enabled(peer_id).unwrap_or(false)
                                && self.medium.is_client_reachable_on_freq(
                                    peer_id,
                                    tx_state.frame.attrs.freq,
                                    now,
                                );
                            let responses = if acked {
                                debug!("Simulated FTM Response from {peer_id} to {chip_id}");
                                crate::ftm::handle_ftm_request(
                                    frame,
                                    &to_wifi_position(&initiator.pose.position),
                                    &to_wifi_position(&responder.pose.position),
                                )
                                .unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                            self.ack_and_flush_ftm(chip_id, &tx_state.frame, acked, responses);
                            // Early return suppresses generic medium forwarding of
                            // intercepted FTM request.
                            return;
                        }
                    }
                }

                // 2. Stations (Loopback/Peers)
                if tx_state.stations {
                    let res = self.medium.transmit(
                        &tx_state.frame,
                        tx_state.get_ieee80211(),
                        &mut self.out_queue,
                        self.clock.now(),
                    );
                    if let Ok(tx_acked) = &res {
                        acked = acked || *tx_acked;
                    }
                    self.medium.wifi_stats.log_outcome(res, |_, _| {});
                }

                // 3. Ack
                let res =
                    self.medium.ack_frame(chip_id, &tx_state.frame, acked, &mut self.out_queue);
                if res.is_ok()
                    && let Some(slice) = self.out_queue.get_mut(ack_pos..)
                {
                    slice.rotate_right(1);
                }
                self.medium.wifi_stats.log_outcome(res, |_, ()| {});
            }
            Err(e) => {
                self.medium.wifi_stats.log_and_incr_err_count(&e);
            }
        }
        self.flush_out_queue();
    }

    pub(crate) fn process_ap_packet(&mut self, packet: bytes::Bytes) {
        trace!("AP_PKT: len {}", packet.len());
        self.medium.wifi_stats.incr_hostapd_frames_rx();
        if !packet.is_empty() {
            let res =
                self.medium.transmit_from_infra(&packet, &mut self.out_queue, self.clock.now());
            self.medium.wifi_stats.log_outcome(res, |_, ()| {});
        }
        self.flush_out_queue();
    }

    async fn route_to_infra(&mut self, chip_id: u32, ieee80211: &Ieee80211) {
        debug!("ROUTING: Guest -> Infra");
        let res = self.gateway.send_80211(ChipId(chip_id), ieee80211).await;
        let clock = &self.clock;
        crate::actor_stats::log_outcome(&mut self.medium.wifi_stats, res, |stats, payload_len| {
            stats.incr_network_packets_tx();
            stats.record_upload_bytes(payload_len, clock.now());
        });
    }
}

pub fn to_wifi_position(pos: &netsim_model::Position) -> crate::types::Position {
    crate::types::Position { x: pos.x, y: pos.y, z: pos.z }
}
