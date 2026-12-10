// Copyright 2025 The Android Open Source Project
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

use std::collections::{BTreeMap, HashSet};

use bytes::Bytes;
use netsim_packets::{FrameDirection, HwsimFrame, HwsimMsg, Ieee80211};
use tracing::debug;

const MAC_MDNS_IPV4: [u8; 6] = [0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB];
const MAC_MDNS_IPV6: [u8; 6] = [0x33, 0x33, 0x00, 0x00, 0x00, 0xFB];

fn is_m2u_candidate(dest_mac: &netsim_packets::MacAddress) -> bool {
    dest_mac.bytes == MAC_MDNS_IPV4 || dest_mac.bytes == MAC_MDNS_IPV6
}

use crate::{
    error::WifiError,
    medium::{
        core::Medium,
        types::{MulticastTargetPreference, MulticastTargetRank, Station, TxActivity, WifiResult},
        utils::{self, build_tx_info},
    },
    stats::WifiApi,
};

const MGMT_FIXED_PARAMS_LEN: usize = size_of::<netsim_packets::BeaconFixedFields>();
const P2P_ATTR_CAPABILITY: u8 = 2;
const P2P_GROUP_CAP_GROUP_OWNER: u8 = 0x01;
// P2P_ATTR_LISTEN_CHANNEL (ID 6): Country(3) + RegClass(1) + Channel(1)
const P2P_ATTR_LISTEN_CHANNEL: u8 = 6;

fn p2p_ie_bodies(ies: &[u8]) -> impl Iterator<Item = &[u8]> {
    use netsim_packets::{IeIterator, p2p, tags};

    IeIterator::new(ies).filter_map(|ie| {
        if ie.id == tags::VENDOR_SPECIFIC
            && let Some((&p2p::OUI, &[p2p::OUI_TYPE, ref rest @ ..])) =
                ie.body.split_first_chunk::<3>()
        {
            Some(rest)
        } else {
            None
        }
    })
}

// Wi-Fi Direct (P2P) attributes share the WFA (u8 id, le u16 len, value) TLV layout with NAN.
fn p2p_attrs(ies: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    use netsim_packets::NanAttributeIterator;

    p2p_ie_bodies(ies).flat_map(NanAttributeIterator::new).map(|attr| (attr.id, attr.val))
}

// Packets flowing from Medium to Guest (Destination)
impl Medium {
    /// Encodes a HwsimMsg and pushes it to the output queue.
    ///
    /// This helper simplifies the error handling and queue management for
    /// outgoing packets.
    fn push_packet(
        &mut self,
        client_id: u32,
        msg: &HwsimMsg,
        out_queue: &mut Vec<(u32, Bytes)>,
    ) -> WifiResult<()> {
        let packet = msg.encode_to_vec().map_err(|e| WifiError::Internal(Box::from(e)))?.into();
        out_queue.push((client_id, packet));
        Ok(())
    }

    fn multicast_target_preference(
        ieee80211: &Ieee80211,
        via_infra_ap: bool,
    ) -> MulticastTargetPreference {
        if via_infra_ap {
            MulticastTargetPreference::HostedAp
        } else if ieee80211.is_from_ds() {
            MulticastTargetPreference::NonHostedInfra
        } else {
            MulticastTargetPreference::Any
        }
    }

    fn multicast_target_sort_key(
        &self,
        station: &Station,
        preference: MulticastTargetPreference,
    ) -> (MulticastTargetRank, [u8; 6]) {
        let client_rank =
            self.clients.get(&station.client_id).map_or(MulticastTargetRank::Unranked, |client| {
                client.multicast_target_rank(station.addr, station.freq, preference)
            });
        (client_rank, station.addr.bytes)
    }

    /// Resolves targets for a given destination address.
    ///
    /// - If unicast and known: returns the specific station.
    /// - If multicast: returns one preferred station per `(client, radio, freq)`,
    ///   favoring interfaces matching `preference` ahead of other home channels and scan MACs.
    /// - If unknown: returns empty list.
    fn resolve_targets(
        &self,
        dest_addr: &netsim_packets::MacAddress,
        preference: MulticastTargetPreference,
    ) -> Vec<Station> {
        let mut targets = Vec::new();
        if self.contains_station(dest_addr) {
            if let Ok(station) = self.get_station(dest_addr) {
                targets.push(station.clone());
            }
        } else if dest_addr.is_multicast() {
            let mut best_by_radio_freq = BTreeMap::new();
            for station in self.stations.values() {
                let key = (station.client_id, station.hwsim_addr.bytes, station.freq);
                let sort_key = self.multicast_target_sort_key(station, preference);
                best_by_radio_freq
                    .entry(key)
                    .and_modify(|(best_sort_key, best_station)| {
                        if sort_key < *best_sort_key {
                            *best_sort_key = sort_key;
                            *best_station = station;
                        }
                    })
                    .or_insert((sort_key, station));
            }
            targets.extend(best_by_radio_freq.into_values().map(|(_, station)| station.clone()));
        } else {
            // Fallback: Android DHCP frames systematically preserve hwsimaddr inside
            // payloads. Slirp returns these dynamically forcing Destination MAC
            // outside standard Random MAC arrays.
            for station in self.stations.values() {
                if &station.hwsim_addr == dest_addr {
                    targets.push(station.clone());
                    break;
                }
            }
        }
        targets
    }

    pub fn ack_frame(
        &mut self,
        client_id: u32,
        frame: &HwsimFrame,
        acked: bool,
        out_queue: &mut Vec<(u32, Bytes)>,
    ) -> WifiResult<()> {
        let tx_mac = frame.ieee80211.get_addr2();
        if !acked
            && frame.attrs.freq.is_some()
            && self.clients.get(&client_id).is_some_and(|c| c.has_p2p_action(tx_mac))
            && matches!(self.classify_tx_activity(&frame.ieee80211), Some(TxActivity::P2pAction))
            && let Some(client) = self.clients.get_mut(&client_id)
        {
            client.on_tx_nack(tx_mac);
        }
        let tx_info = build_tx_info(&frame.hwsim_msg, acked)?;
        self.push_packet(client_id, &tx_info, out_queue)?;
        self.incr_tx(client_id)
    }

    /// Processes an IEEE 802.3 packet (Ethernet frame), typically from Slirp or
    /// a Tun interface.
    ///
    /// Converts the Ethernet frame to an IEEE 802.11 frame and routes it.
    pub fn process_ieee8023_response(
        &mut self,
        packet: &Bytes,
        out_queue: &mut Vec<(u32, Bytes)>,
    ) -> WifiResult<()> {
        if self.debug.debug_no_traffic || self.debug.debug_no_network {
            return Ok(());
        }
        // Try to determine the destination MacAddress from the Ethernet header
        let Some(dest_mac_bytes) = packet.first_chunk::<6>() else {
            return Err(WifiError::Internal(Box::from(
                "Failed to parse Ethernet Destination MAC: packet too short",
            )));
        };
        let dest_mac = netsim_packets::MacAddress::new(*dest_mac_bytes);

        if dest_mac.is_broadcast() || dest_mac.is_multicast() {
            let bssids = self.key_store.bssids.read().clone();
            for bssid in bssids {
                let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Ok(ieee80211) = netsim_packets::Ieee80211::from_ieee8023_qos(
                    packet,
                    bssid,
                    FrameDirection::FromAp,
                    true,
                    seq,
                ) {
                    let _ = self.route_infra_packet(ieee80211, out_queue);
                }
            }
            return Ok(());
        }

        let Some(bssid) = self.key_store.get_station_bssid(&dest_mac) else {
            debug!("Dropping unicast packet to unknown station {}", dest_mac);
            return Ok(());
        };

        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let ieee80211 = netsim_packets::Ieee80211::from_ieee8023_qos(
            packet,
            bssid,
            FrameDirection::FromAp,
            true,
            seq,
        )
        .map_err(|e| WifiError::Internal(Box::from(e)))?;
        self.route_infra_packet(ieee80211, out_queue)
    }

    /// Entry point for transmitting raw IEEE 802.11 bytes from the
    /// infrastructure.
    ///
    /// Decodes the packet and delegates to `route_infra_packet`.
    pub fn transmit_from_infra(
        &mut self,
        packet: &Bytes,
        out_queue: &mut Vec<(u32, Bytes)>,
    ) -> WifiResult<()> {
        if self.debug.debug_no_traffic {
            return Ok(());
        }
        let ieee80211 = Ieee80211::decode_full(packet).map_err(|e| {
            WifiError::Internal(Box::from(format!("Failed to process IEEE 802.11 response: {e}")))
        })?;
        self.route_infra_packet(ieee80211, out_queue)
    }

    /// Routes a decoded IEEE 802.11 frame from the infrastructure to the
    /// appropriate stations.
    ///
    /// Handles encryption (if applicable), resolves targets, and delivers the
    /// packet.
    pub(crate) fn route_infra_packet(
        &mut self,
        ieee80211: Ieee80211,
        out_queue: &mut Vec<(u32, Bytes)>,
    ) -> WifiResult<()> {
        let dest_addr = ieee80211.get_destination();
        let via_infra_ap = self.is_hosted_ap_frame(&ieee80211);
        let mut targets = self.resolve_targets(
            &dest_addr,
            Self::multicast_target_preference(&ieee80211, via_infra_ap),
        );

        if targets.is_empty() && !dest_addr.is_multicast() {
            // Unknown Unicast Flooding: Deliver to all enabled stations
            for station in self.stations.values() {
                targets.push(station.clone());
            }
        }

        // Consider a frame as infra if it is coming from an AP (FromDS=1)
        // OR if it aligns with a hosted AP in key_store.
        let is_infra = ieee80211.is_from_ds() || via_infra_ap;

        let is_m2u_conversion = is_infra
            && (is_m2u_candidate(&dest_addr) || (!dest_addr.is_multicast() && targets.len() > 1));

        for dest in targets {
            if self.enabled(dest.client_id)? {
                let mut target_frame = ieee80211.clone();
                if is_m2u_conversion {
                    let target_mac = netsim_packets::MacAddress::new(dest.addr.into());
                    target_frame.set_destination(&target_mac);
                }

                let Some(frame_to_send) =
                    self.prepare_frame_for_delivery(&target_frame, &ieee80211, is_infra)
                else {
                    continue;
                };

                let msg = utils::create_hwsim_msg_from_frame(
                    &frame_to_send,
                    &dest.hwsim_addr,
                    dest.freq,
                    None,
                )?;
                self.wifi_stats.incr_hwsim_frames_tx();
                self.push_packet(dest.client_id, &msg, out_queue)?;
                self.incr_rx(dest.client_id)?;
            }
        }
        Ok(())
    }

    fn prepare_frame_for_delivery(
        &self,
        frame: &Ieee80211,
        original_frame: &Ieee80211,
        is_infra: bool,
    ) -> Option<Ieee80211> {
        if !is_infra {
            return Some(frame.clone());
        }

        if let Some(encrypted_bytes) = self.key_store.try_encrypt(frame) {
            match Ieee80211::decode(&encrypted_bytes) {
                Ok(decoded) => Some(decoded),
                Err(error) => {
                    tracing::error!(
                        code = crate::err::Code::TxEncryptedFrameDecodeFailed as u32,
                        %error,
                        "Failed to decode encrypted frame"
                    );
                    None
                }
            }
        } else if original_frame.get_bssid().is_some_and(|b| self.key_store.get_gtk(&b).is_some())
            && original_frame.get_destination().is_multicast()
        {
            // Secure network fallback (keys not ready)
            Some(original_frame.clone())
        } else {
            // Open network or fallback
            Some(frame.clone())
        }
    }

    pub fn transmit(
        &mut self,
        frame: &HwsimFrame,
        ieee80211: &Ieee80211,
        out_queue: &mut Vec<(u32, Bytes)>,
    ) -> WifiResult<bool> {
        self.parse_action_frame(ieee80211);
        let source_addr = ieee80211.get_source();
        let source = self.get_station(&source_addr)?.clone();
        let dest_addr = ieee80211.get_destination();
        let via_infra_ap = self.is_hosted_ap_frame(ieee80211);

        let mut targets = self.resolve_targets(
            &dest_addr,
            Self::multicast_target_preference(ieee80211, via_infra_ap),
        );
        let mut flooded = false;
        if targets.is_empty() && !dest_addr.is_multicast() {
            // Flood unknown non-infra unicast (e.g. unlearned virtual P2P interface MAC) to peer radios.
            if !via_infra_ap && dest_addr.bytes != [0; 6] {
                let mut visited = HashSet::new();
                for station in self.stations.values() {
                    if station.client_id != source.client_id
                        && visited.insert((station.client_id, station.hwsim_addr))
                    {
                        targets.push(station.clone());
                    }
                }
                flooded = !targets.is_empty();
            }
            if targets.is_empty() {
                debug!("Dropped packet from {} to {}: no reachable target", source.addr, dest_addr);
                return Ok(false);
            }
        }

        if dest_addr.is_multicast() {
            debug!("Frame multicast {ieee80211}");
            if dest_addr.is_mdns() {
                self.wifi_stats.incr_mdns_count();
            }
        } else {
            debug!("Frame deliver unicast from {} to {}", source.addr, dest_addr);
            self.wifi_stats.incr_wmedium_unicast_frames_tx();
        }

        // Consider a frame as infra if it is coming from an AP (FromDS=1)
        // OR if it aligns with a hosted AP in key_store.
        let is_infra = ieee80211.is_from_ds() || via_infra_ap;

        // RESTRICT: Only run M2U optimizations for infrastructure networks
        let is_m2u_conversion = is_infra
            && (is_m2u_candidate(&dest_addr)
                || (!dest_addr.is_multicast() && !flooded && targets.len() > 1));

        let is_p2p_payload_data = !via_infra_ap && ieee80211.is_payload_bearing_data();
        let src_enabled = self.enabled(source.client_id)?;
        let mut acked = dest_addr.is_multicast() && src_enabled;
        let targets_len = targets.len();
        let now_ms = self.clock.now_millis();

        for dest in targets {
            // Drop unicast packets destined to the sender itself (invalid for hwsim)
            // But ALLOW multicast packets to reach the sender (AP Reflection) if enabled
            if dest.addr == source.addr
                && (!dest_addr.is_multicast() || !self.simulate_ap_reflection)
            {
                continue;
            }
            let dst_enabled = self.enabled(dest.client_id)?;
            if src_enabled && dst_enabled {
                // 1. Apply AP Reflection first on the original broadcast frame
                let reflected_frame =
                    if self.simulate_ap_reflection && ieee80211.is_to_ap() && is_infra {
                        ieee80211
                            .clone()
                            .into_from_ap()
                            .map_err(|e: String| WifiError::Internal(Box::from(e)))?
                            .try_into()
                            .map_err(|e: String| WifiError::Internal(Box::from(e)))?
                    } else {
                        ieee80211.clone()
                    };

                // 2. Create the targeted frame (rewrite MAC if M2U)
                let mut target_frame = reflected_frame.clone();
                if is_m2u_conversion && dest.addr != source_addr {
                    let target_mac = netsim_packets::MacAddress::new(dest.addr.into());
                    target_frame.set_destination(&target_mac);
                }

                // 3. Encryption and Fallback
                let Some(frame_to_send) =
                    self.prepare_frame_for_delivery(&target_frame, &reflected_frame, is_infra)
                else {
                    continue; // Skip on decode failure in transmit
                };

                let msg_result =
                    utils::create_hwsim_msg_with_attrs(frame, &frame_to_send, &dest.hwsim_addr);

                match msg_result {
                    Ok(msg) => {
                        self.wifi_stats.incr_wmedium_frames_tx();
                        self.wifi_stats.incr_hwsim_frames_tx();
                        self.push_packet(dest.client_id, &msg, out_queue)?;
                        self.incr_rx(dest.client_id)?;
                        if (!flooded || targets_len == 1)
                            && ((via_infra_ap && ieee80211.is_to_ap())
                                || self.clients.get(&dest.client_id).is_some_and(|c| {
                                    c.is_reachable_on_freq(frame.attrs.freq, now_ms)
                                }))
                        {
                            acked = true;
                        }

                        if is_p2p_payload_data
                            && !flooded
                            && source.client_id != dest.client_id
                            && !dest_addr.is_multicast()
                        {
                            self.incr_p2p_tx(source.client_id);
                            self.incr_p2p_rx(dest.client_id);
                        }
                    }
                    Err(e) => self.wifi_stats.log_and_incr_err_count(&e),
                }
            }
        }
        Ok(acked)
    }

    pub(crate) fn parse_action_frame(&mut self, ieee80211: &Ieee80211) {
        use netsim_packets::{
            ActionHeader, VendorSpecificPublicActionHeader, category, dpp, management_subtype, nan,
            p2p, public_action,
        };
        use zerocopy::FromBytes;

        if ieee80211.is_mgmt() {
            if ieee80211.stype() == management_subtype::ACTION {
                let payload = ieee80211.get_payload();
                #[allow(clippy::collapsible_if)]
                if let Ok((action_hdr, rest_bytes)) = ActionHeader::ref_from_prefix(&payload) {
                    if action_hdr.category == category::PUBLIC {
                        match action_hdr.action {
                            public_action::FTM_REQUEST => {
                                self.wifi_stats.incr_wifi_api(WifiApi::WifiRttManagerStartRanging);
                            }
                            public_action::FINE_TIMING_MEASUREMENT => {
                                self.wifi_stats
                                    .incr_wifi_api(WifiApi::WifiRttManagerOnRangingResults);
                            }
                            public_action::GAS_INITIAL_REQUEST
                            | public_action::GAS_INITIAL_RESPONSE => {
                                self.wifi_stats
                                    .incr_wifi_api(WifiApi::WifiP2pManagerDiscoverServices);
                            }
                            public_action::VENDOR_SPECIFIC => {
                                if let Ok((vs_hdr, sharing_payload)) =
                                    VendorSpecificPublicActionHeader::ref_from_prefix(rest_bytes)
                                {
                                    match (vs_hdr.oui, vs_hdr.oui_type) {
                                        (nan::OUI, nan::OUI_TYPE) => {
                                            self.parse_nan_action(sharing_payload);
                                        }
                                        (p2p::OUI, p2p::OUI_TYPE) => {
                                            self.parse_p2p_action(sharing_payload);
                                        }
                                        (dpp::OUI, dpp::OUI_TYPE) => {
                                            self.parse_dpp_action(sharing_payload);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            } else {
                let stype = ieee80211.stype();
                if (stype == management_subtype::PROBE_REQUEST
                    || stype == management_subtype::PROBE_RESPONSE)
                    && self.has_p2p_ie(ieee80211)
                {
                    if stype == management_subtype::PROBE_REQUEST {
                        let source_addr = ieee80211.get_source();
                        self.active_p2p_groups.remove(&source_addr);
                    }
                    self.wifi_stats.incr_wifi_api(WifiApi::WifiP2pManagerDiscoverPeers);
                }
                if (stype == management_subtype::BEACON
                    || stype == management_subtype::PROBE_RESPONSE)
                    && self.is_p2p_go(ieee80211)
                    && self.active_p2p_groups.insert(ieee80211.get_source())
                {
                    self.wifi_stats.incr_wifi_api(WifiApi::WifiP2pManagerCreateGroup);
                }
            }
        }
    }

    pub(super) fn classify_tx_activity(&self, ieee80211: &Ieee80211) -> Option<TxActivity> {
        use netsim_packets::{category, management_subtype};

        if self.key_store.has_bssid(&ieee80211.get_addr1()) {
            return if ieee80211.is_to_ap() {
                Some(TxActivity::HostedAp)
            } else if ieee80211.is_mgmt() && ieee80211.stype() == management_subtype::PROBE_REQUEST
            {
                Some(TxActivity::ScanProbe)
            } else {
                None
            };
        }
        if !ieee80211.is_mgmt() {
            return Some(TxActivity::Other);
        }
        match ieee80211.stype() {
            management_subtype::PROBE_REQUEST => {
                match (ieee80211.get_destination().is_multicast(), self.has_p2p_ie(ieee80211)) {
                    (true, true) => Some(TxActivity::P2pSearchProbe {
                        listen_freq: self.p2p_listen_freq(ieee80211),
                    }),
                    (false, true) => Some(TxActivity::P2pAction),
                    (_, false) => Some(TxActivity::ScanProbe),
                }
            }
            management_subtype::PROBE_RESPONSE
                if self.has_p2p_ie(ieee80211) && !self.is_p2p_go(ieee80211) =>
            {
                Some(TxActivity::P2pListenProbeResp)
            }
            management_subtype::ACTION
                if !ieee80211.needs_decryption()
                    && ieee80211.get_payload().first() == Some(&category::PUBLIC) =>
            {
                Some(TxActivity::P2pAction)
            }
            _ => Some(TxActivity::Other),
        }
    }

    fn p2p_listen_freq(&self, ieee80211: &Ieee80211) -> Option<u32> {
        p2p_attrs(&ieee80211.get_payload()).find_map(|(attr_id, attr_val)| {
            if attr_id == P2P_ATTR_LISTEN_CHANNEL
                && let &[_, _, _, _, ch @ 1..=13, ..] = attr_val
            {
                Some(2407 + 5 * u32::from(ch))
            } else {
                None
            }
        })
    }

    pub(crate) fn has_p2p_ie(&self, ieee80211: &Ieee80211) -> bool {
        use netsim_packets::management_subtype;

        let payload = ieee80211.get_payload();
        let offset = match ieee80211.stype() {
            management_subtype::PROBE_REQUEST => 0,
            management_subtype::PROBE_RESPONSE => MGMT_FIXED_PARAMS_LEN,
            _ => return false,
        };

        let Some(ies) = payload.get(offset..) else {
            return false;
        };

        p2p_ie_bodies(ies).next().is_some()
    }

    fn is_p2p_go(&self, ieee80211: &Ieee80211) -> bool {
        use netsim_packets::management_subtype;

        let payload = ieee80211.get_payload();
        let offset = match ieee80211.stype() {
            management_subtype::BEACON | management_subtype::PROBE_RESPONSE => {
                MGMT_FIXED_PARAMS_LEN
            }
            _ => return false,
        };

        let Some(ies) = payload.get(offset..) else {
            return false;
        };

        p2p_attrs(ies).any(|(attr_id, attr_val)| {
            attr_id == P2P_ATTR_CAPABILITY
                && attr_val
                    .get(1)
                    .is_some_and(|&group_cap| group_cap & P2P_GROUP_CAP_GROUP_OWNER != 0)
        })
    }

    fn parse_nan_action(&mut self, sharing_payload: &[u8]) {
        use netsim_packets::{NanAttributeIterator, NanNdpHeader, NanSdaHeader, nan};
        use zerocopy::FromBytes;

        for attr in NanAttributeIterator::new(sharing_payload) {
            match attr.id {
                nan::attr::SDA => {
                    if let Ok((sda_hdr, _)) = NanSdaHeader::ref_from_prefix(attr.val) {
                        let service_type = sda_hdr.control & 0x03;
                        match service_type {
                            nan::service_type::PUBLISH => {
                                let publish_type = (sda_hdr.control >> 2) & 0x01;
                                if publish_type == 0 {
                                    self.wifi_stats
                                        .incr_wifi_api(WifiApi::WifiAwareSessionPublishUnsolicited);
                                } else {
                                    self.wifi_stats
                                        .incr_wifi_api(WifiApi::WifiAwareSessionPublishSolicited);
                                }
                            }
                            nan::service_type::SUBSCRIBE => {
                                let subscribe_type = (sda_hdr.control >> 2) & 0x01;
                                if subscribe_type == 1 {
                                    self.wifi_stats
                                        .incr_wifi_api(WifiApi::WifiAwareSessionSubscribeActive);
                                } else {
                                    self.wifi_stats
                                        .incr_wifi_api(WifiApi::WifiAwareSessionSubscribePassive);
                                }
                            }
                            nan::service_type::FOLLOW_UP => {
                                self.wifi_stats
                                    .incr_wifi_api(WifiApi::WifiAwareDiscoverySessionSendMessage);
                            }
                            _ => {}
                        }
                    }
                }
                nan::attr::NDP => {
                    if let Ok((ndp_hdr, _)) = NanNdpHeader::ref_from_prefix(attr.val) {
                        let ndp_type = ndp_hdr.type_and_status & 0x0F;
                        match ndp_type {
                            nan::ndp_type::REQUEST => {
                                self.wifi_stats.incr_wifi_api(WifiApi::WifiAwareNdpRequest);
                            }
                            nan::ndp_type::RESPONSE => {
                                self.wifi_stats.incr_wifi_api(WifiApi::WifiAwareNdpResponse);
                            }
                            nan::ndp_type::CONFIRM => {
                                self.wifi_stats.incr_wifi_api(WifiApi::WifiAwareNdpConfirm);
                            }
                            nan::ndp_type::TERMINATE => {
                                self.wifi_stats.incr_wifi_api(WifiApi::WifiAwareNdpTerminate);
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn parse_p2p_action(&mut self, sharing_payload: &[u8]) {
        use netsim_packets::p2p;

        if let Some(
            &(p2p::action_type::GO_NEG_REQ
            | p2p::action_type::GO_NEG_RESP
            | p2p::action_type::GO_NEG_CONF
            | p2p::action_type::INVITATION_REQ
            | p2p::action_type::INVITATION_RESP
            | p2p::action_type::PROV_DISC_REQ
            | p2p::action_type::PROV_DISC_RESP),
        ) = sharing_payload.first()
        {
            self.wifi_stats.incr_wifi_api(WifiApi::WifiP2pManagerConnect);
        }
    }

    fn parse_dpp_action(&mut self, sharing_payload: &[u8]) {
        use netsim_packets::dpp;

        if let Some(&dpp_subtype) = sharing_payload.first() {
            match dpp_subtype {
                dpp::action_type::AUTH_REQ => {
                    self.wifi_stats.incr_wifi_api(WifiApi::WifiEasyConnectAuthRequest);
                }
                dpp::action_type::AUTH_RESP => {
                    self.wifi_stats.incr_wifi_api(WifiApi::WifiEasyConnectAuthResponse);
                }
                dpp::action_type::AUTH_CONF => {
                    self.wifi_stats.incr_wifi_api(WifiApi::WifiEasyConnectAuthConfirm);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc};

    use ap_actor::SharedKeyStore;
    use netsim_packets::{
        DataSubType, FrameControl, FrameType, HwsimFrame, HwsimMsg, Ieee80211, Ieee80211ToAp,
        MacAddr, MacAddress, MacHeader3Addr, SequenceControl, category, management_subtype, nan,
        p2p, public_action, tags,
    };
    use zerocopy::IntoBytes;

    use super::{
        MAC_MDNS_IPV4, MAC_MDNS_IPV6, MGMT_FIXED_PARAMS_LEN, P2P_ATTR_CAPABILITY,
        P2P_ATTR_LISTEN_CHANNEL, P2P_GROUP_CAP_GROUP_OWNER,
    };
    use crate::{
        DebugArgs,
        medium::{
            core::Medium,
            types::{MulticastTargetPreference, Station, TxActivity},
            utils::create_hwsim_msg_from_frame,
        },
        stats::{Clock, SystemClock, WifiStats},
    };

    const FREQ_2412: u32 = 2412;
    const FREQ_2437: u32 = 2437;
    const FREQ_2462: u32 = 2462;
    const CH_1: u8 = 1;
    const CH_6: u8 = 6;
    const CH_11: u8 = 11;
    const FC_SUBTYPE_SHIFT: u16 = 4;
    const FC_TO_DS_BIT: u16 = 0x0100;
    const FC_FROM_DS_BIT: u16 = 0x0200;
    const FC_PROTECTED_BIT: u16 = 0x4000;
    const TX_TEST_CLOCK_BASE_MS: u64 = 1_000;
    const SRC_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x01, 0x00];
    const PEER_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x02, 0x00];
    const HOSTED_BSSID: [u8; 6] = [0x00, 0x13, 0x10, 0x85, 0xfe, 0x01];
    const BROADCAST_MAC: [u8; 6] = [0xff; 6];
    const INVALID_CH_LOW: u8 = 0;
    const INVALID_CH_HIGH: u8 = 14;
    const LISTEN_CH_ATTR_LEN: u8 = 5;
    const LISTEN_CH_COUNTRY: [u8; 3] = [b'X', b'X', 0x04];
    const LISTEN_CH_REG_CLASS: u8 = 81;
    const P2P_CAP_ATTR_LEN: u8 = 2;
    const NO_GROUP_CAP: u8 = 0x00;
    const TRUNCATED_CAP_LEN: u8 = 10;
    const NON_WFA_VENDOR_IE: [u8; 7] = [tags::VENDOR_SPECIFIC, 5, 0x00, 0x50, 0xF2, 0x01, 0x00];

    fn test_medium() -> Medium {
        let key_store = Arc::new(SharedKeyStore::new());
        let clock = Arc::new(SystemClock);
        let wifi_stats = WifiStats::new(Arc::clone(&clock) as Arc<dyn Clock>);
        let debug = Arc::new(DebugArgs::default());
        Medium::new(key_store, wifi_stats, clock, debug)
    }

    fn mgmt_frame_with_addrs(
        subtype: u8,
        fc_flags: u16,
        addr1: [u8; 6],
        addr3: [u8; 6],
        body: &[u8],
    ) -> Ieee80211 {
        let fc = (u16::from(subtype) << FC_SUBTYPE_SHIFT) | fc_flags;
        let header = MacHeader3Addr {
            frame_control: FrameControl::new(fc),
            duration_id: zerocopy::U16::new(0),
            addr1: MacAddr::new(addr1),
            addr2: MacAddr::new(SRC_MAC),
            addr3: MacAddr::new(addr3),
            sequence_control: SequenceControl::new(0),
        };
        let raw = [header.as_bytes(), body].concat();
        Ieee80211::decode(&raw).unwrap()
    }

    fn mgmt_frame(subtype: u8, body: &[u8]) -> Ieee80211 {
        mgmt_frame_with_addrs(subtype, 0, BROADCAST_MAC, SRC_MAC, body)
    }

    fn mgmt_frame_to(subtype: u8, fc_flags: u16, dst: [u8; 6], body: &[u8]) -> Ieee80211 {
        mgmt_frame_with_addrs(subtype, fc_flags, dst, dst, body)
    }

    fn probe_resp_with_p2p(group_cap: u8) -> Ieee80211 {
        let fixed = [0u8; MGMT_FIXED_PARAMS_LEN];
        let ie = p2p_ie(&p2p_cap_attr(group_cap));
        mgmt_frame_to(management_subtype::PROBE_RESPONSE, 0, PEER_MAC, &[&fixed[..], &ie].concat())
    }

    fn mgmt_frame_with_fixed_params(subtype: u8, ies: &[u8]) -> Ieee80211 {
        // 0xFF at byte 1 exceeds the remaining payload length so an offset-0 IeIterator stops.
        let mut fixed_params = [0u8; MGMT_FIXED_PARAMS_LEN];
        fixed_params[1] = 0xFF;
        mgmt_frame(subtype, &[fixed_params.as_slice(), ies].concat())
    }

    fn public_action_hwsim_frame(
        fc_flags: u16,
        addr1: MacAddress,
        addr3: MacAddress,
        src: MacAddress,
        freq: u32,
    ) -> HwsimFrame {
        use netsim_packets::{category, public_action};

        let fc = (u16::from(management_subtype::ACTION) << FC_SUBTYPE_SHIFT) | fc_flags;
        let header = MacHeader3Addr {
            frame_control: FrameControl::new(fc),
            duration_id: zerocopy::U16::new(0),
            addr1: MacAddr::new(addr1.bytes),
            addr2: MacAddr::new(src.bytes),
            addr3: MacAddr::new(addr3.bytes),
            sequence_control: SequenceControl::new(0),
        };
        let mut raw = header.as_bytes().to_vec();
        raw.extend_from_slice(&[category::PUBLIC, public_action::VENDOR_SPECIFIC]);
        let ieee80211 = Ieee80211::decode(&raw).unwrap();
        let msg = create_hwsim_msg_from_frame(&ieee80211, &addr1, freq, Some(&src)).unwrap();
        HwsimFrame::parse(&msg).unwrap()
    }

    fn setup_medium_with_p2p_action(hosted_bssid: Option<MacAddress>) -> Medium {
        let mut medium = test_medium();
        medium.add(1);
        if let Some(bssid) = hosted_bssid {
            medium.key_store.add_bssid(bssid);
        }
        let client = medium.clients.get_mut(&1).unwrap();
        let src = MacAddress::new(SRC_MAC);
        client.record_tx(src, TxActivity::Other, FREQ_2412, TX_TEST_CLOCK_BASE_MS);
        client.record_tx(src, TxActivity::P2pAction, FREQ_2462, TX_TEST_CLOCK_BASE_MS);
        medium
    }

    fn wfa_ie(oui_type: u8, attrs: &[u8]) -> Vec<u8> {
        let len = u8::try_from(4 + attrs.len()).expect("WFA IE test payload fits in u8");
        let mut ie = vec![tags::VENDOR_SPECIFIC, len];
        ie.extend_from_slice(&p2p::OUI);
        ie.push(oui_type);
        ie.extend_from_slice(attrs);
        ie
    }

    fn p2p_ie(attrs: &[u8]) -> Vec<u8> {
        wfa_ie(p2p::OUI_TYPE, attrs)
    }

    fn p2p_cap_attr(group_cap: u8) -> [u8; 5] {
        [P2P_ATTR_CAPABILITY, P2P_CAP_ATTR_LEN, 0, 0x00, group_cap]
    }

    fn p2p_go_ie() -> Vec<u8> {
        p2p_ie(&p2p_cap_attr(P2P_GROUP_CAP_GROUP_OWNER))
    }

    fn fixed_params_with_embedded_go_ie() -> Vec<u8> {
        let mut buf = p2p_go_ie();
        buf.resize(MGMT_FIXED_PARAMS_LEN, 0x00);
        buf
    }

    fn listen_ch_attr(ch: u8) -> [u8; 8] {
        let [c0, c1, c2] = LISTEN_CH_COUNTRY;
        [P2P_ATTR_LISTEN_CHANNEL, LISTEN_CH_ATTR_LEN, 0, c0, c1, c2, LISTEN_CH_REG_CLASS, ch]
    }

    #[test]
    fn test_resolve_targets_multicast_dedup_by_client_and_radio() {
        let mut medium = test_medium();
        let shared_hwsim = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let sta_client1_wlan0 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let sta_client1_p2p = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x01]);
        let sta_client2_wlan0 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x02, 0x00]);
        let broadcast = MacAddress::new([0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);

        medium.add(1);
        medium.stations.insert(sta_client1_wlan0, Station::new(1, sta_client1_wlan0, shared_hwsim));
        medium.stations.insert(sta_client1_p2p, Station::new(1, sta_client1_p2p, shared_hwsim));

        let single_client_targets =
            medium.resolve_targets(&broadcast, MulticastTargetPreference::Any);
        assert_eq!(single_client_targets.len(), 1);
        assert_eq!(single_client_targets[0].client_id, 1);

        medium.add(2);
        medium.stations.insert(sta_client2_wlan0, Station::new(2, sta_client2_wlan0, shared_hwsim));

        let multi_client_targets =
            medium.resolve_targets(&broadcast, MulticastTargetPreference::Any);
        let target_clients: HashSet<u32> =
            multi_client_targets.iter().map(|s| s.client_id).collect();
        assert_eq!(multi_client_targets.len(), 2);
        assert_eq!(target_clients, HashSet::from([1, 2]));
    }

    #[test]
    fn test_transmit_unknown_unicast_flood_dedup_by_client_and_radio() {
        let mut medium = test_medium();
        let shared_hwsim = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let sta_client1 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let sta_client2_wlan0 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x02, 0x00]);
        let sta_client2_p2p = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x02, 0x01]);
        let sta_client3 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x03, 0x00]);

        medium.add(1);
        medium.stations.insert(sta_client1, Station::new(1, sta_client1, shared_hwsim));

        medium.add(2);
        medium.stations.insert(sta_client2_wlan0, Station::new(2, sta_client2_wlan0, shared_hwsim));
        medium.stations.insert(sta_client2_p2p, Station::new(2, sta_client2_p2p, shared_hwsim));

        medium.add(3);
        medium.stations.insert(sta_client3, Station::new(3, sta_client3, shared_hwsim));

        let unlearned_dest = MacAddress::new([0x02, 0x15, 0xb2, 0x99, 0x99, 0x99]);
        let ibss_fc = (FrameType::Data as u16) << 2 | u16::from(u8::from(DataSubType::Data)) << 4;
        let header = MacHeader3Addr {
            frame_control: FrameControl::new(ibss_fc),
            duration_id: zerocopy::U16::new(0),
            addr1: MacAddr::new(unlearned_dest.bytes),
            addr2: MacAddr::new(sta_client1.bytes),
            addr3: MacAddr::new(sta_client1.bytes),
            sequence_control: SequenceControl::new(0),
        };
        let ieee80211 = Ieee80211::decode(header.as_bytes()).unwrap();
        let msg = create_hwsim_msg_from_frame(
            &ieee80211,
            &unlearned_dest,
            FREQ_2412,
            Some(&shared_hwsim),
        )
        .unwrap();
        let frame = HwsimFrame::parse(&msg).unwrap();

        let mut out_queue = Vec::new();
        let acked = medium.transmit(&frame, &ieee80211, &mut out_queue).unwrap();
        assert!(!acked);
        let dest_clients: HashSet<u32> = out_queue.iter().map(|(c, _)| *c).collect();
        assert_eq!(out_queue.len(), 2);
        assert_eq!(dest_clients, HashSet::from([2, 3]));
    }

    #[test]
    fn test_process_ieee8023_response_unknown_station_logs_at_debug() {
        let (_, mut medium, frame) = crate::test_support::unknown_station_test_fixture();
        let mut out_queue = Vec::new();
        let (res, warn_count, debug_count) =
            crate::test_support::count_unknown_station_drop_logs(|| {
                medium.process_ieee8023_response(&frame, &mut out_queue)
            });

        assert!(res.is_ok());
        assert_eq!(warn_count, 0, "unknown station unicast drop should not log warn");
        assert_eq!(debug_count, 1, "unknown station unicast drop should log debug");
    }

    #[test]
    fn test_p2p_listen_freq_skips_non_p2p_ies_and_prior_attrs() {
        let medium = test_medium();
        let nan_ie = wfa_ie(nan::OUI_TYPE, &listen_ch_attr(CH_11));
        assert_eq!(
            medium.p2p_listen_freq(&mgmt_frame(management_subtype::PROBE_REQUEST, &nan_ie)),
            None
        );

        let mut body = NON_WFA_VENDOR_IE.to_vec();
        body.extend_from_slice(&nan_ie);
        let mut attrs = p2p_cap_attr(NO_GROUP_CAP).to_vec();
        attrs.extend_from_slice(&listen_ch_attr(CH_11));
        body.extend(p2p_ie(&attrs));

        let frame = mgmt_frame(management_subtype::PROBE_REQUEST, &body);
        assert_eq!(medium.p2p_listen_freq(&frame), Some(FREQ_2462));
    }

    #[test]
    fn test_p2p_listen_freq_handles_malformed_tlv_and_invalid_channel() {
        let medium = test_medium();
        for ch in [INVALID_CH_LOW, INVALID_CH_HIGH] {
            let frame = mgmt_frame(management_subtype::PROBE_REQUEST, &p2p_ie(&listen_ch_attr(ch)));
            assert_eq!(medium.p2p_listen_freq(&frame), None);
        }

        // Truncated TLV in first P2P IE should not block valid Listen Channel in second P2P IE.
        let mut multi_body = p2p_ie(&[P2P_ATTR_CAPABILITY, TRUNCATED_CAP_LEN, 0, 0x00]);
        multi_body.extend(p2p_ie(&listen_ch_attr(CH_1)));
        let multi_ie = mgmt_frame(management_subtype::PROBE_REQUEST, &multi_body);
        assert_eq!(medium.p2p_listen_freq(&multi_ie), Some(FREQ_2412));
    }

    #[test]
    fn test_is_p2p_go_honors_fixed_params_offset() {
        let medium = test_medium();
        let go_ie = p2p_go_ie();
        assert!(
            medium.is_p2p_go(&mgmt_frame_with_fixed_params(management_subtype::BEACON, &go_ie))
        );
        assert!(
            medium.is_p2p_go(&mgmt_frame_with_fixed_params(
                management_subtype::PROBE_RESPONSE,
                &go_ie
            ))
        );

        let fixed_params_with_p2p = fixed_params_with_embedded_go_ie();
        assert!(!medium.is_p2p_go(&mgmt_frame(management_subtype::BEACON, &fixed_params_with_p2p)));
        assert!(
            !medium
                .is_p2p_go(&mgmt_frame(management_subtype::PROBE_RESPONSE, &fixed_params_with_p2p))
        );
        assert!(!medium.is_p2p_go(&mgmt_frame(
            management_subtype::BEACON,
            &fixed_params_with_p2p[..MGMT_FIXED_PARAMS_LEN - 1]
        )));
    }

    #[test]
    fn test_is_p2p_go_requires_go_cap_bit_and_beacon_or_probe_resp() {
        let medium = test_medium();
        let non_go_ie = p2p_ie(&p2p_cap_attr(NO_GROUP_CAP));
        assert!(
            !medium
                .is_p2p_go(&mgmt_frame_with_fixed_params(management_subtype::BEACON, &non_go_ie))
        );
        assert!(!medium.is_p2p_go(&mgmt_frame_with_fixed_params(
            management_subtype::PROBE_RESPONSE,
            &non_go_ie
        )));

        let go_ie = p2p_go_ie();
        assert!(!medium.is_p2p_go(&mgmt_frame(management_subtype::PROBE_REQUEST, &go_ie)));
    }

    #[test]
    fn test_has_p2p_ie_respects_subtype_offset_and_empty_body() {
        let medium = test_medium();
        let go_ie = p2p_go_ie();
        assert!(
            medium.has_p2p_ie(&mgmt_frame_with_fixed_params(
                management_subtype::PROBE_RESPONSE,
                &go_ie
            ))
        );

        let fixed_params_with_p2p = fixed_params_with_embedded_go_ie();
        assert!(
            !medium.has_p2p_ie(&mgmt_frame(
                management_subtype::PROBE_RESPONSE,
                &fixed_params_with_p2p
            ))
        );
        assert!(!medium.has_p2p_ie(&mgmt_frame(
            management_subtype::PROBE_RESPONSE,
            &fixed_params_with_p2p[..MGMT_FIXED_PARAMS_LEN - 1]
        )));

        let nan_ie = wfa_ie(nan::OUI_TYPE, &[]);
        assert!(!medium.has_p2p_ie(&mgmt_frame(management_subtype::PROBE_REQUEST, &nan_ie)));

        let empty_p2p_ie = p2p_ie(&[]);
        assert!(medium.has_p2p_ie(&mgmt_frame(management_subtype::PROBE_REQUEST, &empty_p2p_ie)));
        assert!(
            !medium.has_p2p_ie(&mgmt_frame_with_fixed_params(
                management_subtype::BEACON,
                &empty_p2p_ie
            ))
        );
    }

    #[test]
    fn test_classify_tx_activity_branches() {
        let medium = test_medium();
        let listen_p2p_ie = p2p_ie(&listen_ch_attr(CH_6));
        let ssid_ie = [tags::SSID, 4, b't', b'e', b's', b't'];
        let fixed = [0u8; MGMT_FIXED_PARAMS_LEN];

        let data_frame: Ieee80211 = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: u8::from(DataSubType::Nodata),
            destination: MacAddress::new(PEER_MAC),
            source: MacAddress::new(SRC_MAC),
            bssid: MacAddress::new(PEER_MAC),
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: None,
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![],
        }
        .try_into()
        .unwrap();

        let cases = [
            ("data_frame", data_frame, TxActivity::Other),
            (
                "mcast_probe_req_p2p",
                mgmt_frame_to(management_subtype::PROBE_REQUEST, 0, BROADCAST_MAC, &listen_p2p_ie),
                TxActivity::P2pSearchProbe { listen_freq: Some(FREQ_2437) },
            ),
            (
                "mcast_probe_req_scan",
                mgmt_frame_to(management_subtype::PROBE_REQUEST, 0, BROADCAST_MAC, &ssid_ie),
                TxActivity::ScanProbe,
            ),
            (
                "unicast_probe_req_p2p",
                mgmt_frame_to(management_subtype::PROBE_REQUEST, 0, PEER_MAC, &listen_p2p_ie),
                TxActivity::P2pAction,
            ),
            (
                "unicast_probe_req_non_p2p",
                mgmt_frame_to(management_subtype::PROBE_REQUEST, 0, PEER_MAC, &ssid_ie),
                TxActivity::ScanProbe,
            ),
            (
                "probe_resp_non_go_p2p",
                probe_resp_with_p2p(NO_GROUP_CAP),
                TxActivity::P2pListenProbeResp,
            ),
            (
                "probe_resp_go_p2p",
                probe_resp_with_p2p(P2P_GROUP_CAP_GROUP_OWNER),
                TxActivity::Other,
            ),
            (
                "probe_resp_non_p2p",
                mgmt_frame_to(
                    management_subtype::PROBE_RESPONSE,
                    0,
                    PEER_MAC,
                    &[&fixed[..], &ssid_ie].concat(),
                ),
                TxActivity::Other,
            ),
            (
                "public_action_plaintext",
                mgmt_frame_to(
                    management_subtype::ACTION,
                    0,
                    PEER_MAC,
                    &[category::PUBLIC, public_action::VENDOR_SPECIFIC],
                ),
                TxActivity::P2pAction,
            ),
            (
                "public_action_protected",
                mgmt_frame_to(
                    management_subtype::ACTION,
                    FC_PROTECTED_BIT,
                    PEER_MAC,
                    &[category::PUBLIC, public_action::VENDOR_SPECIFIC],
                ),
                TxActivity::Other,
            ),
            (
                "non_public_action",
                mgmt_frame_to(management_subtype::ACTION, 0, PEER_MAC, &[category::BLOCK_ACK, 0]),
                TxActivity::Other,
            ),
            (
                "beacon",
                mgmt_frame_to(management_subtype::BEACON, 0, BROADCAST_MAC, &[]),
                TxActivity::Other,
            ),
        ];

        for (label, frame, expected) in cases {
            assert_eq!(medium.classify_tx_activity(&frame), Some(expected), "{label}");
        }
    }

    #[test]
    fn test_classify_tx_activity_hosted_ap_branches() {
        let medium = test_medium();
        medium.key_store.add_bssid(MacAddress::new(HOSTED_BSSID));
        let listen_p2p_ie = p2p_ie(&listen_ch_attr(CH_6));

        let tods_data: Ieee80211 = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: u8::from(DataSubType::QosData),
            destination: MacAddress::new(PEER_MAC),
            source: MacAddress::new(SRC_MAC),
            bssid: MacAddress::new(HOSTED_BSSID),
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: Some([0, 0]),
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![],
        }
        .try_into()
        .unwrap();

        let cases = [
            ("tods_data_to_hosted_ap", tods_data, Some(TxActivity::HostedAp)),
            (
                "nontods_assoc_req_addr1_hosted_bssid",
                mgmt_frame_with_addrs(
                    management_subtype::ASSOCIATION_REQUEST,
                    0,
                    HOSTED_BSSID,
                    HOSTED_BSSID,
                    &[],
                ),
                None,
            ),
            (
                "nontods_deauth_addr1_hosted_bssid",
                mgmt_frame_with_addrs(
                    management_subtype::DEAUTHENTICATION,
                    0,
                    HOSTED_BSSID,
                    HOSTED_BSSID,
                    &[],
                ),
                None,
            ),
            (
                "nontods_public_action_addr1_hosted_bssid",
                mgmt_frame_with_addrs(
                    management_subtype::ACTION,
                    0,
                    HOSTED_BSSID,
                    HOSTED_BSSID,
                    &[category::PUBLIC, public_action::FTM_REQUEST],
                ),
                None,
            ),
            (
                "directed_probe_req_addr1_hosted_bssid",
                mgmt_frame_with_addrs(
                    management_subtype::PROBE_REQUEST,
                    0,
                    HOSTED_BSSID,
                    HOSTED_BSSID,
                    &[],
                ),
                Some(TxActivity::ScanProbe),
            ),
            (
                "tods_public_action_to_hosted_ap",
                mgmt_frame_with_addrs(
                    management_subtype::ACTION,
                    FC_TO_DS_BIT,
                    HOSTED_BSSID,
                    PEER_MAC,
                    &[category::PUBLIC, public_action::VENDOR_SPECIFIC],
                ),
                Some(TxActivity::HostedAp),
            ),
            (
                "broadcast_probe_req_with_hosted_bssid_addr3",
                mgmt_frame_with_addrs(
                    management_subtype::PROBE_REQUEST,
                    0,
                    BROADCAST_MAC,
                    HOSTED_BSSID,
                    &listen_p2p_ie,
                ),
                Some(TxActivity::P2pSearchProbe { listen_freq: Some(FREQ_2437) }),
            ),
            (
                "intrabss_public_action_with_hosted_bssid_addr3",
                mgmt_frame_with_addrs(
                    management_subtype::ACTION,
                    0,
                    PEER_MAC,
                    HOSTED_BSSID,
                    &[category::PUBLIC, public_action::VENDOR_SPECIFIC],
                ),
                Some(TxActivity::P2pAction),
            ),
        ];

        for (label, frame, expected) in cases {
            assert_eq!(medium.classify_tx_activity(&frame), expected, "{label}");
        }
    }

    #[test]
    fn test_ack_frame_hosted_ap_tods_nack_preserves_p2p_action() {
        let src = MacAddress::new(SRC_MAC);
        let hosted_bssid = MacAddress::new(HOSTED_BSSID);
        let peer_dst = MacAddress::new(PEER_MAC);
        let mut medium = setup_medium_with_p2p_action(Some(hosted_bssid));

        let frame = public_action_hwsim_frame(FC_TO_DS_BIT, hosted_bssid, peer_dst, src, FREQ_2412);
        let mut out_queue = Vec::new();
        medium.ack_frame(1, &frame, false, &mut out_queue).unwrap();

        assert!(medium.clients[&1].is_reachable_on_freq(Some(FREQ_2462), TX_TEST_CLOCK_BASE_MS));
        assert!(!medium.clients[&1].is_reachable_on_freq(Some(FREQ_2412), TX_TEST_CLOCK_BASE_MS));
    }

    #[test]
    fn test_ack_frame_nack_without_freq_preserves_p2p_action() {
        let src = MacAddress::new(SRC_MAC);
        let peer_dst = MacAddress::new(PEER_MAC);
        let mut medium = setup_medium_with_p2p_action(None);

        let mut frame = public_action_hwsim_frame(0, peer_dst, peer_dst, src, FREQ_2412);
        frame.attrs.freq = None;
        let mut out_queue = Vec::new();
        medium.ack_frame(1, &frame, false, &mut out_queue).unwrap();

        assert!(medium.clients[&1].is_reachable_on_freq(Some(FREQ_2462), TX_TEST_CLOCK_BASE_MS));
        assert!(!medium.clients[&1].is_reachable_on_freq(Some(FREQ_2412), TX_TEST_CLOCK_BASE_MS));
    }

    fn setup_medium_with_same_freq_vifs(
        first_mac: MacAddress,
        first_activity: TxActivity,
        second_mac: MacAddress,
        second_activity: TxActivity,
    ) -> Medium {
        let mut medium = test_medium();
        medium.key_store.add_bssid(MacAddress::new(HOSTED_BSSID));
        medium.add(1);

        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x00]);
        let mut sta_first = Station::new(1, first_mac, hwsim_addr);
        sta_first.update_freq(FREQ_2437);
        let mut sta_second = Station::new(1, second_mac, hwsim_addr);
        sta_second.update_freq(FREQ_2437);
        medium.stations.insert(first_mac, sta_first);
        medium.stations.insert(second_mac, sta_second);

        let client = medium.clients.get_mut(&1).unwrap();
        client.record_tx(first_mac, first_activity, FREQ_2437, TX_TEST_CLOCK_BASE_MS);
        client.record_tx(second_mac, second_activity, FREQ_2437, TX_TEST_CLOCK_BASE_MS + 10);
        medium
    }

    #[test]
    fn test_route_infra_packet_mdns_prefers_hosted_ap_over_newer_same_freq_vif() {
        let p2p_mac = MacAddress::new([0x02, 0x10, 0x00, 0x00, 0x01, 0x01]);
        let wlan0_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x10]);
        let mut medium = setup_medium_with_same_freq_vifs(
            wlan0_mac,
            TxActivity::HostedAp,
            p2p_mac,
            TxActivity::Other,
        );

        let fc = ((FrameType::Data as u16) << 2) | FC_FROM_DS_BIT;
        let header = MacHeader3Addr::new(
            FrameControl::new(fc),
            0,
            MacAddr::new(MAC_MDNS_IPV4),
            MacAddr::new(HOSTED_BSSID),
            MacAddr::new(PEER_MAC),
            SequenceControl::new(0),
        );
        let ieee80211 = Ieee80211::decode(header.as_bytes()).unwrap();
        let mut out_queue = Vec::new();
        medium.route_infra_packet(ieee80211, &mut out_queue).unwrap();

        assert_eq!(out_queue.len(), 1);
        assert_eq!(out_queue[0].0, 1);
        let msg = HwsimMsg::decode_full(&out_queue[0].1).unwrap();
        let emitted = HwsimFrame::parse(&msg).unwrap();
        assert_eq!(emitted.ieee80211.get_destination(), wlan0_mac);
    }

    fn transmit_from_peer_and_expect_client1_dst(
        medium: &mut Medium,
        ieee80211: &Ieee80211,
        rx_hwsim_addr: [u8; 6],
    ) -> MacAddress {
        let peer_mac = MacAddress::new(PEER_MAC);
        let peer_hwsim = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x02, 0x00]);
        medium.add(2);
        let mut peer_sta = Station::new(2, peer_mac, peer_hwsim);
        peer_sta.update_freq(FREQ_2437);
        medium.stations.insert(peer_mac, peer_sta);

        let hwsim_msg = create_hwsim_msg_from_frame(
            ieee80211,
            &MacAddress::new(rx_hwsim_addr),
            FREQ_2437,
            Some(&peer_hwsim),
        )
        .unwrap();
        let frame = HwsimFrame::parse(&hwsim_msg).unwrap();

        let mut out_queue = Vec::new();
        medium.transmit(&frame, ieee80211, &mut out_queue).unwrap();

        let client1_frames: Vec<_> = out_queue.iter().filter(|(cid, _)| *cid == 1).collect();
        assert_eq!(client1_frames.len(), 1);
        let msg = HwsimMsg::decode_full(&client1_frames[0].1).unwrap();
        HwsimFrame::parse(&msg).unwrap().ieee80211.get_destination()
    }

    #[test]
    fn test_transmit_hosted_ap_mdns_prefers_hosted_ap_over_newer_same_freq_vif() {
        let p2p_mac = MacAddress::new([0x02, 0x10, 0x00, 0x00, 0x01, 0x01]);
        let wlan0_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x10]);
        let mut medium = setup_medium_with_same_freq_vifs(
            wlan0_mac,
            TxActivity::HostedAp,
            p2p_mac,
            TxActivity::Other,
        );

        let tods_mdns: Ieee80211 = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: u8::from(DataSubType::Data),
            destination: MacAddress::new(MAC_MDNS_IPV6),
            source: MacAddress::new(PEER_MAC),
            bssid: MacAddress::new(HOSTED_BSSID),
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: None,
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![],
        }
        .try_into()
        .unwrap();

        let dst = transmit_from_peer_and_expect_client1_dst(&mut medium, &tods_mdns, HOSTED_BSSID);
        assert_eq!(dst, wlan0_mac);
    }

    #[test]
    fn test_transmit_non_hosted_from_ds_mdns_prefers_non_hosted_vif_over_newer_wlan0() {
        const NON_HOSTED_BSSID: [u8; 6] = [0x02, 0x99, 0x88, 0x77, 0x66, 0x55];

        let wlan0_mac = MacAddress::new([0x02, 0x10, 0x00, 0x00, 0x01, 0x01]);
        let p2p_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x10]);
        let mut medium = setup_medium_with_same_freq_vifs(
            p2p_mac,
            TxActivity::Other,
            wlan0_mac,
            TxActivity::HostedAp,
        );

        let fc = ((FrameType::Data as u16) << 2) | FC_FROM_DS_BIT;
        let header = MacHeader3Addr::new(
            FrameControl::new(fc),
            0,
            MacAddr::new(MAC_MDNS_IPV4),
            MacAddr::new(NON_HOSTED_BSSID),
            MacAddr::new(PEER_MAC),
            SequenceControl::new(0),
        );
        let fromds_mdns = Ieee80211::decode(header.as_bytes()).unwrap();

        let dst =
            transmit_from_peer_and_expect_client1_dst(&mut medium, &fromds_mdns, NON_HOSTED_BSSID);
        assert_eq!(dst, p2p_mac);
    }
}
