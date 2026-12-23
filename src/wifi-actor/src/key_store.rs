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

use std::sync::Arc;

use ap_actor::SharedKeyStore;
use netsim_packets::{Ieee80211, MacAddress};
use wifi::{ApStationInfo, HostedRxPolicy, KeyStore};

/// Adapts [`ap_actor::SharedKeyStore`] to [`KeyStore`].
#[derive(Clone, Debug)]
pub struct SharedKeyStoreAdapter(pub Arc<SharedKeyStore>);

impl KeyStore for SharedKeyStoreAdapter {
    fn has_bssid(&self, bssid: &MacAddress) -> bool {
        self.0.has_bssid(bssid)
    }

    fn bssids(&self) -> Vec<MacAddress> {
        self.0.bssids.read().iter().copied().collect()
    }

    fn get_bssid_freq(&self, bssid: &MacAddress) -> Option<u32> {
        self.0.get_bssid_freq(bssid)
    }

    fn ap_stations_if_changed(&self, last_version: u64) -> Option<(u64, Vec<ApStationInfo>)> {
        self.0.ap_stations_if_changed(last_version).map(|(ver, infos)| {
            let mapped = infos
                .into_iter()
                .map(|info| ApStationInfo {
                    id: info.id.0,
                    bssid: info.bssid,
                    position: crate::wifi_actor::ap_position_to_wifi(info.position),
                    freq_mhz: ap_actor::channel_to_freq(info.channel).unwrap_or(0),
                })
                .collect();
            (ver, mapped)
        })
    }

    fn hosted_rx_policy(
        &self,
        sta_addr: &MacAddress,
        bssid: &MacAddress,
        hwsim_addr: Option<MacAddress>,
    ) -> Option<HostedRxPolicy> {
        self.0.hosted_rx_policy(sta_addr, bssid, hwsim_addr).map(|policy| HostedRxPolicy {
            requires_controlled_port: policy.requires_controlled_port,
            is_secure: policy.is_secure,
            is_uplink_port_blocked: policy.is_uplink_port_blocked,
            is_associated: policy.is_associated,
            station_bssid_current: policy.station_bssid_current,
            hwsim_alias_current: policy.hwsim_alias_current,
        })
    }

    fn has_gtk(&self, bssid: &MacAddress) -> bool {
        self.0.get_gtk(bssid).is_some()
    }

    fn get_station_bssid(&self, addr: &MacAddress) -> Option<MacAddress> {
        self.0.get_station_bssid(addr)
    }

    fn set_station_bssid(&self, sta_addr: MacAddress, bssid: MacAddress) {
        self.0.set_station_bssid(sta_addr, bssid);
    }

    fn has_station_state(&self, sta_addr: &MacAddress) -> bool {
        self.0.has_station_state(sta_addr)
    }

    fn remove_station(&self, sta_addr: &MacAddress) {
        self.0.remove_station(sta_addr);
    }

    fn set_hwsim_alias_if_same_bssid(
        &self,
        hwsim_addr: MacAddress,
        sta_addr: MacAddress,
        bssid: MacAddress,
    ) {
        self.0.set_hwsim_alias_if_same_bssid(hwsim_addr, sta_addr, bssid);
    }

    fn try_decrypt(&self, ieee80211: &Ieee80211) -> Option<Vec<u8>> {
        self.0.try_decrypt(ieee80211)
    }

    fn try_encrypt(&self, ieee80211: &Ieee80211) -> Option<Vec<u8>> {
        self.0.try_encrypt(ieee80211)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BSSID: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
    const STA_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
    const PEER_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x22]);
    const HWSIM_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x33]);

    #[test]
    fn test_remove_station_clears_target_and_preserves_peer_alias() {
        let store = Arc::new(SharedKeyStore::new());
        store.add_bssid(BSSID);
        store.set_station_bssid(STA_MAC, BSSID);
        store.set_station_bssid(PEER_MAC, BSSID);
        store.set_hwsim_alias(HWSIM_MAC, PEER_MAC, BSSID);

        let adapter = SharedKeyStoreAdapter(Arc::clone(&store));
        assert!(adapter.has_station_state(&STA_MAC));
        adapter.remove_station(&STA_MAC);

        assert!(!adapter.has_station_state(&STA_MAC));
        assert!(adapter.has_station_state(&PEER_MAC));
        assert_eq!(store.get_station_bssid(&STA_MAC), None);
        assert_eq!(store.resolve_hwsim_alias(&HWSIM_MAC), Some(PEER_MAC));
        assert_eq!(store.get_station_bssid(&HWSIM_MAC), Some(BSSID));
    }
}
