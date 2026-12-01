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

use netsim_packets::MacAddress;

use crate::error::WifiError;

pub(crate) type WifiResult<T> = Result<T, WifiError>;

#[derive(Clone, Debug)]
pub struct Station {
    pub client_id: u32,
    pub addr: MacAddress,
    pub hwsim_addr: MacAddress,
    pub freq: u32,
}

impl Station {
    pub fn new(client_id: u32, addr: MacAddress, hwsim_addr: MacAddress) -> Self {
        Self { client_id, addr, hwsim_addr, freq: 0 }
    }

    pub fn update_freq(&mut self, freq: u32) {
        self.freq = freq;
    }
}

const P2P_SOCIAL_CH11_FREQ: u32 = 2462;
// 30 ms active scan dwell; 58-68 ms final-channel return.
const SCAN_DWELL_TTL_MS: u64 = 80;
// Ceil of 300 TU (307.2 ms) for p2p_listen_in_find; covers answered GAS_INIT_REQ while below 337.7 ms timeout.
const P2P_FIND_LISTEN_TTL_MS: u64 = 308;
// wpa_supplicant p2p_go_neg_req_cb 500 ms wait (within 1000 ms RoC cap).
const P2P_ACTION_TTL_MS: u64 = 500;
// mac80211_hwsim max_remain_on_channel_duration = 1000 ms.
const P2P_PROBE_RESP_LISTEN_TTL_MS: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimedFreq {
    freq: u32,
    started_ms: u64,
    ttl_ms: u64,
}

impl TimedFreq {
    fn new(freq: u32, started_ms: u64, ttl_ms: u64) -> Self {
        Self { freq, started_ms, ttl_ms }
    }

    fn is_active(&self, now_ms: u64) -> bool {
        // Reject backward wall-clock jumps where now_ms < started_ms.
        now_ms.checked_sub(self.started_ms).is_some_and(|elapsed| elapsed < self.ttl_ms)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RadioFreq {
    Unseen,
    Idle,
    Tuned(u32),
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

#[derive(Clone, Debug)]
pub struct Client {
    pub enabled: bool,
    pub tx_count: u32,
    pub rx_count: u32,
    pub p2p_tx_count: u64,
    pub p2p_rx_count: u64,
    radio_freq: RadioFreq,
    p2p_listen: Option<P2pListen>,
    p2p_action: Option<TimedFreq>,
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
            tx_count: 0,
            rx_count: 0,
            p2p_tx_count: 0,
            p2p_rx_count: 0,
            radio_freq: RadioFreq::Unseen,
            p2p_listen: None,
            p2p_action: None,
            scan: None,
        }
    }

    fn mark_tx_seen(&mut self) {
        if self.radio_freq == RadioFreq::Unseen {
            self.radio_freq = RadioFreq::Idle;
        }
    }

    pub(super) fn record_tx(&mut self, activity: TxActivity, freq: u32, now_ms: u64) {
        match activity {
            TxActivity::HostedAp => {
                self.scan = None;
                self.radio_freq = RadioFreq::Tuned(freq);
            }
            TxActivity::P2pSearchProbe { listen_freq } if freq == P2P_SOCIAL_CH11_FREQ => {
                self.mark_tx_seen();
                self.p2p_action = None;
                self.p2p_listen = Some(P2pListen::Find(TimedFreq::new(
                    listen_freq.unwrap_or(freq),
                    now_ms,
                    P2P_FIND_LISTEN_TTL_MS,
                )));
                self.scan = None;
            }
            TxActivity::P2pSearchProbe { .. } | TxActivity::ScanProbe => {
                self.mark_tx_seen();
                self.p2p_listen = None;
                self.p2p_action = None;
                self.scan = Some(TimedFreq::new(freq, now_ms, SCAN_DWELL_TTL_MS));
            }
            TxActivity::P2pListenProbeResp => {
                self.mark_tx_seen();
                self.scan = None;
                self.p2p_action = None;
                // Preserve shorter p2p_find dwell so ProbeResp does not inflate it to 1000 ms.
                let preserve_find = matches!(
                    self.p2p_listen,
                    Some(P2pListen::Find(listen)) if listen.freq == freq && listen.is_active(now_ms)
                );
                if !preserve_find {
                    self.p2p_listen = Some(P2pListen::ProbeResp(TimedFreq::new(
                        freq,
                        now_ms,
                        P2P_PROBE_RESP_LISTEN_TTL_MS,
                    )));
                }
            }
            TxActivity::P2pAction => {
                self.mark_tx_seen();
                self.scan = None;
                self.p2p_action = Some(TimedFreq::new(freq, now_ms, P2P_ACTION_TTL_MS));
            }
            TxActivity::Other => {
                self.p2p_listen = None;
                self.p2p_action = None;
                self.scan = None;
                self.radio_freq = RadioFreq::Tuned(freq);
            }
        }
    }

    pub(super) fn on_tx_nack(&mut self) {
        self.p2p_action = None;
    }

    pub(super) fn has_p2p_action(&self) -> bool {
        self.p2p_action.is_some()
    }

    pub(super) fn is_reachable_on_freq(&self, tx_freq: Option<u32>, now_ms: u64) -> bool {
        let Some(tx_freq) = tx_freq else {
            return true;
        };
        if let Some(window) = [self.scan, self.p2p_action, self.p2p_listen.map(P2pListen::timed)]
            .into_iter()
            .flatten()
            .find(|w| w.is_active(now_ms))
        {
            return tx_freq == window.freq;
        }
        match self.radio_freq {
            RadioFreq::Unseen => true,
            RadioFreq::Idle => false,
            RadioFreq::Tuned(freq) => tx_freq == freq,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 10_000;

    fn client_on_radio(freq: u32) -> Client {
        let mut client = Client::new();
        client.record_tx(TxActivity::Other, freq, T0);
        client
    }

    fn assert_only_freq(client: &Client, want: u32, bad: &[u32], now: u64, label: &str) {
        assert!(client.is_reachable_on_freq(Some(want), now), "{label}: expected {want} at {now}");
        for &freq in bad {
            assert!(
                !client.is_reachable_on_freq(Some(freq), now),
                "{label}: stale {freq} at {now}"
            );
        }
    }

    fn assert_ttl_window(client: &Client, active: u32, fallback: u32, end: u64, label: &str) {
        assert_only_freq(client, active, &[fallback], end - 1, label);
        assert_only_freq(client, fallback, &[active], end, label);
    }

    #[test]
    fn test_is_reachable_on_freq_baseline() {
        let cases = [
            (None, Some(2412), true),
            (Some(2462), None, true),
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
            ("off_ch11_search_scan", 2437, find_ch6, 2412, 2412, SCAN_DWELL_TTL_MS),
            ("ch11_search_listen", 2412, find_ch6, 2462, 2437, P2P_FIND_LISTEN_TTL_MS),
            ("ch11_search_default_tx", 2412, find_bare, 2462, 2462, P2P_FIND_LISTEN_TTL_MS),
            ("non_go_probe_resp_listen", 2437, resp, 2412, 2412, P2P_PROBE_RESP_LISTEN_TTL_MS),
        ];
        for (label, radio_freq, activity, tx_freq, active_freq, ttl_ms) in cases {
            let mut client = client_on_radio(radio_freq);
            client.record_tx(activity, tx_freq, T0);
            assert_ttl_window(&client, active_freq, radio_freq, T0 + ttl_ms, label);
        }
    }

    #[test]
    fn test_record_tx_scan_probe_clears_listen_and_expires_to_radio_freq() {
        let mut client = client_on_radio(2437);
        client.record_tx(TxActivity::P2pSearchProbe { listen_freq: Some(2412) }, 2462, T0);
        client.record_tx(TxActivity::ScanProbe, 2462, T0 + 10);

        let end = T0 + 10 + SCAN_DWELL_TTL_MS;
        assert!(!client.is_reachable_on_freq(Some(2412), end));
        assert_ttl_window(&client, 2462, 2437, end, "scan_probe_clears_listen");
    }

    #[test]
    fn test_record_tx_p2p_listen_probe_resp_listen_ttl() {
        let find_ch6 = TxActivity::P2pSearchProbe { listen_freq: Some(2437) };
        let probe_resp = TxActivity::P2pListenProbeResp;
        let expired = T0 + P2P_FIND_LISTEN_TTL_MS;
        let cases = [
            ("same_freq_active", 2437, T0 + 100, T0 + P2P_FIND_LISTEN_TTL_MS),
            ("different_freq", 2417, T0 + 100, T0 + 100 + P2P_PROBE_RESP_LISTEN_TTL_MS),
            ("same_freq_expired", 2437, expired, expired + P2P_PROBE_RESP_LISTEN_TTL_MS),
        ];
        for (label, freq, at_ms, end_ms) in cases {
            let mut client = client_on_radio(2412);
            client.record_tx(find_ch6, 2462, T0);
            client.record_tx(probe_resp, freq, at_ms);
            assert_ttl_window(&client, freq, 2412, end_ms, label);
        }
    }

    #[test]
    fn test_record_tx_standalone_p2p_listen_probe_resp_refreshes_ttl() {
        let mut client = client_on_radio(2412);
        client.record_tx(TxActivity::P2pListenProbeResp, 2437, T0);
        client.record_tx(TxActivity::P2pListenProbeResp, 2437, T0 + 400);

        assert_ttl_window(
            &client,
            2437,
            2412,
            T0 + 400 + P2P_PROBE_RESP_LISTEN_TTL_MS,
            "standalone_probe_resp_refreshes_ttl",
        );
    }

    #[test]
    fn test_record_tx_p2p_action_overrides_listen_and_expires_to_listen() {
        let mut client = client_on_radio(2412);
        client.record_tx(TxActivity::P2pListenProbeResp, 2437, T0);
        client.record_tx(TxActivity::P2pAction, 2462, T0 + 10);

        assert_ttl_window(
            &client,
            2462,
            2437,
            T0 + 10 + P2P_ACTION_TTL_MS,
            "p2p_action_overrides_listen",
        );
    }

    #[test]
    fn test_record_tx_clears_superseded_window() {
        use TxActivity::{Other, P2pAction, P2pSearchProbe, ScanProbe};

        let find_ch6 = P2pSearchProbe { listen_freq: Some(2437) };
        let probe_resp = TxActivity::P2pListenProbeResp;
        let after_scan = T0 + 10 + SCAN_DWELL_TTL_MS;
        let cases = [
            ("action_then_ch11_search", (P2pAction, 2462), (find_ch6, 2462), T0 + 10, 2437, 2462),
            ("scan_then_ch11_search", (ScanProbe, 2462), (find_ch6, 2462), T0 + 10, 2437, 2462),
            ("resp_then_off_ch11", (probe_resp, 2437), (find_ch6, 2417), after_scan, 2412, 2437),
            ("action_then_scan", (P2pAction, 2437), (ScanProbe, 2462), after_scan, 2412, 2437),
            ("scan_then_resp", (ScanProbe, 2462), (probe_resp, 2437), T0 + 10, 2437, 2462),
            ("scan_then_action", (ScanProbe, 2437), (P2pAction, 2462), T0 + 10, 2462, 2437),
            ("action_then_resp", (P2pAction, 2462), (probe_resp, 2437), T0 + 10, 2437, 2462),
            ("resp_then_other", (probe_resp, 2462), (Other, 2437), T0 + 10, 2437, 2462),
            ("action_then_other", (P2pAction, 2462), (Other, 2437), T0 + 10, 2437, 2462),
            ("scan_then_other", (ScanProbe, 2462), (Other, 2437), T0 + 10, 2437, 2462),
        ];
        for (label, prior, next, at_ms, reachable, unreachable) in cases {
            let mut client = client_on_radio(2412);
            client.record_tx(prior.0, prior.1, T0);
            client.record_tx(next.0, next.1, T0 + 10);
            assert_only_freq(&client, reachable, &[unreachable], at_ms, label);
        }
    }

    #[test]
    fn test_unassociated_client_is_unreachable_after_timed_window_expires() {
        let cases = [
            ("scan_probe", TxActivity::ScanProbe, 2412, 2412, SCAN_DWELL_TTL_MS),
            (
                "p2p_search_probe",
                TxActivity::P2pSearchProbe { listen_freq: Some(2437) },
                2462,
                2437,
                P2P_FIND_LISTEN_TTL_MS,
            ),
            (
                "p2p_listen_resp",
                TxActivity::P2pListenProbeResp,
                2437,
                2437,
                P2P_PROBE_RESP_LISTEN_TTL_MS,
            ),
            ("p2p_action", TxActivity::P2pAction, 2462, 2462, P2P_ACTION_TTL_MS),
        ];
        for (label, activity, tx_freq, active_freq, ttl_ms) in cases {
            let mut client = Client::new();
            client.record_tx(activity, tx_freq, T0);
            assert!(client.is_reachable_on_freq(Some(active_freq), T0 + ttl_ms - 1), "{label}");
            for freq in [2412, 2437, 2462] {
                assert!(
                    !client.is_reachable_on_freq(Some(freq), T0 + ttl_ms),
                    "{label}: unexpected wildcard ACK on {freq} after TTL"
                );
            }
        }
    }

    #[test]
    fn test_record_tx_hosted_ap_updates_radio_freq_without_clearing_p2p_windows() {
        let mut client = Client::new();
        client.record_tx(TxActivity::P2pListenProbeResp, 2412, T0);
        client.record_tx(TxActivity::P2pAction, 2462, T0 + 10);
        client.record_tx(TxActivity::HostedAp, 2437, T0 + 20);

        assert_only_freq(&client, 2462, &[2437], T0 + 20, "hosted_ap_keeps_action");
        assert_ttl_window(&client, 2462, 2412, T0 + 10 + P2P_ACTION_TTL_MS, "action_to_listen");
        assert_ttl_window(
            &client,
            2412,
            2437,
            T0 + P2P_PROBE_RESP_LISTEN_TTL_MS,
            "listen_to_radio",
        );
    }

    #[test]
    fn test_record_tx_hosted_ap_clears_scan_window() {
        let mut client = Client::new();
        client.record_tx(TxActivity::ScanProbe, 2412, T0);
        client.record_tx(TxActivity::HostedAp, 2437, T0 + 10);

        assert_only_freq(&client, 2437, &[2412], T0 + 10, "hosted_ap_clears_scan");
    }

    #[test]
    fn test_on_tx_nack_clears_p2p_action_and_restores_active_listen() {
        let mut client = Client::new();
        client.record_tx(TxActivity::P2pSearchProbe { listen_freq: Some(2437) }, 2462, T0);
        client.record_tx(TxActivity::P2pAction, 2462, T0 + 10);
        client.on_tx_nack();

        assert_only_freq(&client, 2437, &[2462], T0 + 10, "on_tx_nack_restores_listen");
    }

    #[test]
    fn test_timed_freq_backward_clock_jump_falls_back_to_radio_freq() {
        let mut client = client_on_radio(2412);
        client.record_tx(TxActivity::ScanProbe, 2462, T0);

        assert_only_freq(&client, 2412, &[2462], T0 - 1, "backward_clock_jump_1ms");
        assert_only_freq(&client, 2412, &[2462], T0 - 500, "backward_clock_jump_500ms");
    }
}
