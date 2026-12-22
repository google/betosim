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
use ap_actor::{ApClient, ApUplinkFrame, SharedKeyStore};
use netsim_model::{Chip, ChipError, ChipId, NetsimRadioStats};
use netsim_packets::MacAddress;
use netsim_proto::stats::WifiIpcStats as ProtoWifiIpcStats;
use slirp_actor::SlirpClient;
use tokio::sync::mpsc::UnboundedSender;
#[cfg(not(target_os = "linux"))]
use tracing::warn;
use tracing::{debug, trace};
use wifi::{ApFtmTarget, DebugArgs, GuestPacketOutcome, Medium, Position, WifiStats};

#[cfg(target_os = "linux")]
use crate::tap_gateway::TapGateway;
use crate::{
    error::WifiError, gateway::GatewayTrait, key_store::SharedKeyStoreAdapter,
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
    InitialChipCount,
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
    InitialChipCount(usize),
    #[cfg(any(test, feature = "testing"))]
    Stations(Box<[wifi::Station]>),
}

pub type SlirpPendingRequest = (
    tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
    tokio::sync::mpsc::UnboundedSender<bytes::Bytes>,
    tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
);

#[derive(Debug)]
pub struct WifiActor {
    pub(crate) ap_client: Option<Arc<ApClient>>,
    pub(super) medium: crate::WifiMedium,
    pub(super) clock: Arc<dyn crate::stats::Clock>,
    pub(crate) active_chips: HashMap<ChipId, Chip>,
    pub(crate) initial_chips: HashMap<ChipId, Chip>,
    pub(crate) senders: HashMap<ChipId, UnboundedSender<bytes::Bytes>>,
    pub(crate) shared_keys: Arc<SharedKeyStore>,
    pub(crate) device_client: device_actor::DeviceClient,
    // Channel to send frames TO the AP Actor (registered via ApClient)
    pub(crate) to_ap: Option<tokio::sync::mpsc::UnboundedSender<ApUplinkFrame>>,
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
        clock: Arc<dyn crate::stats::Clock>,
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
        clock: Arc<dyn crate::stats::Clock>,
        forward_host_mdns: bool,
    ) -> Self {
        let medium = Medium::new(
            SharedKeyStoreAdapter(shared_keys.clone()),
            WifiStats::new(),
            Arc::new(DebugArgs::default()),
        );

        Self {
            ap_client,
            medium,
            clock,
            active_chips: HashMap::new(),
            initial_chips: HashMap::new(),
            senders: HashMap::new(),
            shared_keys,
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
            self.initial_chips.remove(&id);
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

    pub(super) async fn flush_medium_queues(&mut self) {
        while let Some(uplink) = self.medium.pop_ap_frame() {
            if let Some(to_ap) = &self.to_ap {
                crate::stats::log_outcome(
                    &mut self.medium.wifi_stats,
                    to_ap
                        .send(ApUplinkFrame { frame: uplink.frame, hwsim_addr: uplink.hwsim_addr })
                        .map_err(|e| WifiError::hostapd(format!("Failed to send to AP: {e}"))),
                    |stats, ()| stats.incr_hostapd_frames_tx(),
                );
            }
        }

        while let Some((chip_id, ieee80211)) = self.medium.pop_infra_frame() {
            let result = self.gateway.send_80211(ChipId(chip_id), &ieee80211).await;
            let clock = &self.clock;
            crate::stats::log_outcome(&mut self.medium.wifi_stats, result, |stats, payload_len| {
                stats.incr_network_packets_tx();
                stats.record_upload_bytes(payload_len, clock.now());
            });
        }

        for (chip_id, packet) in self.medium.drain_guest_packets() {
            if let Some(sender) = self.senders.get(&ChipId(chip_id)) {
                let _ = sender.send(packet);
            }
        }
    }

    async fn lookup_ap_ftm_target(&self, da: MacAddress) -> Option<ApFtmTarget> {
        let ap_client = self.ap_client.as_ref()?;
        let aps = match ap_client.list_aps().await {
            Ok(aps) => aps,
            Err(error) => {
                debug!(%error, "Failed to list APs for FTM interception");
                return None;
            }
        };
        aps.into_iter().find(|(_, ap)| ap.config.bssid == da).map(|(_, ap_state)| ApFtmTarget {
            bssid: ap_state.config.bssid,
            position: ap_position_to_wifi(ap_state.config.position),
            enabled: ap_state.is_enabled(),
            ftm_responder_enabled: ap_state.config.ftm_responder_enabled,
        })
    }

    pub(crate) async fn process_guest_packet(&mut self, chip_id: u32, packet: bytes::Bytes) {
        trace!("WifiActor: Packet from Guest (Chip {}) len {}", chip_id, packet.len());
        let now = self.clock.now();
        if let GuestPacketOutcome::PendingApFtm(pending) =
            self.medium.handle_guest_packet(chip_id, &packet, now)
        {
            let ap = self.lookup_ap_ftm_target(pending.destination()).await;
            self.medium.complete_ap_ftm(pending, ap);
        }
        self.flush_medium_queues().await;
    }
}

pub fn to_wifi_position(pos: &netsim_model::Position) -> Position {
    Position { x: pos.x, y: pos.y, z: pos.z }
}

pub fn ap_position_to_wifi(pos: ap_actor::Position) -> Position {
    Position { x: pos.x, y: pos.y, z: pos.z }
}
