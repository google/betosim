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

use bytes::Bytes;
use netsim_packets::{DataSubType, Ieee80211};
use tracing::debug;

use crate::{
    error::WifiError,
    medium::{
        WifiResult,
        core::Medium,
        tx_packet_state::{InfraTarget, TxPacketState},
        utils,
    },
};

// Packets flowing from Guest (Source) to Medium
impl Medium {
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
    pub fn resolve_tx_packet(
        &mut self,
        client_id: u32,
        packet: &Bytes,
    ) -> WifiResult<TxPacketState> {
        // 1. Parse & Stats
        let frame = utils::parse_hwsim_frame(packet, client_id).map_err(|e| {
            WifiError::Client(Box::from(format!("error validate for client {client_id}: {e}")))
        })?;

        if self.debug.debug_no_traffic {
            return Ok(TxPacketState {
                infra_target: InfraTarget::None,
                stations: false,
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
            self.get_station_mut(&frame.ieee80211.get_source())
                .map(|sta| sta.update_freq(freq))
                .map_err(|e| self.wifi_stats.log_and_incr_err_count(&e))
                .ok();
            if let Some(activity) = self.classify_tx_activity(&frame.ieee80211)
                && let Some(client) = self.clients.get_mut(&client_id)
            {
                let now_ms = self.clock.now_millis();
                client.record_tx(frame.ieee80211.get_addr2(), activity, freq, now_ms);
            }
        }

        // 3. Decryption
        let (plaintext_bytes, plaintext_ieee80211) = self.try_decrypt_frame(&frame.ieee80211);

        // 4. Routing
        let mut tx_state = TxPacketState {
            infra_target: InfraTarget::None,
            stations: false,
            frame,
            plaintext_ieee80211,
            plaintext_bytes,
        };

        let (infra_target, stations, bssid, src_mac) = {
            // If we have plaintext, use it for routing decisions. Otherwise use the
            // original frame (likely Mgmt/Open).
            let routing_frame = tx_state.get_ieee80211();

            if routing_frame.is_mgmt() {
                self.wifi_stats.incr_mgmt_frames_rx();
            }

            let (infra, stas) = self.determine_routes(client_id, routing_frame);
            (infra, stas, routing_frame.get_bssid(), routing_frame.get_source())
        };

        tx_state.infra_target = infra_target;
        tx_state.stations = stations;

        let routing_frame = tx_state.get_ieee80211();
        let is_hosted_to_ds_nodata = routing_frame.is_data()
            && routing_frame.is_to_ap()
            && routing_frame.stype() == u8::from(DataSubType::Nodata)
            && !self.debug.debug_no_network
            && self.enabled(client_id).unwrap_or(false)
            && bssid.is_some_and(|b| self.key_store.has_bssid(&b));
        // Remember which AP this station is sending infrastructure data frames to, and stage
        // randomized-MAC hardware aliases on unicast AssocReq/ReassocReq until ApActor accepts
        // them.
        if let Some(b) = bssid
            && !b.is_multicast()
            && (tx_state.infra_target != InfraTarget::None || is_hosted_to_ds_nodata)
        {
            if routing_frame.is_data() {
                self.key_store.set_station_bssid(src_mac, b);
                if let Some(hwsim_addr) = tx_state.frame.transmitter {
                    self.key_store.set_hwsim_alias_if_same_bssid(hwsim_addr, src_mac, b);
                }
            } else if let Some(hwsim_addr) = tx_state.frame.transmitter
                && routing_frame.is_mgmt()
                && matches!(
                    routing_frame.stype(),
                    netsim_packets::management_subtype::ASSOCIATION_REQUEST
                        | netsim_packets::management_subtype::REASSOCIATION_REQUEST
                )
                && tx_state.infra_target == InfraTarget::Ap
                && routing_frame.get_addr1() == b
            {
                self.key_store.stage_hwsim_alias(hwsim_addr, src_mac, b);
            }
        }

        Ok(tx_state)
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
    fn determine_routes(&mut self, client_id: u32, ieee80211: &Ieee80211) -> (InfraTarget, bool) {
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
            && !bssid.is_multicast()
            && !self.key_store.has_bssid(&bssid)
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
            // Data Frames
            let is_eapol = ieee80211.is_eapol().unwrap_or_else(|e| {
                debug!("Failed to get ether type for is_eapol(): {e}");
                false
            });

            if is_eapol {
                infra_target = InfraTarget::Ap;
            } else if ieee80211.is_to_ap() {
                // ToDS frames (Station -> AP)
                if ieee80211.stype() != u8::from(DataSubType::Nodata) {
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
            && !ieee80211.get_bssid().is_some_and(|b| self.key_store.has_bssid(&b))
        {
            stations = true;
        }

        (infra_target, stations)
    }

    pub(super) fn is_hosted_ap_frame(&self, ieee80211: &Ieee80211) -> bool {
        ieee80211.get_bssid().is_some_and(|b| self.key_store.has_bssid(&b))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ap_actor::SharedKeyStore;
    use bytes::Bytes;
    use netsim_packets::{
        DataSubType, FrameControl, FrameType, Ieee80211, Ieee80211ToAp, MacAddress, MacHeader3Addr,
        SequenceControl,
    };
    use zerocopy::IntoBytes;

    use crate::{
        DebugArgs,
        medium::{core::Medium, utils::create_hwsim_msg_from_frame},
        stats::{Clock, SystemClock, WifiStats},
    };

    const FREQ_2412: u32 = 2412;

    fn test_medium_with_debug(debug: DebugArgs) -> (Medium, Arc<SharedKeyStore>) {
        let key_store = Arc::new(SharedKeyStore::new());
        let clock = Arc::new(SystemClock);
        let wifi_stats = WifiStats::new(Arc::clone(&clock) as Arc<dyn Clock>);
        let medium = Medium::new(key_store.clone(), wifi_stats, clock, Arc::new(debug));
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
        medium.resolve_tx_packet(1, &bytes).unwrap();

        assert_eq!(key_store.get_station_bssid(&sta_mac), Some(hosted_bssid));
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), Some(hosted_bssid));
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
        medium.resolve_tx_packet(1, &bytes).unwrap();

        assert_eq!(key_store.get_station_bssid(&sta_mac), None);
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), None);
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
        medium.resolve_tx_packet(1, &bytes).unwrap();

        assert_eq!(key_store.get_station_bssid(&sta_mac), None);
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), None);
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
        medium.resolve_tx_packet(1, &bytes).unwrap();

        assert_eq!(key_store.get_station_bssid(&sta_mac), None);
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), None);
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
        medium.resolve_tx_packet(1, &bytes).unwrap();

        assert_eq!(key_store.get_station_bssid(&sta_mac), None);
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), None);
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

        key_store.add_session(sta_mac, vec![0x11; 16]);
        let initial_bytes = build_nodata_bytes(&sta_mac, &old_bssid, &hwsim_addr);
        medium.resolve_tx_packet(1, &initial_bytes).unwrap();

        let auth_bytes = build_mgmt_bytes(
            FC_MGMT_AUTH,
            &sta_mac,
            &candidate_bssid,
            &hwsim_addr,
            &OPEN_AUTH_SEQ1_BODY,
        );
        medium.resolve_tx_packet(1, &auth_bytes).unwrap();

        assert_eq!(key_store.get_station_bssid(&sta_mac), Some(old_bssid));
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), Some(old_bssid));
        assert_eq!(key_store.resolve_hwsim_alias(&hwsim_addr), Some(sta_mac));
    }

    #[test]
    fn test_resolve_tx_packet_stages_hwsim_alias_on_assoc_request() {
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
        let tx_state = medium.resolve_tx_packet(1, &assoc_bytes).unwrap();

        assert_eq!(tx_state.infra_target, super::InfraTarget::Ap);
        assert_eq!(key_store.resolve_hwsim_alias(&hwsim_addr), None);
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), None);
    }

    fn test_medium_with_roamed_hwsim_alias()
    -> (Medium, Arc<SharedKeyStore>, MacAddress, MacAddress, MacAddress, MacAddress, MacAddress)
    {
        let bssid_1 = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
        let bssid_2 = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x02]);
        let sta_1 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x01]);
        let sta_2 = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x02]);
        let hwsim_addr = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let (mut medium, key_store) = test_medium_with_debug(DebugArgs::default());
        key_store.add_bssid(bssid_1);
        key_store.add_bssid(bssid_2);
        medium.add(1);

        // Establish active alias hwsim_addr -> sta_2 on bssid_2, while prior sta_1 remains managed
        // on bssid_1.
        key_store.add_session(sta_2, vec![0x22; 16]);
        medium.resolve_tx_packet(1, &build_nodata_bytes(&sta_2, &bssid_2, &hwsim_addr)).unwrap();
        key_store.add_session(sta_1, vec![0x11; 16]);
        key_store.set_station_bssid(sta_1, bssid_1);

        (medium, key_store, bssid_1, bssid_2, sta_1, sta_2, hwsim_addr)
    }

    fn assert_prior_sta_mgmt_preserves_active_hwsim_alias(fc: u16, body: &[u8]) {
        let (mut medium, key_store, bssid_1, bssid_2, sta_1, sta_2, hwsim_addr) =
            test_medium_with_roamed_hwsim_alias();

        let mgmt_bytes = build_mgmt_bytes(fc, &sta_1, &bssid_1, &hwsim_addr, body);
        let tx_state = medium.resolve_tx_packet(1, &mgmt_bytes).unwrap();

        assert_eq!(tx_state.infra_target, super::InfraTarget::Ap);
        assert_eq!(key_store.resolve_hwsim_alias(&hwsim_addr), Some(sta_2));
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), Some(bssid_2));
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
    fn test_resolve_tx_packet_does_not_overwrite_hwsim_alias_on_prior_sta_nodata() {
        let (mut medium, key_store, bssid_1, bssid_2, sta_1, sta_2, hwsim_addr) =
            test_medium_with_roamed_hwsim_alias();

        let nodata_bytes = build_nodata_bytes(&sta_1, &bssid_1, &hwsim_addr);
        medium.resolve_tx_packet(1, &nodata_bytes).unwrap();

        assert_eq!(key_store.resolve_hwsim_alias(&hwsim_addr), Some(sta_2));
        assert_eq!(key_store.get_station_bssid(&hwsim_addr), Some(bssid_2));
    }
}
