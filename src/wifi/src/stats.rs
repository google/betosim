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

use tracing::{debug, warn};

use crate::{err::Code, error::WifiError};

/// Stats for the Wi-Fi simulation.
///
/// Tracks error counts, packet counts, and throughput metrics.
/// Designed for single-threaded usage within the medium (no internal locking).
#[derive(Clone, Debug, Default)]
pub struct WifiStats {
    pub counts: WifiCounts,
    values: WifiValues,
}

#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiApi {
    // Wi-Fi Aware (NAN)
    WifiAwareSessionPublishUnsolicited = 0,
    WifiAwareSessionPublishSolicited = 1,
    WifiAwareSessionSubscribeActive = 2,
    WifiAwareSessionSubscribePassive = 3,
    WifiAwareDiscoverySessionSendMessage = 4,
    WifiAwareNdpRequest = 5,
    WifiAwareNdpResponse = 6,
    WifiAwareNdpConfirm = 7,
    WifiAwareNdpTerminate = 8,

    // Wi-Fi Direct (P2P)
    WifiP2pManagerCreateGroup = 9,
    WifiP2pManagerConnect = 10,
    WifiP2pManagerDiscoverPeers = 11,
    WifiP2pManagerDiscoverServices = 12,

    // Wi-Fi RTT (FTM)
    WifiRttManagerStartRanging = 13,
    WifiRttManagerOnRangingResults = 14,

    // Wi-Fi Easy Connect (DPP)
    WifiEasyConnectAuthRequest = 15,
    WifiEasyConnectAuthResponse = 16,
    WifiEasyConnectAuthConfirm = 17,

    Count = 18,
}

#[derive(Clone, Debug, Default)]
pub struct WifiApiArray {
    data: [u64; WifiApi::Count as usize],
}

impl WifiApiArray {
    fn get(&self, index: WifiApi) -> u64 {
        self.data.get(index as usize).copied().unwrap_or(0)
    }

    pub fn get_mut(&mut self, index: WifiApi) -> Option<&mut u64> {
        self.data.get_mut(index as usize)
    }
}

#[derive(Clone, Debug, Default)]
pub struct WifiCounts {
    pub hostapd_error: u64,
    pub network_error: u64,
    pub client_error: u64,
    pub frame_error: u64,
    pub transmission_error: u64,
    pub other_error: u64,

    pub hwsim_frames_rx: u64,
    pub hwsim_frames_tx: u64,
    pub network_packets_tx: u64,
    pub network_packets_rx: u64,
    pub hostapd_frames_tx: u64,
    pub hostapd_frames_rx: u64,
    pub wmedium_frames_tx: u64,
    pub wmedium_unicast_frames_tx: u64,
    pub mgmt_frames_rx: u64,
    pub mdns_count: u64,

    pub wifi_apis: WifiApiArray,
}

#[derive(Clone, Debug, Default)]
struct ThroughputValues {
    max_throughput: u64,
    active_window: Option<ThroughputWindow>,
}

#[derive(Clone, Debug)]
struct ThroughputWindow {
    start: Duration,
    end: Duration,
    bytes: u64,
}

#[derive(Clone, Debug, Default)]
struct WifiValues {
    download_throughput: ThroughputValues,
    upload_throughput: ThroughputValues,
}

impl WifiStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_download_bytes(&mut self, bytes: usize, now: Duration) {
        self.values.download_throughput.record(bytes, now, "Download");
    }

    pub fn record_upload_bytes(&mut self, bytes: usize, now: Duration) {
        self.values.upload_throughput.record(bytes, now, "Upload");
    }

    pub fn max_download_mbps(&self) -> f32 {
        Self::bytes_ps_to_mbps(self.values.download_throughput.max_bytes_per_sec())
    }

    pub fn max_upload_mbps(&self) -> f32 {
        Self::bytes_ps_to_mbps(self.values.upload_throughput.max_bytes_per_sec())
    }

    pub fn api_count(&self, api: WifiApi) -> u64 {
        self.counts.wifi_apis.get(api)
    }

    pub fn log_and_incr_err_count(&mut self, error: &WifiError) {
        match error {
            WifiError::Hostapd(_) => {
                warn!(code = Code::StatsHostapdError as u32, %error);
                self.counts.hostapd_error += 1;
            }
            WifiError::Network(_) => {
                warn!(code = Code::StatsNetworkError as u32, %error);
                self.counts.network_error += 1;
            }
            WifiError::Client(_) => {
                warn!(code = Code::StatsClientError as u32, %error);
                self.counts.client_error += 1;
            }
            WifiError::Frame(_) => {
                warn!(code = Code::StatsFrameError as u32, %error);
                self.counts.frame_error += 1;
            }
            WifiError::Transmission(_) => {
                warn!(code = Code::StatsTransmissionError as u32, %error);
                self.counts.transmission_error += 1;
            }
            WifiError::Other(_) => {
                warn!(code = Code::StatsOtherError as u32, %error);
                self.counts.other_error += 1;
            }
            WifiError::Internal(_) => {
                warn!(code = Code::StatsInternalError as u32, %error);
                self.counts.other_error += 1;
            }
        }
    }

    /// Handles the "log on error, increment on success" pattern.
    pub fn log_outcome<T, E, F>(&mut self, result: Result<T, E>, success_op: F)
    where
        E: Into<WifiError>,
        F: FnOnce(&mut Self, T),
    {
        match result {
            Ok(val) => success_op(self, val),
            Err(e) => self.log_and_incr_err_count(&e.into()),
        }
    }

    pub fn incr_hwsim_frames_rx(&mut self) {
        self.counts.hwsim_frames_rx += 1;
    }

    pub fn incr_hwsim_frames_tx(&mut self) {
        self.counts.hwsim_frames_tx += 1;
    }

    pub fn incr_network_packets_tx(&mut self) {
        self.counts.network_packets_tx += 1;
    }

    pub fn incr_network_packets_rx(&mut self) {
        self.counts.network_packets_rx += 1;
    }

    pub fn incr_hostapd_frames_tx(&mut self) {
        self.counts.hostapd_frames_tx += 1;
    }

    pub fn incr_hostapd_frames_rx(&mut self) {
        self.counts.hostapd_frames_rx += 1;
    }

    pub fn incr_wmedium_frames_tx(&mut self) {
        self.counts.wmedium_frames_tx += 1;
    }

    pub fn incr_wmedium_unicast_frames_tx(&mut self) {
        self.counts.wmedium_unicast_frames_tx += 1;
    }

    pub fn incr_mgmt_frames_rx(&mut self) {
        self.counts.mgmt_frames_rx += 1;
    }

    pub fn incr_mdns_count(&mut self) {
        self.counts.mdns_count += 1;
    }

    pub fn incr_wifi_api(&mut self, api: WifiApi) {
        if let Some(count) = self.counts.wifi_apis.get_mut(api) {
            *count += 1;
        }
    }

    fn bytes_ps_to_mbps(bytes_per_second: u64) -> f32 {
        ((bytes_per_second as f64 * 8.0) / (1_000_000.0)) as f32
    }
}

impl ThroughputWindow {
    // Require one full second before reporting an unfinished window so sub-second
    // bursts do not spike MAX() throughput dashboards.
    const MIN_REPORT_DURATION: Duration = Duration::from_secs(1);

    fn mature_rate(&self) -> Option<u64> {
        let elapsed = self.end.saturating_sub(self.start);
        if elapsed < Self::MIN_REPORT_DURATION {
            return None;
        }
        Some((self.bytes as f64 / elapsed.as_secs_f64()) as u64)
    }
}

impl ThroughputValues {
    fn record(&mut self, bytes: usize, now: Duration, name: &str) {
        const WINDOW: Duration = Duration::from_secs(5);
        match &mut self.active_window {
            None => {
                self.active_window =
                    Some(ThroughputWindow { start: now, end: now, bytes: bytes as u64 });
            }
            Some(window) => {
                let elapsed = now.saturating_sub(window.start);
                if elapsed < WINDOW {
                    if now > window.end
                        && let Some(prev_rate) = window.mature_rate()
                    {
                        self.max_throughput = self.max_throughput.max(prev_rate);
                    }
                    window.bytes += bytes as u64;
                    window.end = window.end.max(now);
                    return;
                }
                let current_throughput = (window.bytes as f64 / elapsed.as_secs_f64()) as u64;
                debug!(
                    "{name} Throughput: {:.1} Mbits/sec",
                    WifiStats::bytes_ps_to_mbps(current_throughput)
                );
                let window_peak = window.mature_rate().unwrap_or(0).max(current_throughput);
                self.max_throughput = self.max_throughput.max(window_peak);
                *window = ThroughputWindow { start: now, end: now, bytes: bytes as u64 };
            }
        }
    }

    fn max_bytes_per_sec(&self) -> u64 {
        self.active_window
            .as_ref()
            .and_then(ThroughputWindow::mature_rate)
            .map_or(self.max_throughput, |rate| self.max_throughput.max(rate))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn test_wifi_stats_initial_state() {
        let stats = WifiStats::new();

        assert_eq!(stats.counts.hostapd_error, 0);
        assert_eq!(stats.counts.network_error, 0);
        assert_eq!(stats.counts.client_error, 0);
        assert_eq!(stats.counts.frame_error, 0);
        assert_eq!(stats.counts.transmission_error, 0);
        assert_eq!(stats.counts.other_error, 0);

        assert_eq!(stats.counts.hwsim_frames_rx, 0);
        assert_eq!(stats.counts.hwsim_frames_tx, 0);
        assert_eq!(stats.counts.network_packets_tx, 0);
        assert_eq!(stats.counts.network_packets_rx, 0);
        assert_eq!(stats.counts.hostapd_frames_tx, 0);
        assert_eq!(stats.counts.hostapd_frames_rx, 0);
        assert_eq!(stats.counts.wmedium_frames_tx, 0);
        assert_eq!(stats.counts.wmedium_unicast_frames_tx, 0);
        assert_eq!(stats.counts.mgmt_frames_rx, 0);
        assert_eq!(stats.counts.mdns_count, 0);

        assert_eq!(stats.api_count(WifiApi::WifiAwareSessionPublishUnsolicited), 0);
        assert_eq!(stats.api_count(WifiApi::WifiAwareSessionPublishSolicited), 0);
        assert_eq!(stats.api_count(WifiApi::WifiAwareSessionSubscribeActive), 0);
        assert_eq!(stats.api_count(WifiApi::WifiAwareSessionSubscribePassive), 0);
    }

    #[test]
    fn test_wifi_stats_frame_counter_increments() {
        let mut stats = WifiStats::new();

        stats.incr_hwsim_frames_rx();
        stats.incr_hwsim_frames_tx();
        stats.incr_hwsim_frames_tx();
        stats.incr_network_packets_tx();
        stats.incr_network_packets_rx();
        stats.incr_hostapd_frames_tx();
        stats.incr_hostapd_frames_rx();
        stats.incr_wmedium_frames_tx();
        stats.incr_wmedium_unicast_frames_tx();
        stats.incr_mgmt_frames_rx();
        stats.incr_mdns_count();

        assert_eq!(stats.counts.hwsim_frames_rx, 1);
        assert_eq!(stats.counts.hwsim_frames_tx, 2);
        assert_eq!(stats.counts.network_packets_tx, 1);
        assert_eq!(stats.counts.network_packets_rx, 1);
        assert_eq!(stats.counts.hostapd_frames_tx, 1);
        assert_eq!(stats.counts.hostapd_frames_rx, 1);
        assert_eq!(stats.counts.wmedium_frames_tx, 1);
        assert_eq!(stats.counts.wmedium_unicast_frames_tx, 1);
        assert_eq!(stats.counts.mgmt_frames_rx, 1);
        assert_eq!(stats.counts.mdns_count, 1);
    }

    #[test]
    fn test_wifi_stats_error_increments() {
        let mut stats = WifiStats::new();

        stats.log_and_incr_err_count(&WifiError::Hostapd("test hostapd".into()));
        stats.log_and_incr_err_count(&WifiError::Network("test network".into()));
        stats.log_and_incr_err_count(&WifiError::Client("test client".into()));
        stats.log_and_incr_err_count(&WifiError::Frame("test frame".into()));
        stats.log_and_incr_err_count(&WifiError::Transmission("test tx".into()));
        stats.log_and_incr_err_count(&WifiError::Other("test other".into()));
        stats.log_and_incr_err_count(&WifiError::Internal("test internal".into()));

        assert_eq!(stats.counts.hostapd_error, 1);
        assert_eq!(stats.counts.network_error, 1);
        assert_eq!(stats.counts.client_error, 1);
        assert_eq!(stats.counts.frame_error, 1);
        assert_eq!(stats.counts.transmission_error, 1);
        // Other and Internal map to other_error
        assert_eq!(stats.counts.other_error, 2);
    }

    #[test]
    fn test_wifi_stats_log_outcome_helper() {
        let mut stats = WifiStats::new();

        let ok_result: Result<u32, WifiError> = Ok(42);
        stats.log_outcome(ok_result, |s, val| {
            assert_eq!(val, 42);
            s.incr_hwsim_frames_rx();
        });

        let err_result: Result<(), WifiError> = Err(WifiError::Network("network down".into()));
        stats.log_outcome(err_result, |_s, _val| {
            panic!("Should not execute success operation on error");
        });

        assert_eq!(stats.counts.hwsim_frames_rx, 1);
        assert_eq!(stats.counts.network_error, 1);
    }

    #[test]
    fn test_wifi_stats_api_increments() {
        let mut stats = WifiStats::new();

        for api in [
            WifiApi::WifiAwareSessionPublishUnsolicited,
            WifiApi::WifiAwareSessionPublishSolicited,
            WifiApi::WifiAwareSessionSubscribeActive,
            WifiApi::WifiAwareSessionSubscribePassive,
            WifiApi::WifiAwareDiscoverySessionSendMessage,
            WifiApi::WifiAwareNdpRequest,
            WifiApi::WifiAwareNdpResponse,
            WifiApi::WifiAwareNdpConfirm,
            WifiApi::WifiAwareNdpTerminate,
            WifiApi::WifiP2pManagerCreateGroup,
            WifiApi::WifiP2pManagerConnect,
            WifiApi::WifiP2pManagerDiscoverPeers,
            WifiApi::WifiP2pManagerDiscoverServices,
            WifiApi::WifiRttManagerStartRanging,
            WifiApi::WifiRttManagerOnRangingResults,
            WifiApi::WifiEasyConnectAuthRequest,
            WifiApi::WifiEasyConnectAuthResponse,
            WifiApi::WifiEasyConnectAuthConfirm,
            // Out of bounds check: incrementing Count should not panic
            WifiApi::Count,
        ] {
            stats.incr_wifi_api(api);
        }

        for api in [
            WifiApi::WifiAwareSessionPublishUnsolicited,
            WifiApi::WifiAwareSessionPublishSolicited,
            WifiApi::WifiAwareSessionSubscribeActive,
            WifiApi::WifiAwareSessionSubscribePassive,
            WifiApi::WifiAwareDiscoverySessionSendMessage,
            WifiApi::WifiAwareNdpRequest,
            WifiApi::WifiAwareNdpResponse,
            WifiApi::WifiAwareNdpConfirm,
            WifiApi::WifiAwareNdpTerminate,
            WifiApi::WifiP2pManagerCreateGroup,
            WifiApi::WifiP2pManagerConnect,
            WifiApi::WifiP2pManagerDiscoverPeers,
            WifiApi::WifiP2pManagerDiscoverServices,
            WifiApi::WifiRttManagerStartRanging,
            WifiApi::WifiRttManagerOnRangingResults,
            WifiApi::WifiEasyConnectAuthRequest,
            WifiApi::WifiEasyConnectAuthResponse,
            WifiApi::WifiEasyConnectAuthConfirm,
        ] {
            assert_eq!(stats.api_count(api), 1);
        }
    }

    #[test]
    fn test_wifi_stats_throughput_recording_and_mbps_conversion() {
        let mut stats = WifiStats::new();

        // 1,000,000 bytes per second = 8,000,000 bits per second = 8.0 Mbps
        assert_eq!(WifiStats::bytes_ps_to_mbps(1_000_000), 8.0);
        assert_eq!(WifiStats::bytes_ps_to_mbps(0), 0.0);

        // Window start at t = 1000 ms
        let t1 = Duration::from_millis(1000);
        stats.record_download_bytes(500_000, t1);
        stats.record_upload_bytes(250_000, t1);

        // Within 5 second window (t = 4000 ms, elapsed = 3000 ms < 5000 ms)
        let t2 = Duration::from_millis(4000);
        stats.record_download_bytes(500_000, t2);
        stats.record_upload_bytes(250_000, t2);

        // Window flush at t = 7000 ms (elapsed = 6000 ms >= 5000 ms)
        // Previous window had 1,000,000 bytes download over 6.0s = ~166,666 bytes/sec
        // Previous window had 500,000 bytes upload over 6.0s = ~83,333 bytes/sec
        let t3 = Duration::from_millis(7000);
        stats.record_download_bytes(100_000, t3);
        stats.record_upload_bytes(50_000, t3);

        assert!(stats.max_download_mbps() > 0.0);
        assert!(stats.max_upload_mbps() > 0.0);
    }

    #[test]
    fn test_throughput_reports_unfinished_window_without_resetting() {
        let mut stats = WifiStats::new();

        stats.record_download_bytes(500_000, Duration::from_millis(1000));
        stats.record_upload_bytes(250_000, Duration::from_millis(1000));
        stats.record_download_bytes(500_000, Duration::from_millis(3000));
        stats.record_upload_bytes(250_000, Duration::from_millis(3000));

        assert_eq!(stats.max_download_mbps(), 4.0);
        assert_eq!(stats.max_upload_mbps(), 2.0);

        stats.record_download_bytes(2_000_000, Duration::from_millis(5000));
        stats.record_upload_bytes(1_000_000, Duration::from_millis(5000));

        assert_eq!(stats.max_download_mbps(), 6.0);
        assert_eq!(stats.max_upload_mbps(), 3.0);
    }

    #[test]
    fn test_throughput_skips_zero_duration_window() {
        let mut stats = WifiStats::new();

        stats.record_download_bytes(500_000, Duration::from_millis(1000));
        stats.record_upload_bytes(250_000, Duration::from_millis(1000));
        assert_eq!(stats.max_download_mbps(), 0.0);
        assert_eq!(stats.max_upload_mbps(), 0.0);

        stats.record_download_bytes(500_000, Duration::from_millis(1000));
        stats.record_upload_bytes(250_000, Duration::from_millis(1000));
        assert_eq!(stats.max_download_mbps(), 0.0);
        assert_eq!(stats.max_upload_mbps(), 0.0);
    }

    #[test]
    fn test_throughput_enforces_minimum_unfinished_window_duration() {
        let mut stats = WifiStats::new();

        stats.record_download_bytes(500_000, Duration::from_millis(1000));
        stats.record_upload_bytes(250_000, Duration::from_millis(1000));
        stats.record_download_bytes(500_000, Duration::from_millis(1999));
        stats.record_upload_bytes(250_000, Duration::from_millis(1999));
        assert_eq!(stats.max_download_mbps(), 0.0);
        assert_eq!(stats.max_upload_mbps(), 0.0);

        stats.record_download_bytes(250_000, Duration::from_millis(2000));
        stats.record_upload_bytes(125_000, Duration::from_millis(2000));
        assert_eq!(stats.max_download_mbps(), 10.0);
        assert_eq!(stats.max_upload_mbps(), 5.0);
    }

    #[test]
    fn test_throughput_preserves_higher_completed_window() {
        let mut stats = WifiStats::new();

        stats.record_download_bytes(1_000_000, Duration::from_millis(1000));
        stats.record_upload_bytes(500_000, Duration::from_millis(1000));
        stats.record_download_bytes(250_000, Duration::from_millis(6000));
        stats.record_upload_bytes(125_000, Duration::from_millis(6000));
        assert_eq!(stats.max_download_mbps(), 1.6);
        assert_eq!(stats.max_upload_mbps(), 0.8);

        stats.record_download_bytes(100_000, Duration::from_millis(8000));
        stats.record_upload_bytes(50_000, Duration::from_millis(8000));
        assert_eq!(stats.max_download_mbps(), 1.6);
        assert_eq!(stats.max_upload_mbps(), 0.8);
    }

    #[test]
    fn test_throughput_non_monotonic_timestamp_keeps_latest_window_end() {
        let mut stats = WifiStats::new();

        stats.record_download_bytes(500_000, Duration::from_millis(1000));
        stats.record_download_bytes(500_000, Duration::from_millis(3000));
        stats.record_download_bytes(500_000, Duration::from_millis(2000));

        assert_eq!(stats.max_download_mbps(), 6.0);
    }

    #[test]
    fn test_throughput_stays_monotonic_across_rollover() {
        let mut stats = WifiStats::new();

        stats.record_download_bytes(500_000, Duration::from_millis(1000));
        stats.record_upload_bytes(250_000, Duration::from_millis(1000));
        stats.record_download_bytes(500_000, Duration::from_millis(3000));
        stats.record_upload_bytes(250_000, Duration::from_millis(3000));
        assert_eq!(stats.max_download_mbps(), 4.0);
        assert_eq!(stats.max_upload_mbps(), 2.0);

        // Idle gap triggers rollover where now - start (10s) dilutes the burst rate.
        stats.record_download_bytes(100, Duration::from_secs(11));
        stats.record_upload_bytes(50, Duration::from_secs(11));
        assert_eq!(stats.max_download_mbps(), 4.0);
        assert_eq!(stats.max_upload_mbps(), 2.0);
    }

    #[test]
    fn test_throughput_stays_monotonic_within_active_window() {
        let mut stats = WifiStats::new();

        stats.record_download_bytes(500_000, Duration::from_secs(1));
        stats.record_upload_bytes(250_000, Duration::from_secs(1));
        stats.record_download_bytes(500_000, Duration::from_secs(2));
        stats.record_upload_bytes(250_000, Duration::from_secs(2));
        assert_eq!(stats.max_download_mbps(), 8.0);
        assert_eq!(stats.max_upload_mbps(), 4.0);

        // A late small packet still inside the 5s window must not dilute the earlier peak.
        stats.record_download_bytes(100, Duration::from_secs(5));
        stats.record_upload_bytes(50, Duration::from_secs(5));
        assert_eq!(stats.max_download_mbps(), 8.0);
        assert_eq!(stats.max_upload_mbps(), 4.0);
    }

    #[test]
    fn test_wifi_stats_log_and_incr_err_count_populates_error_stats_table() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));

        let mut stats = WifiStats::new();

        tracing::subscriber::with_default(subscriber, || {
            stats.log_and_incr_err_count(&WifiError::Hostapd("hostapd error".into()));
            stats.log_and_incr_err_count(&WifiError::Network("network error".into()));
            stats.log_and_incr_err_count(&WifiError::Client("client error".into()));
            stats.log_and_incr_err_count(&WifiError::Frame("frame error".into()));
            stats.log_and_incr_err_count(&WifiError::Transmission("tx error".into()));
            stats.log_and_incr_err_count(&WifiError::Other("other error".into()));
            stats.log_and_incr_err_count(&WifiError::Internal("internal error".into()));
        });

        let snapshot = table.snapshot();
        assert_eq!(
            snapshot,
            vec![
                (Code::StatsFrameError as u32, 1),
                (Code::StatsNetworkError as u32, 1),
                (Code::StatsClientError as u32, 1),
                (Code::StatsHostapdError as u32, 1),
                (Code::StatsTransmissionError as u32, 1),
                (Code::StatsOtherError as u32, 1),
                (Code::StatsInternalError as u32, 1),
            ]
        );

        assert_eq!(stats.counts.hostapd_error, 1);
        assert_eq!(stats.counts.network_error, 1);
        assert_eq!(stats.counts.client_error, 1);
        assert_eq!(stats.counts.frame_error, 1);
        assert_eq!(stats.counts.transmission_error, 1);
        assert_eq!(stats.counts.other_error, 2);
    }
}
