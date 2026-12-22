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

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use netsim_packets::{Ieee80211, MacAddr, management_subtype};
use tracing::{debug, info, warn};

use super::{ieee802_11::Ieee80211Manager, state::ApState};
use crate::{
    err::Code,
    error::ApError,
    shared::{ApStationInfo, SharedKeyStore},
    types::{
        ApConfig, ApDownlinkFrame, ApId, DEFAULT_AP_ID, DEFAULT_BEACON_INTERVAL_TUS, Position,
        channel_to_freq,
    },
};

// 1024 microseconds per Time Unit (TU).
const TU_INTERVAL_US: u128 = 1024;

// Reason Code 3: deauthenticated because sending STA is leaving (or has left) IBSS or ESS.
const DEAUTH_REASON_STA_LEAVING: u16 = 3;

/// Origin of a frame emitted by [`ApEngine`] so callers can apply transport-level
/// error handling without inspecting raw 802.11 payloads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxFrameKind {
    Beacon,
    Delayed,
    UnicastResponse,
    BroadcastResponse,
    Deauth,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TxFrame {
    pub kind: TxFrameKind,
    pub downlink: ApDownlinkFrame,
}

/// Synchronous update parameters for an Access Point inside [`ApEngine`].
#[derive(Clone, Debug, Default)]
pub struct ApPatch {
    pub position: Option<Position>,
    pub enabled: Option<bool>,
    pub ssid: Option<String>,
    pub channel: Option<u8>,
    pub force_disconnect: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct BeaconSchedule {
    period: Duration,
    next_at: Duration,
}

impl BeaconSchedule {
    fn advance_to(&mut self, now: Duration, strict: bool) {
        if now < self.next_at || (!strict && now == self.next_at) {
            return;
        }
        let period_nanos = self.period.as_nanos();
        let rem_nanos = now.saturating_sub(self.next_at).as_nanos() % period_nanos;
        if !strict && rem_nanos == 0 {
            self.next_at = now;
            return;
        }
        let until_next = period_nanos - rem_nanos;
        self.next_at = now.saturating_add(Duration::new(
            (until_next / 1_000_000_000) as u64,
            (until_next % 1_000_000_000) as u32,
        ));
    }
}

/// Synchronous, sans-I/O multi-AP 802.11 protocol and lifecycle engine.
#[derive(Debug)]
pub struct ApEngine {
    aps: HashMap<ApId, ApState>,
    manager: Ieee80211Manager,
    shared_keys: Arc<SharedKeyStore>,
    next_ap_id: u32,
    beacon_interval_tus: u16,
    beacon_schedule: Option<BeaconSchedule>,
    default_ap_config: Option<ApConfig>,
    tx_queue: VecDeque<TxFrame>,
}

impl ApEngine {
    pub fn new(shared_keys: Arc<SharedKeyStore>) -> Self {
        Self {
            aps: HashMap::new(),
            manager: Ieee80211Manager::new(),
            shared_keys,
            next_ap_id: DEFAULT_AP_ID.0 + 1,
            beacon_interval_tus: DEFAULT_BEACON_INTERVAL_TUS,
            beacon_schedule: None,
            default_ap_config: None,
            tx_queue: VecDeque::new(),
        }
    }

    pub fn set_shared_keys(&mut self, shared_keys: Arc<SharedKeyStore>) {
        self.shared_keys = shared_keys;
        for (&ap_id, ap_state) in &self.aps {
            self.register_ap_station(ap_id, &ap_state.config);
        }
    }

    pub fn set_beacon_interval(&mut self, interval: Duration, now: Duration) {
        if interval.is_zero() {
            self.beacon_schedule = None;
            return;
        }
        self.beacon_interval_tus = (interval.as_micros() / TU_INTERVAL_US) as u16;
        self.beacon_schedule = Some(BeaconSchedule { period: interval, next_at: now });
    }

    pub fn create_ap(
        &mut self,
        id: Option<ApId>,
        config: ApConfig,
        now: Duration,
        initial_tx_sequence: u16,
    ) -> Result<ApId, ApError> {
        let id_val = if let Some(i) = id {
            if i.0 >= self.next_ap_id {
                self.next_ap_id = i.0 + 1;
            }
            i
        } else {
            let i = self.next_ap_id;
            self.next_ap_id += 1;
            ApId(i)
        };

        if self.aps.contains_key(&id_val) {
            return Err(ApError::ApAlreadyExists(id_val));
        }

        let had_enabled_ap = self.has_enabled_ap();
        let state = ApState::new(id_val, config, now, initial_tx_sequence);
        if id_val == DEFAULT_AP_ID {
            self.default_ap_config = Some(state.config.clone());
        }
        self.register_ap_station(id_val, &state.config);
        self.aps.insert(id_val, state);
        if !had_enabled_ap && self.has_enabled_ap() {
            self.skip_missed_beacons(now);
        }

        info!("Created AP with ID: {id_val}");
        Ok(id_val)
    }

    pub fn get_ap(&self, id: ApId) -> Option<&ApState> {
        self.aps.get(&id)
    }

    pub fn list_aps(&self) -> Vec<ApState> {
        self.aps.values().cloned().collect()
    }

    pub fn update_ap(
        &mut self,
        id: ApId,
        patch: ApPatch,
        now: Duration,
    ) -> Result<ApState, ApError> {
        let had_enabled_ap = self.has_enabled_ap();
        let ap_state = self.aps.get_mut(&id).ok_or(ApError::ApNotFound(id))?;

        let mut station_changed = patch.position.is_some();
        if let Some(pos) = patch.position {
            ap_state.config.position = pos;
        }
        if let Some(ssid) = patch.ssid {
            ap_state.config.ssid = ssid;
        }
        for mac_str in patch.force_disconnect {
            let Ok(mac) = mac_str.parse::<MacAddr>() else {
                warn!(
                    code = Code::ForceDisconnectInvalidMac as u32,
                    "Invalid MAC address in force_disconnect: {mac_str}"
                );
                continue;
            };

            if !ap_state.associations.contains(&mac) {
                warn!(
                    code = Code::ForceDisconnectUnknownMac as u32,
                    "Requested force disconnect for unknown MAC: {mac}"
                );
                continue;
            }
            Self::deauth_station(
                &self.manager,
                &self.shared_keys,
                &mut self.tx_queue,
                ap_state,
                mac,
            );
        }
        if let Some(channel) = patch.channel {
            ap_state.config.channel = channel;
            self.shared_keys.set_bssid_freq(ap_state.config.bssid, channel_to_freq(channel));
            station_changed = true;
        }

        if let Some(enabled) = patch.enabled {
            ap_state.enabled = enabled;
        }

        if station_changed {
            self.shared_keys.update_ap_station(ApStationInfo::from_config(id, &ap_state.config));
        }

        let updated = ap_state.clone();
        if !had_enabled_ap && self.has_enabled_ap() {
            self.skip_missed_beacons(now);
        }
        Ok(updated)
    }

    pub fn delete_ap(&mut self, id: ApId) {
        if let Some(mut state) = self.aps.remove(&id) {
            for mac in std::mem::take(&mut state.associations) {
                if self.aps.values().any(|other| {
                    other.config.bssid == state.config.bssid && other.associations.contains(&mac)
                }) {
                    continue;
                }
                let frame =
                    self.manager.build_deauth_frame(&mut state, mac, DEAUTH_REASON_STA_LEAVING);
                self.tx_queue.push_back(TxFrame {
                    kind: TxFrameKind::Deauth,
                    downlink: ApDownlinkFrame::from_channel(frame.into(), state.config.channel),
                });
                self.shared_keys.remove_station_for_bssid(&mac, &state.config.bssid);
            }
            self.shared_keys.remove_ap_station_by_id(id);
            let survivors = self.aps.iter().filter(|(_, ap)| ap.config.bssid == state.config.bssid);
            if let Some((&oid, other)) = survivors.min_by_key(|(oid, _)| oid.0) {
                self.register_ap_station(oid, &other.config);
            } else {
                self.shared_keys.remove_bssid(&state.config.bssid);
            }
            info!("Deleted AP with ID: {id}");
        } else {
            warn!(
                code = Code::DeleteApNotFound as u32,
                "Attempted to delete non-existent AP with ID: {id}"
            );
        }
    }

    pub fn disconnect_station(&mut self, id: ApId, mac: MacAddr) -> Result<(), ApError> {
        let ap_state = self.aps.get_mut(&id).ok_or(ApError::ApNotFound(id))?;

        if ap_state.associations.contains(&mac) {
            info!("ApEngine: Force disconnecting MAC {mac} from AP {id}");
            Self::deauth_station(
                &self.manager,
                &self.shared_keys,
                &mut self.tx_queue,
                ap_state,
                mac,
            );
        } else {
            warn!(
                code = Code::DisconnectUnknownMac as u32,
                "ApEngine: Requested disconnect for unknown MAC {mac} on AP {id}"
            );
        }
        Ok(())
    }

    pub fn reset(&mut self, now: Duration, initial_tx_sequence: u16) {
        let had_enabled_ap = self.has_enabled_ap();
        self.aps.retain(|id, _| *id == DEFAULT_AP_ID);
        let base_config =
            self.default_ap_config.clone().unwrap_or_else(|| ApState::default().config);
        self.shared_keys.reset_with_ap(
            ApStationInfo::from_config(DEFAULT_AP_ID, &base_config),
            base_config.is_secure(),
            base_config.enterprise_enabled,
            channel_to_freq(base_config.channel),
        );
        if let Some(default_ap) = self.aps.get_mut(&DEFAULT_AP_ID) {
            default_ap.reset(base_config, now);
        } else {
            self.aps.insert(
                DEFAULT_AP_ID,
                ApState::new(DEFAULT_AP_ID, base_config, now, initial_tx_sequence),
            );
        }
        self.next_ap_id = DEFAULT_AP_ID.0 + 1;
        self.tx_queue.clear();
        if !had_enabled_ap && self.has_enabled_ap() {
            self.skip_missed_beacons(now);
        }
    }

    pub fn handle_frame(&mut self, uplink: &crate::types::ApUplinkFrame, now: Duration) {
        let Ok(ieee_frame) = Ieee80211::decode(&uplink.frame) else {
            warn!(code = Code::StreamFrameParseFailed as u32, "Failed to parse IEEE 802.11 frame");
            return;
        };

        let dest = ieee_frame.get_addr1();
        if dest.is_broadcast() {
            for ap in self.aps.values_mut() {
                if let Ok(frames) = self.manager.handle_frame(
                    ap,
                    uplink,
                    &self.shared_keys,
                    self.beacon_interval_tus,
                    now,
                ) {
                    let channel = ap.config.channel;
                    self.tx_queue.extend(frames.into_iter().map(|payload| TxFrame {
                        kind: TxFrameKind::BroadcastResponse,
                        downlink: ApDownlinkFrame::from_channel(payload, channel),
                    }));
                }
            }
            return;
        }

        let is_assoc_or_reassoc_req = ieee_frame.is_mgmt()
            && matches!(
                ieee_frame.stype(),
                management_subtype::ASSOCIATION_REQUEST | management_subtype::REASSOCIATION_REQUEST
            );
        let src = ieee_frame.get_source();
        let Some(ap) = self.aps.values_mut().find(|ap| ap.config.bssid == dest) else {
            debug!("No AP found for unicast frame dest: {dest}");
            return;
        };

        let Ok(frames) =
            self.manager.handle_frame(ap, uplink, &self.shared_keys, self.beacon_interval_tus, now)
        else {
            return;
        };

        // Infer AssocReq/ReassocReq acceptance from post-state; rejected
        // requests leave target AP associations and SharedKeyStore binding
        // unchanged.
        let clear_other_aps = is_assoc_or_reassoc_req
            && ap.associations.contains(&src)
            && self.shared_keys.get_station_bssid(&src) == Some(dest);
        let response_freq_mhz = channel_to_freq(ap.config.channel);

        if clear_other_aps {
            for ap in self.aps.values_mut() {
                if ap.config.bssid != dest {
                    ap.clear_station_state(&src);
                }
            }
        }

        self.tx_queue.extend(frames.into_iter().map(|payload| TxFrame {
            kind: TxFrameKind::UnicastResponse,
            downlink: ApDownlinkFrame::new(payload, response_freq_mhz),
        }));
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        let mut earliest: Option<Duration> = None;
        let mut has_enabled_ap = false;
        for ap in self.aps.values() {
            if !ap.enabled {
                continue;
            }
            has_enabled_ap = true;
            if let Some(&(due, _)) = ap.delayed_frames.front() {
                earliest = Some(earliest.map_or(due, |cur| cur.min(due)));
            }
        }
        if has_enabled_ap && let Some(schedule) = self.beacon_schedule {
            earliest = Some(earliest.map_or(schedule.next_at, |cur| cur.min(schedule.next_at)));
        }
        earliest
    }

    pub fn tick(&mut self, now: Duration) {
        let beacons_due = self.beacon_schedule.is_some_and(|schedule| now >= schedule.next_at);

        for ap in self.aps.values_mut() {
            if !ap.enabled {
                continue;
            }

            while let Some(&(due, _)) = ap.delayed_frames.front() {
                if now >= due {
                    if let Some((_, downlink)) = ap.delayed_frames.pop_front() {
                        self.tx_queue.push_back(TxFrame { kind: TxFrameKind::Delayed, downlink });
                    }
                } else {
                    break;
                }
            }

            if beacons_due
                && let Ok(frames) = self.manager.generate_beacon(ap, self.beacon_interval_tus, now)
            {
                let channel = ap.config.channel;
                self.tx_queue.extend(frames.into_iter().map(|payload| TxFrame {
                    kind: TxFrameKind::Beacon,
                    downlink: ApDownlinkFrame::from_channel(payload, channel),
                }));
            }
        }

        if beacons_due && let Some(schedule) = &mut self.beacon_schedule {
            schedule.advance_to(now, true);
        }
    }

    pub fn drain_tx_frames(&mut self) -> impl Iterator<Item = TxFrame> + '_ {
        self.tx_queue.drain(..)
    }

    fn has_enabled_ap(&self) -> bool {
        self.aps.values().any(|ap| ap.enabled)
    }

    fn skip_missed_beacons(&mut self, now: Duration) {
        if let Some(schedule) = &mut self.beacon_schedule {
            schedule.advance_to(now, false);
        }
    }

    fn deauth_station(
        manager: &Ieee80211Manager,
        shared_keys: &SharedKeyStore,
        tx_queue: &mut VecDeque<TxFrame>,
        ap_state: &mut ApState,
        mac: MacAddr,
    ) {
        ap_state.clear_station_state(&mac);
        shared_keys.remove_station_for_bssid(&mac, &ap_state.config.bssid);
        let frame = manager.build_deauth_frame(ap_state, mac, DEAUTH_REASON_STA_LEAVING);
        tx_queue.push_back(TxFrame {
            kind: TxFrameKind::Deauth,
            downlink: ApDownlinkFrame::from_channel(frame.into(), ap_state.config.channel),
        });
    }

    fn register_ap_station(&self, id: ApId, config: &ApConfig) {
        self.shared_keys.register_ap(
            ApStationInfo::from_config(id, config),
            config.is_secure(),
            config.enterprise_enabled,
            channel_to_freq(config.channel),
        );
    }
}

#[cfg(test)]
mod tests {
    use netsim_packets::{
        AssociationRequestFixedFields, FrameControl, Ieee80211, MacAddr, MacHeader3Addr,
        SequenceControl, management_subtype, tags, write_ie,
    };
    use zerocopy::{FromBytes, IntoBytes, U16};

    use super::*;
    use crate::shared::{CCMP_TK_LEN, SharedKeyStore};

    const SHARED_BSSID: MacAddr = MacAddr::new([0x02, 0xAA, 0x00, 0x00, 0x00, 0x03]);
    const ROAM_BSSID: MacAddr = MacAddr::new([0x02, 0xAA, 0x00, 0x00, 0x00, 0x04]);
    const TEST_STA: MacAddr = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
    const OTHER_STA: MacAddr = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x22]);
    const SURVIVOR_AP_ID: ApId = ApId(1);
    const DELETED_AP_ID: ApId = ApId(2);

    #[derive(Debug)]
    struct DeauthFrame {
        da: MacAddr,
        sa: MacAddr,
        bssid: MacAddr,
        reason: u16,
    }

    fn build_assoc_req(sta: MacAddr, bssid: MacAddr, ssid: &str) -> Vec<u8> {
        let fc = FrameControl::new((u16::from(management_subtype::ASSOCIATION_REQUEST)) << 4);
        let hdr = MacHeader3Addr::new(fc, 0, bssid, sta, bssid, SequenceControl::new(0));
        let fixed = AssociationRequestFixedFields {
            capabilities: U16::new(0x0401),
            listen_interval: U16::new(10),
        };
        let mut frame = [hdr.as_bytes(), fixed.as_bytes()].concat();
        write_ie(&mut frame, tags::SSID, ssid.as_bytes()).unwrap();
        frame
    }

    fn delete_duplicate_bssid_ap(
        bssid: MacAddr,
        survivor_stas: &[MacAddr],
        deleted_stas: &[MacAddr],
    ) -> (Arc<SharedKeyStore>, Vec<DeauthFrame>) {
        let shared_keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(Arc::clone(&shared_keys));
        let config = ApConfig {
            bssid,
            wpa_passphrase: Some("password123".to_string()),
            ..ApConfig::default()
        };
        // Seed associations directly because unicast dispatch stops at the first
        // matching AP in randomized HashMap iteration order.
        for (id, stas) in [(SURVIVOR_AP_ID, survivor_stas), (DELETED_AP_ID, deleted_stas)] {
            engine.create_ap(Some(id), config.clone(), Duration::ZERO, 0).unwrap();
            engine.aps.get_mut(&id).unwrap().associations.extend(stas.iter().copied());
        }
        for &sta in survivor_stas.iter().chain(deleted_stas) {
            shared_keys.add_session_for_bssid(sta, bssid, vec![0x42; CCMP_TK_LEN]);
        }
        engine.delete_ap(DELETED_AP_ID);

        let deauths = engine
            .drain_tx_frames()
            .filter_map(|tx| {
                assert_eq!(tx.kind, TxFrameKind::Deauth);
                let frame = Ieee80211::decode(&tx.downlink.frame).expect("valid 802.11 frame");
                if !frame.is_mgmt() || frame.stype() != management_subtype::DEAUTHENTICATION {
                    return None;
                }
                let (hdr, rest) = MacHeader3Addr::read_from_prefix(&tx.downlink.frame)
                    .expect("deauth MAC header");
                let reason =
                    u16::from_le_bytes(rest.try_into().expect("2-byte deauth reason code"));
                Some(DeauthFrame { da: hdr.addr1, sa: hdr.addr2, bssid: hdr.addr3, reason })
            })
            .collect();
        (shared_keys, deauths)
    }

    #[test]
    fn test_delete_duplicate_bssid_keeps_shared_station() {
        let (shared_keys, deauths) =
            delete_duplicate_bssid_ap(SHARED_BSSID, &[TEST_STA], &[TEST_STA]);

        assert!(deauths.is_empty(), "unexpected deauth frames: {deauths:?}");
        assert_eq!(shared_keys.get_station_bssid(&TEST_STA), Some(SHARED_BSSID));
        assert!(!shared_keys.is_uplink_port_blocked(&TEST_STA, &SHARED_BSSID));
    }

    #[test]
    fn test_delete_duplicate_bssid_removes_unshared_station() {
        let (shared_keys, deauths) =
            delete_duplicate_bssid_ap(SHARED_BSSID, &[OTHER_STA], &[TEST_STA]);

        let [deauth] = deauths.as_slice() else {
            panic!("expected 1 deauth frame, got {deauths:?}");
        };
        assert_eq!(deauth.da, TEST_STA);
        assert_eq!(deauth.sa, SHARED_BSSID);
        assert_eq!(deauth.bssid, SHARED_BSSID);
        assert_eq!(deauth.reason, DEAUTH_REASON_STA_LEAVING);
        assert!(!shared_keys.has_station(&TEST_STA));
        assert_eq!(shared_keys.get_station_bssid(&OTHER_STA), Some(SHARED_BSSID));
    }

    #[test]
    fn test_next_deadline_and_tick_schedule_beacons_and_delayed_m1() {
        let keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(keys);
        let cfg = ApConfig {
            ssid: "SecureAP".to_string(),
            bssid: SHARED_BSSID,
            wpa_passphrase: Some("password123".to_string()),
            ..ApConfig::default()
        };
        engine.create_ap(Some(ApId(1)), cfg, Duration::ZERO, 0).unwrap();
        engine.set_beacon_interval(Duration::from_millis(100), Duration::ZERO);

        assert_eq!(engine.next_deadline(), Some(Duration::ZERO));
        engine.tick(Duration::ZERO);
        let first_tick: Vec<_> = engine.drain_tx_frames().collect();
        assert_eq!(first_tick.len(), 1);
        assert_eq!(first_tick[0].kind, TxFrameKind::Beacon);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(100)));

        let assoc_req = crate::types::ApUplinkFrame::new(
            build_assoc_req(TEST_STA, SHARED_BSSID, "SecureAP").into(),
            None,
        );
        engine.handle_frame(&assoc_req, Duration::from_millis(10));
        let assoc_out: Vec<_> = engine.drain_tx_frames().collect();
        assert_eq!(assoc_out.len(), 1);
        assert_eq!(assoc_out[0].kind, TxFrameKind::UnicastResponse);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(100)));

        engine.tick(Duration::from_millis(100));
        let t100: Vec<_> = engine.drain_tx_frames().collect();
        assert_eq!(t100.len(), 1);
        assert_eq!(t100[0].kind, TxFrameKind::Beacon);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(160)));

        engine.tick(Duration::from_millis(160));
        let t160: Vec<_> = engine.drain_tx_frames().collect();
        assert_eq!(t160.len(), 1);
        assert_eq!(t160[0].kind, TxFrameKind::Delayed);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(200)));
    }

    #[test]
    fn test_handle_frame_roam_clears_previous_ap_state() {
        let keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(Arc::clone(&keys));
        for (id, ssid, bssid) in [(ApId(1), "AP1", SHARED_BSSID), (ApId(2), "AP2", ROAM_BSSID)] {
            let cfg = ApConfig { ssid: ssid.to_string(), bssid, ..ApConfig::default() };
            engine.create_ap(Some(id), cfg, Duration::ZERO, 0).unwrap();
        }

        engine.handle_frame(
            &crate::types::ApUplinkFrame::new(
                build_assoc_req(TEST_STA, SHARED_BSSID, "AP1").into(),
                None,
            ),
            Duration::ZERO,
        );
        let _ = engine.drain_tx_frames().count();
        assert!(engine.get_ap(ApId(1)).unwrap().associations.contains(&TEST_STA));

        engine.handle_frame(
            &crate::types::ApUplinkFrame::new(
                build_assoc_req(TEST_STA, ROAM_BSSID, "AP2").into(),
                None,
            ),
            Duration::from_millis(50),
        );
        let _ = engine.drain_tx_frames().count();
        assert!(!engine.get_ap(ApId(1)).unwrap().associations.contains(&TEST_STA));
        assert!(engine.get_ap(ApId(2)).unwrap().associations.contains(&TEST_STA));
        assert_eq!(keys.get_station_bssid(&TEST_STA), Some(ROAM_BSSID));
    }

    #[test]
    fn test_zero_beacon_interval_disables_schedule() {
        let keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(keys);
        engine.create_ap(Some(ApId(1)), ApConfig::default(), Duration::ZERO, 0).unwrap();
        engine.set_beacon_interval(Duration::from_millis(100), Duration::ZERO);
        assert_eq!(engine.next_deadline(), Some(Duration::ZERO));

        engine.set_beacon_interval(Duration::ZERO, Duration::from_millis(10));
        assert_eq!(engine.next_deadline(), None);
    }

    #[test]
    fn test_tick_skips_missed_beacon_periods() {
        let keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(keys);
        engine.create_ap(Some(ApId(1)), ApConfig::default(), Duration::ZERO, 0).unwrap();
        engine.set_beacon_interval(Duration::from_millis(100), Duration::ZERO);

        engine.tick(Duration::ZERO);
        let _ = engine.drain_tx_frames().count();

        engine.tick(Duration::from_millis(350));
        let frames: Vec<_> = engine.drain_tx_frames().collect();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind, TxFrameKind::Beacon);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(400)));
    }

    #[test]
    fn test_reenable_skips_missed_beacons_without_delaying_handshake_frames() {
        let keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(keys);
        engine.create_ap(Some(ApId(1)), ApConfig::default(), Duration::ZERO, 0).unwrap();
        engine.set_beacon_interval(Duration::from_millis(100), Duration::ZERO);

        engine.tick(Duration::ZERO);
        assert_eq!(engine.drain_tx_frames().count(), 1);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(100)));

        engine.aps.get_mut(&ApId(1)).unwrap().delayed_frames.push_back((
            Duration::from_millis(195),
            ApDownlinkFrame::from_channel(bytes::Bytes::from_static(b"eapol-m1"), CH_1),
        ));

        engine
            .update_ap(
                ApId(1),
                ApPatch { enabled: Some(false), ..ApPatch::default() },
                Duration::from_millis(10),
            )
            .unwrap();
        assert_eq!(engine.next_deadline(), None);

        engine
            .update_ap(
                ApId(1),
                ApPatch { enabled: Some(true), ..ApPatch::default() },
                Duration::from_millis(190),
            )
            .unwrap();
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(195)));

        engine.tick(Duration::from_millis(190));
        assert_eq!(engine.drain_tx_frames().count(), 0);

        engine.tick(Duration::from_millis(195));
        let at_195: Vec<_> = engine.drain_tx_frames().collect();
        assert_eq!(at_195.len(), 1);
        assert_eq!(at_195[0].kind, TxFrameKind::Delayed);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(200)));

        engine.tick(Duration::from_millis(200));
        let at_200: Vec<_> = engine.drain_tx_frames().collect();
        assert_eq!(at_200.len(), 1);
        assert_eq!(at_200[0].kind, TxFrameKind::Beacon);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(300)));
    }

    #[test]
    fn test_create_ap_after_delete_skips_missed_beacons() {
        let keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(keys);
        engine.create_ap(Some(ApId(1)), ApConfig::default(), Duration::ZERO, 0).unwrap();
        engine.set_beacon_interval(Duration::from_millis(100), Duration::ZERO);
        engine.tick(Duration::ZERO);
        let _ = engine.drain_tx_frames().count();

        engine.delete_ap(ApId(1));
        assert_eq!(engine.next_deadline(), None);

        engine
            .create_ap(Some(ApId(2)), ApConfig::default(), Duration::from_millis(190), 0)
            .unwrap();
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(200)));
    }

    #[test]
    fn test_reset_after_disable_skips_missed_beacons() {
        let keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(keys);
        engine.create_ap(Some(DEFAULT_AP_ID), ApConfig::default(), Duration::ZERO, 0).unwrap();
        engine.set_beacon_interval(Duration::from_millis(100), Duration::ZERO);
        engine.tick(Duration::ZERO);
        let _ = engine.drain_tx_frames().count();

        engine
            .update_ap(
                DEFAULT_AP_ID,
                ApPatch { enabled: Some(false), ..ApPatch::default() },
                Duration::from_millis(10),
            )
            .unwrap();
        assert_eq!(engine.next_deadline(), None);

        engine.reset(Duration::from_millis(190), 0);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(200)));
    }

    #[test]
    fn test_beacon_schedule_advance_to_boundaries() {
        for (now_ms, strict, expected_ms) in
            [(50, false, 100), (100, false, 100), (200, false, 200), (200, true, 300)]
        {
            let mut schedule = BeaconSchedule {
                period: Duration::from_millis(100),
                next_at: Duration::from_millis(100),
            };
            schedule.advance_to(Duration::from_millis(now_ms), strict);
            assert_eq!(schedule.next_at, Duration::from_millis(expected_ms));
        }
    }

    #[test]
    fn test_active_ap_preserves_overdue_beacon_deadline_on_lifecycle_ops() {
        let keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(keys);
        engine.create_ap(Some(DEFAULT_AP_ID), ApConfig::default(), Duration::ZERO, 0).unwrap();
        engine.set_beacon_interval(Duration::from_millis(100), Duration::ZERO);
        engine.tick(Duration::ZERO);
        let _ = engine.drain_tx_frames().count();
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(100)));

        engine
            .create_ap(Some(ApId(2)), ApConfig::default(), Duration::from_millis(190), 0)
            .unwrap();
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(100)));

        engine
            .update_ap(
                ApId(2),
                ApPatch { enabled: Some(true), ..ApPatch::default() },
                Duration::from_millis(190),
            )
            .unwrap();
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(100)));

        engine.reset(Duration::from_millis(190), 0);
        assert_eq!(engine.next_deadline(), Some(Duration::from_millis(100)));
    }

    const CH_1: u8 = 1;
    const CH_11: u8 = 11;
    const CH_36: u8 = 36;
    const FREQ_2462: u32 = 2462;
    const FREQ_5180: u32 = 5180;
    const FC_PROBE_REQ: u16 = (management_subtype::PROBE_REQUEST as u16) << 4;

    fn engine_with_ap(
        id: ApId,
        channel: u8,
        sta: Option<MacAddr>,
    ) -> (Arc<SharedKeyStore>, ApEngine) {
        let shared_keys = Arc::new(SharedKeyStore::new());
        let mut engine = ApEngine::new(Arc::clone(&shared_keys));
        let config = ApConfig { bssid: SHARED_BSSID, channel, ..ApConfig::default() };
        engine.create_ap(Some(id), config, Duration::ZERO, 0).unwrap();
        if let Some(mac) = sta {
            engine.aps.get_mut(&id).unwrap().associations.insert(mac);
        }
        (shared_keys, engine)
    }

    fn take_single_deauth(engine: &mut ApEngine) -> ApDownlinkFrame {
        let deauths: Vec<_> = engine
            .drain_tx_frames()
            .filter(|tx| {
                Ieee80211::decode(&tx.downlink.frame)
                    .is_ok_and(|f| f.is_mgmt() && f.stype() == management_subtype::DEAUTHENTICATION)
            })
            .map(|tx| tx.downlink)
            .collect();
        let [deauth] = deauths.try_into().expect("expected 1 deauth frame");
        deauth
    }

    fn build_probe_req(da: MacAddr, sa: MacAddr) -> Vec<u8> {
        let mut raw = MacHeader3Addr::new(
            FrameControl::new(FC_PROBE_REQ),
            0,
            da,
            sa,
            da,
            SequenceControl::new(0),
        )
        .as_bytes()
        .to_vec();
        write_ie(&mut raw, tags::SSID, &[]).unwrap();
        raw
    }

    #[test]
    fn test_delete_deauth_carries_ap_freq_and_clears_key_store() {
        let (shared_keys, mut engine) = engine_with_ap(SURVIVOR_AP_ID, CH_11, Some(TEST_STA));
        engine.delete_ap(SURVIVOR_AP_ID);

        assert_eq!(shared_keys.get_bssid_freq(&SHARED_BSSID), None);
        assert_eq!(take_single_deauth(&mut engine).freq_mhz, Some(FREQ_2462));
    }

    #[test]
    fn test_channel_update_preserves_queued_deauth_freq() {
        let (shared_keys, mut engine) = engine_with_ap(SURVIVOR_AP_ID, CH_11, Some(TEST_STA));
        engine.disconnect_station(SURVIVOR_AP_ID, TEST_STA).unwrap();
        engine
            .update_ap(
                SURVIVOR_AP_ID,
                ApPatch { channel: Some(CH_36), ..ApPatch::default() },
                Duration::ZERO,
            )
            .unwrap();

        assert_eq!(shared_keys.get_bssid_freq(&SHARED_BSSID), Some(FREQ_5180));
        assert_eq!(take_single_deauth(&mut engine).freq_mhz, Some(FREQ_2462));
    }

    #[test]
    fn test_combined_channel_update_and_force_disconnect_uses_prior_freq() {
        let (shared_keys, mut engine) = engine_with_ap(SURVIVOR_AP_ID, CH_11, Some(TEST_STA));
        engine
            .update_ap(
                SURVIVOR_AP_ID,
                ApPatch {
                    channel: Some(CH_36),
                    force_disconnect: vec![TEST_STA.to_string()],
                    ..ApPatch::default()
                },
                Duration::ZERO,
            )
            .unwrap();

        assert_eq!(shared_keys.get_bssid_freq(&SHARED_BSSID), Some(FREQ_5180));
        assert_eq!(take_single_deauth(&mut engine).freq_mhz, Some(FREQ_2462));
    }

    #[test]
    fn test_delayed_frame_preserves_freq_after_channel_update() {
        let (_, mut engine) = engine_with_ap(SURVIVOR_AP_ID, CH_11, None);
        engine.aps.get_mut(&SURVIVOR_AP_ID).unwrap().delayed_frames.push_back((
            Duration::ZERO,
            ApDownlinkFrame::from_channel(bytes::Bytes::from_static(b"m1"), CH_11),
        ));
        engine
            .update_ap(
                SURVIVOR_AP_ID,
                ApPatch { channel: Some(CH_36), ..ApPatch::default() },
                Duration::ZERO,
            )
            .unwrap();
        engine.tick(Duration::ZERO);

        let delayed = engine
            .drain_tx_frames()
            .find(|tx| tx.downlink.frame.as_ref() == b"m1")
            .expect("delayed frame emitted");
        assert_eq!(delayed.kind, TxFrameKind::Delayed);
        assert_eq!(delayed.downlink.freq_mhz, Some(FREQ_2462));
    }

    #[test]
    fn test_beacon_carries_ap_channel_freq() {
        let (_, mut engine) = engine_with_ap(SURVIVOR_AP_ID, CH_36, None);
        engine.set_beacon_interval(Duration::from_millis(100), Duration::ZERO);
        engine.tick(Duration::ZERO);

        let beacon = engine
            .drain_tx_frames()
            .find(|tx| {
                Ieee80211::decode(&tx.downlink.frame)
                    .is_ok_and(|f| f.is_mgmt() && f.stype() == management_subtype::BEACON)
            })
            .expect("beacon emitted");
        assert_eq!(beacon.kind, TxFrameKind::Beacon);
        assert_eq!(beacon.downlink.freq_mhz, Some(FREQ_5180));
    }

    #[test]
    fn test_broadcast_probe_response_carries_ap_channel_freq() {
        let (_, mut engine) = engine_with_ap(SURVIVOR_AP_ID, CH_36, None);
        engine.handle_frame(
            &crate::types::ApUplinkFrame::new(
                build_probe_req(MacAddr::BROADCAST, TEST_STA).into(),
                None,
            ),
            Duration::ZERO,
        );

        let resp = engine
            .drain_tx_frames()
            .find(|tx| {
                Ieee80211::decode(&tx.downlink.frame)
                    .is_ok_and(|f| f.is_mgmt() && f.stype() == management_subtype::PROBE_RESPONSE)
            })
            .expect("broadcast probe response emitted");
        assert_eq!(resp.kind, TxFrameKind::BroadcastResponse);
        assert_eq!(resp.downlink.freq_mhz, Some(FREQ_5180));
    }

    #[test]
    fn test_unicast_probe_response_carries_ap_channel_freq() {
        let (_, mut engine) = engine_with_ap(SURVIVOR_AP_ID, CH_36, None);
        engine.handle_frame(
            &crate::types::ApUplinkFrame::new(
                build_probe_req(SHARED_BSSID, OTHER_STA).into(),
                None,
            ),
            Duration::ZERO,
        );

        let resp = engine
            .drain_tx_frames()
            .find(|tx| {
                Ieee80211::decode(&tx.downlink.frame)
                    .is_ok_and(|f| f.is_mgmt() && f.stype() == management_subtype::PROBE_RESPONSE)
            })
            .expect("unicast probe response emitted");
        assert_eq!(resp.kind, TxFrameKind::UnicastResponse);
        assert_eq!(resp.downlink.freq_mhz, Some(FREQ_5180));
    }
}
