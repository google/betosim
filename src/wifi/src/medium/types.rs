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

use std::time::Duration;

use netsim_packets::MacAddress;

use crate::Position;

pub(super) const DEFAULT_TX_POWER_DBM: i32 = 10;
#[derive(Clone, Debug)]
pub struct Station {
    pub client_id: u32,
    pub addr: MacAddress,
    pub hwsim_addr: MacAddress,
    pub freq: u32,
    pub position: Position,
    pub last_synced_position: Position,
    pub tx_power_dbm: i32,
    pub is_ap: bool,
}

impl Station {
    pub fn new(client_id: u32, addr: MacAddress, hwsim_addr: MacAddress) -> Self {
        Self {
            client_id,
            addr,
            hwsim_addr,
            freq: 0,
            position: Position::default(),
            last_synced_position: Position::default(),
            tx_power_dbm: DEFAULT_TX_POWER_DBM,
            is_ap: false,
        }
    }

    pub(super) fn new_ap(
        id: u32,
        addr: MacAddress,
        bssid: MacAddress,
        position: Position,
        freq: u32,
    ) -> Self {
        let base = Self::new(id, addr, bssid);
        Self { freq, position, last_synced_position: position, is_ap: true, ..base }
    }

    pub(super) fn inherit_radio_config(&mut self, other: &Station) {
        self.position = other.position;
        self.tx_power_dbm = other.tx_power_dbm;
    }

    pub fn update_freq(&mut self, freq: u32) {
        self.freq = freq;
    }
}

const P2P_SOCIAL_CH11_FREQ: u32 = 2462;
// Goldfish and Cuttlefish hwsim radios advertise 2 concurrent channel contexts (kChannels = 2).
const MAX_CONCURRENT_CHANNELS: usize = 2;
// Cap tracked hwsim MAC refcounts so canceled hardware scans (mac80211_hwsim_cancel_hw_scan
// skips DEL_MAC_ADDR) cannot grow per-client state without bound.
pub(super) const MAX_TRACKED_MAC_REFS: usize = 16;
// 30 ms active scan dwell; 58-68 ms final-channel return.
const SCAN_DWELL_TTL: Duration = Duration::from_millis(80);
// Ceil of 300 TU (307.2 ms) for p2p_listen_in_find; covers answered GAS_INIT_REQ while below 337.7 ms timeout.
const P2P_FIND_LISTEN_TTL: Duration = Duration::from_millis(308);
// wpa_supplicant p2p_go_neg_req_cb 500 ms wait (within 1000 ms RoC cap).
const P2P_ACTION_TTL: Duration = Duration::from_millis(500);
// mac80211_hwsim max_remain_on_channel_duration = 1000 ms.
const P2P_PROBE_RESP_LISTEN_TTL: Duration = Duration::from_millis(1_000);

type OptMac = Option<MacAddress>;
type MacPair = (MacAddress, MacAddress);

fn matches_radio(slot: OptMac, hwsim: MacAddress) -> bool {
    slot.is_none_or(|h| h == hwsim)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimedFreq {
    hwsim: OptMac,
    mac: MacAddress,
    freq: u32,
    started_at: Duration,
    ttl: Duration,
}

impl TimedFreq {
    fn new(hwsim: OptMac, mac: MacAddress, freq: u32, started_at: Duration, ttl: Duration) -> Self {
        Self { hwsim, mac, freq, started_at, ttl }
    }

    fn is_active(&self, now: Duration) -> bool {
        // Reject backward wall-clock jumps where now < started_at.
        now.checked_sub(self.started_at).is_some_and(|elapsed| elapsed < self.ttl)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HomeChannel {
    hwsim: OptMac,
    mac: MacAddress,
    freq: u32,
    hosted_ap: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MulticastTargetPreference {
    /// Prefer interfaces with active hosted-AP traffic (e.g. `wlan0`).
    HostedAp,
    /// Prefer non-hosted interfaces for non-hosted FromDS BSSIDs (peer P2P GO or external SoftAP).
    NonHostedInfra,
    /// Rank interfaces solely by channel match and MRU order.
    Any,
}

// Declaration order defines priority (lower wins); payload is MRU slot index (0 = newest).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MulticastTargetRank {
    PreferredHomeChannel(usize),
    PreferredOtherFreq(usize),
    SameFreqHomeChannel(usize),
    OtherFreqHomeChannel(usize),
    Unranked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum P2pListen {
    Find(TimedFreq),
    ProbeResp(TimedFreq),
}

impl P2pListen {
    fn timed(self) -> TimedFreq {
        match self {
            Self::Find(window) | Self::ProbeResp(window) => window,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TxActivity {
    HostedAp,
    P2pSearchProbe { listen_freq: Option<u32> },
    ScanProbe,
    P2pListenProbeResp,
    P2pAction,
    Other,
}

#[derive(Clone, Copy, Debug)]
struct TrackedMac {
    hwsim: MacAddress,
    mac: MacAddress,
    count: u32,
    non_scan_tx: bool,
    scan_tx: bool,
}

#[derive(Clone, Debug)]
pub struct Client {
    pub enabled: bool,
    pub ranging_position: Position,
    pub tx_count: u32,
    pub rx_count: u32,
    pub p2p_tx_count: u64,
    pub p2p_rx_count: u64,
    has_seen_tx: bool,
    home_channels: [Option<HomeChannel>; MAX_CONCURRENT_CHANNELS],
    tracked_macs: Vec<TrackedMac>,
    p2p_listen: Option<P2pListen>,
    p2p_action: [Option<TimedFreq>; MAX_CONCURRENT_CHANNELS],
    scan: Option<TimedFreq>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Self {
        Self {
            enabled: true,
            ranging_position: Position::default(),
            tx_count: 0,
            rx_count: 0,
            p2p_tx_count: 0,
            p2p_rx_count: 0,
            has_seen_tx: false,
            home_channels: [None; MAX_CONCURRENT_CHANNELS],
            tracked_macs: Vec::new(),
            p2p_listen: None,
            p2p_action: [None; MAX_CONCURRENT_CHANNELS],
            scan: None,
        }
    }

    fn timed_windows(&self) -> impl Iterator<Item = TimedFreq> + '_ {
        self.scan
            .into_iter()
            .chain(self.p2p_action.into_iter().flatten())
            .chain(self.p2p_listen.map(P2pListen::timed))
    }

    fn is_protected_mac(&self, entry: &TrackedMac) -> bool {
        let hit = |s, m| m == entry.mac && matches_radio(s, entry.hwsim);
        entry.count > 1
            || entry.non_scan_tx
            || self.home_channels.iter().flatten().any(|h| hit(h.hwsim, h.mac))
            || self.timed_windows().any(|w| hit(w.hwsim, w.mac))
    }

    fn clear_scan_for(&mut self, mac: MacAddress) {
        if self.scan.is_some_and(|w| w.mac == mac) {
            self.scan = None;
        }
    }

    fn clear_p2p_action_for(&mut self, mac: MacAddress) {
        for slot in &mut self.p2p_action {
            if slot.is_some_and(|w| w.mac == mac) {
                *slot = None;
            }
        }
    }

    fn clear_timed_windows_for(&mut self, mac: MacAddress) {
        self.clear_scan_for(mac);
        self.clear_p2p_action_for(mac);
        if self.p2p_listen.is_some_and(|l| l.timed().mac == mac) {
            self.p2p_listen = None;
        }
    }

    fn upsert_mru_slot<T, const N: usize>(
        slots: &mut [Option<T>; N],
        replace_pos: Option<usize>,
        value: T,
    ) {
        if let Some(prefix) = replace_pos.and_then(|pos| slots.get_mut(..=pos)) {
            prefix.rotate_right(1);
        } else {
            slots.rotate_right(1);
        }
        if let Some(first) = slots.first_mut() {
            *first = Some(value);
        }
    }

    fn upsert_p2p_action(&mut self, hwsim: OptMac, mac: MacAddress, freq: u32, now: Duration) {
        let replace_pos = self
            .p2p_action
            .iter()
            .position(|slot| slot.is_some_and(|w| w.mac == mac && w.hwsim == hwsim))
            .or_else(|| {
                self.p2p_action.iter().position(|slot| !slot.is_some_and(|w| w.is_active(now)))
            });
        Self::upsert_mru_slot(
            &mut self.p2p_action,
            replace_pos,
            TimedFreq::new(hwsim, mac, freq, now, P2P_ACTION_TTL),
        );
    }

    fn upsert_home_channel(&mut self, hwsim: OptMac, mac: MacAddress, freq: u32, hosted_ap: bool) {
        let replace_pos = self
            .home_channels
            .iter()
            .position(|slot| slot.is_some_and(|h| h.mac == mac && h.hwsim == hwsim));
        Self::upsert_mru_slot(
            &mut self.home_channels,
            replace_pos,
            HomeChannel { hwsim, mac, freq, hosted_ap },
        );
    }

    pub fn multicast_target_rank(
        &self,
        mac: MacAddress,
        freq: u32,
        preference: MulticastTargetPreference,
    ) -> MulticastTargetRank {
        let Some((pos, home)) = self
            .home_channels
            .iter()
            .enumerate()
            .find_map(|(pos, slot)| slot.filter(|h| h.mac == mac).map(|h| (pos, h)))
        else {
            return MulticastTargetRank::Unranked;
        };
        let is_preferred = match preference {
            MulticastTargetPreference::HostedAp => home.hosted_ap,
            MulticastTargetPreference::NonHostedInfra => !home.hosted_ap,
            MulticastTargetPreference::Any => false,
        };
        match (is_preferred, home.freq == freq) {
            (true, true) => MulticastTargetRank::PreferredHomeChannel(pos),
            (true, false) => MulticastTargetRank::PreferredOtherFreq(pos),
            (false, true) => MulticastTargetRank::SameFreqHomeChannel(pos),
            (false, false) => MulticastTargetRank::OtherFreqHomeChannel(pos),
        }
    }

    pub(super) fn retire_mac(&mut self, hwsim: MacAddress, mac: MacAddress) {
        let hit = |s, m| m == mac && matches_radio(s, hwsim);
        while let Some(suffix) = self
            .home_channels
            .iter()
            .position(|slot| slot.is_some_and(|h| hit(h.hwsim, h.mac)))
            .and_then(|pos| self.home_channels.get_mut(pos..))
        {
            suffix.rotate_left(1);
            if let Some(last) = suffix.last_mut() {
                *last = None;
            }
        }
        self.scan.take_if(|w| hit(w.hwsim, w.mac));
        self.p2p_action.iter_mut().for_each(|s| _ = s.take_if(|w| hit(w.hwsim, w.mac)));
        self.p2p_listen.take_if(|l| hit(l.timed().hwsim, l.timed().mac));
    }

    pub(super) fn has_tracked_radio(&self, hwsim: MacAddress) -> bool {
        self.tracked_macs.iter().any(|t| t.hwsim == hwsim)
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn tracked_radios_for_alias(
        &self,
        alias: MacAddress,
    ) -> impl Iterator<Item = MacAddress> + '_ {
        self.tracked_macs
            .iter()
            .filter(move |t| t.mac == alias && t.hwsim != alias)
            .map(|t| t.hwsim)
    }

    pub(super) fn add_mac_addr_for(
        &mut self,
        hwsim: MacAddress,
        mac: MacAddress,
        live: bool,
    ) -> Option<MacPair> {
        if let Some(pos) = self.tracked_macs.iter().position(|t| t.hwsim == hwsim && t.mac == mac) {
            let mut entry = self.tracked_macs.remove(pos);
            entry.count = entry.count.saturating_add(1);
            self.tracked_macs.push(entry);
            return None;
        }
        let evicted = (self.tracked_macs.len() >= MAX_TRACKED_MAC_REFS).then(|| {
            let idx = self
                .tracked_macs
                .iter()
                .position(|t| !self.is_protected_mac(t) && t.scan_tx)
                .or_else(|| self.tracked_macs.iter().rposition(|t| !self.is_protected_mac(t)))
                .unwrap_or(0);
            let removed = self.tracked_macs.remove(idx);
            self.retire_mac(removed.hwsim, removed.mac);
            (removed.hwsim, removed.mac)
        });
        let count = 1 + u32::from(live);
        self.tracked_macs.push(TrackedMac {
            hwsim,
            mac,
            count,
            non_scan_tx: false,
            scan_tx: false,
        });
        evicted
    }

    pub(super) fn del_mac_addr_for(&mut self, hw: MacAddress, mac: MacAddress, peer: bool) -> bool {
        if let Some(pos) = self.tracked_macs.iter().position(|t| t.hwsim == hw && t.mac == mac) {
            if let Some(entry) = self.tracked_macs.get_mut(pos)
                && entry.count > 1
            {
                entry.count -= 1;
                return false;
            }
            self.tracked_macs.remove(pos);
            return true;
        }
        !peer && !self.tracked_macs.iter().any(|t| t.mac == mac)
    }

    #[cfg(test)]
    fn add_mac_addr(&mut self, mac: MacAddress) -> Option<MacAddress> {
        self.add_mac_addr_for(mac, mac, false).map(|(_, m)| m)
    }

    #[cfg(test)]
    fn del_mac_addr(&mut self, mac: MacAddress) -> bool {
        if !self.del_mac_addr_for(mac, mac, false) {
            return false;
        }
        self.retire_mac(mac, mac);
        true
    }

    #[cfg(test)]
    pub(super) fn record_tx(&mut self, src: MacAddress, act: TxActivity, freq: u32, now: Duration) {
        self.record_tx_for(None, src, act, freq, now);
    }

    pub(super) fn record_tx_for(
        &mut self,
        hwsim: Option<MacAddress>,
        src_mac: MacAddress,
        activity: TxActivity,
        freq: u32,
        now: Duration,
    ) {
        if freq == 0 {
            return;
        }
        self.has_seen_tx = true;
        let pos = match hwsim {
            Some(h) => self.tracked_macs.iter().position(|t| t.hwsim == h && t.mac == src_mac),
            None => self.tracked_macs.iter().position(|t| t.mac == src_mac),
        };
        if let Some(pos) = pos {
            let mut entry = self.tracked_macs.remove(pos);
            if matches!(activity, TxActivity::ScanProbe) {
                if entry.count == 1 {
                    entry.scan_tx = true;
                }
            } else {
                entry.non_scan_tx = true;
            }
            self.tracked_macs.push(entry);
        }
        match activity {
            TxActivity::HostedAp => {
                self.clear_scan_for(src_mac);
                self.upsert_home_channel(hwsim, src_mac, freq, true);
            }
            TxActivity::P2pSearchProbe { listen_freq } if freq == P2P_SOCIAL_CH11_FREQ => {
                self.clear_p2p_action_for(src_mac);
                self.clear_scan_for(src_mac);
                self.p2p_listen = Some(P2pListen::Find(TimedFreq::new(
                    hwsim,
                    src_mac,
                    listen_freq.unwrap_or(freq),
                    now,
                    P2P_FIND_LISTEN_TTL,
                )));
            }
            TxActivity::P2pSearchProbe { .. } | TxActivity::ScanProbe => {
                if self.p2p_listen.is_some_and(|l| l.timed().mac == src_mac) {
                    self.p2p_listen = None;
                }
                self.clear_p2p_action_for(src_mac);
                self.scan = Some(TimedFreq::new(hwsim, src_mac, freq, now, SCAN_DWELL_TTL));
            }
            TxActivity::P2pListenProbeResp => {
                self.clear_scan_for(src_mac);
                self.clear_p2p_action_for(src_mac);
                // Preserve shorter p2p_find dwell so ProbeResp does not inflate it to 1000 ms.
                let preserve_find = matches!(
                    self.p2p_listen,
                    Some(P2pListen::Find(listen))
                        if listen.mac == src_mac && listen.freq == freq && listen.is_active(now)
                );
                if !preserve_find {
                    self.p2p_listen = Some(P2pListen::ProbeResp(TimedFreq::new(
                        hwsim,
                        src_mac,
                        freq,
                        now,
                        P2P_PROBE_RESP_LISTEN_TTL,
                    )));
                }
            }
            TxActivity::P2pAction => {
                self.clear_scan_for(src_mac);
                self.upsert_p2p_action(hwsim, src_mac, freq, now);
            }
            TxActivity::Other => {
                self.clear_timed_windows_for(src_mac);
                self.upsert_home_channel(hwsim, src_mac, freq, false);
            }
        }
    }

    pub(super) fn on_tx_nack(&mut self, src_mac: MacAddress) {
        self.clear_p2p_action_for(src_mac);
    }

    pub(super) fn has_p2p_action(&self, src_mac: MacAddress) -> bool {
        self.p2p_action.iter().flatten().any(|w| w.mac == src_mac)
    }

    pub fn can_receive_infra_on_freq(&self, ap_freq: u32, now: Duration) -> bool {
        !self.has_seen_tx
            || self.scan.is_some_and(|w| w.freq == ap_freq && w.is_active(now))
            || self.home_channels.iter().flatten().any(|h| h.freq == ap_freq)
    }

    pub(super) fn is_reachable_on_freq(&self, tx_freq: Option<u32>, now: Duration) -> bool {
        let Some(tx_freq) = tx_freq.filter(|&freq| freq != 0) else {
            return true;
        };
        if !self.has_seen_tx {
            return true;
        }
        let effective_window_for =
            |mac: MacAddress| self.timed_windows().find(|w| w.mac == mac && w.is_active(now));
        if self
            .timed_windows()
            .filter(|w| w.is_active(now))
            .any(|w| effective_window_for(w.mac).is_some_and(|top| top.freq == tx_freq))
        {
            return true;
        }
        self.home_channels
            .iter()
            .flatten()
            .any(|h| h.freq == tx_freq && effective_window_for(h.mac).is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: Duration = Duration::from_secs(10);
    const RADIO_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x10]);
    const P2P_VIF_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x20]);
    const THIRD_VIF_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x30]);

    const fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn client_on_radio(freq: u32) -> Client {
        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::Other, freq, T0);
        client
    }

    fn assert_only_freq(client: &Client, want: u32, bad: &[u32], now: Duration, label: &str) {
        assert!(
            client.is_reachable_on_freq(Some(want), now),
            "{label}: expected {want} at {now:?}"
        );
        for &freq in bad {
            assert!(
                !client.is_reachable_on_freq(Some(freq), now),
                "{label}: stale {freq} at {now:?}"
            );
        }
    }

    fn assert_ttl_window(client: &Client, active: u32, fallback: u32, end: Duration, label: &str) {
        assert_only_freq(client, active, &[fallback], end - ms(1), label);
        assert_only_freq(client, fallback, &[active], end, label);
    }

    #[test]
    fn test_is_reachable_on_freq_baseline() {
        let cases = [
            (None, Some(2412), true),
            (Some(2462), None, true),
            (Some(2462), Some(0), true),
            (Some(2462), Some(2462), true),
            (Some(2462), Some(2412), false),
        ];
        for (radio_freq, tx_freq, expected) in cases {
            let client = radio_freq.map_or_else(Client::new, client_on_radio);
            assert_eq!(
                client.is_reachable_on_freq(tx_freq, T0),
                expected,
                "radio={radio_freq:?} tx={tx_freq:?}"
            );
        }
    }

    #[test]
    fn test_record_tx_single_activity_ttl_windows() {
        let find_ch6 = TxActivity::P2pSearchProbe { listen_freq: Some(2437) };
        let find_bare = TxActivity::P2pSearchProbe { listen_freq: None };
        let resp = TxActivity::P2pListenProbeResp;
        let cases = [
            ("off_ch11_search_scan", 2437, find_ch6, 2412, 2412, SCAN_DWELL_TTL),
            ("ch11_search_listen", 2412, find_ch6, 2462, 2437, P2P_FIND_LISTEN_TTL),
            ("ch11_search_default_tx", 2412, find_bare, 2462, 2462, P2P_FIND_LISTEN_TTL),
            ("non_go_probe_resp_listen", 2437, resp, 2412, 2412, P2P_PROBE_RESP_LISTEN_TTL),
        ];
        for (label, radio_freq, activity, tx_freq, active_freq, ttl) in cases {
            let mut client = client_on_radio(radio_freq);
            client.record_tx(RADIO_MAC, activity, tx_freq, T0);
            assert_ttl_window(&client, active_freq, radio_freq, T0 + ttl, label);
        }
    }

    #[test]
    fn test_record_tx_scan_probe_clears_listen_and_expires_to_radio_freq() {
        let mut client = client_on_radio(2437);
        client.record_tx(
            RADIO_MAC,
            TxActivity::P2pSearchProbe { listen_freq: Some(2412) },
            2462,
            T0,
        );
        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 2462, T0 + ms(10));

        let end = T0 + ms(10) + SCAN_DWELL_TTL;
        assert!(!client.is_reachable_on_freq(Some(2412), end));
        assert_ttl_window(&client, 2462, 2437, end, "scan_probe_clears_listen");
    }

    #[test]
    fn test_record_tx_p2p_listen_probe_resp_listen_ttl() {
        let find_ch6 = TxActivity::P2pSearchProbe { listen_freq: Some(2437) };
        let probe_resp = TxActivity::P2pListenProbeResp;
        let expired = T0 + P2P_FIND_LISTEN_TTL;
        let cases = [
            ("same_freq_active", 2437, T0 + ms(100), T0 + P2P_FIND_LISTEN_TTL),
            ("different_freq", 2417, T0 + ms(100), T0 + ms(100) + P2P_PROBE_RESP_LISTEN_TTL),
            ("same_freq_expired", 2437, expired, expired + P2P_PROBE_RESP_LISTEN_TTL),
        ];
        for (label, freq, at, end) in cases {
            let mut client = client_on_radio(2412);
            client.record_tx(RADIO_MAC, find_ch6, 2462, T0);
            client.record_tx(RADIO_MAC, probe_resp, freq, at);
            assert_ttl_window(&client, freq, 2412, end, label);
        }
    }

    #[test]
    fn test_record_tx_standalone_p2p_listen_probe_resp_refreshes_ttl() {
        let mut client = client_on_radio(2412);
        client.record_tx(RADIO_MAC, TxActivity::P2pListenProbeResp, 2437, T0);
        client.record_tx(RADIO_MAC, TxActivity::P2pListenProbeResp, 2437, T0 + ms(400));

        assert_ttl_window(
            &client,
            2437,
            2412,
            T0 + ms(400) + P2P_PROBE_RESP_LISTEN_TTL,
            "standalone_probe_resp_refreshes_ttl",
        );
    }

    #[test]
    fn test_record_tx_p2p_action_overrides_listen_and_expires_to_listen() {
        let mut client = client_on_radio(2412);
        client.record_tx(RADIO_MAC, TxActivity::P2pListenProbeResp, 2437, T0);
        client.record_tx(RADIO_MAC, TxActivity::P2pAction, 2462, T0 + ms(10));

        assert_ttl_window(
            &client,
            2462,
            2437,
            T0 + ms(10) + P2P_ACTION_TTL,
            "p2p_action_overrides_listen",
        );
    }

    #[test]
    fn test_record_tx_clears_superseded_window() {
        use TxActivity::{Other, P2pAction, P2pSearchProbe, ScanProbe};

        let find_ch6 = P2pSearchProbe { listen_freq: Some(2437) };
        let probe_resp = TxActivity::P2pListenProbeResp;
        let after_scan = T0 + ms(10) + SCAN_DWELL_TTL;
        let cases = [
            (
                "action_then_ch11_search",
                (P2pAction, 2462),
                (find_ch6, 2462),
                T0 + ms(10),
                2437,
                2462,
            ),
            ("scan_then_ch11_search", (ScanProbe, 2462), (find_ch6, 2462), T0 + ms(10), 2437, 2462),
            ("resp_then_off_ch11", (probe_resp, 2437), (find_ch6, 2417), after_scan, 2412, 2437),
            ("action_then_scan", (P2pAction, 2437), (ScanProbe, 2462), after_scan, 2412, 2437),
            ("scan_then_resp", (ScanProbe, 2462), (probe_resp, 2437), T0 + ms(10), 2437, 2462),
            ("scan_then_action", (ScanProbe, 2437), (P2pAction, 2462), T0 + ms(10), 2462, 2437),
            ("action_then_resp", (P2pAction, 2462), (probe_resp, 2437), T0 + ms(10), 2437, 2462),
            ("resp_then_other", (probe_resp, 2462), (Other, 2437), T0 + ms(10), 2437, 2462),
            ("action_then_other", (P2pAction, 2462), (Other, 2437), T0 + ms(10), 2437, 2462),
            ("scan_then_other", (ScanProbe, 2462), (Other, 2437), T0 + ms(10), 2437, 2462),
        ];
        for (label, prior, next, at, reachable, unreachable) in cases {
            let mut client = client_on_radio(2412);
            client.record_tx(RADIO_MAC, prior.0, prior.1, T0);
            client.record_tx(RADIO_MAC, next.0, next.1, T0 + ms(10));
            assert_only_freq(&client, reachable, &[unreachable], at, label);
        }
    }

    #[test]
    fn test_unassociated_client_is_unreachable_after_timed_window_expires() {
        let cases = [
            ("scan_probe", TxActivity::ScanProbe, 2412, 2412, SCAN_DWELL_TTL),
            (
                "p2p_search_probe",
                TxActivity::P2pSearchProbe { listen_freq: Some(2437) },
                2462,
                2437,
                P2P_FIND_LISTEN_TTL,
            ),
            (
                "p2p_listen_resp",
                TxActivity::P2pListenProbeResp,
                2437,
                2437,
                P2P_PROBE_RESP_LISTEN_TTL,
            ),
            ("p2p_action", TxActivity::P2pAction, 2462, 2462, P2P_ACTION_TTL),
        ];
        for (label, activity, tx_freq, active_freq, ttl) in cases {
            let mut client = Client::new();
            client.record_tx(RADIO_MAC, activity, tx_freq, T0);
            assert!(client.is_reachable_on_freq(Some(active_freq), T0 + ttl - ms(1)), "{label}");
            for freq in [2412, 2437, 2462] {
                assert!(
                    !client.is_reachable_on_freq(Some(freq), T0 + ttl),
                    "{label}: unexpected wildcard ACK on {freq} after TTL"
                );
            }
        }
    }

    #[test]
    fn test_record_tx_hosted_ap_updates_radio_freq_without_clearing_p2p_windows() {
        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::P2pListenProbeResp, 2412, T0);
        client.record_tx(RADIO_MAC, TxActivity::P2pAction, 2462, T0 + ms(10));
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0 + ms(20));

        assert_only_freq(&client, 2462, &[2437], T0 + ms(20), "hosted_ap_keeps_action");
        assert_ttl_window(&client, 2462, 2412, T0 + ms(10) + P2P_ACTION_TTL, "action_to_listen");
        assert_ttl_window(&client, 2412, 2437, T0 + P2P_PROBE_RESP_LISTEN_TTL, "listen_to_radio");
    }

    #[test]
    fn test_record_tx_hosted_ap_clears_scan_window() {
        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 2412, T0);
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0 + ms(10));

        assert_only_freq(&client, 2437, &[2412], T0 + ms(10), "hosted_ap_clears_scan");
    }

    #[test]
    fn test_on_tx_nack_clears_p2p_action_and_restores_active_listen() {
        let mut client = Client::new();
        client.record_tx(
            RADIO_MAC,
            TxActivity::P2pSearchProbe { listen_freq: Some(2437) },
            2462,
            T0,
        );
        client.record_tx(RADIO_MAC, TxActivity::P2pAction, 2462, T0 + ms(10));
        client.on_tx_nack(RADIO_MAC);

        assert_only_freq(&client, 2437, &[2462], T0 + ms(10), "on_tx_nack_restores_listen");
    }

    #[test]
    fn test_timed_freq_backward_clock_jump_falls_back_to_radio_freq() {
        let mut client = client_on_radio(2412);
        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 2462, T0);

        assert_only_freq(&client, 2412, &[2462], T0 - ms(1), "backward_clock_jump_1ms");
        assert_only_freq(&client, 2412, &[2462], T0 - ms(500), "backward_clock_jump_500ms");
    }

    #[test]
    fn test_concurrent_home_channels_preserve_two_vifs() {
        let mut client = Client::new();
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, 2462, T0);
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0 + ms(10));

        assert!(client.is_reachable_on_freq(Some(2437), T0 + ms(10)));
        assert!(client.is_reachable_on_freq(Some(2462), T0 + ms(10)));
        assert!(!client.is_reachable_on_freq(Some(2412), T0 + ms(10)));
    }

    #[test]
    fn test_third_persistent_vif_evicts_lru_home_channel() {
        let mut client = Client::new();
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, 2462, T0);
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0 + ms(10));
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, 2462, T0 + ms(20));

        client.record_tx(THIRD_VIF_MAC, TxActivity::Other, 2412, T0 + ms(30));

        assert!(client.is_reachable_on_freq(Some(2462), T0 + ms(30)));
        assert!(client.is_reachable_on_freq(Some(2412), T0 + ms(30)));
        assert!(!client.is_reachable_on_freq(Some(2437), T0 + ms(30)));
    }

    #[test]
    fn test_scan_probe_does_not_shadow_other_vif_home_channel() {
        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0);
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, 2462, T0 + ms(5));
        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 2412, T0 + ms(10));

        let end = T0 + ms(10) + SCAN_DWELL_TTL;
        assert!(client.is_reachable_on_freq(Some(2412), end - ms(1)));
        assert!(client.is_reachable_on_freq(Some(2462), end - ms(1)));
        assert!(!client.is_reachable_on_freq(Some(2437), end - ms(1)));
        assert!(!client.is_reachable_on_freq(Some(2417), end - ms(1)));

        assert!(!client.is_reachable_on_freq(Some(2412), end));
        assert!(client.is_reachable_on_freq(Some(2437), end));
        assert!(client.is_reachable_on_freq(Some(2462), end));
    }

    #[test]
    fn test_canceled_randomized_scans_evict_old_scans_without_dropping_home_channels() {
        const CANCELED_SCANS: u8 = 20;
        let mut client = Client::new();
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0);
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, 2462, T0 + ms(5));

        let mut evicted = Vec::new();
        for i in 1..=CANCELED_SCANS {
            let scan_mac = MacAddress::new([0x02, 0xCC, 0x00, 0x00, 0x00, i]);
            if let Some(mac) = client.add_mac_addr(scan_mac) {
                evicted.push(mac);
            }
            client.record_tx(scan_mac, TxActivity::ScanProbe, 2412, T0 + ms(10 + u64::from(i)));
        }

        assert_eq!(evicted.len(), 5);
        assert!(!evicted.contains(&P2P_VIF_MAC));
        assert!(!evicted.contains(&RADIO_MAC));
        let after_scans = T0 + ms(10 + u64::from(CANCELED_SCANS)) + SCAN_DWELL_TTL;
        assert!(client.is_reachable_on_freq(Some(2437), after_scans));
        assert!(client.is_reachable_on_freq(Some(2462), after_scans));
        assert!(!client.is_reachable_on_freq(Some(2412), after_scans));
    }

    #[test]
    fn test_add_and_del_mac_addr_refcount_retires_only_on_last_delete() {
        let mut client = Client::new();
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0);
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, 2462, T0 + ms(5));

        assert!(!client.del_mac_addr(P2P_VIF_MAC));
        assert!(client.is_reachable_on_freq(Some(2462), T0 + ms(10)));
        assert!(client.del_mac_addr(P2P_VIF_MAC));
        assert!(!client.is_reachable_on_freq(Some(2462), T0 + ms(10)));
        assert!(client.is_reachable_on_freq(Some(2437), T0 + ms(10)));
    }

    #[test]
    fn test_del_mac_addr_retiring_last_home_channel_becomes_idle_not_unseen() {
        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0);

        assert!(client.del_mac_addr(RADIO_MAC));
        assert!(!client.is_reachable_on_freq(Some(2437), T0 + ms(10)));
        assert!(!client.is_reachable_on_freq(Some(2462), T0 + ms(10)));
    }

    #[test]
    fn test_del_mac_addr_clears_active_timed_window_owned_by_retired_mac() {
        for (name, activity, freq) in [
            ("scan", TxActivity::ScanProbe, 2412),
            ("p2p_action", TxActivity::P2pAction, 2462),
            ("p2p_listen", TxActivity::P2pListenProbeResp, 2462),
        ] {
            let mut client = Client::new();
            client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0);
            client.record_tx(P2P_VIF_MAC, activity, freq, T0 + ms(10));

            assert!(client.del_mac_addr(THIRD_VIF_MAC), "{name}: non-owner delete");
            assert!(
                client.is_reachable_on_freq(Some(freq), T0 + ms(20)),
                "{name}: non-owner delete keeps active window reachable"
            );
            assert!(
                client.is_reachable_on_freq(Some(2437), T0 + ms(20)),
                "{name}: non-owner delete keeps wlan0 home reachable"
            );

            assert!(client.del_mac_addr(P2P_VIF_MAC), "{name}: owner delete");
            assert_only_freq(&client, 2437, &[freq], T0 + ms(20), &format!("{name}_owner_cleared"));
        }
    }

    #[test]
    fn test_canceled_scans_preserve_active_p2p_dev_mac_and_refresh_recency() {
        const CANCELED_SCANS: u8 = 20;
        let mut client = Client::new();
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);
        client.record_tx(
            P2P_VIF_MAC,
            TxActivity::P2pSearchProbe { listen_freq: Some(2412) },
            2462,
            T0,
        );

        let mut evicted = Vec::new();
        for i in 1..=CANCELED_SCANS {
            let scan_mac = MacAddress::new([0x02, 0xDD, 0x00, 0x00, 0x00, i]);
            if let Some(mac) = client.add_mac_addr(scan_mac) {
                evicted.push(mac);
            }
            if i == 10 {
                client.record_tx(P2P_VIF_MAC, TxActivity::P2pAction, 2462, T0 + ms(20));
            }
        }

        assert_eq!(evicted.len(), 5);
        assert!(!evicted.contains(&P2P_VIF_MAC));
    }

    #[test]
    fn test_other_mac_tx_preserves_concurrent_scan_window() {
        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2437, T0);
        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 2412, T0 + ms(10));

        // Concurrent P2P GO beacon on P2P_VIF_MAC must not clear wlan0's active scan dwell.
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, 2462, T0 + ms(20));

        let scan_end = T0 + ms(10) + SCAN_DWELL_TTL;
        assert!(client.is_reachable_on_freq(Some(2412), scan_end - ms(1)));
        assert!(client.is_reachable_on_freq(Some(2462), scan_end - ms(1)));
        assert!(!client.is_reachable_on_freq(Some(2437), scan_end - ms(1)));
        assert!(client.is_reachable_on_freq(Some(2437), scan_end));
        assert!(client.is_reachable_on_freq(Some(2462), scan_end));
    }

    #[test]
    fn test_wlan0_scan_preserves_p2p_dev_eviction_protection_after_window_expires() {
        const CANCELED_SCANS: u8 = 20;
        let mut client = Client::new();
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);
        client.record_tx(
            P2P_VIF_MAC,
            TxActivity::P2pSearchProbe { listen_freq: Some(2412) },
            2462,
            T0,
        );
        // Simulate wlan0 scanning and p2p-dev's listen window expiring before canceled scans.
        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 2437, T0 + ms(10));

        let mut evicted = Vec::new();
        for i in 1..=CANCELED_SCANS {
            let scan_mac = MacAddress::new([0x02, 0xEE, 0x00, 0x00, 0x00, i]);
            if let Some(mac) = client.add_mac_addr(scan_mac) {
                evicted.push(mac);
            }
            client.record_tx(scan_mac, TxActivity::ScanProbe, 2412, T0 + ms(5_000 + u64::from(i)));
        }

        assert_eq!(evicted.len(), 5);
        assert!(!evicted.contains(&P2P_VIF_MAC));
    }

    #[test]
    fn test_concurrent_p2p_action_on_wlan0_preserves_p2p_dev_listen_window() {
        let mut client = Client::new();
        client.record_tx(
            P2P_VIF_MAC,
            TxActivity::P2pSearchProbe { listen_freq: Some(2412) },
            2462,
            T0,
        );
        client.record_tx(RADIO_MAC, TxActivity::P2pAction, 2437, T0 + ms(10));

        assert!(client.is_reachable_on_freq(Some(2412), T0 + ms(20)));
        assert!(client.is_reachable_on_freq(Some(2437), T0 + ms(20)));
        assert!(!client.is_reachable_on_freq(Some(2462), T0 + ms(20)));
    }

    #[test]
    fn test_idle_p2p_dev_mac_survives_canceled_scans_and_keeps_refcount() {
        const CANCELED_SCANS: u8 = 20;
        let mut client = Client::new();
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);

        let mut evicted = Vec::new();
        for i in 1..=CANCELED_SCANS {
            let scan_mac = MacAddress::new([0x02, 0xFF, 0x00, 0x00, 0x00, i]);
            if let Some(mac) = client.add_mac_addr(scan_mac) {
                evicted.push(mac);
            }
            client.record_tx(scan_mac, TxActivity::ScanProbe, 2412, T0 + ms(u64::from(i)));
        }

        assert_eq!(evicted.len(), 5);
        assert!(!evicted.contains(&P2P_VIF_MAC));
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);
        assert!(!client.del_mac_addr(P2P_VIF_MAC));
    }

    #[test]
    fn test_concurrent_p2p_action_on_wlan0_preserves_p2p_dev_action_and_nack_is_mac_scoped() {
        let mut client = Client::new();
        client.record_tx(P2P_VIF_MAC, TxActivity::P2pAction, 2462, T0);
        client.record_tx(RADIO_MAC, TxActivity::P2pAction, 2437, T0 + ms(10));

        assert!(client.is_reachable_on_freq(Some(2462), T0 + ms(20)));
        assert!(client.is_reachable_on_freq(Some(2437), T0 + ms(20)));

        client.on_tx_nack(RADIO_MAC);
        assert!(client.is_reachable_on_freq(Some(2462), T0 + ms(20)));
        assert!(!client.is_reachable_on_freq(Some(2437), T0 + ms(20)));
    }

    #[test]
    fn test_unassociated_wlan0_non_randomized_scan_survives_canceled_randomized_scans() {
        const CANCELED_SCANS: u8 = 20;
        let mut client = Client::new();
        assert_eq!(client.add_mac_addr(RADIO_MAC), None);
        assert_eq!(client.add_mac_addr(RADIO_MAC), None);
        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 2412, T0);
        assert!(!client.del_mac_addr(RADIO_MAC));

        let mut evicted = Vec::new();
        for i in 1..=CANCELED_SCANS {
            let scan_mac = MacAddress::new([0x02, 0xFA, 0x00, 0x00, 0x00, i]);
            if let Some(mac) = client.add_mac_addr(scan_mac) {
                evicted.push(mac);
            }
            client.record_tx(scan_mac, TxActivity::ScanProbe, 2437, T0 + ms(u64::from(i)));
        }

        assert_eq!(evicted.len(), 5);
        assert!(!evicted.contains(&RADIO_MAC));
        assert_eq!(client.add_mac_addr(RADIO_MAC), None);
        assert!(!client.del_mac_addr(RADIO_MAC));
    }

    #[test]
    fn test_early_canceled_scans_without_probe_tx_preserve_idle_p2p_dev_mac() {
        const CANCELED_SCANS: u8 = 20;
        let mut client = Client::new();
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);

        let mut evicted = Vec::new();
        for i in 1..=CANCELED_SCANS {
            let scan_mac = MacAddress::new([0x02, 0xFB, 0x00, 0x00, 0x00, i]);
            if let Some(mac) = client.add_mac_addr(scan_mac) {
                evicted.push(mac);
            }
        }

        assert_eq!(evicted.len(), 5);
        assert!(!evicted.contains(&P2P_VIF_MAC));
        assert_eq!(client.add_mac_addr(P2P_VIF_MAC), None);
        assert!(!client.del_mac_addr(P2P_VIF_MAC));
    }

    #[test]
    fn test_forced_eviction_of_protected_mac_retires_its_channel_state() {
        let mut client = Client::new();
        let first_mac = MacAddress::new([0x02, 0xFC, 0x00, 0x00, 0x00, 0x01]);
        assert_eq!(client.add_mac_addr(first_mac), None);
        client.record_tx(first_mac, TxActivity::P2pAction, 2412, T0);

        for i in 2..=MAX_TRACKED_MAC_REFS as u8 {
            let mac = MacAddress::new([0x02, 0xFC, 0x00, 0x00, 0x00, i]);
            assert_eq!(client.add_mac_addr(mac), None);
            client.record_tx(mac, TxActivity::Other, 2437, T0 + ms(u64::from(i)));
        }

        let extra_mac = MacAddress::new([0x02, 0xFC, 0x00, 0x00, 0x00, 0xFF]);
        assert_eq!(client.add_mac_addr(extra_mac), Some(first_mac));
        assert!(!client.is_reachable_on_freq(Some(2412), T0 + ms(50)));
        assert!(client.is_reachable_on_freq(Some(2437), T0 + ms(50)));
    }

    fn assert_preferred_rank_chain(
        client: &Client,
        preference: MulticastTargetPreference,
        preferred_mac: MacAddress,
        secondary_mac: MacAddress,
        scan_mac: MacAddress,
        home_freq: u32,
        other_freq: u32,
    ) {
        let preferred_home = client.multicast_target_rank(preferred_mac, home_freq, preference);
        let preferred_other = client.multicast_target_rank(preferred_mac, other_freq, preference);
        let secondary_home = client.multicast_target_rank(secondary_mac, home_freq, preference);
        let secondary_other = client.multicast_target_rank(secondary_mac, other_freq, preference);
        let scan = client.multicast_target_rank(scan_mac, home_freq, preference);

        assert!(preferred_home < preferred_other);
        assert!(preferred_other < secondary_home);
        assert!(secondary_home < secondary_other);
        assert!(secondary_other < scan);
    }

    #[test]
    fn test_multicast_target_rank_prefers_hosted_ap_over_other_and_scan() {
        const FREQ_2437: u32 = 2437;
        const FREQ_2412: u32 = 2412;
        const SCAN_MAC: MacAddress = MacAddress::new([0x02, 0xAA, 0x00, 0x00, 0x00, 0x01]);

        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, FREQ_2437, T0);
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, FREQ_2437, T0 + Duration::from_millis(10));
        client.record_tx(
            SCAN_MAC,
            TxActivity::ScanProbe,
            FREQ_2437,
            T0 + Duration::from_millis(20),
        );

        assert_preferred_rank_chain(
            &client,
            MulticastTargetPreference::HostedAp,
            RADIO_MAC,
            P2P_VIF_MAC,
            SCAN_MAC,
            FREQ_2437,
            FREQ_2412,
        );
    }

    #[test]
    fn test_multicast_target_rank_uses_mru_when_preference_is_any() {
        const FREQ_2437: u32 = 2437;
        const FREQ_2412: u32 = 2412;

        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, FREQ_2437, T0);
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, FREQ_2437, T0 + Duration::from_millis(10));

        let p2p_same_freq =
            client.multicast_target_rank(P2P_VIF_MAC, FREQ_2437, MulticastTargetPreference::Any);
        let wlan0_same_freq =
            client.multicast_target_rank(RADIO_MAC, FREQ_2437, MulticastTargetPreference::Any);
        let p2p_other_freq =
            client.multicast_target_rank(P2P_VIF_MAC, FREQ_2412, MulticastTargetPreference::Any);
        assert!(p2p_same_freq < wlan0_same_freq);
        assert!(wlan0_same_freq < p2p_other_freq);
    }

    #[test]
    fn test_multicast_target_rank_prefers_non_hosted_vif_for_non_hosted_infra() {
        const FREQ_2437: u32 = 2437;
        const FREQ_2412: u32 = 2412;
        const SCAN_MAC: MacAddress = MacAddress::new([0x02, 0xAA, 0x00, 0x00, 0x00, 0x01]);

        let mut client = Client::new();
        client.record_tx(P2P_VIF_MAC, TxActivity::Other, FREQ_2437, T0);
        client.record_tx(
            RADIO_MAC,
            TxActivity::HostedAp,
            FREQ_2437,
            T0 + Duration::from_millis(10),
        );
        client.record_tx(
            SCAN_MAC,
            TxActivity::ScanProbe,
            FREQ_2437,
            T0 + Duration::from_millis(20),
        );

        assert_preferred_rank_chain(
            &client,
            MulticastTargetPreference::NonHostedInfra,
            P2P_VIF_MAC,
            RADIO_MAC,
            SCAN_MAC,
            FREQ_2437,
            FREQ_2412,
        );
    }

    #[test]
    fn test_multicast_target_rank_prefers_newer_rotated_mac_on_same_freq() {
        const FREQ_2437: u32 = 2437;
        const ROTATED_STA_1: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
        const ROTATED_STA_2: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x12]);

        let mut client = Client::new();
        client.record_tx(ROTATED_STA_1, TxActivity::HostedAp, FREQ_2437, T0);
        client.record_tx(
            ROTATED_STA_2,
            TxActivity::HostedAp,
            FREQ_2437,
            T0 + Duration::from_millis(10),
        );

        let rank_1 = client.multicast_target_rank(
            ROTATED_STA_1,
            FREQ_2437,
            MulticastTargetPreference::HostedAp,
        );
        let rank_2 = client.multicast_target_rank(
            ROTATED_STA_2,
            FREQ_2437,
            MulticastTargetPreference::HostedAp,
        );
        assert!(rank_2 < rank_1);
    }

    #[test]
    fn test_can_receive_infra_on_freq_preserves_home_channel_during_p2p_windows() {
        let mut client = Client::new();
        client.record_tx(RADIO_MAC, TxActivity::HostedAp, 2412, T0);
        client.record_tx(RADIO_MAC, TxActivity::P2pListenProbeResp, 2462, T0 + ms(10));
        client.record_tx(RADIO_MAC, TxActivity::P2pAction, 2437, T0 + ms(20));

        assert!(client.can_receive_infra_on_freq(2412, T0 + ms(20)));
        assert!(!client.can_receive_infra_on_freq(2462, T0 + ms(20)));
        assert!(!client.can_receive_infra_on_freq(2437, T0 + ms(20)));
        assert!(!client.can_receive_infra_on_freq(5180, T0 + ms(20)));
    }

    #[test]
    fn test_can_receive_infra_on_freq_allows_active_scan_and_home_channel() {
        let mut client = client_on_radio(2412);
        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 5180, T0);
        let end = T0 + SCAN_DWELL_TTL;

        assert!(client.can_receive_infra_on_freq(5180, end - ms(1)));
        assert!(client.can_receive_infra_on_freq(2412, end - ms(1)));
        assert!(!client.can_receive_infra_on_freq(2437, end - ms(1)));
        assert!(client.can_receive_infra_on_freq(2412, end));
        assert!(!client.can_receive_infra_on_freq(5180, end));
    }

    #[test]
    fn test_can_receive_infra_on_freq_allows_unseen_and_blocks_idle() {
        let mut client = Client::new();
        assert!(client.can_receive_infra_on_freq(5180, T0));

        client.record_tx(RADIO_MAC, TxActivity::ScanProbe, 2412, T0);
        assert!(!client.can_receive_infra_on_freq(2412, T0 + SCAN_DWELL_TTL));
        assert!(!client.can_receive_infra_on_freq(5180, T0 + SCAN_DWELL_TTL));
    }

    #[test]
    fn test_record_tx_ignores_zero_freq() {
        let mut unseen = Client::new();
        unseen.record_tx(RADIO_MAC, TxActivity::ScanProbe, 0, T0);
        assert!(unseen.can_receive_infra_on_freq(5180, T0));
        assert!(unseen.is_reachable_on_freq(Some(2437), T0));

        let mut tuned = client_on_radio(2412);
        tuned.record_tx(RADIO_MAC, TxActivity::Other, 0, T0 + ms(10));
        assert!(tuned.can_receive_infra_on_freq(2412, T0 + ms(10)));
        assert!(!tuned.can_receive_infra_on_freq(5180, T0 + ms(10)));
    }
}
