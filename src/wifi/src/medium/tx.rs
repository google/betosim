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

use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};

use netsim_packets::{
    FrameDirection, HwsimFrame, HwsimMsg, Ieee80211, MacAddress, management_subtype,
};
use tracing::{debug, trace};

use crate::{
    DownlinkEthernetOutcome, ETHERNET_HEADER_LEN, KeyStore,
    err::Code,
    error::{WifiError, WifiResult},
    medium::{
        core::Medium,
        path_loss,
        types::{
            DEFAULT_TX_POWER_DBM, MulticastTargetPreference, MulticastTargetRank, Station,
            TxActivity,
        },
        utils::{self, build_tx_info},
    },
    stats::WifiApi,
};

const MAC_MDNS_IPV4: [u8; 6] = [0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB];
const MAC_MDNS_IPV6: [u8; 6] = [0x33, 0x33, 0x00, 0x00, 0x00, 0xFB];
const MGMT_FIXED_PARAMS_LEN: usize = size_of::<netsim_packets::BeaconFixedFields>();
const P2P_ATTR_CAPABILITY: u8 = 2;
const P2P_GROUP_CAP_GROUP_OWNER: u8 = 0x01;
// P2P_ATTR_LISTEN_CHANNEL (ID 6): Country(3) + RegClass(1) + Channel(1)
const P2P_ATTR_LISTEN_CHANNEL: u8 = 6;

fn is_m2u_candidate(dest_mac: &MacAddress) -> bool {
    dest_mac.bytes == MAC_MDNS_IPV4 || dest_mac.bytes == MAC_MDNS_IPV6
}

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
impl<K: KeyStore> Medium<K> {
    /// Encodes a HwsimMsg and pushes it to the guest outbound queue.
    fn push_packet(&mut self, client_id: u32, msg: &HwsimMsg) -> WifiResult<()> {
        let packet = msg.encode_to_vec().map_err(|e| WifiError::Internal(Box::from(e)))?.into();
        self.guest_tx_queue.push((client_id, packet));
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

    pub(super) fn ack_frame(
        &mut self,
        client_id: u32,
        frame: &HwsimFrame,
        acked: bool,
    ) -> WifiResult<()> {
        let tx_mac = frame.ieee80211.get_addr2();
        if !acked
            && frame.attrs.freq.is_some_and(|freq| freq != 0)
            && self.clients.get(&client_id).is_some_and(|c| c.has_p2p_action(tx_mac))
            && matches!(self.classify_tx_activity(&frame.ieee80211), Some(TxActivity::P2pAction))
            && let Some(client) = self.clients.get_mut(&client_id)
        {
            client.on_tx_nack(tx_mac);
        }
        let tx_info = build_tx_info(&frame.hwsim_msg, acked)?;
        self.push_packet(client_id, &tx_info)?;
        self.incr_tx(client_id)
    }

    fn route_ieee8023_packet(
        &mut self,
        packet: &[u8],
        dest_mac: MacAddress,
        now: Duration,
        conversion_err: fn(String) -> WifiError,
    ) -> WifiResult<()> {
        if dest_mac.is_broadcast() || dest_mac.is_multicast() {
            for bssid in self.key_store.bssids() {
                let seq = self.next_seq();
                if let Ok(ieee80211) =
                    Ieee80211::from_ieee8023_qos(packet, bssid, FrameDirection::FromAp, true, seq)
                {
                    let _ = self.route_infra_packet(ieee80211, None, now);
                }
            }
            return Ok(());
        }

        let Some(bssid) = self.key_store.get_station_bssid(&dest_mac) else {
            debug!("Dropping unicast packet to unknown station {dest_mac}");
            return Ok(());
        };

        let seq = self.next_seq();
        let ieee80211 =
            Ieee80211::from_ieee8023_qos(packet, bssid, FrameDirection::FromAp, true, seq)
                .map_err(conversion_err)?;
        self.route_infra_packet(ieee80211, None, now)
    }

    /// Processes a downlink Ethernet frame from an infra gateway (Slirp or TAP),
    /// recording RX packet and throughput metrics and queuing resulting 802.11
    /// HWSIM frames for delivery via [`Self::drain_guest_packets`].
    pub fn handle_downlink_ethernet(
        &mut self,
        packet: &[u8],
        now: Duration,
    ) -> DownlinkEthernetOutcome {
        self.wifi_stats.incr_network_packets_rx();
        let Some(dest_mac_bytes) = packet.first_chunk::<6>() else {
            return DownlinkEthernetOutcome::PacketTooShort;
        };
        let dest_mac = MacAddress::new(*dest_mac_bytes);
        self.wifi_stats
            .record_download_bytes(packet.len().saturating_sub(ETHERNET_HEADER_LEN), now);
        if self.debug.debug_no_traffic {
            return DownlinkEthernetOutcome::Handled;
        }
        if let Err(err) =
            self.route_ieee8023_packet(packet, dest_mac, now, |e| WifiError::Frame(Box::from(e)))
        {
            self.wifi_stats.log_and_incr_err_count(&err);
        }
        DownlinkEthernetOutcome::Handled
    }

    /// Processes an IEEE 802.3 packet (Ethernet frame) injected on the medium
    /// control/host-mDNS path, converting it to 802.11 and queuing delivery.
    pub fn process_ieee8023_response(&mut self, packet: &[u8], now: Duration) -> WifiResult<()> {
        if self.debug.debug_no_traffic || self.debug.debug_no_network {
            return Ok(());
        }
        let Some(dest_mac_bytes) = packet.first_chunk::<6>() else {
            return Err(WifiError::Internal(Box::from(
                "Failed to parse Ethernet Destination MAC: packet too short",
            )));
        };
        let dest_mac = MacAddress::new(*dest_mac_bytes);
        self.route_ieee8023_packet(packet, dest_mac, now, |e| WifiError::Internal(Box::from(e)))
    }

    /// Processes a raw IEEE 802.11 frame received from the hosted AP backend and
    /// queues resulting HWSIM deliveries in [`Self::drain_guest_packets`].
    ///
    /// Uses `freq_mhz` when non-zero; otherwise looks up the BSSID frequency in
    /// the key store.
    pub fn handle_ap_frame(&mut self, frame: &[u8], freq_mhz: Option<u32>, now: Duration) {
        trace!("AP_PKT: len {}", frame.len());
        self.wifi_stats.incr_hostapd_frames_rx();
        if !frame.is_empty() {
            let res = self.transmit_from_infra(frame, freq_mhz, now);
            self.wifi_stats.log_outcome(res, |_, ()| {});
        }
    }

    /// Entry point for transmitting raw IEEE 802.11 bytes from the
    /// infrastructure.
    ///
    /// Decodes the packet and delegates to `route_infra_packet`.
    pub(super) fn transmit_from_infra(
        &mut self,
        packet: &[u8],
        freq_mhz: Option<u32>,
        now: Duration,
    ) -> WifiResult<()> {
        if self.debug.debug_no_traffic {
            return Ok(());
        }
        let ieee80211 = Ieee80211::decode_full(packet).map_err(|e| {
            WifiError::Internal(Box::from(format!("Failed to process IEEE 802.11 response: {e}")))
        })?;
        self.route_infra_packet(ieee80211, freq_mhz, now)
    }

    /// Returns whether `client_id` can receive a non-Beacon hosted-AP frame on `freq`.
    ///
    /// Frames without a known AP frequency (`None`) match all clients.
    fn can_client_receive_infra_on_freq(
        &self,
        client_id: u32,
        freq: Option<u32>,
        now: Duration,
    ) -> bool {
        let Some(freq) = freq else {
            return true;
        };
        self.clients
            .get(&client_id)
            .is_some_and(|client| client.can_receive_infra_on_freq(freq, now))
    }

    fn hosted_ap_freq(&self, ieee80211: &Ieee80211) -> Option<u32> {
        ieee80211.get_bssid().and_then(|b| self.key_store.get_bssid_freq(&b))
    }

    /// Routes a decoded IEEE 802.11 frame from the infrastructure to the
    /// appropriate stations.
    ///
    /// Handles encryption (if applicable), resolves targets, and delivers the
    /// packet.
    pub(super) fn route_infra_packet(
        &mut self,
        ieee80211: Ieee80211,
        freq_mhz: Option<u32>,
        now: Duration,
    ) -> WifiResult<()> {
        self.sync_ap_stations();
        let tx_station = if ieee80211.is_from_ds() {
            ieee80211.get_bssid().and_then(|b| self.find_ap_station_by_bssid(&b))
        } else {
            let src = ieee80211.get_source();
            self.find_ap_station_by_bssid(&src).or_else(|| self.stations.get(&src))
        }
        .cloned();
        let dest_addr = ieee80211.get_destination();
        let via_infra_ap = self.is_hosted_ap_frame(&ieee80211);
        let ap_freq =
            freq_mhz.filter(|&freq| freq != 0).or_else(|| self.hosted_ap_freq(&ieee80211));
        let mut targets = self.resolve_targets(
            &dest_addr,
            Self::multicast_target_preference(&ieee80211, via_infra_ap),
        );

        let mut flooded = false;
        if targets.is_empty() && !dest_addr.is_multicast() {
            // Unknown Unicast Flooding: Deliver to all enabled stations
            for station in self.stations.values() {
                targets.push(station.clone());
            }
            flooded = !targets.is_empty();
        }

        // Consider a frame as infra if it is coming from an AP (FromDS=1)
        // OR if it aligns with a hosted AP in key_store.
        let is_infra = ieee80211.is_from_ds() || via_infra_ap;

        let is_m2u_conversion = is_infra
            && (is_m2u_candidate(&dest_addr) || (!dest_addr.is_multicast() && targets.len() > 1));

        // Deliver hosted-AP beacons stamped with `ap_freq` to all enabled stations so passive
        // scans (5 GHz / NO-IR / DFS) discover APs while the guest drops off-channel beacons.
        // Known unicast replies also match `dest.freq == ap_freq` so non-ToDS Auth/Assoc/EAPOL M1
        // handshakes after a passive scan deliver even before the first hosted-AP ToDS frame.
        let is_beacon = ieee80211.is_mgmt() && ieee80211.stype() == management_subtype::BEACON;
        let dedup_mcast = ap_freq.is_some() && dest_addr.is_multicast() && !is_m2u_conversion;
        let mut delivered_radios = HashSet::new();
        for dest in targets {
            if self.enabled(dest.client_id)? {
                let unicast_on_ap_freq = !dest_addr.is_multicast()
                    && !flooded
                    && ap_freq.is_some_and(|f| dest.freq == f);
                if (!is_beacon
                    && !unicast_on_ap_freq
                    && !self.can_client_receive_infra_on_freq(dest.client_id, ap_freq, now))
                    || (dedup_mcast && !delivered_radios.insert((dest.client_id, dest.hwsim_addr)))
                {
                    continue;
                }
                let mut target_frame = ieee80211.clone();
                if is_m2u_conversion {
                    let target_mac = MacAddress::new(dest.addr.into());
                    target_frame.set_destination(&target_mac);
                }

                let Some(frame_to_send) =
                    self.prepare_frame_for_delivery(&target_frame, &ieee80211, is_infra)
                else {
                    continue;
                };

                let frame_freq = ap_freq.unwrap_or(dest.freq);
                let signal_dbm = tx_station.as_ref().map_or_else(
                    || path_loss::compute_fspl_rssi(DEFAULT_TX_POWER_DBM, 0.0, frame_freq),
                    |s| {
                        let f = ap_freq.unwrap_or(if s.freq != 0 { s.freq } else { dest.freq });
                        self.compute_signal_dbm(s, &dest, f)
                    },
                );
                let msg = utils::create_hwsim_msg_from_frame_with_signal(
                    &frame_to_send,
                    &dest.hwsim_addr,
                    frame_freq,
                    None,
                    signal_dbm,
                )?;
                self.wifi_stats.incr_hwsim_frames_tx();
                self.push_packet(dest.client_id, &msg)?;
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
                        code = Code::TxEncryptedFrameDecodeFailed as u32,
                        %error,
                        "Failed to decode encrypted frame"
                    );
                    None
                }
            }
        } else if original_frame.get_bssid().is_some_and(|b| self.key_store.has_gtk(&b))
            && original_frame.get_destination().is_multicast()
        {
            // Secure network fallback (keys not ready)
            Some(original_frame.clone())
        } else {
            // Open network or fallback
            Some(frame.clone())
        }
    }

    pub(super) fn transmit(
        &mut self,
        frame: &HwsimFrame,
        ieee80211: &Ieee80211,
        now: Duration,
    ) -> WifiResult<bool> {
        self.parse_action_frame(ieee80211);
        let source_addr = ieee80211.get_addr2();
        let source = self.get_station(&source_addr)?.clone();
        let tx_radio = frame
            .transmitter
            .and_then(|tx| self.find_station_by_hwsim(source.client_id, tx))
            .unwrap_or(&source)
            .clone();
        let via_infra_ap = self.is_hosted_ap_frame(ieee80211);
        let is_guest_ap_to_ds =
            !via_infra_ap && ieee80211.is_to_ap() && self.contains_station(&ieee80211.get_addr1());
        let dest_addr =
            if is_guest_ap_to_ds { ieee80211.get_addr1() } else { ieee80211.get_destination() };
        let is_hosted_to_ap = via_infra_ap && ieee80211.is_to_ap();
        let src_enabled = self.enabled(source.client_id)?;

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
                debug!("Dropped packet from {} to {dest_addr}: no reachable target", source.addr);
                return Ok(src_enabled && is_hosted_to_ap);
            }
        }

        if dest_addr.is_multicast() {
            debug!("Frame multicast {ieee80211}");
            if dest_addr.is_mdns() {
                self.wifi_stats.incr_mdns_count();
            }
        } else {
            debug!("Frame deliver unicast from {} to {dest_addr}", source.addr);
            self.wifi_stats.incr_wmedium_unicast_frames_tx();
        }

        // Treat only frames on a hosted KeyStore BSSID as infrastructure so guest-hosted
        // FromDS=1 multicast frames preserve their destination MAC and ciphertext.
        let is_infra = via_infra_ap;

        // RESTRICT: Only run M2U optimizations for infrastructure networks
        let is_m2u_conversion = is_infra
            && (is_m2u_candidate(&dest_addr)
                || (!dest_addr.is_multicast() && !flooded && targets.len() > 1));

        let is_p2p_payload_data = !via_infra_ap && ieee80211.is_payload_bearing_data();
        let ap_freq = is_hosted_to_ap.then(|| self.hosted_ap_freq(ieee80211)).flatten();
        // Hosted-AP ToDS frames are ACKed by the AP even if the peer is off-channel, disabled, or self.
        let mut acked = src_enabled && (dest_addr.is_multicast() || is_hosted_to_ap);
        let targets_len = targets.len();
        let tx_freq = frame.attrs.freq.filter(|&freq| freq != 0);
        let reflected_ap_tx = if self.simulate_ap_reflection && ieee80211.is_to_ap() && is_infra {
            self.sync_ap_stations();
            ieee80211.get_bssid().and_then(|b| self.find_ap_station_by_bssid(&b)).cloned()
        } else {
            None
        };

        let is_guest_from_ds_mcast =
            !via_infra_ap && ieee80211.is_from_ds() && dest_addr.is_multicast();
        let dedup_mcast = (is_hosted_to_ap
            && ap_freq.is_some()
            && dest_addr.is_multicast()
            && !is_m2u_conversion)
            || is_guest_from_ds_mcast;
        let mut delivered_radios = HashSet::new();
        for dest in targets {
            // Drop unicast self-delivery (invalid for hwsim) and guest FromDS=1 multicast
            // loopback on the originating radio; allow other multicast when AP reflection is on.
            let skip_self_delivery = (is_guest_from_ds_mcast
                && (dest.client_id, dest.hwsim_addr) == (tx_radio.client_id, tx_radio.hwsim_addr))
                || (dest.addr == source.addr
                    && (!dest_addr.is_multicast() || !self.simulate_ap_reflection));
            if skip_self_delivery {
                continue;
            }
            let dst_enabled = self.enabled(dest.client_id)?;
            if src_enabled && dst_enabled {
                // Deliver peer and reflected frames with their true HWSIM_ATTR_FREQ so guest
                // mac80211_hwsim handles RX channel filtering (preserving passive scans,
                // remain_on_channel P2P listen, SoftAP/P2P GO beacons, and Wi-Fi Aware NAN).
                if dedup_mcast && !delivered_radios.insert((dest.client_id, dest.hwsim_addr)) {
                    continue;
                }

                // 1. Apply AP Reflection first on the original broadcast frame
                let reflected_frame = if self.simulate_ap_reflection && is_hosted_to_ap {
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

                let effective_tx = reflected_ap_tx.as_ref().unwrap_or(&tx_radio);
                let rssi_freq = ap_freq.or(tx_freq).unwrap_or(effective_tx.freq);
                let signal_dbm = self.compute_signal_dbm(effective_tx, &dest, rssi_freq);
                let msg_result = utils::create_hwsim_msg_with_attrs(
                    frame,
                    &frame_to_send,
                    &dest.hwsim_addr,
                    ap_freq,
                    signal_dbm,
                );

                match msg_result {
                    Ok(msg) => {
                        self.wifi_stats.incr_wmedium_frames_tx();
                        self.wifi_stats.incr_hwsim_frames_tx();
                        self.push_packet(dest.client_id, &msg)?;
                        self.incr_rx(dest.client_id)?;
                        if (!flooded || targets_len == 1)
                            && self
                                .clients
                                .get(&dest.client_id)
                                .is_some_and(|client| client.is_reachable_on_freq(tx_freq, now))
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

    pub(super) fn parse_action_frame(&mut self, ieee80211: &Ieee80211) {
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

    pub(super) fn has_p2p_ie(&self, ieee80211: &Ieee80211) -> bool {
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
    use std::{
        collections::HashSet,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use bytes::Bytes;
    use netsim_packets::{
        DataSubType, FrameControl, FrameType, HwsimFrame, HwsimMsg, Ieee80211, Ieee80211ToAp,
        MacAddr, MacAddress, MacHeader3Addr, SequenceControl, category, management_subtype, nan,
        p2p, public_action, tags,
    };
    use tracing_subscriber::layer::SubscriberExt;
    use zerocopy::IntoBytes;

    use super::{
        MAC_MDNS_IPV4, MAC_MDNS_IPV6, MGMT_FIXED_PARAMS_LEN, P2P_ATTR_CAPABILITY,
        P2P_ATTR_LISTEN_CHANNEL, P2P_GROUP_CAP_GROUP_OWNER,
    };
    use crate::{
        DebugArgs, DownlinkEthernetOutcome, ETHERNET_HEADER_LEN,
        key_store::{KeyStore, testing::TestKeyStore},
        medium::{
            core::Medium,
            types::{MulticastTargetPreference, Station, TxActivity},
            utils::create_hwsim_msg_from_frame,
        },
        stats::WifiStats,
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
    const TX_TEST_CLOCK_BASE: Duration = Duration::from_millis(1_000);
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
    const UNKNOWN_STATION_ETHERNET_FRAME: [u8; 14] = [
        0x02, 0x00, 0x00, 0x00, 0x01, 0x01, // dst
        0x02, 0x00, 0x00, 0x00, 0x01, 0x02, // src
        0x08, 0x00, // EtherType: IPv4
    ];

    fn test_medium() -> (Medium<TestKeyStore>, TestKeyStore) {
        let key_store = TestKeyStore::new();
        let wifi_stats = WifiStats::new();
        let debug = Arc::new(DebugArgs::default());
        (Medium::new(key_store.clone(), wifi_stats, debug), key_store)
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

    fn setup_medium_with_p2p_action(hosted_bssid: Option<MacAddress>) -> Medium<TestKeyStore> {
        let (mut medium, key_store) = test_medium();
        medium.add(1);
        if let Some(bssid) = hosted_bssid {
            key_store.add_bssid(bssid);
        }
        let client = medium.clients.get_mut(&1).unwrap();
        let src = MacAddress::new(SRC_MAC);
        client.record_tx(src, TxActivity::Other, FREQ_2412, TX_TEST_CLOCK_BASE);
        client.record_tx(src, TxActivity::P2pAction, FREQ_2462, TX_TEST_CLOCK_BASE);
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

    fn count_unknown_station_drop_logs<F: FnOnce() -> R, R>(f: F) -> (R, usize, usize) {
        struct LogCounter {
            warn_count: Arc<AtomicUsize>,
            debug_count: Arc<AtomicUsize>,
        }

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogCounter {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct Visitor(String);
                impl tracing::field::Visit for Visitor {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "message" {
                            self.0 = format!("{value:?}");
                        }
                    }
                }

                let mut visitor = Visitor(String::new());
                event.record(&mut visitor);

                if visitor.0.contains("Dropping unicast packet to unknown station") {
                    match *event.metadata().level() {
                        tracing::Level::WARN => {
                            self.warn_count.fetch_add(1, Ordering::Relaxed);
                        }
                        tracing::Level::DEBUG => {
                            self.debug_count.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                }
            }
        }

        let warn_count = Arc::new(AtomicUsize::new(0));
        let debug_count = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(LogCounter { warn_count: warn_count.clone(), debug_count: debug_count.clone() });
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());

        let res = tracing::subscriber::with_default(subscriber, f);
        (res, warn_count.load(Ordering::Relaxed), debug_count.load(Ordering::Relaxed))
    }

    #[test]
    fn test_resolve_targets_multicast_dedup_by_client_and_radio() {
        let (mut medium, _) = test_medium();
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
        let (mut medium, _) = test_medium();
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

        let acked = medium.transmit(&frame, &ieee80211, Duration::ZERO).unwrap();
        assert!(!acked);
        let out_queue: Vec<_> = medium.drain_guest_packets().collect();
        let dest_clients: HashSet<u32> = out_queue.iter().map(|(c, _)| *c).collect();
        assert_eq!(out_queue.len(), 2);
        assert_eq!(dest_clients, HashSet::from([2, 3]));
    }

    #[test]
    fn test_handle_downlink_ethernet_unknown_station_logs_at_debug() {
        let (mut medium, _) = test_medium();
        let (outcome, warn_count, debug_count) = count_unknown_station_drop_logs(|| {
            medium.handle_downlink_ethernet(&UNKNOWN_STATION_ETHERNET_FRAME, TX_TEST_CLOCK_BASE)
        });

        assert_eq!(outcome, DownlinkEthernetOutcome::Handled);
        assert_eq!(medium.wifi_stats.counts.network_packets_rx, 1);
        assert_eq!(medium.wifi_stats.counts.frame_error, 0);
        assert_eq!(warn_count, 0, "unknown station unicast drop should not log warn");
        assert_eq!(debug_count, 1, "unknown station unicast drop should log debug");
    }

    #[test]
    fn test_handle_downlink_ethernet_multicast_fans_out_to_bssid() {
        let (mut medium, key_store) = test_medium();
        let bssid = MacAddress::new(HOSTED_BSSID);
        let sta = MacAddress::new(SRC_MAC);
        key_store.add_bssid(bssid);
        medium.insert_station_for_test(1, sta);

        let mut bcast_eth = UNKNOWN_STATION_ETHERNET_FRAME.to_vec();
        bcast_eth[..6].copy_from_slice(&BROADCAST_MAC);
        assert_eq!(
            medium.handle_downlink_ethernet(&bcast_eth, TX_TEST_CLOCK_BASE),
            DownlinkEthernetOutcome::Handled
        );
        assert_eq!(medium.drain_guest_packets().len(), 1);
        assert_eq!(medium.wifi_stats.counts.network_packets_rx, 1);
    }

    #[test]
    fn test_handle_downlink_ethernet_short_packet_returns_packet_too_short() {
        let (mut medium, _) = test_medium();
        assert_eq!(
            medium.handle_downlink_ethernet(&[0x01, 0x02, 0x03], TX_TEST_CLOCK_BASE),
            DownlinkEthernetOutcome::PacketTooShort
        );
        assert_eq!(medium.wifi_stats.counts.network_packets_rx, 1);
        assert_eq!(medium.wifi_stats.counts.frame_error, 0);
        assert!(medium.drain_guest_packets().next().is_none());
    }

    #[test]
    fn test_handle_downlink_ethernet_conversion_error_records_frame_error() {
        let (mut medium, key_store) = test_medium();
        let bssid = MacAddress::new(HOSTED_BSSID);
        let sta = MacAddress::new(SRC_MAC);
        key_store.add_bssid(bssid);
        key_store.set_station_bssid(sta, bssid);

        let truncated_unicast = [SRC_MAC.as_slice(), &[0x02, 0x00, 0x00, 0x01]].concat();
        assert_eq!(
            medium.handle_downlink_ethernet(&truncated_unicast, TX_TEST_CLOCK_BASE),
            DownlinkEthernetOutcome::Handled
        );
        assert_eq!(medium.wifi_stats.counts.network_packets_rx, 1);
        assert_eq!(medium.wifi_stats.counts.frame_error, 1);
        assert_eq!(medium.wifi_stats.counts.other_error, 0);
        assert!(medium.drain_guest_packets().next().is_none());
    }

    #[test]
    fn test_handle_downlink_ethernet_debug_no_traffic_skips_conversion_error() {
        let key_store = TestKeyStore::new();
        let bssid = MacAddress::new(HOSTED_BSSID);
        let sta = MacAddress::new(SRC_MAC);
        key_store.add_bssid(bssid);
        key_store.set_station_bssid(sta, bssid);
        let debug = Arc::new(DebugArgs { debug_no_traffic: true, ..Default::default() });
        let mut medium = Medium::new(key_store, WifiStats::new(), debug);

        let truncated_unicast = [SRC_MAC.as_slice(), &[0x02, 0x00, 0x00, 0x01]].concat();
        assert_eq!(
            medium.handle_downlink_ethernet(&truncated_unicast, TX_TEST_CLOCK_BASE),
            DownlinkEthernetOutcome::Handled
        );
        assert_eq!(medium.wifi_stats.counts.network_packets_rx, 1);
        assert_eq!(medium.wifi_stats.counts.frame_error, 0);
        assert_eq!(medium.wifi_stats.counts.other_error, 0);
        assert!(medium.drain_guest_packets().next().is_none());
    }

    #[test]
    fn test_handle_downlink_ethernet_debug_no_traffic_records_stats_without_delivery() {
        let key_store = TestKeyStore::new();
        let bssid = MacAddress::new(HOSTED_BSSID);
        key_store.add_bssid(bssid);
        let debug = Arc::new(DebugArgs { debug_no_traffic: true, ..Default::default() });
        let mut medium = Medium::new(key_store, WifiStats::new(), debug);
        medium.insert_station_for_test(1, MacAddress::new(SRC_MAC));

        let mut bcast_eth = vec![0xAAu8; ETHERNET_HEADER_LEN + 200_000];
        bcast_eth[..6].copy_from_slice(&BROADCAST_MAC);
        assert_eq!(
            medium.handle_downlink_ethernet(&bcast_eth, Duration::from_secs(1)),
            DownlinkEthernetOutcome::Handled
        );
        assert_eq!(
            medium.handle_downlink_ethernet(&bcast_eth, Duration::from_secs(7)),
            DownlinkEthernetOutcome::Handled
        );
        assert_eq!(medium.wifi_stats.counts.network_packets_rx, 2);
        assert!(medium.wifi_stats.max_download_mbps() > 0.0);
        assert!(medium.drain_guest_packets().next().is_none());
    }

    #[test]
    fn test_handle_ap_frame_delivers_beacon_and_counts_rx() {
        let (mut medium, key_store) = test_medium();
        let bssid = MacAddress::new(HOSTED_BSSID);
        let sta = MacAddress::new(SRC_MAC);
        key_store.add_bssid(bssid);
        medium.insert_station_for_test(1, sta);

        let ieee =
            mgmt_frame_with_addrs(management_subtype::BEACON, 0, BROADCAST_MAC, bssid.bytes, &[]);
        let raw_beacon = ieee.encode_to_vec().unwrap();
        medium.handle_ap_frame(&raw_beacon, None, Duration::ZERO);
        assert_eq!(medium.wifi_stats.counts.hostapd_frames_rx, 1);
        assert_eq!(medium.drain_guest_packets().len(), 1);
    }

    #[test]
    fn test_p2p_listen_freq_skips_non_p2p_ies_and_prior_attrs() {
        let (medium, _) = test_medium();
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
        let (medium, _) = test_medium();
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
        let (medium, _) = test_medium();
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
        let (medium, _) = test_medium();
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
        let (medium, _) = test_medium();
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
        let (medium, _) = test_medium();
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
        let (medium, key_store) = test_medium();
        key_store.add_bssid(MacAddress::new(HOSTED_BSSID));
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
        medium.ack_frame(1, &frame, false).unwrap();

        assert!(medium.clients[&1].is_reachable_on_freq(Some(FREQ_2462), TX_TEST_CLOCK_BASE));
        assert!(!medium.clients[&1].is_reachable_on_freq(Some(FREQ_2412), TX_TEST_CLOCK_BASE));
    }

    #[test]
    fn test_ack_frame_nack_without_freq_preserves_p2p_action() {
        let src = MacAddress::new(SRC_MAC);
        let peer_dst = MacAddress::new(PEER_MAC);
        let mut medium = setup_medium_with_p2p_action(None);

        let mut frame = public_action_hwsim_frame(0, peer_dst, peer_dst, src, FREQ_2412);
        frame.attrs.freq = None;
        medium.ack_frame(1, &frame, false).unwrap();

        assert!(medium.clients[&1].is_reachable_on_freq(Some(FREQ_2462), TX_TEST_CLOCK_BASE));
        assert!(!medium.clients[&1].is_reachable_on_freq(Some(FREQ_2412), TX_TEST_CLOCK_BASE));

        frame.attrs.freq = Some(0);
        medium.ack_frame(1, &frame, false).unwrap();
        assert!(medium.clients[&1].is_reachable_on_freq(Some(FREQ_2462), TX_TEST_CLOCK_BASE));
        assert!(!medium.clients[&1].is_reachable_on_freq(Some(FREQ_2412), TX_TEST_CLOCK_BASE));
    }

    const FREQ_5180: u32 = 5180;
    const STA_A_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x11, 0x01];
    const STA_B_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x11, 0x02];
    const STA_C_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x11, 0x03];
    const OTHER_AP_BSSID: [u8; 6] = [0x00, 0x13, 0x10, 0x85, 0xfe, 0x02];
    const SHARED_HWSIM_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x11, 0x00];

    fn mock_medium() -> Medium<TestKeyStore> {
        test_medium().0
    }

    fn record_tx(
        medium: &mut Medium<TestKeyStore>,
        id: u32,
        mac: MacAddress,
        act: TxActivity,
        freq: u32,
    ) {
        medium.clients.get_mut(&id).unwrap().record_tx(mac, act, freq, TX_TEST_CLOCK_BASE);
    }

    fn add_station(
        medium: &mut Medium<TestKeyStore>,
        id: u32,
        mac: [u8; 6],
        freq: Option<u32>,
    ) -> MacAddress {
        let addr = MacAddress::new(mac);
        medium.add(id);
        let mut sta = Station::new(id, addr, addr);
        if let Some(freq) = freq {
            sta.update_freq(freq);
            record_tx(medium, id, addr, TxActivity::Other, freq);
        }
        medium.stations.insert(addr, sta);
        addr
    }

    fn hosted_ap_medium(ap_freq: u32) -> (Medium<TestKeyStore>, MacAddress) {
        let medium = mock_medium();
        let bssid = MacAddress::new(HOSTED_BSSID);
        medium.key_store.add_bssid_with_freq(bssid, ap_freq);
        (medium, bssid)
    }

    fn hosted_ap_pair(
        ap_freq: u32,
        f1: Option<u32>,
        f2: Option<u32>,
    ) -> (Medium<TestKeyStore>, MacAddress, MacAddress, MacAddress) {
        let (mut medium, bssid) = hosted_ap_medium(ap_freq);
        let sender = add_station(&mut medium, 1, STA_A_MAC, f1);
        let peer = add_station(&mut medium, 2, STA_B_MAC, f2);
        (medium, bssid, sender, peer)
    }

    fn decode_rx_freq(packet: &Bytes) -> Option<u32> {
        let msg = HwsimMsg::decode_full(packet).unwrap();
        netsim_packets::HwsimAttrSet::parse(&msg.attributes).unwrap().freq
    }

    fn rx_ids(out: &[(u32, Bytes)]) -> HashSet<u32> {
        out.iter().map(|(id, _)| *id).collect()
    }

    fn assert_single_rx(out: &[(u32, Bytes)], id: u32, freq: u32) {
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].0, decode_rx_freq(&out[0].1)), (id, Some(freq)));
    }

    fn make_hdr(fc: u16, a1: [u8; 6], a2: [u8; 6], a3: [u8; 6]) -> Ieee80211 {
        let header = MacHeader3Addr {
            frame_control: FrameControl::new(fc),
            duration_id: zerocopy::U16::new(0),
            addr1: MacAddr::new(a1),
            addr2: MacAddr::new(a2),
            addr3: MacAddr::new(a3),
            sequence_control: SequenceControl::new(0),
        };
        Ieee80211::decode(header.as_bytes()).unwrap()
    }

    fn route_mgmt(
        medium: &mut Medium<TestKeyStore>,
        stype: u8,
        bssid: [u8; 6],
    ) -> Vec<(u32, Bytes)> {
        let fc = u16::from(stype) << FC_SUBTYPE_SHIFT;
        medium
            .route_infra_packet(make_hdr(fc, BROADCAST_MAC, bssid, bssid), None, TX_TEST_CLOCK_BASE)
            .unwrap();
        medium.drain_guest_packets().collect()
    }

    fn route_beacon(medium: &mut Medium<TestKeyStore>, bssid: [u8; 6]) -> Vec<(u32, Bytes)> {
        route_mgmt(medium, management_subtype::BEACON, bssid)
    }

    fn tx_data(
        m: &mut Medium<TestKeyStore>,
        flags: u16,
        a1: MacAddress,
        src: MacAddress,
        a3: MacAddress,
        freq: u32,
    ) -> (bool, Vec<(u32, Bytes)>) {
        let fc = ((FrameType::Data as u16) << 2)
            | (u16::from(u8::from(DataSubType::Data)) << FC_SUBTYPE_SHIFT)
            | flags;
        let ieee = make_hdr(fc, a1.bytes, src.bytes, a3.bytes);
        let msg = create_hwsim_msg_from_frame(&ieee, &a1, freq, Some(&src)).unwrap();
        let frame = HwsimFrame::parse(&msg).unwrap();
        let acked = m.transmit(&frame, &ieee, TX_TEST_CLOCK_BASE).unwrap();
        (acked, m.drain_guest_packets().collect())
    }

    fn tx_peer(
        m: &mut Medium<TestKeyStore>,
        dst: MacAddress,
        src: MacAddress,
        f: u32,
    ) -> (bool, Vec<(u32, Bytes)>) {
        tx_data(m, 0, dst, src, src, f)
    }

    fn tx_tods(
        m: &mut Medium<TestKeyStore>,
        bssid: MacAddress,
        src: MacAddress,
        dst: MacAddress,
        f: u32,
    ) -> (bool, Vec<(u32, Bytes)>) {
        tx_data(m, FC_TO_DS_BIT, bssid, src, dst, f)
    }

    fn add_dual_mac_client(
        medium: &mut Medium<TestKeyStore>,
        id: u32,
        macs: [([u8; 6], u32); 2],
        home: u32,
    ) {
        let hwsim = MacAddress::new(SHARED_HWSIM_MAC);
        medium.add(id);
        record_tx(medium, id, MacAddress::new(macs[1].0), TxActivity::Other, home);
        for (mac, freq) in macs {
            let mut sta = Station::new(id, MacAddress::new(mac), hwsim);
            sta.update_freq(freq);
            medium.stations.insert(sta.addr, sta);
        }
    }

    #[test]
    fn test_route_infra_packet_stamps_ap_channel_freq_over_nonzero_station_freq() {
        let (mut medium, _) = hosted_ap_medium(FREQ_5180);
        let sta_mac = add_station(&mut medium, 1, STA_A_MAC, Some(FREQ_5180));
        medium.stations.get_mut(&sta_mac).unwrap().update_freq(FREQ_2412);
        assert_single_rx(&route_beacon(&mut medium, HOSTED_BSSID), 1, FREQ_5180);
    }

    #[test]
    fn test_route_infra_packet_falls_back_to_station_freq_when_ap_freq_unset() {
        let mut medium = mock_medium();
        medium.key_store.add_bssid(MacAddress::new(HOSTED_BSSID));
        let sta_mac = add_station(&mut medium, 1, STA_A_MAC, None);
        medium.stations.get_mut(&sta_mac).unwrap().update_freq(FREQ_2412);
        assert_single_rx(&route_beacon(&mut medium, HOSTED_BSSID), 1, FREQ_2412);
    }

    #[test]
    fn test_route_infra_packet_isolates_probe_responses_by_channel() {
        let (mut medium, _) = hosted_ap_medium(FREQ_5180);
        add_station(&mut medium, 1, STA_A_MAC, Some(FREQ_2437));
        add_station(&mut medium, 2, STA_B_MAC, Some(FREQ_5180));
        add_station(&mut medium, 3, STA_C_MAC, None);

        let probe_out = route_mgmt(&mut medium, management_subtype::PROBE_RESPONSE, HOSTED_BSSID);
        assert_eq!(rx_ids(&probe_out), HashSet::from([2, 3]));
        assert!(probe_out.iter().all(|(_, pkt)| decode_rx_freq(pkt) == Some(FREQ_5180)));
    }

    #[test]
    fn test_route_infra_packet_delivers_passive_beacons_to_all_enabled_stations() {
        let (mut medium, _) = hosted_ap_medium(FREQ_5180);
        add_station(&mut medium, 1, STA_A_MAC, Some(FREQ_2437));
        add_station(&mut medium, 2, STA_B_MAC, Some(FREQ_5180));
        add_station(&mut medium, 3, STA_C_MAC, None);

        let bcn_out = route_beacon(&mut medium, HOSTED_BSSID);
        assert_eq!(rx_ids(&bcn_out), HashSet::from([1, 2, 3]));
        assert!(bcn_out.iter().all(|(_, pkt)| decode_rx_freq(pkt) == Some(FREQ_5180)));
    }

    #[test]
    fn test_route_infra_packet_delivers_hosted_ap_during_p2p_listen() {
        let (mut medium, _) = hosted_ap_medium(FREQ_2412);
        medium.key_store.add_bssid_with_freq(MacAddress::new(OTHER_AP_BSSID), FREQ_5180);
        let sta = add_station(&mut medium, 1, STA_A_MAC, None);
        record_tx(&mut medium, 1, sta, TxActivity::HostedAp, FREQ_2412);
        record_tx(&mut medium, 1, sta, TxActivity::P2pListenProbeResp, FREQ_2462);

        let pr = management_subtype::PROBE_RESPONSE;
        assert_single_rx(&route_mgmt(&mut medium, pr, HOSTED_BSSID), 1, FREQ_2412);
        assert!(route_mgmt(&mut medium, pr, OTHER_AP_BSSID).is_empty());
    }

    #[test]
    fn test_route_infra_packet_delivers_unicast_auth_resp_after_passive_scan() {
        let (mut medium, _) = hosted_ap_medium(FREQ_5180);
        let sta = add_station(&mut medium, 1, STA_A_MAC, Some(FREQ_2412));
        // Non-ToDS AUTH to a hosted AP updates Station::freq without Client::record_tx.
        medium.stations.get_mut(&sta).unwrap().update_freq(FREQ_5180);

        let fc = u16::from(management_subtype::AUTHENTICATION) << FC_SUBTYPE_SHIFT;
        let auth_resp = make_hdr(fc, STA_A_MAC, HOSTED_BSSID, HOSTED_BSSID);
        medium.route_infra_packet(auth_resp, None, TX_TEST_CLOCK_BASE).unwrap();
        let out: Vec<_> = medium.drain_guest_packets().collect();
        assert_single_rx(&out, 1, FREQ_5180);
        assert!(
            route_mgmt(&mut medium, management_subtype::PROBE_RESPONSE, HOSTED_BSSID).is_empty()
        );
    }

    #[test]
    fn test_route_infra_packet_deduplicates_multicast_across_stale_scan_freqs() {
        let (mut medium, _) = hosted_ap_medium(FREQ_5180);
        let macs = [(STA_A_MAC, FREQ_2412), (STA_B_MAC, FREQ_5180)];
        add_dual_mac_client(&mut medium, 1, macs, FREQ_5180);
        assert_single_rx(&route_beacon(&mut medium, HOSTED_BSSID), 1, FREQ_5180);
    }

    fn handle_ap_mgmt(
        medium: &mut Medium<TestKeyStore>,
        stype: u8,
        dst: [u8; 6],
        freq_mhz: Option<u32>,
    ) -> Vec<(u32, Bytes)> {
        let raw = mgmt_frame_with_addrs(stype, 0, dst, HOSTED_BSSID, &[]).encode_to_vec().unwrap();
        medium.handle_ap_frame(&raw, freq_mhz, TX_TEST_CLOCK_BASE);
        medium.drain_guest_packets().collect()
    }

    fn add_station_with_scan(
        medium: &mut Medium<TestKeyStore>,
        id: u32,
        mac: [u8; 6],
        home_freq: u32,
        scan_freq: u32,
    ) {
        let sta = add_station(medium, id, mac, None);
        record_tx(medium, id, sta, TxActivity::HostedAp, home_freq);
        record_tx(medium, id, sta, TxActivity::ScanProbe, scan_freq);
        medium.stations.get_mut(&sta).unwrap().update_freq(scan_freq);
    }

    #[test]
    fn test_handle_ap_frame_uses_carried_freq_after_bssid_removal() {
        let mut medium = mock_medium();
        add_station_with_scan(&mut medium, 1, STA_A_MAC, FREQ_2437, FREQ_5180);

        let out = handle_ap_mgmt(
            &mut medium,
            management_subtype::DEAUTHENTICATION,
            STA_A_MAC,
            Some(FREQ_2437),
        );
        assert_single_rx(&out, 1, FREQ_2437);
    }

    #[test]
    fn test_handle_ap_frame_gates_off_channel_station_after_bssid_removal() {
        let mut medium = mock_medium();
        add_station_with_scan(&mut medium, 1, STA_A_MAC, FREQ_2437, FREQ_5180);
        add_station(&mut medium, 2, STA_B_MAC, Some(FREQ_5180));

        let out = handle_ap_mgmt(
            &mut medium,
            management_subtype::PROBE_RESPONSE,
            BROADCAST_MAC,
            Some(FREQ_2437),
        );
        assert_single_rx(&out, 1, FREQ_2437);
    }

    #[test]
    fn test_handle_ap_frame_prefers_carried_freq_over_updated_bssid() {
        let (mut medium, _) = hosted_ap_medium(FREQ_5180);
        add_station_with_scan(&mut medium, 1, STA_A_MAC, FREQ_2437, FREQ_5180);

        let out = handle_ap_mgmt(
            &mut medium,
            management_subtype::DEAUTHENTICATION,
            STA_A_MAC,
            Some(FREQ_2437),
        );
        assert_single_rx(&out, 1, FREQ_2437);
    }

    #[test]
    fn test_handle_ap_frame_treats_zero_carried_freq_as_unset() {
        let (mut medium, _) = hosted_ap_medium(FREQ_5180);
        let sta = add_station(&mut medium, 1, STA_A_MAC, Some(FREQ_5180));
        medium.stations.get_mut(&sta).unwrap().update_freq(FREQ_2412);

        let out = handle_ap_mgmt(&mut medium, management_subtype::BEACON, BROADCAST_MAC, Some(0));
        assert_single_rx(&out, 1, FREQ_5180);
    }

    #[test]
    fn test_transmit_delivers_peer_broadcast_with_sender_freq_for_passive_listen() {
        let mut medium = mock_medium();
        medium.simulate_ap_reflection = false;
        let sender = add_station(&mut medium, 1, STA_A_MAC, Some(FREQ_5180));
        add_station(&mut medium, 2, STA_B_MAC, Some(FREQ_2412));
        add_station(&mut medium, 3, STA_C_MAC, Some(FREQ_5180));

        let (acked, out) = tx_peer(&mut medium, MacAddress::new(BROADCAST_MAC), sender, FREQ_5180);
        assert!(acked);
        assert_eq!(rx_ids(&out), HashSet::from([2, 3]));
        assert!(out.iter().all(|(_, pkt)| decode_rx_freq(pkt) == Some(FREQ_5180)));
    }

    #[test]
    fn test_transmit_nacks_off_channel_unicast_while_preserving_sender_freq() {
        let mut medium = mock_medium();
        medium.simulate_ap_reflection = false;
        let sender = add_station(&mut medium, 1, STA_A_MAC, Some(FREQ_2412));
        let peer_other = add_station(&mut medium, 2, STA_C_MAC, Some(FREQ_5180));
        let (acked, out) = tx_peer(&mut medium, peer_other, sender, FREQ_2412);
        assert!(!acked);
        assert_single_rx(&out, 2, FREQ_2412);
    }

    #[test]
    fn test_transmit_acks_p2p_social_channel_2462_listen() {
        let mut medium = mock_medium();
        let sender = add_station(&mut medium, 1, STA_A_MAC, Some(FREQ_2462));
        let peer = add_station(&mut medium, 2, STA_B_MAC, Some(FREQ_5180));
        let probe = TxActivity::P2pSearchProbe { listen_freq: None };
        record_tx(&mut medium, 2, peer, probe, FREQ_2462);
        let (acked, out) = tx_peer(&mut medium, peer, sender, FREQ_2462);
        assert!(acked);
        assert_single_rx(&out, 2, FREQ_2462);
    }

    #[test]
    fn test_transmit_acks_hosted_ap_tods_to_off_channel_peer_with_ap_freq() {
        let (mut m, bssid, src, peer) = hosted_ap_pair(FREQ_2412, Some(FREQ_2412), Some(FREQ_5180));
        let (acked, out) = tx_tods(&mut m, bssid, src, peer, FREQ_2412);
        assert!(acked);
        assert_single_rx(&out, 2, FREQ_2412);
    }

    #[test]
    fn test_transmit_hosted_ap_tods_reflection_uses_ap_freq() {
        let (mut m, bssid, src, peer) = hosted_ap_pair(FREQ_2412, Some(FREQ_2462), Some(FREQ_2412));
        let (acked, out) = tx_tods(&mut m, bssid, src, peer, FREQ_2462);
        assert!(acked);
        assert_single_rx(&out, 2, FREQ_2412);
    }

    #[test]
    fn test_transmit_acks_and_drops_hosted_ap_tods_to_disabled_peer() {
        let (mut m, bssid, src, peer) = hosted_ap_pair(FREQ_2412, Some(FREQ_2412), Some(FREQ_2412));
        m.clients.get_mut(&2).unwrap().enabled = false;
        let (acked, out) = tx_tods(&mut m, bssid, src, peer, FREQ_2412);
        assert!(acked && out.is_empty());
    }

    #[test]
    fn test_transmit_hosted_ap_tods_self_unicast_and_empty_targets_ack() {
        let bssid = MacAddress::new(HOSTED_BSSID);
        let src = MacAddress::new(STA_A_MAC);
        let unknown = MacAddress::new(STA_C_MAC);
        let cases = [
            ("hosted_self_enabled", FC_TO_DS_BIT, true, bssid, src, true),
            ("hosted_unknown_enabled", FC_TO_DS_BIT, true, bssid, unknown, true),
            ("peer_unknown_enabled", 0, true, unknown, src, false),
            ("hosted_self_disabled", FC_TO_DS_BIT, false, bssid, src, false),
            ("hosted_unknown_disabled", FC_TO_DS_BIT, false, bssid, unknown, false),
        ];
        for (label, flags, src_enabled, a1, a3, expected_ack) in cases {
            let (mut m, _) = hosted_ap_medium(FREQ_2412);
            add_station(&mut m, 1, STA_A_MAC, Some(FREQ_2412));
            m.clients.get_mut(&1).unwrap().enabled = src_enabled;
            let (acked, out) = tx_data(&mut m, flags, a1, src, a3, FREQ_2412);
            assert_eq!(acked, expected_ack, "{label}");
            assert!(out.is_empty(), "{label}");
        }
    }

    #[test]
    fn test_transmit_deduplicates_hosted_ap_multicast_reflection() {
        let (mut m, bssid) = hosted_ap_medium(FREQ_5180);
        let src = add_station(&mut m, 1, STA_A_MAC, Some(FREQ_5180));
        add_dual_mac_client(&mut m, 2, [(STA_B_MAC, FREQ_2412), (STA_C_MAC, FREQ_5180)], FREQ_5180);

        let (acked, out) = tx_tods(&mut m, bssid, src, MacAddress::new(BROADCAST_MAC), FREQ_5180);
        assert!(acked);
        assert_eq!(out.len(), 2);
        assert_eq!(out.iter().filter(|(id, _)| *id == 2).count(), 1);
        assert!(out.iter().all(|(_, pkt)| decode_rx_freq(pkt) == Some(FREQ_5180)));
    }

    #[test]
    fn test_transmit_acks_and_delivers_zero_freq_unicast() {
        let mut m = mock_medium();
        let src = add_station(&mut m, 1, STA_A_MAC, Some(FREQ_2412));
        let peer = add_station(&mut m, 2, STA_B_MAC, Some(FREQ_5180));
        let (acked, out) = tx_peer(&mut m, peer, src, 0);
        assert!(acked);
        assert_single_rx(&out, 2, 0);
    }

    fn setup_medium_with_same_freq_vifs(
        first_mac: MacAddress,
        first_activity: TxActivity,
        second_mac: MacAddress,
        second_activity: TxActivity,
    ) -> Medium<TestKeyStore> {
        let (mut medium, key_store) = test_medium();
        key_store.add_bssid(MacAddress::new(HOSTED_BSSID));
        medium.add(1);

        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x00]);
        let mut sta_first = Station::new(1, first_mac, hwsim_addr);
        sta_first.update_freq(FREQ_2437);
        let mut sta_second = Station::new(1, second_mac, hwsim_addr);
        sta_second.update_freq(FREQ_2437);
        medium.stations.insert(first_mac, sta_first);
        medium.stations.insert(second_mac, sta_second);

        let client = medium.clients.get_mut(&1).unwrap();
        client.record_tx(first_mac, first_activity, FREQ_2437, TX_TEST_CLOCK_BASE);
        client.record_tx(
            second_mac,
            second_activity,
            FREQ_2437,
            TX_TEST_CLOCK_BASE + Duration::from_millis(10),
        );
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
        medium.route_infra_packet(ieee80211, None, TX_TEST_CLOCK_BASE).unwrap();
        let out_queue: Vec<_> = medium.drain_guest_packets().collect();

        assert_eq!(out_queue.len(), 1);
        assert_eq!(out_queue[0].0, 1);
        let msg = HwsimMsg::decode_full(&out_queue[0].1).unwrap();
        let emitted = HwsimFrame::parse(&msg).unwrap();
        assert_eq!(emitted.ieee80211.get_destination(), wlan0_mac);
    }

    fn transmit_from_peer_and_expect_client1_dst(
        medium: &mut Medium<TestKeyStore>,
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

        medium.transmit(&frame, ieee80211, TX_TEST_CLOCK_BASE).unwrap();
        let out_queue: Vec<_> = medium.drain_guest_packets().collect();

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
    fn test_resolve_targets_non_hosted_from_ds_mdns_prefers_non_hosted_vif_over_newer_wlan0() {
        const NON_HOSTED_BSSID: [u8; 6] = [0x02, 0x99, 0x88, 0x77, 0x66, 0x55];

        let wlan0_mac = MacAddress::new([0x02, 0x10, 0x00, 0x00, 0x01, 0x01]);
        let p2p_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x10]);
        let medium = setup_medium_with_same_freq_vifs(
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

        let resolved = medium.resolve_targets(
            &MacAddress::new(MAC_MDNS_IPV4),
            Medium::<TestKeyStore>::multicast_target_preference(&fromds_mdns, false),
        );
        assert_eq!(resolved.len(), 1);
        assert_eq!((resolved[0].client_id, resolved[0].addr), (1, p2p_mac));
    }

    #[test]
    fn test_transmit_non_hosted_from_ds_mdns_preserves_multicast_destination() {
        const NON_HOSTED_BSSID: [u8; 6] = [0x02, 0x99, 0x88, 0x77, 0x66, 0x55];

        let p2p_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x10]);
        let wlan0_mac = MacAddress::new([0x02, 0x10, 0x00, 0x00, 0x01, 0x01]);
        let mut medium = setup_medium_with_same_freq_vifs(
            p2p_mac,
            TxActivity::Other,
            wlan0_mac,
            TxActivity::HostedAp,
        );
        add_station(&mut medium, 2, NON_HOSTED_BSSID, Some(FREQ_2437));

        let (acked, out_queue) = tx_data(
            &mut medium,
            FC_FROM_DS_BIT,
            MacAddress::new(MAC_MDNS_IPV4),
            MacAddress::new(NON_HOSTED_BSSID),
            MacAddress::new(PEER_MAC),
            FREQ_2437,
        );
        assert!(acked);
        assert_eq!(out_queue.len(), 1);
        assert_eq!(out_queue[0].0, 1);
        let decoded = HwsimFrame::parse(&HwsimMsg::decode_full(&out_queue[0].1).unwrap()).unwrap();
        assert_eq!(decoded.ieee80211.get_destination(), MacAddress::new(MAC_MDNS_IPV4));
    }

    #[test]
    fn test_guest_hotspot_tods_ack_and_routing() {
        const GUEST_AP_MAC: [u8; 6] = [0x02, 0x30, 0x40, 0x50, 0x01, 0x01];
        const GUEST_CLIENT_A_MAC: [u8; 6] = [0x02, 0x30, 0x40, 0x50, 0x01, 0x02];
        const GUEST_CLIENT_B_MAC: [u8; 6] = [0x02, 0x30, 0x40, 0x50, 0x01, 0x03];
        const GUEST_EXTERNAL_MAC: [u8; 6] = [0x02, 0x30, 0x40, 0x50, 0x01, 0xFE];

        let cases = [
            ("unicast_peer_on_channel", GUEST_CLIENT_B_MAC, true, FREQ_5180, true, vec![1]),
            ("unknown_unicast_on_channel", GUEST_EXTERNAL_MAC, true, FREQ_5180, true, vec![1]),
            ("disabled_ap_nacks", BROADCAST_MAC, false, FREQ_5180, false, vec![]),
            ("off_channel_ap_nacks", BROADCAST_MAC, true, FREQ_2412, false, vec![1]),
        ];

        for (label, addr3, ap_enabled, ap_freq, expected_ack, expected_rx) in cases {
            let mut medium = mock_medium();
            add_station(&mut medium, 1, GUEST_AP_MAC, Some(ap_freq));
            add_station(&mut medium, 2, GUEST_CLIENT_A_MAC, Some(FREQ_5180));
            add_station(&mut medium, 3, GUEST_CLIENT_B_MAC, Some(FREQ_5180));
            medium.set_enabled(1, ap_enabled);

            let (acked, out) = tx_data(
                &mut medium,
                FC_TO_DS_BIT | FC_PROTECTED_BIT,
                MacAddress::new(GUEST_AP_MAC),
                MacAddress::new(GUEST_CLIENT_A_MAC),
                MacAddress::new(addr3),
                FREQ_5180,
            );
            assert_eq!(acked, expected_ack, "{label}");
            let actual_rx: Vec<u32> = out.iter().map(|(id, _)| *id).collect();
            assert_eq!(actual_rx, expected_rx, "{label}");
        }
    }

    #[test]
    fn test_guest_hotspot_fromds_multicast_skips_sibling_vif_on_same_radio() {
        let mut medium = mock_medium();
        add_dual_mac_client(
            &mut medium,
            1,
            [(STA_A_MAC, FREQ_2412), (STA_B_MAC, FREQ_5180)],
            FREQ_5180,
        );
        add_station(&mut medium, 2, STA_C_MAC, Some(FREQ_5180));

        for (label, dst) in [("broadcast", BROADCAST_MAC), ("mdns_ipv4", MAC_MDNS_IPV4)] {
            let (acked, out) = tx_data(
                &mut medium,
                FC_FROM_DS_BIT,
                MacAddress::new(dst),
                MacAddress::new(STA_B_MAC),
                MacAddress::new(STA_C_MAC),
                FREQ_5180,
            );
            assert!(acked, "{label}");
            assert_eq!(out.len(), 1, "{label}");
            assert_eq!(out[0].0, 2, "{label}");
        }
    }

    #[test]
    fn test_guest_hotspot_fromds_multicast_dedups_dual_freq_receiver_radio() {
        let mut medium = mock_medium();
        add_station(&mut medium, 1, STA_C_MAC, Some(FREQ_5180));
        add_dual_mac_client(
            &mut medium,
            2,
            [(STA_A_MAC, FREQ_2412), (STA_B_MAC, FREQ_5180)],
            FREQ_5180,
        );

        for (label, dst) in [("broadcast", BROADCAST_MAC), ("mdns_ipv4", MAC_MDNS_IPV4)] {
            let (acked, out) = tx_data(
                &mut medium,
                FC_FROM_DS_BIT,
                MacAddress::new(dst),
                MacAddress::new(STA_C_MAC),
                MacAddress::new(STA_B_MAC),
                FREQ_5180,
            );
            assert!(acked, "{label}");
            assert_single_rx(&out, 2, FREQ_5180);
        }
    }

    #[test]
    fn test_guest_hotspot_fromds_multicast_skips_tx_radio_on_addr2_reuse() {
        const RADIO_A_HWSIM: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x22, 0x01];
        const RADIO_B_HWSIM: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x22, 0x02];
        let mut medium = mock_medium();
        medium.add(1);
        for (addr, hwsim) in [(STA_A_MAC, RADIO_A_HWSIM), (STA_B_MAC, RADIO_B_HWSIM)] {
            let mut sta = Station::new(1, MacAddress::new(addr), MacAddress::new(hwsim));
            sta.update_freq(FREQ_5180);
            medium.stations.insert(sta.addr, sta);
        }

        let radio_b = MacAddress::new(RADIO_B_HWSIM);
        let fc = ((FrameType::Data as u16) << 2)
            | (u16::from(u8::from(DataSubType::Data)) << FC_SUBTYPE_SHIFT)
            | FC_FROM_DS_BIT;
        for (label, dst) in [("broadcast", BROADCAST_MAC), ("mdns_ipv4", MAC_MDNS_IPV4)] {
            let ieee = make_hdr(fc, dst, STA_A_MAC, STA_C_MAC);
            let msg = create_hwsim_msg_from_frame(
                &ieee,
                &MacAddress::new(dst),
                FREQ_5180,
                Some(&radio_b),
            )
            .unwrap();
            let frame = HwsimFrame::parse(&msg).unwrap();
            let acked = medium.transmit(&frame, &ieee, TX_TEST_CLOCK_BASE).unwrap();
            let out: Vec<_> = medium.drain_guest_packets().collect();
            assert!(acked, "{label}");
            assert_eq!(out.len(), 1, "{label}");
            let rx_msg = HwsimMsg::decode_full(&out[0].1).unwrap();
            let attrs = netsim_packets::HwsimAttrSet::parse(&rx_msg.attributes).unwrap();
            assert_eq!(
                (out[0].0, attrs.receiver, attrs.freq),
                (1, Some(MacAddr::new(RADIO_A_HWSIM)), Some(FREQ_5180)),
                "{label}"
            );
        }
    }
}
