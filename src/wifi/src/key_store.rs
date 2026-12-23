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

use netsim_packets::{Ieee80211, MacAddress};

use crate::types::Position;

/// Snapshot of a hosted AP's identity, position, and channel frequency.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ApStationInfo {
    pub id: u32,
    pub bssid: MacAddress,
    pub position: Position,
    pub freq_mhz: u32,
}

/// Snapshot of per-packet RX gating and station state for a hosted BSSID.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostedRxPolicy {
    pub requires_controlled_port: bool,
    pub is_secure: bool,
    pub is_uplink_port_blocked: bool,
    pub is_associated: bool,
    pub station_bssid_current: bool,
    pub hwsim_alias_current: bool,
}

/// Abstraction over AP BSSID, station association alias, and CCMP key state.
pub trait KeyStore: Send + Sync + std::fmt::Debug {
    fn has_bssid(&self, bssid: &MacAddress) -> bool;
    fn bssids(&self) -> Vec<MacAddress>;
    fn get_bssid_freq(&self, bssid: &MacAddress) -> Option<u32>;
    fn ap_stations_if_changed(&self, last_version: u64) -> Option<(u64, Vec<ApStationInfo>)>;
    fn hosted_rx_policy(
        &self,
        sta_addr: &MacAddress,
        bssid: &MacAddress,
        hwsim_addr: Option<MacAddress>,
    ) -> Option<HostedRxPolicy>;
    fn has_gtk(&self, bssid: &MacAddress) -> bool;
    fn get_station_bssid(&self, addr: &MacAddress) -> Option<MacAddress>;
    fn set_station_bssid(&self, sta_addr: MacAddress, bssid: MacAddress);
    fn has_station_state(&self, sta_addr: &MacAddress) -> bool;
    fn remove_station(&self, sta_addr: &MacAddress);
    fn set_hwsim_alias_if_same_bssid(
        &self,
        hwsim_addr: MacAddress,
        sta_addr: MacAddress,
        bssid: MacAddress,
    );
    fn try_decrypt(&self, ieee80211: &Ieee80211) -> Option<Vec<u8>>;
    fn try_encrypt(&self, ieee80211: &Ieee80211) -> Option<Vec<u8>>;
}

#[cfg(test)]
pub mod testing {
    use std::{
        collections::{HashMap, HashSet},
        sync::{Arc, RwLock},
    };

    use netsim_packets::{Ieee80211, MacAddress};

    use super::{ApStationInfo, HostedRxPolicy, KeyStore};

    /// Recorded [`KeyStore`] state-mutation calls emitted by `Medium`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum KeyStoreCall {
        SetStationBssid { sta_addr: MacAddress, bssid: MacAddress },
        SetHwsimAliasIfSameBssid { hwsim_addr: MacAddress, sta_addr: MacAddress, bssid: MacAddress },
    }

    #[derive(Default, Debug)]
    struct TestKeyStoreState {
        bssids: HashSet<MacAddress>,
        bssid_freqs: HashMap<MacAddress, u32>,
        ap_stations: HashMap<u32, ApStationInfo>,
        ap_stations_version: u64,
        bssid_policies: HashMap<MacAddress, HostedRxPolicy>,
        decrypted_frame: Option<Vec<u8>>,
        stations: HashMap<MacAddress, MacAddress>,
        hwsim_aliases: HashMap<MacAddress, MacAddress>,
        calls: Vec<KeyStoreCall>,
    }

    /// Minimal in-memory [`KeyStore`] fake with a call log for unit tests.
    #[derive(Clone, Default, Debug)]
    pub struct TestKeyStore(Arc<RwLock<TestKeyStoreState>>);

    impl TestKeyStore {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn add_bssid(&self, bssid: MacAddress) {
            self.0.write().unwrap().bssids.insert(bssid);
        }

        pub fn add_bssid_with_freq(&self, bssid: MacAddress, freq: u32) {
            let mut state = self.0.write().unwrap();
            state.bssids.insert(bssid);
            state.bssid_freqs.insert(bssid, freq);
        }

        pub fn add_ap_station(&self, info: ApStationInfo) {
            let mut state = self.0.write().unwrap();
            state.bssids.insert(info.bssid);
            state.ap_stations.insert(info.id, info);
            state.ap_stations_version += 1;
        }

        pub fn remove_ap_station(&self, id: u32) {
            let mut state = self.0.write().unwrap();
            if state.ap_stations.remove(&id).is_some() {
                state.ap_stations_version += 1;
            }
        }

        pub fn set_bssid_policy(&self, bssid: MacAddress, policy: HostedRxPolicy) {
            let mut state = self.0.write().unwrap();
            state.bssids.insert(bssid);
            state.bssid_policies.insert(bssid, policy);
        }

        pub fn set_decrypted_frame(&self, bytes: Vec<u8>) {
            self.0.write().unwrap().decrypted_frame = Some(bytes);
        }

        pub fn set_hwsim_alias(&self, hwsim_addr: MacAddress, sta_addr: MacAddress) {
            let mut state = self.0.write().unwrap();
            if hwsim_addr == sta_addr {
                state.hwsim_aliases.remove(&hwsim_addr);
            } else {
                state.hwsim_aliases.insert(hwsim_addr, sta_addr);
            }
        }

        pub fn resolve_hwsim_alias(&self, hwsim_addr: &MacAddress) -> Option<MacAddress> {
            self.0.read().unwrap().hwsim_aliases.get(hwsim_addr).copied()
        }

        pub fn take_calls(&self) -> Vec<KeyStoreCall> {
            std::mem::take(&mut self.0.write().unwrap().calls)
        }
    }

    impl KeyStore for TestKeyStore {
        fn has_bssid(&self, bssid: &MacAddress) -> bool {
            self.0.read().unwrap().bssids.contains(bssid)
        }

        fn bssids(&self) -> Vec<MacAddress> {
            self.0.read().unwrap().bssids.iter().copied().collect()
        }

        fn get_bssid_freq(&self, bssid: &MacAddress) -> Option<u32> {
            self.0.read().unwrap().bssid_freqs.get(bssid).copied()
        }

        fn ap_stations_if_changed(&self, last_version: u64) -> Option<(u64, Vec<ApStationInfo>)> {
            let state = self.0.read().unwrap();
            if state.ap_stations_version == last_version {
                return None;
            }
            Some((state.ap_stations_version, state.ap_stations.values().copied().collect()))
        }

        fn hosted_rx_policy(
            &self,
            _sta_addr: &MacAddress,
            bssid: &MacAddress,
            _hwsim_addr: Option<MacAddress>,
        ) -> Option<HostedRxPolicy> {
            let state = self.0.read().unwrap();
            if !state.bssids.contains(bssid) {
                return None;
            }
            Some(state.bssid_policies.get(bssid).copied().unwrap_or_default())
        }

        fn has_gtk(&self, _bssid: &MacAddress) -> bool {
            false
        }

        fn get_station_bssid(&self, addr: &MacAddress) -> Option<MacAddress> {
            let state = self.0.read().unwrap();
            state
                .hwsim_aliases
                .get(addr)
                .and_then(|target| state.stations.get(target))
                .or_else(|| state.stations.get(addr))
                .copied()
        }

        fn set_station_bssid(&self, sta_addr: MacAddress, bssid: MacAddress) {
            let mut state = self.0.write().unwrap();
            state.calls.push(KeyStoreCall::SetStationBssid { sta_addr, bssid });
            state.stations.insert(sta_addr, bssid);
        }

        fn has_station_state(&self, sta_addr: &MacAddress) -> bool {
            self.0.read().unwrap().stations.contains_key(sta_addr)
        }

        fn remove_station(&self, sta_addr: &MacAddress) {
            let mut state = self.0.write().unwrap();
            state.stations.remove(sta_addr);
            state.hwsim_aliases.retain(|_, target_sta| target_sta != sta_addr);
        }

        fn set_hwsim_alias_if_same_bssid(
            &self,
            hwsim_addr: MacAddress,
            sta_addr: MacAddress,
            bssid: MacAddress,
        ) {
            self.0.write().unwrap().calls.push(KeyStoreCall::SetHwsimAliasIfSameBssid {
                hwsim_addr,
                sta_addr,
                bssid,
            });
        }

        fn try_decrypt(&self, ieee80211: &Ieee80211) -> Option<Vec<u8>> {
            if ieee80211.needs_decryption() {
                self.0.read().unwrap().decrypted_frame.clone()
            } else {
                None
            }
        }

        fn try_encrypt(&self, _ieee80211: &Ieee80211) -> Option<Vec<u8>> {
            None
        }
    }
}
