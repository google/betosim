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
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use netsim_proto::stats::{
    WifiApiStats, WifiAwareDiscoverySessionStats, WifiAwareNdpStats, WifiAwareSessionStats,
    WifiEasyConnectStats, WifiP2pManagerStats, WifiRttManagerStats,
};
use tracing::warn;

use crate::{
    error::WifiError,
    stats::{WifiApi, WifiStats},
};

pub trait Clock: Send + Sync + std::fmt::Debug {
    fn now(&self) -> Duration;
}

#[derive(Debug, Clone)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default)]
pub struct MockClock {
    time_millis: Arc<std::sync::atomic::AtomicU64>,
}

impl MockClock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn store(&self, time: u64) {
        self.time_millis.store(time, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Clock for MockClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.time_millis.load(std::sync::atomic::Ordering::Relaxed))
    }
}

pub fn log_and_incr_err_count(stats: &mut WifiStats, error: &WifiError) {
    match error {
        WifiError::Core(err) => stats.log_and_incr_err_count(err),
        WifiError::Chip(_) => {
            warn!(code = crate::err::Code::StatsChipError as u32, %error);
            stats.counts.other_error += 1;
        }
    }
}

/// Handles the "log on error, increment on success" pattern.
pub fn log_outcome<T, E, F>(stats: &mut WifiStats, result: Result<T, E>, success_op: F)
where
    E: Into<WifiError>,
    F: FnOnce(&mut WifiStats, T),
{
    match result {
        Ok(val) => success_op(stats, val),
        Err(e) => log_and_incr_err_count(stats, &e.into()),
    }
}

pub fn to_proto(stats: &WifiStats) -> netsim_proto::stats::WifiIpcStats {
    let mut wifi_stats = netsim_proto::stats::WifiStats::new();

    let saturate = |val: u64| -> i32 { std::cmp::min(val, i32::MAX as u64) as i32 };

    wifi_stats.set_hostapd_errors(saturate(stats.counts.hostapd_error));
    wifi_stats.set_network_errors(saturate(stats.counts.network_error));
    wifi_stats.set_client_errors(saturate(stats.counts.client_error));
    wifi_stats.set_frame_errors(saturate(stats.counts.frame_error));
    wifi_stats.set_transmission_errors(saturate(stats.counts.transmission_error));
    wifi_stats.set_other_errors(saturate(stats.counts.other_error));

    wifi_stats.set_hwsim_frames_rx(saturate(stats.counts.hwsim_frames_rx));
    wifi_stats.set_hwsim_frames_tx(saturate(stats.counts.hwsim_frames_tx));
    wifi_stats.set_network_packets_tx(saturate(stats.counts.network_packets_tx));
    wifi_stats.set_network_packets_rx(saturate(stats.counts.network_packets_rx));
    wifi_stats.set_hostapd_frames_tx(saturate(stats.counts.hostapd_frames_tx));
    wifi_stats.set_hostapd_frames_rx(saturate(stats.counts.hostapd_frames_rx));
    wifi_stats.set_wmedium_frames_tx(saturate(stats.counts.wmedium_frames_tx));
    wifi_stats.set_wmedium_unicast_frames_tx(saturate(stats.counts.wmedium_unicast_frames_tx));
    wifi_stats.set_mgmt_frames_rx(saturate(stats.counts.mgmt_frames_rx));
    wifi_stats.set_mdns_count(saturate(stats.counts.mdns_count));

    let mut wifi = WifiApiStats::new();
    let get_api = |api: WifiApi| -> i32 { saturate(stats.api_count(api)) };

    let mut wifi_aware_session = WifiAwareSessionStats::new();
    wifi_aware_session
        .set_publish_unsolicited(get_api(WifiApi::WifiAwareSessionPublishUnsolicited));
    wifi_aware_session.set_publish_solicited(get_api(WifiApi::WifiAwareSessionPublishSolicited));
    wifi_aware_session.set_subscribe_active(get_api(WifiApi::WifiAwareSessionSubscribeActive));
    wifi_aware_session.set_subscribe_passive(get_api(WifiApi::WifiAwareSessionSubscribePassive));
    wifi.wifi_aware_session = netsim_proto::protobuf::MessageField::some(wifi_aware_session);

    let mut wifi_aware_discovery_session = WifiAwareDiscoverySessionStats::new();
    wifi_aware_discovery_session
        .set_send_message(get_api(WifiApi::WifiAwareDiscoverySessionSendMessage));
    wifi.wifi_aware_discovery_session =
        netsim_proto::protobuf::MessageField::some(wifi_aware_discovery_session);

    let mut wifi_aware_ndp = WifiAwareNdpStats::new();
    wifi_aware_ndp.set_request(get_api(WifiApi::WifiAwareNdpRequest));
    wifi_aware_ndp.set_response(get_api(WifiApi::WifiAwareNdpResponse));
    wifi_aware_ndp.set_confirm(get_api(WifiApi::WifiAwareNdpConfirm));
    wifi_aware_ndp.set_terminate(get_api(WifiApi::WifiAwareNdpTerminate));
    wifi.wifi_aware_ndp = netsim_proto::protobuf::MessageField::some(wifi_aware_ndp);

    let mut wifi_p2p_manager = WifiP2pManagerStats::new();
    wifi_p2p_manager.set_create_group(get_api(WifiApi::WifiP2pManagerCreateGroup));
    wifi_p2p_manager.set_connect(get_api(WifiApi::WifiP2pManagerConnect));
    wifi_p2p_manager.set_discover_peers(get_api(WifiApi::WifiP2pManagerDiscoverPeers));
    wifi_p2p_manager.set_discover_services(get_api(WifiApi::WifiP2pManagerDiscoverServices));
    wifi.wifi_p2p_manager = netsim_proto::protobuf::MessageField::some(wifi_p2p_manager);

    let mut wifi_rtt_manager = WifiRttManagerStats::new();
    wifi_rtt_manager.set_start_ranging(get_api(WifiApi::WifiRttManagerStartRanging));
    wifi_rtt_manager.set_on_ranging_results(get_api(WifiApi::WifiRttManagerOnRangingResults));
    wifi.wifi_rtt_manager = netsim_proto::protobuf::MessageField::some(wifi_rtt_manager);

    let mut wifi_easy_connect = WifiEasyConnectStats::new();
    wifi_easy_connect.set_auth_request(get_api(WifiApi::WifiEasyConnectAuthRequest));
    wifi_easy_connect.set_auth_response(get_api(WifiApi::WifiEasyConnectAuthResponse));
    wifi_easy_connect.set_auth_confirm(get_api(WifiApi::WifiEasyConnectAuthConfirm));
    wifi.wifi_easy_connect = netsim_proto::protobuf::MessageField::some(wifi_easy_connect);

    wifi_stats.set_max_download_throughput(stats.max_download_mbps());
    wifi_stats.set_max_upload_throughput(stats.max_upload_mbps());

    let mut ipc_stats = netsim_proto::stats::WifiIpcStats::new();
    ipc_stats.wifi_stats = netsim_proto::protobuf::MessageField::some(wifi_stats);
    ipc_stats.wifi_api_stats = netsim_proto::protobuf::MessageField::some(wifi);

    ipc_stats
}

#[cfg(test)]
mod tests {
    use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
    use netsim_model::ChipError;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::err::Code;

    #[test]
    fn test_wifi_stats_saturation_to_i32_max() {
        let mut stats = WifiStats::new();

        stats.counts.hostapd_error = (i32::MAX as u64) + 500;
        stats.counts.hwsim_frames_rx = (i32::MAX as u64) + 1000;
        if let Some(count) =
            stats.counts.wifi_apis.get_mut(WifiApi::WifiAwareSessionPublishUnsolicited)
        {
            *count = (i32::MAX as u64) + 2000;
        }

        let ipc = to_proto(&stats);
        let wifi = ipc.wifi_stats.as_ref().expect("wifi_stats present");
        assert_eq!(wifi.hostapd_errors(), i32::MAX);
        assert_eq!(wifi.hwsim_frames_rx(), i32::MAX);

        let api = ipc.wifi_api_stats.as_ref().expect("wifi_api_stats present");
        let aware = api.wifi_aware_session.as_ref().expect("aware present");
        assert_eq!(aware.publish_unsolicited(), i32::MAX);
    }

    #[test]
    fn test_log_and_incr_err_count_populates_error_stats_table() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));

        let mut stats = WifiStats::new();

        tracing::subscriber::with_default(subscriber, || {
            log_and_incr_err_count(
                &mut stats,
                &WifiError::Chip(ChipError::Internal("chip error".into())),
            );
            log_and_incr_err_count(&mut stats, &WifiError::internal("internal error"));
        });

        assert_eq!(
            table.snapshot(),
            vec![
                (Code::StatsChipError as u32, 1),
                (crate::core_err::Code::StatsInternalError as u32, 1)
            ]
        );

        let ipc = to_proto(&stats);
        let wifi = ipc.wifi_stats.as_ref().expect("wifi_stats present");
        assert_eq!(wifi.other_errors(), 2);
    }

    #[test]
    fn test_to_proto_maps_all_counters_and_api_stats() {
        let mut stats = WifiStats::new();
        stats.counts.hostapd_error = 101;
        stats.counts.network_error = 102;
        stats.counts.client_error = 103;
        stats.counts.frame_error = 104;
        stats.counts.transmission_error = 105;
        stats.counts.other_error = 106;
        stats.counts.hwsim_frames_rx = 107;
        stats.counts.hwsim_frames_tx = 108;
        stats.counts.network_packets_tx = 109;
        stats.counts.network_packets_rx = 110;
        stats.counts.hostapd_frames_tx = 111;
        stats.counts.hostapd_frames_rx = 112;
        stats.counts.wmedium_frames_tx = 113;
        stats.counts.wmedium_unicast_frames_tx = 114;
        stats.counts.mgmt_frames_rx = 115;
        stats.counts.mdns_count = 116;

        stats.record_download_bytes(1_000_000, Duration::from_secs(1));
        stats.record_download_bytes(0, Duration::from_secs(6));
        stats.record_upload_bytes(500_000, Duration::from_secs(1));
        stats.record_upload_bytes(0, Duration::from_secs(6));

        for (idx, api) in [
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
        ]
        .into_iter()
        .enumerate()
        {
            *stats.counts.wifi_apis.get_mut(api).unwrap() = (idx as u64) + 1;
        }

        let ipc = to_proto(&stats);
        let wifi = ipc.wifi_stats.as_ref().expect("wifi_stats present");
        assert_eq!(wifi.hostapd_errors(), 101);
        assert_eq!(wifi.network_errors(), 102);
        assert_eq!(wifi.client_errors(), 103);
        assert_eq!(wifi.frame_errors(), 104);
        assert_eq!(wifi.transmission_errors(), 105);
        assert_eq!(wifi.other_errors(), 106);
        assert_eq!(wifi.hwsim_frames_rx(), 107);
        assert_eq!(wifi.hwsim_frames_tx(), 108);
        assert_eq!(wifi.network_packets_tx(), 109);
        assert_eq!(wifi.network_packets_rx(), 110);
        assert_eq!(wifi.hostapd_frames_tx(), 111);
        assert_eq!(wifi.hostapd_frames_rx(), 112);
        assert_eq!(wifi.wmedium_frames_tx(), 113);
        assert_eq!(wifi.wmedium_unicast_frames_tx(), 114);
        assert_eq!(wifi.mgmt_frames_rx(), 115);
        assert_eq!(wifi.mdns_count(), 116);
        assert_eq!(wifi.max_download_throughput(), 1.6);
        assert_eq!(wifi.max_upload_throughput(), 0.8);

        let api = ipc.wifi_api_stats.as_ref().expect("wifi_api_stats present");
        let aware = api.wifi_aware_session.as_ref().expect("aware session present");
        assert_eq!(aware.publish_unsolicited(), 1);
        assert_eq!(aware.publish_solicited(), 2);
        assert_eq!(aware.subscribe_active(), 3);
        assert_eq!(aware.subscribe_passive(), 4);

        let discovery = api.wifi_aware_discovery_session.as_ref().expect("discovery present");
        assert_eq!(discovery.send_message(), 5);

        let ndp = api.wifi_aware_ndp.as_ref().expect("ndp present");
        assert_eq!(ndp.request(), 6);
        assert_eq!(ndp.response(), 7);
        assert_eq!(ndp.confirm(), 8);
        assert_eq!(ndp.terminate(), 9);

        let p2p = api.wifi_p2p_manager.as_ref().expect("p2p present");
        assert_eq!(p2p.create_group(), 10);
        assert_eq!(p2p.connect(), 11);
        assert_eq!(p2p.discover_peers(), 12);
        assert_eq!(p2p.discover_services(), 13);

        let rtt = api.wifi_rtt_manager.as_ref().expect("rtt present");
        assert_eq!(rtt.start_ranging(), 14);
        assert_eq!(rtt.on_ranging_results(), 15);

        let easy = api.wifi_easy_connect.as_ref().expect("easy connect present");
        assert_eq!(easy.auth_request(), 16);
        assert_eq!(easy.auth_response(), 17);
        assert_eq!(easy.auth_confirm(), 18);
    }
}
