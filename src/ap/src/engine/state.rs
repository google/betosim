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
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

use netsim_packets::{Ieee80211, MacAddr, SequenceControl};

use crate::{
    eap_auth::EapAuthenticator,
    sae::SaeStateMachine,
    types::{
        ApConfig, ApDownlinkFrame, ApId, DEFAULT_AP_BSSID, DEFAULT_AP_ID, EXPECTED_DEFAULT_AP_BSSID,
    },
    wpa_auth::WpaAuthenticator,
};

#[derive(Clone, Debug)]
pub struct ApState {
    pub id: ApId,
    pub config: ApConfig,
    pub(super) wpa_sessions: HashMap<MacAddr, WpaAuthenticator>,
    pub(super) sae_sessions: HashMap<MacAddr, SaeStateMachine>,
    pub(super) eap_sessions: HashMap<MacAddr, EapAuthenticator>,
    pub associations: HashSet<MacAddr>,
    pub(super) delayed_frames: VecDeque<(Duration, ApDownlinkFrame)>,
    pub(super) enabled: bool,
    tx_sequence: u16,
    start_time: Duration,
}

impl Default for ApState {
    fn default() -> Self {
        Self {
            id: DEFAULT_AP_ID,
            config: ApConfig { bssid: EXPECTED_DEFAULT_AP_BSSID, ..ApConfig::default() },
            wpa_sessions: HashMap::new(),
            sae_sessions: HashMap::new(),
            eap_sessions: HashMap::new(),
            associations: HashSet::new(),
            delayed_frames: VecDeque::new(),
            enabled: true,
            tx_sequence: 0,
            start_time: Duration::ZERO,
        }
    }
}

impl ApState {
    pub fn new(id: ApId, mut config: ApConfig, now: Duration, initial_tx_sequence: u16) -> Self {
        if config.bssid == DEFAULT_AP_BSSID {
            config.bssid = id.bssid();
        }

        Self {
            id,
            config,
            tx_sequence: initial_tx_sequence % 4096,
            start_time: now,
            ..Self::default()
        }
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn tsf_micros(&self, now: Duration) -> u64 {
        now.saturating_sub(self.start_time).as_micros() as u64
    }

    pub(super) fn reset(&mut self, config: ApConfig, now: Duration) {
        *self = Self { id: self.id, config, start_time: now, ..Self::default() };
    }

    pub(super) fn purge_delayed_frames(&mut self, sta_mac: &MacAddr) {
        self.delayed_frames.retain(|(_, downlink)| {
            !Ieee80211::decode(&downlink.frame).is_ok_and(|ieee| ieee.get_destination() == *sta_mac)
        });
    }

    pub(super) fn clear_station_state(&mut self, sta_mac: &MacAddr) {
        if self.associations.remove(sta_mac) {
            let bssid = self.config.bssid;
            tracing::info!("ApEngine: Implicit deauth of {sta_mac} from BSSID {bssid}");
        }
        self.wpa_sessions.remove(sta_mac);
        self.purge_delayed_frames(sta_mac);
        self.sae_sessions.remove(sta_mac);
        self.eap_sessions.remove(sta_mac);
    }

    /// Fetches the next monotonic sequence control for 802.11 transmissions
    /// and advances the internal counter (wrapping at 4096).
    /// The Fragment Number is always set to 0.
    pub(super) fn next_seq_control(&mut self) -> SequenceControl {
        let sc = SequenceControl::new(self.tx_sequence << 4);
        self.tx_sequence = (self.tx_sequence + 1) % 4096;
        sc
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::expected_default_ap_bssid;

    #[test]
    fn test_ap_state_reset() {
        let initial_config = ApConfig {
            ssid: "InitialSsid".to_string(),
            bssid: expected_default_ap_bssid(),
            channel: 6,
            ..ApConfig::default()
        };
        let mut state = ApState::new(DEFAULT_AP_ID, initial_config.clone(), Duration::ZERO, 17);

        state.config.ssid = "MutatedSsid".to_string();
        state.config.channel = 11;
        state.enabled = false;
        let sta_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x10]);
        state.associations.insert(sta_mac);
        state.delayed_frames.push_back((
            Duration::from_millis(150),
            ApDownlinkFrame::new(bytes::Bytes::from_static(b"frame"), None),
        ));
        let _ = state.next_seq_control();

        assert_eq!(state.config.ssid, "MutatedSsid");
        assert_eq!(state.config.channel, 11);
        assert!(!state.enabled);
        assert!(!state.associations.is_empty());
        assert!(!state.delayed_frames.is_empty());

        let reset_at = Duration::from_secs(5);
        state.reset(initial_config, reset_at);

        assert_eq!(state.config.ssid, "InitialSsid");
        assert_eq!(state.config.channel, 6);
        assert!(state.enabled);
        assert!(state.wpa_sessions.is_empty());
        assert!(state.sae_sessions.is_empty());
        assert!(state.eap_sessions.is_empty());
        assert!(state.associations.is_empty());
        assert!(state.delayed_frames.is_empty());
        assert_eq!(state.tsf_micros(Duration::from_secs(7)), 2_000_000);
        let sc = state.next_seq_control();
        assert_eq!(sc.get(), 0);
    }

    #[test]
    fn test_purge_delayed_frames_removes_only_target_station() {
        use netsim_packets::{EthernetFrame, FrameDirection, Ieee80211, ether_type};
        use zerocopy::IntoBytes;
        const MIN_ETH_LEN: usize = 60;
        let bssid = expected_default_ap_bssid();
        let [sta_a, sta_b] = [0x11, 0x22].map(|b| MacAddr::new([0x02, 0, 0, 0, 0, b]));
        let make_delayed = |dst: MacAddr| {
            let mut eth = EthernetFrame::new(dst, bssid, ether_type::EAPOL).as_bytes().to_vec();
            eth.resize(MIN_ETH_LEN, 0);
            let pkt = Ieee80211::from_ieee8023(&eth, bssid, FrameDirection::FromAp, 1).unwrap();
            (
                Duration::from_millis(150),
                ApDownlinkFrame::new(bytes::Bytes::from(pkt.encode_to_vec().unwrap()), None),
            )
        };
        let mut state = ApState::default();
        state.delayed_frames.extend([make_delayed(sta_a), make_delayed(sta_b)]);
        state.purge_delayed_frames(&sta_a);
        assert_eq!(state.delayed_frames.len(), 1);
        assert_eq!(
            Ieee80211::decode(&state.delayed_frames[0].1.frame).unwrap().get_destination(),
            sta_b
        );
    }
}
