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

use std::time::Duration;

use bytes::Bytes;
use netsim_packets::{
    DataSubType, HwsimCmd, HwsimFrame, HwsimMsg, HwsimMsgHdr, Ieee80211, MacAddress, NlMsgHdr,
};
use tracing::debug;

use crate::{
    ApFtmTarget, ApUplinkFrame, KeyStore,
    error::{WifiError, WifiResult},
    ftm,
    medium::{
        core::Medium,
        tx_packet_state::{GuestPacketOutcome, InfraTarget, PendingApFtm, TxPacketState},
        utils,
    },
    pmsr,
};

const PAE_GROUP_ADDR: MacAddress = MacAddress::new([0x01, 0x80, 0xc2, 0x00, 0x00, 0x03]);

fn is_eapol_or_log(frame: &Ieee80211) -> bool {
    frame.is_eapol().unwrap_or_else(|error| {
        debug!(%error, "Failed to get ether type for is_eapol()");
        false
    })
}

// Packets flowing from Guest (Source) to Medium
impl<K: KeyStore> Medium<K> {
    /// Main entry point for processing RX packets from a guest (radio).
    ///
    /// # Flow
    /// 1. **Parse & Stats**: Validates `HwsimFrame` and updates RX statistics.
    /// 2. **Station Tracking**: Updates the known state (frequency, etc.) of
    ///    the source station.
    /// 3. **Decryption**: Attempts to decrypt the frame if a key session
    ///    exists.
    /// 4. **Routing**: Determines where the packet should go (`ap`, `slirp`,
    ///    `stations`).
    fn resolve_tx_packet(
        &mut self,
        client_id: u32,
        packet: &[u8],
        now: Duration,
    ) -> WifiResult<TxPacketState> {
        // 1. Parse & Stats
        let frame = utils::parse_hwsim_frame(packet, client_id).map_err(|e| {
            WifiError::Client(Box::from(format!("error validate for client {client_id}: {e}")))
        })?;

        if self.debug.debug_no_traffic {
            return Ok(TxPacketState {
                infra_target: InfraTarget::None,
                stations: false,
                is_hosted_ap_nullfunc: false,
                frame,
                plaintext_ieee80211: None,
                plaintext_bytes: None,
            });
        }

        self.wifi_stats.incr_hwsim_frames_rx();

        // 2. Station Tracking
        self.upsert_station(client_id, &frame).map_err(|e| {
            WifiError::Client(Box::from(format!(
                "error upsert station for client {client_id}: {e}"
            )))
        })?;

        if let Some(freq) = frame.attrs.freq.filter(|&freq| freq != 0) {
            let tx_addr = frame.ieee80211.get_addr2();
            if let Some(sta) = self.stations.get_mut(&tx_addr) {
                sta.update_freq(freq);
            }
            if let Some(activity) = self.classify_tx_activity(&frame.ieee80211)
                && let Some(client) = self.clients.get_mut(&client_id)
            {
                client.record_tx_for(frame.attrs.transmitter, tx_addr, activity, freq, now);
            }
        }

        // 3. Decryption
        let (plaintext_bytes, plaintext_ieee80211) = self.try_decrypt_frame(&frame.ieee80211);

        // 4. Routing
        let wire_frame = &frame.ieee80211;
        let routing_frame = plaintext_ieee80211.as_ref().unwrap_or(wire_frame);
        if routing_frame.is_mgmt() {
            self.wifi_stats.incr_mgmt_frames_rx();
        }
        let src_mac = routing_frame.get_source();
        let hosted_policy = wire_frame.get_bssid().and_then(|bssid| {
            self.key_store
                .hosted_rx_policy(&src_mac, &bssid, frame.transmitter)
                .map(|policy| (bssid, policy))
        });
        let bssid_is_hosted = hosted_policy.is_some();
        let undecrypted_hosted_protected = bssid_is_hosted
            && wire_frame.is_data()
            && wire_frame.needs_decryption()
            && plaintext_ieee80211.is_none();
        let active_hosted_policy = hosted_policy.filter(|_| !undecrypted_hosted_protected);
        let known_to_ap_eapol = (active_hosted_policy.is_some()
            && routing_frame.is_data()
            && routing_frame.is_payload_bearing_data()
            && routing_frame.is_to_ap())
        .then(|| is_eapol_or_log(routing_frame));
        let drop_hosted_data = active_hosted_policy.is_some_and(|(bssid, policy)| {
            if !routing_frame.is_data() {
                return false;
            }
            let Some(is_eapol) = known_to_ap_eapol else {
                return true;
            };
            if is_eapol {
                let dest = routing_frame.get_destination();
                dest != bssid && dest != PAE_GROUP_ADDR
            } else {
                policy.is_uplink_port_blocked
                    || (!wire_frame.needs_decryption() && policy.is_secure)
            }
        });
        let (infra_target, stations) = if undecrypted_hosted_protected || drop_hosted_data {
            (InfraTarget::None, false)
        } else {
            self.determine_routes(client_id, routing_frame, bssid_is_hosted, known_to_ap_eapol)
        };
        let is_hosted_ap_nullfunc = active_hosted_policy.is_some_and(|(_, policy)| {
            routing_frame.is_data()
                && routing_frame.is_to_ap()
                && (routing_frame.stype() == u8::from(DataSubType::Nodata)
                    || routing_frame.is_qos_nodata())
                && routing_frame.as_bytes().len() == routing_frame.hdr_length()
                && (!policy.is_uplink_port_blocked || policy.is_associated)
        });

        if let Some((bssid, policy)) = active_hosted_policy {
            let open_bssid = !policy.requires_controlled_port;
            let to_slirp_or_open_nodata = infra_target == InfraTarget::Slirp
                || (is_hosted_ap_nullfunc
                    && open_bssid
                    && !self.debug.debug_no_network
                    && self.enabled(client_id).unwrap_or(false));
            let updated_station_bssid = to_slirp_or_open_nodata && !policy.station_bssid_current;
            if updated_station_bssid {
                self.key_store.set_station_bssid(src_mac, bssid);
            }
            if let Some(hwsim_addr) = frame.transmitter
                && !policy.is_uplink_port_blocked
                && (plaintext_ieee80211.is_some() || !policy.is_secure)
                && (to_slirp_or_open_nodata
                    || (infra_target == InfraTarget::Ap && routing_frame.is_data()))
                && (updated_station_bssid || !policy.hwsim_alias_current)
            {
                self.key_store.set_hwsim_alias_if_same_bssid(hwsim_addr, src_mac, bssid);
            }
        }

        Ok(TxPacketState {
            infra_target,
            stations,
            is_hosted_ap_nullfunc,
            frame,
            plaintext_ieee80211,
            plaintext_bytes,
        })
    }

    /// Attempts to decrypt the 802.11 frame using the shared key store.
    fn try_decrypt_frame(&self, ieee80211: &Ieee80211) -> (Option<Bytes>, Option<Ieee80211>) {
        if let Some(bytes) = self.key_store.try_decrypt(ieee80211) {
            match Ieee80211::decode(&bytes) {
                Ok(parsed) => (Some(Bytes::from(bytes)), Some(parsed)),
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        }
    }

    /// Routes the packet to the appropriate destinations (AP, Slirp, Stations).
    ///
    /// Returns `(InfraTarget, stations)`.
    fn determine_routes(
        &mut self,
        client_id: u32,
        ieee80211: &Ieee80211,
        bssid_is_hosted: bool,
        known_to_ap_eapol: Option<bool>,
    ) -> (InfraTarget, bool) {
        let dest_addr = ieee80211.get_destination();
        let mut infra_target = InfraTarget::None;
        let mut stations = false;

        // --- Stations (Loopback / Peer-to-Peer) ---
        if self.contains_station(&dest_addr) {
            if !self.debug.debug_no_wmedium {
                stations = true;
            }
            return (infra_target, stations);
        }

        if dest_addr.is_multicast()
            && !(self.debug.debug_no_wmedium
                || (self.debug.debug_no_mdns_wmedium && dest_addr.is_mdns()))
        {
            stations = true;
        }

        // --- AP & Slirp ---

        // Check BSSID match for Infrastructure frames against ALL active APs
        if let Some(bssid) = ieee80211.get_bssid()
            && (ieee80211.is_data() || !bssid.is_multicast())
            && !bssid_is_hosted
        {
            if !dest_addr.is_multicast()
                && dest_addr.bytes != [0; 6]
                && !self.debug.debug_no_wmedium
            {
                stations = true;
            }
            return (infra_target, stations);
        }

        if ieee80211.is_data() {
            if ieee80211.is_to_ap() {
                // ToDS frames (Station -> AP)
                let is_eapol = known_to_ap_eapol.unwrap_or_else(|| is_eapol_or_log(ieee80211));
                if is_eapol {
                    return (InfraTarget::Ap, false);
                }
                if ieee80211.is_payload_bearing_data() {
                    // Check if should go to Slirp
                    if self.debug.debug_no_network
                        || (self.debug.debug_no_guest_to_host_mdns && dest_addr.is_mdns())
                    {
                        infra_target = InfraTarget::None;
                    } else if self.enabled(client_id).unwrap_or(false) {
                        infra_target = InfraTarget::Slirp;
                    } else {
                        // If client disabled, only multicast or own-BSSID traffic?
                        if dest_addr.is_multicast() || self.key_store.has_bssid(&dest_addr) {
                            infra_target = InfraTarget::Slirp;
                        }
                    }
                }
            }
        } else {
            // Management or Control Frames
            let addr1 = ieee80211.get_addr1(); // Destination/RA
            if addr1.is_multicast() || addr1.is_broadcast() || self.key_store.has_bssid(&addr1) {
                infra_target = InfraTarget::Ap;
            }
        }

        if infra_target == InfraTarget::None
            && !dest_addr.is_multicast()
            && dest_addr.bytes != [0; 6]
            && !self.debug.debug_no_wmedium
            && !bssid_is_hosted
        {
            stations = true;
        }

        (infra_target, stations)
    }

    pub(super) fn is_hosted_ap_frame(&self, ieee80211: &Ieee80211) -> bool {
        ieee80211.get_bssid().is_some_and(|b| self.key_store.has_bssid(&b))
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn resolve_tx_packet_for_testing(
        &mut self,
        client_id: u32,
        packet: &[u8],
        now: Duration,
    ) -> WifiResult<()> {
        std::hint::black_box(self.resolve_tx_packet(client_id, packet, now)?);
        Ok(())
    }

    /// Processes an inbound packet from a guest Wi-Fi radio synchronously.
    ///
    /// Populates the guest, AP, and infra outbound queues, returning
    /// [`GuestPacketOutcome::PendingApFtm`] when an unencrypted unicast FTM
    /// Request targets an AP BSSID whose live position/state must be queried
    /// asynchronously via [`Self::complete_ap_ftm`].
    pub fn handle_guest_packet(
        &mut self,
        client_id: u32,
        packet: &[u8],
        now: Duration,
    ) -> GuestPacketOutcome {
        if self.try_handle_hwsim_control(client_id, packet) {
            return GuestPacketOutcome::Done;
        }

        let tx_state = match self.resolve_tx_packet(client_id, packet, now) {
            Ok(state) => state,
            Err(e) => {
                self.wifi_stats.log_and_incr_err_count(&e);
                return GuestPacketOutcome::Done;
            }
        };

        let ack_pos = self.guest_tx_queue.len();
        let acked = self.enabled(client_id).unwrap_or(false)
            && (!matches!(tx_state.infra_target, InfraTarget::None)
                || tx_state.is_hosted_ap_nullfunc);

        let mut queue_infra = false;
        match tx_state.infra_target {
            InfraTarget::Ap => {
                let frame = tx_state.ieee80211();
                if ftm::is_ftm_action_frame(frame) {
                    if frame.get_destination().is_multicast() {
                        debug!("Ignoring multicast FTM request from chip {client_id}");
                        self.ack_and_deliver_ftm(
                            client_id,
                            &tx_state.frame,
                            acked,
                            Vec::new(),
                            now,
                        );
                        return GuestPacketOutcome::Done;
                    }
                    return GuestPacketOutcome::PendingApFtm(Box::new(PendingApFtm {
                        client_id,
                        tx_state,
                        acked,
                        now,
                    }));
                }
                debug!("ROUTING: Guest -> AP");
                self.ap_tx_queue.push_back(ApUplinkFrame {
                    frame: tx_state.ieee80211_bytes(),
                    hwsim_addr: tx_state.frame.transmitter,
                });
            }
            InfraTarget::Slirp => {
                debug!("ROUTING: Guest -> Infra");
                queue_infra = true;
            }
            InfraTarget::None => {
                if self.try_intercept_p2p_ftm(client_id, &tx_state, now) {
                    return GuestPacketOutcome::Done;
                }
            }
        }

        self.finish_tx_after_infra(client_id, &tx_state, acked, ack_pos, now);
        if queue_infra {
            self.infra_tx_queue.push_back((client_id, tx_state.into_ieee80211()));
        }
        GuestPacketOutcome::Done
    }

    /// Completes TX processing for a [`PendingApFtm`] once the async caller has
    /// resolved the destination AP state (or `None` if no hosted AP matched).
    pub fn complete_ap_ftm(&mut self, pending: Box<PendingApFtm>, ap: Option<ApFtmTarget>) {
        if let Some(ap) = ap {
            let (acked, responses) = self.resolve_ap_ftm_responses(
                pending.client_id,
                pending.tx_state.ieee80211(),
                &ap,
                pending.acked,
            );
            self.ack_and_deliver_ftm(
                pending.client_id,
                &pending.tx_state.frame,
                acked,
                responses,
                pending.now,
            );
            return;
        }

        debug!("ROUTING: Guest -> AP");
        let ack_pos = self.guest_tx_queue.len();
        self.ap_tx_queue.push_back(ApUplinkFrame {
            frame: pending.tx_state.ieee80211_bytes(),
            hwsim_addr: pending.tx_state.frame.transmitter,
        });
        self.finish_tx_after_infra(
            pending.client_id,
            &pending.tx_state,
            pending.acked,
            ack_pos,
            pending.now,
        );
    }

    fn try_handle_hwsim_control(&mut self, client_id: u32, packet: &[u8]) -> bool {
        // Fast path: inspect HwsimMsgHdr to handle control commands without
        // decoding attributes for standard frames.
        let Some((hwsim_hdr, attrs)) = packet
            .get(NlMsgHdr::SIZE..)
            .and_then(|rest| HwsimMsgHdr::parse(rest).zip(rest.get(HwsimMsgHdr::SIZE..)))
        else {
            return false;
        };

        match hwsim_hdr.hwsim_cmd {
            HwsimCmd::StartPmsr => {
                if let Ok(hwsim_msg) = HwsimMsg::decode_full(packet) {
                    let initiator_pos = self
                        .clients
                        .get(&client_id)
                        .filter(|c| c.enabled)
                        .map(|c| c.ranging_position);
                    if let Some(resp) =
                        pmsr::handle_start_pmsr(&hwsim_msg, client_id, initiator_pos, |peer_mac| {
                            self.pmsr_peer_position(client_id, peer_mac)
                        })
                    {
                        self.guest_tx_queue.push((client_id, resp));
                    }
                    return true;
                }
                false
            }
            HwsimCmd::AbortPmsr => true,
            HwsimCmd::AddMacAddr => {
                if let Err(e) = self.add_mac_addr(client_id, attrs) {
                    self.wifi_stats.log_and_incr_err_count(&e);
                }
                true
            }
            HwsimCmd::DelMacAddr => {
                if let Err(e) = self.del_mac_addr(client_id, attrs) {
                    self.wifi_stats.log_and_incr_err_count(&e);
                }
                true
            }
            _ => false,
        }
    }

    fn try_intercept_p2p_ftm(
        &mut self,
        client_id: u32,
        tx_state: &TxPacketState,
        now: Duration,
    ) -> bool {
        let frame = tx_state.ieee80211();
        if !tx_state.stations || ftm::parse_ftm_request(frame).is_none() {
            return false;
        }
        let Some(peer_id) = self.get_station_chip_id(&frame.get_destination()) else {
            return false;
        };
        let (Some(initiator), Some(responder)) =
            (self.clients.get(&client_id), self.clients.get(&peer_id))
        else {
            return false;
        };
        let acked = initiator.enabled
            && responder.enabled
            && responder.is_reachable_on_freq(tx_state.frame.attrs.freq, now);
        let responses = if acked {
            debug!("Simulated FTM Response from {peer_id} to {client_id}");
            ftm::handle_ftm_request(frame, &initiator.ranging_position, &responder.ranging_position)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.ack_and_deliver_ftm(client_id, &tx_state.frame, acked, responses, now);
        true
    }

    fn resolve_ap_ftm_responses(
        &self,
        client_id: u32,
        frame: &Ieee80211,
        ap: &ApFtmTarget,
        acked: bool,
    ) -> (bool, Vec<Bytes>) {
        if !acked || !ap.enabled {
            return (false, Vec::new());
        }
        let src = frame.get_source();
        if self.get_station_chip_id(&src) != Some(client_id) {
            debug!(
                "FTM request source {src} is not owned by chip {client_id}; suppressing AP FTM response"
            );
            return (false, Vec::new());
        }
        if !ap.ftm_responder_enabled {
            return (true, Vec::new());
        }
        let Some(initiator) = self.clients.get(&client_id) else {
            debug!("Unknown initiator chip {client_id} for FTM; sending ACK only");
            return (true, Vec::new());
        };
        let Some(responses) =
            ftm::handle_ftm_request(frame, &initiator.ranging_position, &ap.position)
        else {
            debug!("Truncated FTM request for {:?}; sending ACK only", ap.bssid);
            return (true, Vec::new());
        };
        debug!(
            "Simulated {} AP FTM Response(s) from {:?} to {client_id}",
            responses.len(),
            ap.bssid
        );
        (true, responses)
    }

    fn ack_and_deliver_ftm(
        &mut self,
        client_id: u32,
        frame: &HwsimFrame,
        acked: bool,
        responses: Vec<Bytes>,
        now: Duration,
    ) {
        let res = self.ack_frame(client_id, frame, acked);
        self.wifi_stats.log_outcome(res, |_, ()| {});
        if acked {
            for resp in responses {
                let res = self.transmit_from_infra(&resp, None, now);
                self.wifi_stats.log_outcome(res, |_, ()| {});
            }
        }
    }

    fn finish_tx_after_infra(
        &mut self,
        client_id: u32,
        tx_state: &TxPacketState,
        mut acked: bool,
        ack_pos: usize,
        now: Duration,
    ) {
        if tx_state.stations {
            let res = self.transmit(&tx_state.frame, tx_state.ieee80211(), now);
            if let Ok(tx_acked) = &res {
                acked = acked || *tx_acked;
            }
            self.wifi_stats.log_outcome(res, |_, _| {});
        }
        let res = self.ack_frame(client_id, &tx_state.frame, acked);
        if res.is_ok()
            && let Some(slice) = self.guest_tx_queue.get_mut(ack_pos..)
        {
            slice.rotate_right(1);
        }
        self.wifi_stats.log_outcome(res, |_, ()| {});
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use bytes::Bytes;
    use netsim_packets::*;
    use zerocopy::IntoBytes;

    use super::PAE_GROUP_ADDR;
    use crate::{
        DebugArgs, GuestPacketOutcome, HostedRxPolicy,
        key_store::testing::{KeyStoreCall, TestKeyStore},
        medium::{core::Medium, tx_packet_state::InfraTarget, utils::create_hwsim_msg_from_frame},
        stats::WifiStats,
    };

    const FREQ_2412: u32 = 2412;
    const T0: Duration = Duration::from_secs(1);
    const REASSOC_REQ_FIXED_FIELDS_LEN: usize = 10;
    const FC_TO_DS: u16 = 0x0100;
    const FC_FROM_DS: u16 = 0x0200;
    const FC_TO_DS_PROTECTED: u16 = 0x4100;
    const LLC_SNAP_EAPOL_START: [u8; 12] =
        [0xAA, 0xAA, 0x03, 0x00, 0x00, 0x00, 0x88, 0x8E, 0x01, 0x01, 0x00, 0x00];
    const QOS_CTRL_EMPTY: [u8; 2] = [0x00, 0x00];
    const HOSTED_BSSID: MacAddress = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
    const OTHER_BSSID: MacAddress = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x02]);
    const BROADCAST_ADDR: MacAddress = MacAddress::new([0xFF; 6]);
    const STA_R1: MacAddress = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x01]);
    const STA_R2: MacAddress = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x02]);
    const PEER_DST: MacAddress = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x00, 0xfe]);
    const HWSIM_ADDR: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);
    const ASSOC_REQ_BODY: [u8; 4] = [0x11, 0x04, 10, 0]; // caps 0x0411, listen_interval 10
    const MIN_IPV4_PAYLOAD_LEN: usize = 46;

    const fn fc(frame_type: FrameType, stype: u8, flags: u16) -> u16 {
        ((frame_type as u16) << 2) | ((stype as u16) << 4) | flags
    }

    const fn fc_data(stype: DataSubType, flags: u16) -> u16 {
        fc(FrameType::Data, stype as u8, flags)
    }

    fn hwsim_bytes(ieee: &Ieee80211, bssid: &MacAddress) -> Bytes {
        let msg = create_hwsim_msg_from_frame(ieee, bssid, FREQ_2412, Some(&HWSIM_ADDR)).unwrap();
        Bytes::from(msg.encode_to_vec().unwrap())
    }

    fn assert_tx_eapol(
        medium: &mut Medium<TestKeyStore>,
        sta: MacAddress,
        dst: MacAddress,
        target: InfraTarget,
    ) {
        let eth_hdr = EthernetFrame::new(dst, sta, ether_type::EAPOL);
        let eapol = EapolHeader::new(EAPOL_VERSION, EAPOL_TYPE_KEY, 0);
        let eth = [eth_hdr.as_bytes(), eapol.as_bytes()].concat();
        let ieee = Ieee80211::from_ieee8023(&eth, HOSTED_BSSID, FrameDirection::ToAp, 1).unwrap();
        let state = medium
            .resolve_tx_packet(1, &hwsim_bytes(&ieee, &HOSTED_BSSID), Duration::ZERO)
            .unwrap();
        assert_eq!(state.infra_target, target);
        assert!(!state.stations);
    }

    fn test_medium_with_debug(debug: DebugArgs) -> (Medium<TestKeyStore>, TestKeyStore) {
        let key_store = TestKeyStore::new();
        let wifi_stats = WifiStats::new();
        let medium = Medium::new(key_store.clone(), wifi_stats, Arc::new(debug));
        (medium, key_store)
    }

    fn build_nodata_bytes(
        sta_mac: &MacAddress,
        target_bssid: &MacAddress,
        hwsim_addr: &MacAddress,
    ) -> Bytes {
        let null_frame = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: u8::from(DataSubType::Nodata),
            destination: *target_bssid,
            source: *sta_mac,
            bssid: *target_bssid,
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
        };
        let ieee: Ieee80211 = null_frame.try_into().unwrap();
        let msg =
            create_hwsim_msg_from_frame(&ieee, target_bssid, FREQ_2412, Some(hwsim_addr)).unwrap();
        Bytes::from(msg.encode_to_vec().unwrap())
    }

    #[test]
    fn test_resolve_tx_packet_hosted_to_ds_nodata_registers_bssid() {
        let hosted_bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let sta_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.add_bssid(hosted_bssid);
        medium.add(1);

        let bytes = build_nodata_bytes(&sta_mac, &hosted_bssid, &hwsim_addr);
        let state = medium.resolve_tx_packet(1, &bytes, Duration::ZERO).unwrap();

        assert!(state.is_hosted_ap_nullfunc);
        assert_eq!(
            key_store.take_calls(),
            vec![
                KeyStoreCall::SetStationBssid { sta_addr: sta_mac, bssid: hosted_bssid },
                KeyStoreCall::SetHwsimAliasIfSameBssid {
                    hwsim_addr,
                    sta_addr: sta_mac,
                    bssid: hosted_bssid,
                },
            ]
        );
    }

    #[test]
    fn test_resolve_tx_packet_unhosted_to_ds_nodata_ignores_bssid() {
        let hosted_bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let unhosted_bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x02]);
        let sta_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.add_bssid(hosted_bssid);
        medium.add(1);

        let bytes = build_nodata_bytes(&sta_mac, &unhosted_bssid, &hwsim_addr);
        let state = medium.resolve_tx_packet(1, &bytes, Duration::ZERO).unwrap();

        assert!(!state.is_hosted_ap_nullfunc);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_disabled_client_nodata_ignores_bssid() {
        let hosted_bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let sta_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.add_bssid(hosted_bssid);
        medium.add(1);
        medium.set_enabled(1, false);

        let bytes = build_nodata_bytes(&sta_mac, &hosted_bssid, &hwsim_addr);
        medium.resolve_tx_packet(1, &bytes, Duration::ZERO).unwrap();

        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_no_network_nodata_ignores_bssid() {
        let hosted_bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let sta_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let (mut medium, key_store) =
            test_medium_with_debug(DebugArgs { debug_no_network: true, ..Default::default() });
        key_store.add_bssid(hosted_bssid);
        medium.add(1);

        let bytes = build_nodata_bytes(&sta_mac, &hosted_bssid, &hwsim_addr);
        medium.resolve_tx_packet(1, &bytes, Duration::ZERO).unwrap();

        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_dropped_non_nodata_to_ds_ignores_bssid() {
        let hosted_bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let sta_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let mdns_mac = MacAddress::new([0x01, 0x00, 0x5e, 0x00, 0x00, 0xfb]);

        let (mut medium, key_store) = test_medium_with_debug(DebugArgs {
            debug_no_guest_to_host_mdns: true,
            ..Default::default()
        });
        key_store.add_bssid(hosted_bssid);
        medium.add(1);

        let to_ap = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: u8::from(DataSubType::Data),
            destination: mdns_mac,
            source: sta_mac,
            bssid: hosted_bssid,
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: None,
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![0x12, 0x34],
        };
        let ieee: Ieee80211 = to_ap.try_into().unwrap();
        let msg = create_hwsim_msg_from_frame(&ieee, &hosted_bssid, FREQ_2412, Some(&hwsim_addr))
            .unwrap();
        let bytes = Bytes::from(msg.encode_to_vec().unwrap());
        medium.resolve_tx_packet(1, &bytes, Duration::ZERO).unwrap();

        assert!(key_store.take_calls().is_empty());
    }

    fn build_mgmt_bytes(
        fc: u16,
        sta_mac: &MacAddress,
        target_bssid: &MacAddress,
        hwsim_addr: &MacAddress,
        body: &[u8],
    ) -> Bytes {
        let header = MacHeader3Addr::new(
            FrameControl::new(fc),
            0,
            *target_bssid,
            *sta_mac,
            *target_bssid,
            SequenceControl::new(0),
        );
        let raw = [header.as_bytes(), body].concat();
        let ieee = Ieee80211::decode(&raw).unwrap();
        let msg =
            create_hwsim_msg_from_frame(&ieee, target_bssid, FREQ_2412, Some(hwsim_addr)).unwrap();
        Bytes::from(msg.encode_to_vec().unwrap())
    }

    #[test]
    fn test_resolve_tx_packet_preserves_hwsim_alias_on_candidate_auth() {
        const FC_MGMT_AUTH: u16 = 0x00B0;
        const OPEN_AUTH_SEQ1_BODY: [u8; 6] = [0x00, 0x00, 0x01, 0x00, 0x00, 0x00];
        let old_bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let candidate_bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x02]);
        let sta_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.add_bssid(old_bssid);
        key_store.add_bssid(candidate_bssid);
        medium.add(1);

        let initial_bytes = build_nodata_bytes(&sta_mac, &old_bssid, &hwsim_addr);
        medium.resolve_tx_packet(1, &initial_bytes, Duration::ZERO).unwrap();
        let _ = key_store.take_calls();

        let auth_bytes = build_mgmt_bytes(
            FC_MGMT_AUTH,
            &sta_mac,
            &candidate_bssid,
            &hwsim_addr,
            &OPEN_AUTH_SEQ1_BODY,
        );
        medium.resolve_tx_packet(1, &auth_bytes, Duration::ZERO).unwrap();

        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_handle_guest_packet_queues_hwsim_addr_on_assoc_request() {
        const FC_MGMT_ASSOC_REQ: u16 = 0x0000;
        const ASSOC_REQ_BODY: [u8; 4] = [0x11, 0x04, 0x0a, 0x00];
        let bssid = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let sta_mac = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.add_bssid(bssid);
        medium.add(1);

        let assoc_bytes =
            build_mgmt_bytes(FC_MGMT_ASSOC_REQ, &sta_mac, &bssid, &hwsim_addr, &ASSOC_REQ_BODY);
        assert!(matches!(
            medium.handle_guest_packet(1, &assoc_bytes, Duration::ZERO),
            GuestPacketOutcome::Done
        ));

        let uplink = medium.pop_ap_frame().expect("expected queued AP uplink frame");
        assert_eq!(
            Ieee80211::decode(&uplink.frame).unwrap().stype(),
            management_subtype::ASSOCIATION_REQUEST
        );
        assert_eq!(uplink.hwsim_addr, Some(hwsim_addr));
        assert!(medium.pop_ap_frame().is_none());
        assert!(key_store.take_calls().is_empty());
    }

    fn test_medium_with_roamed_hwsim_alias()
    -> (Medium<TestKeyStore>, TestKeyStore, MacAddress, MacAddress, MacAddress) {
        let bssid_1 = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let bssid_2 = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x02]);
        let sta_1 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x01]);
        let sta_2 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x02]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.add_bssid(bssid_1);
        key_store.add_bssid(bssid_2);
        medium.add(1);

        medium
            .resolve_tx_packet(
                1,
                &build_nodata_bytes(&sta_2, &bssid_2, &hwsim_addr),
                Duration::ZERO,
            )
            .unwrap();
        let _ = key_store.take_calls();

        (medium, key_store, bssid_1, sta_1, hwsim_addr)
    }

    fn assert_prior_sta_mgmt_preserves_active_hwsim_alias(fc: u16, body: &[u8]) {
        let (mut medium, key_store, bssid_1, sta_1, hwsim_addr) =
            test_medium_with_roamed_hwsim_alias();

        let mgmt_bytes = build_mgmt_bytes(fc, &sta_1, &bssid_1, &hwsim_addr, body);
        let tx_state = medium.resolve_tx_packet(1, &mgmt_bytes, Duration::ZERO).unwrap();

        assert_eq!(tx_state.infra_target, super::InfraTarget::Ap);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_does_not_overwrite_hwsim_alias_on_disassoc() {
        const FC_MGMT_DISASSOC: u16 = 0x00A0;
        const DISASSOC_REASON_STA_LEAVING: [u8; 2] = [0x08, 0x00];
        assert_prior_sta_mgmt_preserves_active_hwsim_alias(
            FC_MGMT_DISASSOC,
            &DISASSOC_REASON_STA_LEAVING,
        );
    }

    #[test]
    fn test_resolve_tx_packet_does_not_overwrite_hwsim_alias_on_deauth() {
        const FC_MGMT_DEAUTH: u16 = 0x00C0;
        const DEAUTH_REASON_STA_LEAVING: [u8; 2] = [0x03, 0x00];
        assert_prior_sta_mgmt_preserves_active_hwsim_alias(
            FC_MGMT_DEAUTH,
            &DEAUTH_REASON_STA_LEAVING,
        );
    }

    #[test]
    fn test_resolve_tx_packet_does_not_overwrite_hwsim_alias_on_prior_sta_auth() {
        const FC_MGMT_AUTH: u16 = 0x00B0;
        const OPEN_AUTH_SEQ1_BODY: [u8; 6] = [0x00, 0x00, 0x01, 0x00, 0x00, 0x00];
        assert_prior_sta_mgmt_preserves_active_hwsim_alias(FC_MGMT_AUTH, &OPEN_AUTH_SEQ1_BODY);
    }

    #[test]
    fn test_resolve_tx_packet_delegates_same_bssid_alias_check_on_prior_sta_nodata() {
        let (mut medium, key_store, bssid_1, sta_1, hwsim_addr) =
            test_medium_with_roamed_hwsim_alias();

        let nodata_bytes = build_nodata_bytes(&sta_1, &bssid_1, &hwsim_addr);
        medium.resolve_tx_packet(1, &nodata_bytes, Duration::ZERO).unwrap();

        assert_eq!(
            key_store.take_calls(),
            vec![
                KeyStoreCall::SetStationBssid { sta_addr: sta_1, bssid: bssid_1 },
                KeyStoreCall::SetHwsimAliasIfSameBssid {
                    hwsim_addr,
                    sta_addr: sta_1,
                    bssid: bssid_1,
                },
            ]
        );
    }

    fn setup_hosted_medium(policy: HostedRxPolicy) -> (Medium<TestKeyStore>, TestKeyStore) {
        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.set_bssid_policy(HOSTED_BSSID, policy);
        medium.add(1);
        (medium, key_store)
    }

    fn setup_open_hosted_medium() -> (Medium<TestKeyStore>, TestKeyStore) {
        setup_hosted_medium(HostedRxPolicy::default())
    }

    fn raw_ieee(fc: u16, addr1: MacAddress, bssid: MacAddress, body: &[u8]) -> Ieee80211 {
        raw_ieee_3addr(fc, [addr1, STA_R2, bssid], body)
    }

    fn raw_ieee_3addr(fc: u16, [a1, a2, a3]: [MacAddress; 3], body: &[u8]) -> Ieee80211 {
        let hdr =
            MacHeader3Addr::new(FrameControl::new(fc), 0, a1, a2, a3, SequenceControl::new(0));
        Ieee80211::decode(&[hdr.as_bytes(), body].concat()).unwrap()
    }

    fn hosted_pkt(fc: u16, body: &[u8]) -> Bytes {
        hwsim_bytes(&raw_ieee(fc, HOSTED_BSSID, HOSTED_BSSID, body), &HOSTED_BSSID)
    }

    fn assoc_req_bytes(addr1: MacAddress, bssid: MacAddress) -> Bytes {
        let fc_assoc = fc(FrameType::Management, management_subtype::ASSOCIATION_REQUEST, 0);
        hwsim_bytes(&raw_ieee(fc_assoc, addr1, bssid, &ASSOC_REQ_BODY), &bssid)
    }

    fn assert_non_data_preserves_alias(pkt: Bytes, expected: InfraTarget) {
        let (mut medium, key_store) = setup_open_hosted_medium();
        assert_eq!(
            medium.resolve_tx_packet(1, &pkt, Duration::ZERO).unwrap().infra_target,
            expected
        );
        assert!(key_store.take_calls().is_empty());
    }

    fn assert_dropped_preserves_state(pkt: Bytes) {
        let (mut medium, key_store) = setup_open_hosted_medium();
        let state = medium.resolve_tx_packet(1, &pkt, Duration::ZERO).unwrap();
        assert_eq!(
            (state.infra_target, state.stations, state.is_hosted_ap_nullfunc),
            (InfraTarget::None, false, false),
        );
        assert!(!medium.contains_station(&HOSTED_BSSID));
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_control_frame_preserves_hwsim_alias() {
        let pkt = hosted_pkt(fc(FrameType::Control, 0, 0), &[]);
        assert_non_data_preserves_alias(pkt, InfraTarget::Ap);
    }

    #[test]
    fn test_resolve_tx_packet_unhosted_assoc_req_preserves_hwsim_alias() {
        let pkt = assoc_req_bytes(OTHER_BSSID, OTHER_BSSID);
        assert_non_data_preserves_alias(pkt, InfraTarget::None);
    }

    #[test]
    fn test_resolve_tx_packet_broadcast_assoc_req_preserves_hwsim_alias() {
        let pkt = assoc_req_bytes(BROADCAST_ADDR, HOSTED_BSSID);
        assert_non_data_preserves_alias(pkt, InfraTarget::Ap);
    }

    fn assert_hosted_mgmt_queues_hwsim_addr(req: Bytes, expected_stype: u8) {
        let (mut medium, key_store) = setup_open_hosted_medium();
        assert!(matches!(
            medium.handle_guest_packet(1, &req, Duration::ZERO),
            GuestPacketOutcome::Done
        ));
        let uplink = medium.pop_ap_frame().expect("expected queued AP uplink frame");
        assert_eq!(Ieee80211::decode(&uplink.frame).unwrap().stype(), expected_stype);
        assert_eq!(uplink.hwsim_addr, Some(HWSIM_ADDR));
        assert!(medium.pop_ap_frame().is_none());
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_handle_guest_packet_hosted_reassoc_req_queues_hwsim_addr() {
        let fc_reassoc = fc(FrameType::Management, management_subtype::REASSOCIATION_REQUEST, 0);
        assert_hosted_mgmt_queues_hwsim_addr(
            hosted_pkt(fc_reassoc, &[0; REASSOC_REQ_FIXED_FIELDS_LEN]),
            management_subtype::REASSOCIATION_REQUEST,
        );
    }

    #[test]
    fn test_handle_guest_packet_hosted_assoc_req_queues_hwsim_addr() {
        assert_hosted_mgmt_queues_hwsim_addr(
            assoc_req_bytes(HOSTED_BSSID, HOSTED_BSSID),
            management_subtype::ASSOCIATION_REQUEST,
        );
    }

    #[test]
    fn test_resolve_tx_packet_undecrypted_protected_nodata_preserves_state() {
        let fc = fc_data(DataSubType::Nodata, FC_TO_DS_PROTECTED);
        assert_dropped_preserves_state(hosted_pkt(fc, &[]));
    }

    #[test]
    fn test_resolve_tx_packet_drops_hosted_non_payload_data_with_body() {
        let fc = fc_data(DataSubType::Nodata, FC_TO_DS);
        let ieee = raw_ieee(fc, HOSTED_BSSID, BROADCAST_ADDR, &[0xAA, 0xBB]);
        assert_dropped_preserves_state(hwsim_bytes(&ieee, &HOSTED_BSSID));
    }

    #[test]
    fn test_determine_routes_ignores_non_payload_data_for_slirp() {
        let (mut medium, _key_store) = setup_open_hosted_medium();
        let ieee = raw_ieee(fc_data(DataSubType::CfAck, FC_TO_DS), HOSTED_BSSID, HOSTED_BSSID, &[]);
        assert_eq!(medium.determine_routes(1, &ieee, true, None), (InfraTarget::None, false));
    }

    #[test]
    fn test_resolve_tx_packet_drops_empty_hosted_cf_ack_to_broadcast() {
        let ieee =
            raw_ieee(fc_data(DataSubType::CfAck, FC_TO_DS), HOSTED_BSSID, BROADCAST_ADDR, &[]);
        assert_dropped_preserves_state(hwsim_bytes(&ieee, &HOSTED_BSSID));
    }

    #[test]
    fn test_resolve_tx_packet_hosted_eapol_updates_alias_for_managed_sta() {
        let (mut medium, key_store) = setup_open_hosted_medium();
        assert_tx_eapol(&mut medium, STA_R2, HOSTED_BSSID, InfraTarget::Ap);
        assert_eq!(
            key_store.take_calls(),
            vec![KeyStoreCall::SetHwsimAliasIfSameBssid {
                hwsim_addr: HWSIM_ADDR,
                sta_addr: STA_R2,
                bssid: HOSTED_BSSID,
            }]
        );
    }

    #[test]
    fn test_resolve_tx_packet_hosted_eapol_ignores_unmanaged_sta() {
        let (mut medium, key_store) =
            setup_hosted_medium(HostedRxPolicy { hwsim_alias_current: true, ..Default::default() });
        assert_tx_eapol(&mut medium, STA_R2, HOSTED_BSSID, InfraTarget::Ap);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_drops_hosted_eapol_to_peer() {
        let (mut medium, key_store) = setup_open_hosted_medium();
        medium.add(2);
        medium
            .resolve_tx_packet(2, &assoc_req_bytes(HOSTED_BSSID, HOSTED_BSSID), Duration::ZERO)
            .unwrap();
        let _ = key_store.take_calls();
        assert_tx_eapol(&mut medium, STA_R1, STA_R2, InfraTarget::None);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_drops_hosted_eapol_to_broadcast() {
        let (mut medium, key_store) = setup_open_hosted_medium();
        assert_tx_eapol(&mut medium, STA_R1, BROADCAST_ADDR, InfraTarget::None);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_hosted_to_ds_qos_nodata_registers_bssid_and_acks() {
        let (mut medium, key_store) = setup_open_hosted_medium();
        let pkt = hosted_pkt(fc_data(DataSubType::QosNodata, FC_TO_DS), &QOS_CTRL_EMPTY);
        let state = medium.resolve_tx_packet(1, &pkt, Duration::ZERO).unwrap();
        assert_eq!(
            (state.infra_target, state.stations, state.is_hosted_ap_nullfunc),
            (InfraTarget::None, false, true),
        );
        assert_eq!(
            key_store.take_calls(),
            vec![
                KeyStoreCall::SetStationBssid { sta_addr: STA_R2, bssid: HOSTED_BSSID },
                KeyStoreCall::SetHwsimAliasIfSameBssid {
                    hwsim_addr: HWSIM_ADDR,
                    sta_addr: STA_R2,
                    bssid: HOSTED_BSSID,
                },
            ]
        );
    }

    #[test]
    fn test_resolve_tx_packet_drops_hosted_qos_nodata_with_body() {
        let fc = fc_data(DataSubType::QosNodata, FC_TO_DS);
        assert_dropped_preserves_state(hosted_pkt(fc, &[0, 0, 0xAA, 0xBB]));
    }

    #[test]
    fn test_resolve_tx_packet_undecrypted_protected_qos_nodata_preserves_state() {
        let fc = fc_data(DataSubType::QosNodata, FC_TO_DS_PROTECTED);
        assert_dropped_preserves_state(hosted_pkt(fc, &QOS_CTRL_EMPTY));
    }

    #[test]
    fn test_resolve_tx_packet_routes_unhosted_protected_data_to_stations() {
        let (mut medium, key_store) = setup_open_hosted_medium();
        let fc = fc_data(DataSubType::Data, FC_TO_DS_PROTECTED);
        let ieee = raw_ieee(fc, OTHER_BSSID, OTHER_BSSID, &[0xAA; 16]);
        let state =
            medium.resolve_tx_packet(1, &hwsim_bytes(&ieee, &OTHER_BSSID), Duration::ZERO).unwrap();
        assert_eq!((state.infra_target, state.stations), (InfraTarget::None, true));
        assert!(key_store.take_calls().is_empty());
    }

    fn assert_non_to_ds_eapol_dropped(flags: u16, addr2: MacAddress, addr3: MacAddress) {
        let (mut medium, key_store) = setup_open_hosted_medium();
        let fc = fc_data(DataSubType::Data, flags);
        let ieee = raw_ieee_3addr(fc, [PAE_GROUP_ADDR, addr2, addr3], &LLC_SNAP_EAPOL_START);
        let state = medium
            .resolve_tx_packet(1, &hwsim_bytes(&ieee, &PAE_GROUP_ADDR), Duration::ZERO)
            .unwrap();
        assert_eq!((state.infra_target, state.stations), (InfraTarget::None, false));
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_drops_from_ds_hosted_eapol_without_updating_alias() {
        assert_non_to_ds_eapol_dropped(FC_FROM_DS, HOSTED_BSSID, STA_R2);
    }

    #[test]
    fn test_resolve_tx_packet_drops_ibss_hosted_eapol_without_updating_alias() {
        assert_non_to_ds_eapol_dropped(0, STA_R2, HOSTED_BSSID);
    }

    #[test]
    fn test_resolve_tx_packet_multicast_bssid_to_ds_data_does_not_route_to_slirp() {
        let (mut medium, _key_store) = setup_open_hosted_medium();
        let fc = fc_data(DataSubType::Data, FC_TO_DS);
        let ieee = raw_ieee_3addr(fc, [BROADCAST_ADDR, STA_R1, OTHER_BSSID], &[0xAA, 0xAA, 0x03]);
        let state = medium
            .resolve_tx_packet(1, &hwsim_bytes(&ieee, &BROADCAST_ADDR), Duration::ZERO)
            .unwrap();
        assert_eq!((state.infra_target, state.stations), (InfraTarget::None, true));
    }

    #[test]
    fn test_resolve_tx_packet_drops_non_to_ds_hosted_nodata() {
        let fc = fc_data(DataSubType::Nodata, FC_FROM_DS);
        let ieee = raw_ieee_3addr(fc, [STA_R1, HOSTED_BSSID, STA_R2], &[]);
        assert_dropped_preserves_state(hwsim_bytes(&ieee, &STA_R1));
    }

    #[test]
    fn test_determine_routes_ignores_non_to_ds_eapol() {
        let (mut medium, _key_store) = setup_open_hosted_medium();
        let fc = fc_data(DataSubType::Data, FC_FROM_DS);
        let ieee = raw_ieee_3addr(fc, [HOSTED_BSSID, HOSTED_BSSID, STA_R2], &LLC_SNAP_EAPOL_START);
        assert_eq!(medium.determine_routes(1, &ieee, true, None), (InfraTarget::None, false));
    }

    #[test]
    fn test_resolve_tx_packet_secure_ap_plaintext_eapol_preserves_alias() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            requires_controlled_port: true,
            is_secure: true,
            is_associated: true,
            station_bssid_current: true,
            ..Default::default()
        });
        assert_tx_eapol(&mut medium, STA_R2, HOSTED_BSSID, InfraTarget::Ap);
        assert!(key_store.take_calls().is_empty());
    }

    fn to_ap_ipv4(sta: MacAddress) -> Ieee80211 {
        let hdr = EthernetFrame::new(PEER_DST, sta, ether_type::IPV4);
        let eth = [hdr.as_bytes(), &[0u8; MIN_IPV4_PAYLOAD_LEN]].concat();
        Ieee80211::from_ieee8023(&eth, HOSTED_BSSID, FrameDirection::ToAp, 1).unwrap()
    }

    #[test]
    fn test_resolve_tx_packet_drops_from_ds_hosted_payload_data() {
        const LLC_SNAP_IPV4: [u8; 8] = [0xAA, 0xAA, 0x03, 0x00, 0x00, 0x00, 0x08, 0x00];
        let fc = fc_data(DataSubType::Data, FC_FROM_DS);
        let ieee = raw_ieee_3addr(fc, [BROADCAST_ADDR, HOSTED_BSSID, STA_R1], &LLC_SNAP_IPV4);
        assert_dropped_preserves_state(hwsim_bytes(&ieee, &HOSTED_BSSID));
    }

    #[test]
    fn test_resolve_tx_packet_secure_ap_encrypted_data_updates_alias() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            requires_controlled_port: true,
            is_secure: true,
            is_associated: true,
            station_bssid_current: true,
            ..Default::default()
        });
        key_store.set_decrypted_frame(to_ap_ipv4(STA_R2).as_bytes().to_vec());
        let enc = raw_ieee(
            fc_data(DataSubType::Data, FC_TO_DS_PROTECTED),
            HOSTED_BSSID,
            HOSTED_BSSID,
            &[0xAA; 16],
        );
        let state =
            medium.resolve_tx_packet(1, &hwsim_bytes(&enc, &HOSTED_BSSID), Duration::ZERO).unwrap();
        assert_eq!(state.infra_target, InfraTarget::Slirp);
        assert_eq!(
            key_store.take_calls(),
            vec![KeyStoreCall::SetHwsimAliasIfSameBssid {
                hwsim_addr: HWSIM_ADDR,
                sta_addr: STA_R2,
                bssid: HOSTED_BSSID,
            }]
        );
    }

    #[test]
    fn test_resolve_tx_packet_enterprise_open_blocked_eapol_preserves_alias() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            requires_controlled_port: true,
            is_uplink_port_blocked: true,
            is_associated: true,
            station_bssid_current: true,
            ..Default::default()
        });
        assert_tx_eapol(&mut medium, STA_R2, HOSTED_BSSID, InfraTarget::Ap);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_enterprise_open_authorized_data_updates_alias() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            requires_controlled_port: true,
            is_associated: true,
            station_bssid_current: true,
            ..Default::default()
        });
        let plain = to_ap_ipv4(STA_R2);
        let state = medium
            .resolve_tx_packet(1, &hwsim_bytes(&plain, &HOSTED_BSSID), Duration::ZERO)
            .unwrap();
        assert_eq!(state.infra_target, InfraTarget::Slirp);
        assert_eq!(
            key_store.take_calls(),
            vec![KeyStoreCall::SetHwsimAliasIfSameBssid {
                hwsim_addr: HWSIM_ADDR,
                sta_addr: STA_R2,
                bssid: HOSTED_BSSID,
            }]
        );
    }

    #[test]
    fn test_resolve_tx_packet_enterprise_open_authorized_nodata_preserves_alias() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            requires_controlled_port: true,
            is_associated: true,
            station_bssid_current: true,
            ..Default::default()
        });
        let pkt = hosted_pkt(fc_data(DataSubType::Nodata, FC_TO_DS), &[]);
        let state = medium.resolve_tx_packet(1, &pkt, Duration::ZERO).unwrap();
        assert!(state.is_hosted_ap_nullfunc);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_secure_ap_unassociated_plaintext_nodata_nacked() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            requires_controlled_port: true,
            is_secure: true,
            is_uplink_port_blocked: true,
            station_bssid_current: true,
            ..Default::default()
        });
        let pkt = hosted_pkt(fc_data(DataSubType::Nodata, FC_TO_DS), &[]);
        let state = medium.resolve_tx_packet(1, &pkt, Duration::ZERO).unwrap();
        assert!(!state.is_hosted_ap_nullfunc);
        assert_eq!(state.infra_target, InfraTarget::None);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_enterprise_open_unassociated_nodata_nacked() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            requires_controlled_port: true,
            is_uplink_port_blocked: true,
            station_bssid_current: true,
            ..Default::default()
        });
        let pkt = hosted_pkt(fc_data(DataSubType::Nodata, FC_TO_DS), &[]);
        let state = medium.resolve_tx_packet(1, &pkt, Duration::ZERO).unwrap();
        assert!(!state.is_hosted_ap_nullfunc);
        assert_eq!(state.infra_target, InfraTarget::None);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_secure_ap_associated_qos_nodata_acks_without_hijack() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            requires_controlled_port: true,
            is_secure: true,
            is_uplink_port_blocked: true,
            is_associated: true,
            station_bssid_current: true,
            ..Default::default()
        });
        let pkt = hosted_pkt(fc_data(DataSubType::QosNodata, FC_TO_DS), &QOS_CTRL_EMPTY);
        let state = medium.resolve_tx_packet(1, &pkt, Duration::ZERO).unwrap();
        assert!(state.is_hosted_ap_nullfunc);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_open_ap_cross_bssid_nodata_nacked() {
        let (mut medium, key_store) = setup_hosted_medium(HostedRxPolicy {
            is_uplink_port_blocked: true,
            station_bssid_current: true,
            ..Default::default()
        });
        let pkt = hosted_pkt(fc_data(DataSubType::Nodata, FC_TO_DS), &[]);
        let state = medium.resolve_tx_packet(1, &pkt, Duration::ZERO).unwrap();
        assert!(!state.is_hosted_ap_nullfunc);
        assert_eq!(state.infra_target, InfraTarget::None);
        assert!(key_store.take_calls().is_empty());
    }

    #[test]
    fn test_resolve_tx_packet_open_ap_first_data_frame_registers_bssid_and_alias() {
        let (mut medium, key_store) = setup_open_hosted_medium();
        let state = medium
            .resolve_tx_packet(1, &hwsim_bytes(&to_ap_ipv4(STA_R2), &HOSTED_BSSID), Duration::ZERO)
            .unwrap();
        assert_eq!(state.infra_target, InfraTarget::Slirp);
        assert_eq!(
            key_store.take_calls(),
            vec![
                KeyStoreCall::SetStationBssid { sta_addr: STA_R2, bssid: HOSTED_BSSID },
                KeyStoreCall::SetHwsimAliasIfSameBssid {
                    hwsim_addr: HWSIM_ADDR,
                    sta_addr: STA_R2,
                    bssid: HOSTED_BSSID,
                },
            ]
        );
    }

    #[test]
    fn test_resolve_tx_packet_open_ap_self_mac_data_delegates_alias_update() {
        let (mut medium, key_store) = setup_open_hosted_medium();
        let tx_state = medium
            .resolve_tx_packet(
                1,
                &hwsim_bytes(&to_ap_ipv4(HWSIM_ADDR), &HOSTED_BSSID),
                Duration::ZERO,
            )
            .unwrap();
        assert_eq!(tx_state.infra_target, InfraTarget::Slirp);
        assert_eq!(
            key_store.take_calls(),
            vec![
                KeyStoreCall::SetStationBssid { sta_addr: HWSIM_ADDR, bssid: HOSTED_BSSID },
                KeyStoreCall::SetHwsimAliasIfSameBssid {
                    hwsim_addr: HWSIM_ADDR,
                    sta_addr: HWSIM_ADDR,
                    bssid: HOSTED_BSSID,
                },
            ]
        );
    }

    const HWSIM_TX_STAT_ACK: u32 = 1 << 2;

    fn measurement_rtt_ps(hwsim_bytes: &[u8]) -> u64 {
        use netsim_packets::{
            ActionHeader, FineTimingMeasurement, HwsimFrame, HwsimMsg, MacHeader3Addr,
            SIFS_DURATION_PICOSECONDS, decode_timestamp_48bit,
        };
        use zerocopy::FromBytes;

        let msg = HwsimMsg::decode_full(hwsim_bytes).unwrap();
        let frame = HwsimFrame::parse(&msg).unwrap();
        let (_, action_payload) = MacHeader3Addr::ref_from_prefix(&frame.data).unwrap();
        let (_, ftm_bytes) = ActionHeader::ref_from_prefix(action_payload).unwrap();
        let (ftm, _) = FineTimingMeasurement::ref_from_prefix(ftm_bytes).unwrap();
        (decode_timestamp_48bit(&ftm.toa) - decode_timestamp_48bit(&ftm.tod))
            - SIFS_DURATION_PICOSECONDS
    }

    fn build_hosted_ap_ftm_medium() -> (Medium<TestKeyStore>, MacAddress, Bytes) {
        use netsim_packets::{category, management_subtype, public_action};

        let bssid = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let sta_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x00]);
        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.add_bssid(bssid);
        medium.add(1);
        medium.insert_station_for_test(1, sta_mac);
        medium.set_chip_position(1, crate::Position { x: 300.0, y: 0.0, z: 0.0 });

        let fc = u16::from(management_subtype::ACTION) << 4;
        let ftm_req = build_mgmt_bytes(
            fc,
            &sta_mac,
            &bssid,
            &sta_mac,
            &[category::PUBLIC, public_action::FTM_REQUEST, 1],
        );
        (medium, bssid, ftm_req)
    }

    #[test]
    fn test_handle_guest_packet_ap_ftm_interception() {
        use netsim_packets::{HwsimAttrSet, HwsimCmd, HwsimMsg};

        use crate::{ApFtmTarget, GuestPacketOutcome};

        let (mut medium, bssid, ftm_req) = build_hosted_ap_ftm_medium();
        let pending = match medium.handle_guest_packet(1, &ftm_req, T0) {
            GuestPacketOutcome::PendingApFtm(pending) => pending,
            GuestPacketOutcome::Done => panic!("expected PendingApFtm for unicast FTM to AP"),
        };
        assert_eq!(pending.destination(), bssid);

        medium.complete_ap_ftm(
            pending,
            Some(ApFtmTarget {
                bssid,
                position: crate::Position::default(),
                enabled: true,
                ftm_responder_enabled: true,
            }),
        );
        let packets: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(packets.len(), 3, "expected ACK followed by Initial and Measurement FTM frames");
        let ack_msg = HwsimMsg::decode_full(&packets[0].1).unwrap();
        assert_eq!(ack_msg.hwsim_hdr.hwsim_cmd, HwsimCmd::TxInfoFrame);
        assert_ne!(
            HwsimAttrSet::parse(&ack_msg.attributes).unwrap().flags.unwrap() & HWSIM_TX_STAT_ACK,
            0
        );
        assert!(measurement_rtt_ps(&packets[2].1).abs_diff(2_001_384) < 100);
        assert!(medium.pop_ap_frame().is_none());
    }

    #[test]
    fn test_handle_guest_packet_ap_ftm_fallback_forwards_to_ap() {
        use crate::GuestPacketOutcome;

        let (mut medium, _, ftm_req) = build_hosted_ap_ftm_medium();
        let pending = match medium.handle_guest_packet(1, &ftm_req, T0) {
            GuestPacketOutcome::PendingApFtm(pending) => pending,
            GuestPacketOutcome::Done => panic!("expected PendingApFtm"),
        };
        medium.complete_ap_ftm(pending, None);
        let uplink = medium.pop_ap_frame().expect("expected fallback FTM uplink frame");
        assert_eq!(uplink.hwsim_addr, Some(MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x00])));
        assert!(medium.pop_ap_frame().is_none());
        assert_eq!(medium.drain_guest_packets().len(), 1);
    }

    #[test]
    fn test_handle_guest_packet_p2p_ftm_interception() {
        use netsim_packets::{category, management_subtype, public_action};

        use crate::GuestPacketOutcome;

        let init_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x01]);
        let peer_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x02, 0x02]);
        let (mut medium, _) = test_medium_with_debug(DebugArgs::default());
        medium.insert_station_for_test(1, init_mac);
        medium.insert_station_for_test(2, peer_mac);
        medium.set_chip_position(2, crate::Position { x: 3.0, y: 4.0, z: 12.0 });

        let fc = u16::from(management_subtype::ACTION) << 4;
        let p2p_ftm = build_mgmt_bytes(
            fc,
            &init_mac,
            &peer_mac,
            &init_mac,
            &[category::PUBLIC, public_action::FTM_REQUEST, 1],
        );
        assert!(matches!(medium.handle_guest_packet(1, &p2p_ftm, T0), GuestPacketOutcome::Done));
        let packets: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(packets.len(), 3);
        assert!(packets.iter().all(|(id, _)| *id == 1));
        assert!(measurement_rtt_ps(&packets[2].1).abs_diff(86_727) < 10);
    }

    #[test]
    fn test_handle_guest_packet_start_pmsr_hwsim_fallback_and_disabled_skip() {
        use netsim_packets::{HwsimCmd, HwsimMsg};

        use crate::GuestPacketOutcome;

        let init_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x01]);
        let hwsim_target = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x02, 0x00]);
        let rand_disabled = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x02, 0x01]);
        let rand_enabled = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x02, 0x02]);
        let (mut medium, _) = test_medium_with_debug(DebugArgs::default());
        medium.add(1);
        medium.add(2);
        medium.add(3);
        medium.set_enabled(2, false);
        medium.set_chip_position(2, crate::Position { x: 99.0, y: 0.0, z: 0.0 });
        medium.set_chip_position(3, crate::Position { x: 3.0, y: 4.0, z: 12.0 });
        medium
            .stations
            .insert(init_mac, crate::medium::types::Station::new(1, init_mac, hwsim_target));
        medium.stations.insert(
            rand_disabled,
            crate::medium::types::Station::new(2, rand_disabled, hwsim_target),
        );
        medium.stations.insert(
            rand_enabled,
            crate::medium::types::Station::new(3, rand_enabled, hwsim_target),
        );

        let pmsr_req =
            crate::pmsr::testing::build_start_pmsr_bytes(init_mac.bytes, hwsim_target.bytes);
        assert!(matches!(medium.handle_guest_packet(1, &pmsr_req, T0), GuestPacketOutcome::Done));
        let packets: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(packets.len(), 1);
        let report = HwsimMsg::decode_full(&packets[0].1).unwrap();
        assert_eq!(report.hwsim_hdr.hwsim_cmd, HwsimCmd::ReportPmsr);
        let (_, result) = crate::pmsr::testing::decode_report_pmsr_single_peer(&report);
        assert_eq!(result.dist_mm, Some(13_000));
    }

    fn build_direct_lookup_pmsr_medium() -> (Medium<TestKeyStore>, Bytes) {
        use crate::{medium::types::Station, pmsr::testing::build_start_pmsr_multi_bytes};

        let init_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x01]);
        let direct_enabled = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x03, 0x01]);
        let direct_disabled = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x02, 0x00]);
        let other_hwsim = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x09, 0x00]);
        let alias_sta = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x04, 0x01]);
        let self_alias_sta = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x04, 0x02]);

        let (mut medium, _) = test_medium_with_debug(DebugArgs::default());
        for id in 1..=4 {
            medium.add(id);
        }
        medium.set_enabled(2, false);
        medium.set_chip_position(2, crate::Position { x: 99.0, y: 0.0, z: 0.0 });
        medium.set_chip_position(3, crate::Position { x: 3.0, y: 4.0, z: 12.0 });
        medium.set_chip_position(4, crate::Position { x: 3.0, y: 4.0, z: 12.0 });

        medium.stations.insert(init_mac, Station::new(1, init_mac, init_mac));
        medium.stations.insert(direct_enabled, Station::new(3, direct_enabled, other_hwsim));
        // Direct keys whose MACs match client 4's hwsim_addr must not fall through.
        medium.stations.insert(direct_disabled, Station::new(2, direct_disabled, other_hwsim));
        medium.stations.insert(alias_sta, Station::new(4, alias_sta, direct_disabled));
        medium.stations.insert(self_alias_sta, Station::new(4, self_alias_sta, init_mac));

        let req = build_start_pmsr_multi_bytes(
            init_mac.bytes,
            &[direct_enabled.bytes, direct_disabled.bytes, init_mac.bytes],
        );
        (medium, req)
    }

    #[test]
    fn test_handle_guest_packet_start_pmsr_direct_peer_lookup_skips_hwsim_fallthrough() {
        use netsim_packets::{HwsimCmd, HwsimMsg};

        use crate::{
            GuestPacketOutcome,
            pmsr::testing::{
                FAILURE_NO_RESPONSE, STATUS_FAILURE, STATUS_SUCCESS, decode_report_pmsr_peers,
            },
        };

        let (mut medium, req) = build_direct_lookup_pmsr_medium();
        assert!(matches!(medium.handle_guest_packet(1, &req, T0), GuestPacketOutcome::Done));
        let packets: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(packets.len(), 1);
        let report = HwsimMsg::decode_full(&packets[0].1).unwrap();
        assert_eq!(report.hwsim_hdr.hwsim_cmd, HwsimCmd::ReportPmsr);
        let (_, peers) = decode_report_pmsr_peers(&report);
        assert_eq!(peers.len(), 3);
        assert_eq!(peers[0].0.status, STATUS_SUCCESS);
        assert_eq!(peers[0].0.dist_mm, Some(13_000));
        assert_eq!((peers[1].0.status, peers[1].1), (STATUS_FAILURE, Some(FAILURE_NO_RESPONSE)));
        assert_eq!((peers[2].0.status, peers[2].1), (STATUS_FAILURE, Some(FAILURE_NO_RESPONSE)));
    }

    #[test]
    fn test_handle_guest_packet_start_pmsr_disabled_initiator_reports_no_response() {
        use netsim_packets::{HwsimCmd, HwsimMsg};

        use crate::{
            GuestPacketOutcome,
            pmsr::testing::{FAILURE_NO_RESPONSE, STATUS_FAILURE, decode_report_pmsr_peers},
        };

        let (mut medium, req) = build_direct_lookup_pmsr_medium();
        medium.set_enabled(1, false);
        assert!(matches!(medium.handle_guest_packet(1, &req, T0), GuestPacketOutcome::Done));
        let packets: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(packets.len(), 1);
        let report = HwsimMsg::decode_full(&packets[0].1).unwrap();
        assert_eq!(report.hwsim_hdr.hwsim_cmd, HwsimCmd::ReportPmsr);
        let (_, peers) = decode_report_pmsr_peers(&report);
        assert_eq!(peers.len(), 3);
        assert!(
            peers
                .iter()
                .all(|(p, reason)| p.status == STATUS_FAILURE
                    && *reason == Some(FAILURE_NO_RESPONSE))
        );
    }

    #[test]
    fn test_non_finite_chip_position_keeps_fspl_and_clamps_ftm_rtt() {
        use crate::{ApFtmTarget, GuestPacketOutcome, Position};

        let (mut medium, bssid, ftm_req) = build_hosted_ap_ftm_medium();
        let initial_pos = Position { x: 300.0, y: 0.0, z: 0.0 };
        medium.set_chip_position(1, Position { x: f32::NAN, y: 0.0, z: 0.0 });
        assert_eq!(medium.list_stations()[0].position, initial_pos);
        let pending = match medium.handle_guest_packet(1, &ftm_req, T0) {
            GuestPacketOutcome::PendingApFtm(pending) => pending,
            GuestPacketOutcome::Done => panic!("expected PendingApFtm for unicast FTM to AP"),
        };
        medium.complete_ap_ftm(
            pending,
            Some(ApFtmTarget {
                bssid,
                position: Position::default(),
                enabled: true,
                ftm_responder_enabled: true,
            }),
        );
        let packets: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(packets.len(), 3);
        assert_eq!(measurement_rtt_ps(&packets[2].1), 0);
    }

    #[test]
    fn test_non_finite_peer_chip_position_fails_pmsr() {
        use netsim_packets::{HwsimCmd, HwsimMsg};

        use crate::{
            GuestPacketOutcome, Position,
            pmsr::testing::{FAILURE_NO_RESPONSE, STATUS_FAILURE, decode_report_pmsr_peers},
        };

        let (mut pmsr_medium, req) = build_direct_lookup_pmsr_medium();
        pmsr_medium.set_chip_position(3, Position { x: f32::INFINITY, y: 0.0, z: 0.0 });
        assert!(matches!(pmsr_medium.handle_guest_packet(1, &req, T0), GuestPacketOutcome::Done));
        let packets: Vec<_> = pmsr_medium.drain_guest_packets().collect();
        assert_eq!(packets.len(), 1);
        let report = HwsimMsg::decode_full(&packets[0].1).unwrap();
        assert_eq!(report.hwsim_hdr.hwsim_cmd, HwsimCmd::ReportPmsr);
        let (_, peers) = decode_report_pmsr_peers(&report);
        assert_eq!((peers[0].0.status, peers[0].1), (STATUS_FAILURE, Some(FAILURE_NO_RESPONSE)));
    }

    #[test]
    fn test_guest_hotspot_fromds_tracks_transmitter_addr2_not_addr3() {
        const GUEST_AP_MAC: MacAddress = MacAddress::new([0x02, 0x20, 0x30, 0x40, 0x60, 0x01]);
        const GUEST_AP_HWSIM_MAC: MacAddress =
            MacAddress::new([0x02, 0x20, 0x30, 0x40, 0x60, 0x10]);
        const CLIENT_A_MAC: MacAddress = MacAddress::new([0x02, 0x20, 0x30, 0x40, 0x60, 0x02]);
        const EXTERNAL_MAC: MacAddress = MacAddress::new([0x02, 0x20, 0x30, 0x40, 0x60, 0xFE]);
        const FREQ_5180: u32 = 5180;
        const IPV4_SNAP_BODY: [u8; 8] = [0xAA, 0xAA, 0x03, 0x00, 0x00, 0x00, 0x08, 0x00];

        let (mut medium, _) = test_medium_with_debug(DebugArgs::default());
        medium.add(1);
        medium.add(2);
        medium
            .resolve_tx_packet(
                2,
                &build_nodata_bytes(&CLIENT_A_MAC, &OTHER_BSSID, &CLIENT_A_MAC),
                Duration::ZERO,
            )
            .unwrap();
        assert_eq!(medium.get_station(&CLIENT_A_MAC).unwrap().freq, FREQ_2412);

        let from_ds_cases = [
            ("bridged_external_sa", CLIENT_A_MAC, EXTERNAL_MAC),
            ("reflected_client_sa", BROADCAST_ADDR, CLIENT_A_MAC),
        ];
        for (label, addr1, addr3) in from_ds_cases {
            let ieee = raw_ieee_3addr(
                fc_data(DataSubType::Data, FC_FROM_DS),
                [addr1, GUEST_AP_MAC, addr3],
                &IPV4_SNAP_BODY,
            );
            let msg =
                create_hwsim_msg_from_frame(&ieee, &addr1, FREQ_5180, Some(&GUEST_AP_HWSIM_MAC))
                    .unwrap();
            let state = medium
                .resolve_tx_packet(1, &Bytes::from(msg.encode_to_vec().unwrap()), Duration::ZERO)
                .unwrap();
            assert_eq!((state.infra_target, state.stations), (InfraTarget::None, true), "{label}");
        }

        assert!(medium.contains_station(&GUEST_AP_MAC));
        assert!(!medium.contains_station(&GUEST_AP_HWSIM_MAC));
        assert_eq!(medium.get_station(&GUEST_AP_MAC).unwrap().hwsim_addr, GUEST_AP_HWSIM_MAC);
        assert_eq!(medium.get_station(&GUEST_AP_MAC).unwrap().freq, FREQ_5180);
        assert!(!medium.contains_station(&EXTERNAL_MAC));
        assert_eq!(medium.get_station(&CLIENT_A_MAC).unwrap().freq, FREQ_2412);
    }
}
