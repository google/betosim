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
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use bytes::Bytes;
use netsim_packets::{HwsimCmd, HwsimFrame, Ieee80211, MacAddress};
use tracing::{info, warn};

use crate::{
    ApUplinkFrame, DebugArgs, KeyStore, Position,
    err::Code,
    error::{WifiError, WifiResult},
    medium::{
        path_loss,
        types::{Client, MAX_TRACKED_MAC_REFS, Station},
        utils,
    },
    stats::WifiStats,
};

const AP_PERM_MAC_OUI0: u8 = 0x42;
#[cfg(any(test, feature = "testing"))]
const HWSIM_PERM_MAC_BIT: u8 = 0x40;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum StationTarget {
    Guest(u32, MacAddress),
    Ap(MacAddress),
}

fn ap_perm_mac(ap_id: u32) -> MacAddress {
    let [b0, b1, b2, b3] = ap_id.to_be_bytes();
    MacAddress::new([AP_PERM_MAC_OUI0, b0, b1, b2, b3, 0x00])
}

fn is_finite_position(pos: Position) -> bool {
    pos.x.is_finite() && pos.y.is_finite() && pos.z.is_finite()
}

impl From<&Station> for StationTarget {
    fn from(s: &Station) -> Self {
        if s.is_ap { Self::Ap(s.addr) } else { Self::Guest(s.client_id, s.hwsim_addr) }
    }
}

fn canonical_target_pair(a: StationTarget, b: StationTarget) -> (StationTarget, StationTarget) {
    let key = |t| match t {
        StationTarget::Guest(cid, m) => (0u8, cid, m.bytes),
        StationTarget::Ap(m) => (1u8, 0, m.bytes),
    };
    if key(a) <= key(b) { (a, b) } else { (b, a) }
}

#[derive(Debug)]
pub struct Medium<K: KeyStore> {
    pub(super) stations: HashMap<MacAddress, Station>,
    /// Key-store-backed stations detached from `stations` by single-device `reset`
    /// while their sessions stay live: maps `sta_addr -> (client_id, hwsim_addr)`.
    detached_stations: HashMap<MacAddress, (u32, MacAddress)>,
    eager_stations: HashMap<(u32, MacAddress), Station>,
    ap_stations: HashMap<MacAddress, Station>,
    pub(super) clients: HashMap<u32, Client>,
    /// If true, the Medium reflects `ToDS` frames as `FromDS` frames when
    /// delivering to other stations. This allows peer-to-peer
    /// communication via the AP without passing through a full AP stack.
    pub(super) simulate_ap_reflection: bool,
    pub(super) key_store: K,
    pub wifi_stats: WifiStats,
    pub(super) debug: Arc<DebugArgs>,
    seq: u16,
    pub(super) active_p2p_groups: HashSet<MacAddress>,
    ap_stations_version: u64,
    snr_overrides: HashMap<(StationTarget, StationTarget), i32>,
    link_rssi_overrides: HashMap<(u32, u32), i32>,
    chip_positions: HashMap<u32, Position>,
    pub(super) guest_tx_queue: Vec<(u32, Bytes)>,
    pub(super) ap_tx_queue: VecDeque<ApUplinkFrame>,
    pub(super) infra_tx_queue: VecDeque<(u32, Ieee80211)>,
}

impl<K: KeyStore> Medium<K> {
    pub fn new(key_store: K, wifi_stats: WifiStats, debug: Arc<DebugArgs>) -> Self {
        Self {
            stations: HashMap::new(),
            detached_stations: HashMap::new(),
            eager_stations: HashMap::new(),
            ap_stations: HashMap::new(),
            clients: HashMap::new(),
            simulate_ap_reflection: true,
            key_store,
            wifi_stats,
            debug,
            seq: 100,
            active_p2p_groups: HashSet::new(),
            ap_stations_version: 0,
            snr_overrides: HashMap::new(),
            link_rssi_overrides: HashMap::new(),
            chip_positions: HashMap::new(),
            guest_tx_queue: Vec::new(),
            ap_tx_queue: VecDeque::new(),
            infra_tx_queue: VecDeque::new(),
        }
    }

    pub fn add(&mut self, client_id: u32) {
        let _ = self.clients.entry(client_id).or_insert_with(|| {
            info!("Insert client {client_id}");
            Client::new()
        });
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn insert_station_for_test(&mut self, client_id: u32, mac: MacAddress) {
        self.add(client_id);
        self.detached_stations.remove(&mac);
        self.stations.insert(mac, Station::new(client_id, mac, mac));
    }

    /// Returns an iterator draining all pending `(client_id, hwsim_bytes)` packets for guest radios.
    pub fn drain_guest_packets(&mut self) -> impl ExactSizeIterator<Item = (u32, Bytes)> + '_ {
        self.guest_tx_queue.drain(..)
    }

    /// Pops the next queued 802.11 frame targeting the AP backend, if any.
    pub fn pop_ap_frame(&mut self) -> Option<ApUplinkFrame> {
        self.ap_tx_queue.pop_front()
    }

    /// Pops the next queued `(client_id, ieee80211)` frame targeting the infra gateway, if any.
    pub fn pop_infra_frame(&mut self) -> Option<(u32, Ieee80211)> {
        self.infra_tx_queue.pop_front()
    }

    pub(super) fn next_seq(&mut self) -> u16 {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        seq
    }

    fn prune_client_stations(&mut self, client_id: u32, clear_key_store: bool) {
        // Clear key-store entries only when the client leaves; single-device reset
        // does not notify ap-actor or the guest, so keep live sessions intact and
        // track only key-store-backed detached MACs so remove/del still clears them.
        if !clear_key_store {
            self.detached_stations.retain(|addr, _| self.key_store.has_station_state(addr));
        }
        self.stations.retain(|_, s| {
            if s.client_id == client_id {
                self.active_p2p_groups.remove(&s.addr);
                if clear_key_store {
                    self.key_store.remove_station(&s.addr);
                } else if self.key_store.has_station_state(&s.addr) {
                    self.detached_stations.insert(s.addr, (client_id, s.hwsim_addr));
                }
                false
            } else {
                true
            }
        });
        if clear_key_store {
            self.detached_stations.retain(|addr, &mut (cid, _)| {
                if cid == client_id {
                    self.key_store.remove_station(addr);
                    false
                } else {
                    true
                }
            });
        }
        self.eager_stations.retain(|&(cid, _), _| cid != client_id);
        self.clear_snr_overrides(|t| matches!(t, StationTarget::Guest(cid, _) if cid == client_id));
    }

    pub fn remove(&mut self, client_id: u32) {
        self.prune_client_stations(client_id, true);
        self.chip_positions.remove(&client_id);
        self.link_rssi_overrides.retain(|&(tx, rx), _| tx != client_id && rx != client_id);
        self.clients.remove(&client_id);
    }

    pub fn reset(&mut self, client_id: u32) {
        self.prune_client_stations(client_id, false);
        self.chip_positions.remove(&client_id);
        self.link_rssi_overrides.retain(|&(tx, _), _| tx != client_id);
        if let Some(client) = self.clients.get_mut(&client_id) {
            *client = Client::new();
        }
    }

    fn require_client_mut(&mut self, client_id: u32, cmd: HwsimCmd) -> WifiResult<&mut Client> {
        self.clients.get_mut(&client_id).ok_or_else(|| {
            WifiError::Internal(Box::from(format!("client {client_id} is missing for {cmd:?}")))
        })
    }

    fn insert_eager_placeholder(&mut self, cid: u32, perm: MacAddress, placeholder: Station) {
        let full =
            self.eager_stations.keys().filter(|&&(c, _)| c == cid).count() >= MAX_TRACKED_MAC_REFS;
        if !self.eager_stations.contains_key(&(cid, perm)) && full {
            let c = self.clients.get(&cid);
            if let Some(&k) = self
                .eager_stations
                .keys()
                .filter(|&&(id, _)| id == cid)
                .min_by_key(|&&(_, p)| (c.is_some_and(|c| c.has_tracked_radio(p)), p.bytes))
            {
                self.eager_stations.remove(&k);
            }
        }
        self.eager_stations.insert((cid, perm), placeholder);
    }

    fn has_live_radio(&self, cid: u32, hwsim: MacAddress) -> bool {
        self.stations.values().any(|s| s.client_id == cid && s.hwsim_addr == hwsim)
    }

    fn ensure_eager_guest_radio(&mut self, cid: u32, perm: MacAddress) {
        if self.has_live_radio(cid, perm) || self.eager_stations.contains_key(&(cid, perm)) {
            return;
        }
        info!(
            "Insert eager station with client id {cid}, hwsimaddr: {perm}, Ieee80211 addr: {perm}"
        );
        let mut station = Station::new(cid, perm, perm);
        if let Some(&pos) = self.chip_positions.get(&cid) {
            station.position = pos;
        }
        self.insert_eager_placeholder(cid, perm, station);
    }

    fn has_live_station(&self, cid: u32, hwsim: MacAddress, addr: &MacAddress) -> bool {
        self.stations.get(addr).is_some_and(|s| s.client_id == cid && s.hwsim_addr == hwsim)
    }

    fn retire_tracked_mac(
        &mut self,
        cid: u32,
        hwsim: MacAddress,
        mac: MacAddress,
        restore_eager: bool,
    ) {
        if let std::collections::hash_map::Entry::Occupied(entry) = self.stations.entry(mac)
            && entry.get().client_id == cid
            && entry.get().hwsim_addr == hwsim
        {
            let removed = entry.remove();
            self.active_p2p_groups.remove(&mac);
            self.key_store.remove_station(&mac);
            if restore_eager && !self.has_live_radio(cid, hwsim) {
                let mut placeholder = Station::new(cid, hwsim, hwsim);
                placeholder.inherit_radio_config(&removed);
                self.insert_eager_placeholder(cid, hwsim, placeholder);
            }
        } else if let std::collections::hash_map::Entry::Occupied(entry) =
            self.detached_stations.entry(mac)
            && *entry.get() == (cid, hwsim)
        {
            entry.remove();
            self.key_store.remove_station(&mac);
        }
        if let Some(c) = self.clients.get_mut(&cid) {
            c.retire_mac(hwsim, mac);
        }
    }

    pub(super) fn add_mac_addr(&mut self, client_id: u32, raw_attrs: &[u8]) -> WifiResult<()> {
        let (tx, rx) = utils::parse_mac_addr_attrs(HwsimCmd::AddMacAddr, raw_attrs, client_id)?;
        let live_match = self.has_live_station(client_id, tx, &rx)
            || (self.detached_stations.get(&rx) == Some(&(client_id, tx))
                && self.key_store.has_station_state(&rx));
        let client = self.require_client_mut(client_id, HwsimCmd::AddMacAddr)?;
        if let Some((ev_tx, ev_rx)) = client.add_mac_addr_for(tx, rx, live_match) {
            let tracked_tx = client.has_tracked_radio(ev_tx);
            self.retire_tracked_mac(client_id, ev_tx, ev_rx, tracked_tx);
            if !tracked_tx && !self.has_live_radio(client_id, ev_tx) {
                self.eager_stations.remove(&(client_id, ev_tx));
            }
        }
        self.ensure_eager_guest_radio(client_id, tx);
        Ok(())
    }

    pub(super) fn del_mac_addr(&mut self, client_id: u32, raw_attrs: &[u8]) -> WifiResult<()> {
        let (tx, rx) = utils::parse_mac_addr_attrs(HwsimCmd::DelMacAddr, raw_attrs, client_id)?;
        let peer_owns =
            self.stations.get(&rx).is_some_and(|s| s.client_id == client_id && s.hwsim_addr != tx);
        let client = self.require_client_mut(client_id, HwsimCmd::DelMacAddr)?;
        // Retire untracked DelMacAddr unless another radio on this client tracks or owns rx.
        if client.del_mac_addr_for(tx, rx, peer_owns) {
            self.retire_tracked_mac(client_id, tx, rx, true);
        }
        Ok(())
    }

    pub(super) fn sync_ap_stations(&mut self) {
        let Some((ver, infos)) = self.key_store.ap_stations_if_changed(self.ap_stations_version)
        else {
            return;
        };
        self.ap_stations_version = ver;
        let mut cleared = HashSet::new();
        let mut active = HashSet::with_capacity(infos.len());
        for info in infos {
            let perm = ap_perm_mac(info.id);
            let freq = info.freq_mhz;
            let info_pos = info.position;
            let finite = is_finite_position(info_pos);
            active.insert(perm);
            if let Some(s) = self.ap_stations.get_mut(&perm) {
                let pos_changed = finite && info_pos != s.last_synced_position;
                if s.hwsim_addr != info.bssid || pos_changed {
                    cleared.insert(perm);
                }
                (s.hwsim_addr, s.freq) = (info.bssid, freq);
                if pos_changed {
                    (s.position, s.last_synced_position) = (info_pos, info_pos);
                }
            } else {
                let pos = if finite { info_pos } else { Position::default() };
                self.ap_stations
                    .insert(perm, Station::new_ap(info.id, perm, info.bssid, pos, freq));
                cleared.insert(perm);
            }
        }
        self.ap_stations.retain(|mac, _| active.contains(mac) || !cleared.insert(*mac));
        if !cleared.is_empty() {
            self.clear_snr_overrides(|t| matches!(t, StationTarget::Ap(m) if cleared.contains(&m)));
        }
    }

    fn clear_snr_overrides(&mut self, mut drop_target: impl FnMut(StationTarget) -> bool) {
        self.snr_overrides.retain(|&(a, b), _| !drop_target(a) && !drop_target(b));
    }

    fn set_guest_positions(&mut self, cid: u32, pos: Position) {
        if let Some(client) = self.clients.get_mut(&cid) {
            client.ranging_position = pos;
        }
        self.chip_positions.insert(cid, pos);
        self.stations
            .values_mut()
            .chain(self.eager_stations.values_mut())
            .filter(|s| s.client_id == cid)
            .for_each(|s| s.position = pos);
        self.clear_snr_overrides(|t| matches!(t, StationTarget::Guest(id, _) if id == cid));
    }

    pub fn set_chip_position(&mut self, client_id: u32, pos: Position) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.ranging_position = pos;
        }
        if is_finite_position(pos) && self.chip_positions.get(&client_id) != Some(&pos) {
            self.set_guest_positions(client_id, pos);
        }
    }

    pub fn set_chip_links(&mut self, client_id: u32, links: impl IntoIterator<Item = (u32, i8)>) {
        self.link_rssi_overrides.retain(|&(tx, _), _| tx != client_id);
        self.link_rssi_overrides
            .extend(links.into_iter().map(|(rx, rssi)| ((client_id, rx), i32::from(rssi))));
    }

    pub(super) fn find_ap_station_by_bssid(&self, bssid: &MacAddress) -> Option<&Station> {
        self.ap_stations.values().filter(|s| &s.hwsim_addr == bssid).min_by_key(|s| s.addr.bytes)
    }

    pub(super) fn compute_signal_dbm(&self, tx: &Station, rx: &Station, freq_mhz: u32) -> i32 {
        if !tx.is_ap
            && !rx.is_ap
            && let Some(&rssi) = self.link_rssi_overrides.get(&(tx.client_id, rx.client_id))
        {
            return rssi;
        }
        let pair = canonical_target_pair(StationTarget::from(tx), StationTarget::from(rx));
        if let Some(&snr) = self.snr_overrides.get(&pair) {
            return path_loss::snr_to_rssi(snr);
        }
        let dist = crate::ftm::calculate_distance(&tx.position, &rx.position);
        path_loss::compute_fspl_rssi(tx.tx_power_dbm, dist, freq_mhz)
    }

    pub fn list_stations(&mut self) -> Vec<Station> {
        self.sync_ap_stations();
        let rank = |s: &Station| (s.addr != s.hwsim_addr, s.addr.bytes);
        let mut by_radio: HashMap<(u32, MacAddress), &Station> = HashMap::new();
        for s in self.stations.values() {
            let slot = by_radio.entry((s.client_id, s.hwsim_addr)).or_insert(s);
            if rank(s) < rank(slot) {
                *slot = s;
            }
        }
        self.eager_stations.iter().for_each(|(&k, s)| _ = by_radio.entry(k).or_insert(s));
        let mut stations: Vec<Station> =
            by_radio.into_values().chain(self.ap_stations.values()).cloned().collect();
        stations.sort_by_key(|s| (s.addr.bytes, s.hwsim_addr.bytes, s.is_ap, s.client_id));
        stations
    }

    pub(super) fn contains_client(&self, client_id: u32) -> bool {
        self.clients.contains_key(&client_id)
    }

    pub(super) fn contains_station(&self, addr: &MacAddress) -> bool {
        self.stations.contains_key(addr)
    }

    pub(super) fn get_station_chip_id(&self, addr: &MacAddress) -> Option<u32> {
        self.stations.get(addr).map(|s| s.client_id)
    }

    pub(super) fn pmsr_peer_position(
        &self,
        initiator_id: u32,
        peer_mac: MacAddress,
    ) -> Option<Position> {
        let enabled_peer = |station: &Station| {
            if station.client_id == initiator_id {
                None
            } else {
                self.clients
                    .get(&station.client_id)
                    .filter(|c| c.enabled)
                    .map(|c| c.ranging_position)
            }
        };
        if let Some(station) = self.stations.get(&peer_mac) {
            return enabled_peer(station);
        }
        self.stations
            .values()
            .filter(|s| s.hwsim_addr == peer_mac)
            .filter_map(|s| enabled_peer(s).map(|pos| (s.client_id, pos)))
            .min_by_key(|(id, _)| *id)
            .map(|(_, pos)| pos)
    }

    pub(super) fn get_station(&self, addr: &MacAddress) -> WifiResult<&Station> {
        self.stations.get(addr).ok_or_else(|| {
            WifiError::Internal(Box::from(format!("Station not found for address: {addr}")))
        })
    }

    pub(super) fn find_station_by_hwsim(
        &self,
        client_id: u32,
        hwsim_addr: MacAddress,
    ) -> Option<&Station> {
        self.stations.get(&hwsim_addr).filter(|s| s.client_id == client_id).or_else(|| {
            self.stations.values().find(|s| s.client_id == client_id && s.hwsim_addr == hwsim_addr)
        })
    }

    fn insert_guest_station(&mut self, client_id: u32, addr: MacAddress, hwsim_addr: MacAddress) {
        if self.stations.contains_key(&addr) {
            return;
        }
        info!(
            "Insert station with client id {client_id}, hwsimaddr: {hwsim_addr}, \
            Ieee80211 addr: {addr}"
        );
        let mut station = Station::new(client_id, addr, hwsim_addr);
        if let Some(base) = self.eager_stations.remove(&(client_id, hwsim_addr)) {
            station.inherit_radio_config(&base);
        } else if let Some(base) = self.find_station_by_hwsim(client_id, hwsim_addr) {
            station.inherit_radio_config(base);
        } else if let Some(&pos) = self.chip_positions.get(&client_id) {
            station.position = pos;
        }
        self.detached_stations.remove(&addr);
        self.stations.insert(addr, station);
    }

    pub(super) fn upsert_station(&mut self, client_id: u32, frame: &HwsimFrame) -> WifiResult<()> {
        let tx_addr = frame.ieee80211.get_addr2();
        let hwsim_addr = frame.transmitter.ok_or(WifiError::Internal(Box::from(format!(
            "Missing transmitter attribute in frame for client: {client_id}"
        ))))?;
        if !self.stations.contains_key(&tx_addr) && !self.key_store.has_bssid(&tx_addr) {
            self.insert_guest_station(client_id, tx_addr, hwsim_addr);
        }
        if !self.contains_client(client_id) {
            warn!(code = Code::MediumClientMissing as u32, "Client {client_id} is missing");
            self.add(client_id);
        }
        Ok(())
    }

    pub fn set_enabled(&mut self, client_id: u32, enabled: bool) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.enabled = enabled;
        }
    }

    pub fn enabled(&self, client_id: u32) -> WifiResult<bool> {
        self.clients
            .get(&client_id)
            .map(|c| c.enabled)
            .ok_or_else(|| WifiError::Internal(Box::from(format!("client {client_id} is missing"))))
    }

    pub(super) fn incr_tx(&mut self, client_id: u32) -> WifiResult<()> {
        self.clients.get_mut(&client_id).map_or(
            Err(WifiError::Internal(Box::from(format!(
                "client {client_id} is missing for incr_tx"
            )))),
            |c| {
                c.tx_count += 1;
                Ok(())
            },
        )
    }

    pub(super) fn incr_rx(&mut self, client_id: u32) -> WifiResult<()> {
        self.clients.get_mut(&client_id).map_or(
            Err(WifiError::Internal(Box::from(format!(
                "client {client_id} is missing for incr_rx"
            )))),
            |c| {
                c.rx_count += 1;
                Ok(())
            },
        )
    }

    pub fn get_tx_count(&self, client_id: u32) -> u32 {
        self.clients.get(&client_id).map_or(0, |c| c.tx_count)
    }

    pub fn get_rx_count(&self, client_id: u32) -> u32 {
        self.clients.get(&client_id).map_or(0, |c| c.rx_count)
    }

    pub(super) fn incr_p2p_tx(&mut self, client_id: u32) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.p2p_tx_count += 1;
        } else {
            warn!(
                code = Code::MediumP2pTxClientMissing as u32,
                "client {client_id} is missing for incr_p2p_tx"
            );
        }
    }

    pub(super) fn incr_p2p_rx(&mut self, client_id: u32) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.p2p_rx_count += 1;
        } else {
            warn!(
                code = Code::MediumP2pRxClientMissing as u32,
                "client {client_id} is missing for incr_p2p_rx"
            );
        }
    }

    pub fn get_p2p_tx_count(&self, client_id: u32) -> u64 {
        self.clients.get(&client_id).map_or(0, |c| c.p2p_tx_count)
    }

    pub fn get_p2p_rx_count(&self, client_id: u32) -> u64 {
        self.clients.get(&client_id).map_or(0, |c| c.p2p_rx_count)
    }
}

#[cfg(any(test, feature = "testing"))]
impl<K: KeyStore> Medium<K> {
    fn lookup_ap_target(&self, mac: MacAddress) -> Option<StationTarget> {
        if self.ap_stations.contains_key(&mac) {
            return Some(StationTarget::Ap(mac));
        }
        self.find_ap_station_by_bssid(&mac).map(|ap| StationTarget::Ap(ap.addr))
    }

    fn lookup_guest_target(&self, mac: MacAddress) -> Option<StationTarget> {
        if let Some(s) = self.stations.get(&mac) {
            return Some(StationTarget::Guest(s.client_id, s.hwsim_addr));
        }
        if let Some(s) = self
            .stations
            .values()
            .filter(|s| s.hwsim_addr == mac)
            .min_by_key(|s| (s.client_id, s.addr.bytes))
        {
            return Some(StationTarget::Guest(s.client_id, s.hwsim_addr));
        }
        if let Some(&(cid, perm)) =
            self.eager_stations.keys().filter(|&&(_, p)| p == mac).min_by_key(|&&(c, _)| c)
        {
            return Some(StationTarget::Guest(cid, perm));
        }
        self.clients
            .iter()
            .flat_map(|(&cid, c)| c.tracked_radios_for_alias(mac).map(move |p| (cid, p)))
            .filter(|&(cid, p)| {
                self.eager_stations.contains_key(&(cid, p)) || self.has_live_radio(cid, p)
            })
            .min_by_key(|&(cid, p)| (cid, p.bytes))
            .map(|(cid, p)| StationTarget::Guest(cid, p))
    }

    fn resolve_station_target(&mut self, mac: MacAddress) -> WifiResult<StationTarget> {
        self.sync_ap_stations();
        let mut alt = mac.bytes;
        alt[0] ^= HWSIM_PERM_MAC_BIT;
        let alt = MacAddress::new(alt);
        self.lookup_ap_target(mac)
            .or_else(|| self.lookup_guest_target(mac))
            .or_else(|| self.lookup_guest_target(alt))
            .or_else(|| self.lookup_ap_target(alt))
            .ok_or_else(|| WifiError::Client(format!("Unknown MAC: {mac}").into()))
    }

    fn update_target_stations(&mut self, target: StationTarget, mut f: impl FnMut(&mut Station)) {
        match target {
            StationTarget::Ap(perm) => {
                if let Some(ap) = self.ap_stations.get_mut(&perm) {
                    f(ap);
                }
            }
            StationTarget::Guest(cid, hwsim) => {
                self.stations
                    .values_mut()
                    .chain(self.eager_stations.get_mut(&(cid, hwsim)))
                    .filter(|s| s.client_id == cid && s.hwsim_addr == hwsim)
                    .for_each(f);
            }
        }
    }

    pub fn set_position(&mut self, mac: MacAddress, pos: Position) -> WifiResult<Option<u32>> {
        if !is_finite_position(pos) {
            return Err(WifiError::Client(Box::from("Non-finite position")));
        }
        let target = self.resolve_station_target(mac)?;
        match target {
            StationTarget::Guest(cid, _) => {
                self.set_guest_positions(cid, pos);
                Ok(Some(cid))
            }
            StationTarget::Ap(_) => {
                self.update_target_stations(target, |s| s.position = pos);
                self.clear_snr_overrides(|t| t == target);
                Ok(None)
            }
        }
    }

    pub fn set_tx_power(&mut self, mac: MacAddress, tx_power_dbm: i32) -> WifiResult<()> {
        let target = self.resolve_station_target(mac)?;
        self.update_target_stations(target, |s| s.tx_power_dbm = tx_power_dbm);
        self.clear_snr_overrides(|t| t == target);
        Ok(())
    }

    pub fn set_snr(&mut self, mac1: MacAddress, mac2: MacAddress, snr: i32) -> WifiResult<()> {
        let (t1, t2) = (self.resolve_station_target(mac1)?, self.resolve_station_target(mac2)?);
        self.snr_overrides.insert(canonical_target_pair(t1, t2), snr);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{key_store::testing::TestKeyStore, stats::WifiApi};

    #[test]
    fn test_p2p_telemetry_counters() {
        let key_store = TestKeyStore::new();
        let wifi_stats = WifiStats::new();
        let debug = Arc::new(DebugArgs::default());

        let mut medium = Medium::new(key_store, wifi_stats, debug);
        let client_id = 1;
        medium.add(client_id);

        assert_eq!(medium.get_p2p_tx_count(client_id), 0);
        assert_eq!(medium.get_p2p_rx_count(client_id), 0);

        medium.incr_p2p_tx(client_id);
        assert_eq!(medium.get_p2p_tx_count(client_id), 1);
        assert_eq!(medium.get_p2p_rx_count(client_id), 0);

        medium.incr_p2p_rx(client_id);
        assert_eq!(medium.get_p2p_tx_count(client_id), 1);
        assert_eq!(medium.get_p2p_rx_count(client_id), 1);

        medium.reset(client_id);
        assert_eq!(medium.get_p2p_tx_count(client_id), 0);
        assert_eq!(medium.get_p2p_rx_count(client_id), 0);
    }

    #[test]
    fn test_transmit_unknown_unicast_single_station_returns_ok_false() {
        use netsim_packets::{FrameType, HwsimFrame, Ieee80211, Ieee80211ToAp, MacAddress};

        use crate::medium::{types::Station, utils::create_hwsim_msg_from_frame};

        let key_store = TestKeyStore::new();
        let wifi_stats = WifiStats::new();
        let debug = Arc::new(DebugArgs::default());

        let mut medium = Medium::new(key_store, wifi_stats, debug);
        let client_id = 1;
        let src_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let unknown_dest = MacAddress::new([0x00, 0x00, 0x00, 0x00, 0x00, 0xFE]);
        let bssid = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);

        medium.add(client_id);
        medium.stations.insert(src_mac, Station::new(client_id, src_mac, src_mac));

        let to_ds_frame = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: 0,
            destination: unknown_dest,
            source: src_mac,
            bssid,
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: None,
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![0xAB; 64],
        };
        let ieee80211: Ieee80211 = to_ds_frame.try_into().unwrap();
        let msg = create_hwsim_msg_from_frame(&ieee80211, &bssid, 2412, Some(&src_mac)).unwrap();
        let frame = HwsimFrame::parse(&msg).unwrap();

        let res = medium.transmit(&frame, &ieee80211, Duration::from_secs(1));

        assert!(!res.unwrap());
        assert!(medium.drain_guest_packets().next().is_none());
    }

    #[test]
    fn test_parse_action_frame() {
        use netsim_packets::{
            FrameControl, Ieee80211, MacAddr, MacHeader3Addr, SequenceControl, category,
            public_action,
        };
        use zerocopy::IntoBytes;

        let key_store = TestKeyStore::new();
        let wifi_stats = WifiStats::new();
        let debug = Arc::new(DebugArgs::default());

        let mut medium = Medium::new(key_store, wifi_stats, debug);

        // Construct FTM Request Frame (Public Action 32)
        let mut req_frame = Vec::new();

        // Header
        let header = MacHeader3Addr {
            frame_control: FrameControl::new(0x00D0), // Action
            duration_id: zerocopy::U16::new(0),
            addr1: MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]),
            addr2: MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]),
            addr3: MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]),
            sequence_control: SequenceControl::new(0),
        };
        req_frame.extend_from_slice(header.as_bytes());

        // Body
        req_frame.push(category::PUBLIC);
        req_frame.push(public_action::FTM_REQUEST);
        req_frame.push(1); // Trigger = 1

        let ieee80211 = Ieee80211::decode(&req_frame).unwrap();

        medium.parse_action_frame(&ieee80211);

        assert_eq!(medium.wifi_stats.api_count(WifiApi::WifiRttManagerStartRanging), 1);
    }

    const MISSING_UPSERT_CLIENT_ID: u32 = 77;
    const MISSING_P2P_TX_CLIENT_ID: u32 = 88;
    const MISSING_P2P_RX_CLIENT_ID: u32 = 89;
    const STATION_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x11];
    const UNKNOWN_STATION_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x22];
    const BSSID_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

    fn new_error_stats_medium() -> Medium<TestKeyStore> {
        let key_store = TestKeyStore::new();
        let wifi_stats = WifiStats::new();
        let debug = Arc::new(DebugArgs::default());
        Medium::new(key_store, wifi_stats, debug)
    }

    fn record_error_stats(f: impl FnOnce()) -> Vec<(u32, u32)> {
        use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
        use tracing_subscriber::layer::SubscriberExt;

        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));
        tracing::subscriber::with_default(subscriber, f);
        table.snapshot()
    }

    fn to_ds_data_hwsim_msg() -> netsim_packets::HwsimMsg {
        use netsim_packets::{FrameType, Ieee80211, Ieee80211ToAp};

        use crate::medium::utils::create_hwsim_msg_from_frame;

        let src_mac = MacAddress::new(STATION_MAC);
        let bssid = MacAddress::new(BSSID_MAC);
        let to_ds = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: 0,
            destination: MacAddress::new(UNKNOWN_STATION_MAC),
            source: src_mac,
            bssid,
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: None,
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![0u8; 16],
        };
        let ieee80211: Ieee80211 = to_ds.try_into().unwrap();
        create_hwsim_msg_from_frame(&ieee80211, &bssid, 2412, Some(&src_mac)).unwrap()
    }

    #[test]
    fn test_upsert_station_for_missing_client_records_medium_client_missing() {
        let mut medium = new_error_stats_medium();
        let msg = to_ds_data_hwsim_msg();
        let frame = HwsimFrame::parse(&msg).unwrap();

        let snapshot = record_error_stats(|| {
            medium.upsert_station(MISSING_UPSERT_CLIENT_ID, &frame).unwrap();
        });

        assert_eq!(snapshot, vec![(Code::MediumClientMissing as u32, 1)]);
    }

    #[test]
    fn test_incr_p2p_tx_for_missing_client_records_medium_p2p_tx_client_missing() {
        let mut medium = new_error_stats_medium();

        let snapshot = record_error_stats(|| medium.incr_p2p_tx(MISSING_P2P_TX_CLIENT_ID));

        assert_eq!(snapshot, vec![(Code::MediumP2pTxClientMissing as u32, 1)]);
    }

    #[test]
    fn test_incr_p2p_rx_for_missing_client_records_medium_p2p_rx_client_missing() {
        let mut medium = new_error_stats_medium();

        let snapshot = record_error_stats(|| medium.incr_p2p_rx(MISSING_P2P_RX_CLIENT_ID));

        assert_eq!(snapshot, vec![(Code::MediumP2pRxClientMissing as u32, 1)]);
    }

    const ACTIVE_GROUP_CLIENT_ID: u32 = 10;
    const PEER_GROUP_CLIENT_ID: u32 = 20;
    const SECOND_PEER_CLIENT_ID: u32 = 30;
    const BROADCAST_MAC: [u8; 6] = [0xFF; 6];
    const ACTIVE_GO_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x02, 0x01];
    const PEER_GO_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x02, 0x02];
    const SECOND_PEER_GO_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x02, 0x03];
    const P2P_GO_CHANNEL_FREQ: u32 = 2462;
    const P2P_ATTR_CAPABILITY_ID: u8 = 2;
    const P2P_CAPABILITY_ATTR_LEN: u16 = 2;
    const P2P_GROUP_CAP_GO: u8 = 0x01;
    const FC_SUBTYPE_SHIFT: u16 = 4;

    fn p2p_go_beacon_hwsim_frame(go_mac: [u8; 6]) -> HwsimFrame {
        use netsim_packets::{
            BeaconFixedFields, FrameControl, Ieee80211, MacAddr, MacHeader3Addr, SequenceControl,
            management_subtype, p2p, tags, write_ie,
        };
        use zerocopy::IntoBytes;

        use crate::medium::utils::create_hwsim_msg_from_frame;

        let header = MacHeader3Addr {
            frame_control: FrameControl::new(
                u16::from(management_subtype::BEACON) << FC_SUBTYPE_SHIFT,
            ),
            duration_id: zerocopy::U16::new(0),
            addr1: MacAddr::new(BROADCAST_MAC),
            addr2: MacAddr::new(go_mac),
            addr3: MacAddr::new(go_mac),
            sequence_control: SequenceControl::new(0),
        };
        let p2p_ie_body = [
            p2p::OUI.as_slice(),
            &[p2p::OUI_TYPE, P2P_ATTR_CAPABILITY_ID],
            &P2P_CAPABILITY_ATTR_LEN.to_le_bytes(),
            &[0, P2P_GROUP_CAP_GO],
        ]
        .concat();

        let mut raw_beacon = Vec::new();
        raw_beacon.extend_from_slice(header.as_bytes());
        raw_beacon.resize(raw_beacon.len() + size_of::<BeaconFixedFields>(), 0);
        write_ie(&mut raw_beacon, tags::VENDOR_SPECIFIC, &p2p_ie_body).unwrap();

        let ieee80211 = Ieee80211::decode(&raw_beacon).unwrap();
        let broadcast = MacAddress::new(BROADCAST_MAC);
        let transmitter = MacAddress::new(go_mac);
        let msg = create_hwsim_msg_from_frame(
            &ieee80211,
            &broadcast,
            P2P_GO_CHANNEL_FREQ,
            Some(&transmitter),
        )
        .unwrap();
        HwsimFrame::parse(&msg).unwrap()
    }

    fn p2p_create_group_count(medium: &Medium<TestKeyStore>) -> u64 {
        medium.wifi_stats.api_count(WifiApi::WifiP2pManagerCreateGroup)
    }

    fn register_p2p_go(medium: &mut Medium<TestKeyStore>, client_id: u32, go_beacon: &HwsimFrame) {
        medium.add(client_id);
        medium.upsert_station(client_id, go_beacon).unwrap();
        medium.parse_action_frame(&go_beacon.ieee80211);
    }

    #[test]
    fn test_reset_prunes_client_from_active_p2p_groups() {
        let mut medium = new_error_stats_medium();
        let active_beacon = p2p_go_beacon_hwsim_frame(ACTIVE_GO_MAC);
        let peer_beacon = p2p_go_beacon_hwsim_frame(PEER_GO_MAC);
        let second_peer_beacon = p2p_go_beacon_hwsim_frame(SECOND_PEER_GO_MAC);
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        register_p2p_go(&mut medium, PEER_GROUP_CLIENT_ID, &peer_beacon);
        register_p2p_go(&mut medium, SECOND_PEER_CLIENT_ID, &second_peer_beacon);

        medium.reset(ACTIVE_GROUP_CLIENT_ID);
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        medium.parse_action_frame(&peer_beacon.ieee80211);
        medium.parse_action_frame(&second_peer_beacon.ieee80211);

        assert_eq!(p2p_create_group_count(&medium), 4);
    }

    #[test]
    fn test_remove_prunes_client_from_active_p2p_groups() {
        let mut medium = new_error_stats_medium();
        let active_beacon = p2p_go_beacon_hwsim_frame(ACTIVE_GO_MAC);
        let peer_beacon = p2p_go_beacon_hwsim_frame(PEER_GO_MAC);
        let second_peer_beacon = p2p_go_beacon_hwsim_frame(SECOND_PEER_GO_MAC);
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        register_p2p_go(&mut medium, PEER_GROUP_CLIENT_ID, &peer_beacon);
        register_p2p_go(&mut medium, SECOND_PEER_CLIENT_ID, &second_peer_beacon);

        medium.remove(ACTIVE_GROUP_CLIENT_ID);
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        medium.parse_action_frame(&peer_beacon.ieee80211);
        medium.parse_action_frame(&second_peer_beacon.ieee80211);

        assert_eq!(p2p_create_group_count(&medium), 4);
    }

    #[test]
    fn test_add_mac_addr_truncated_attrs_returns_client_error() {
        let mut medium = new_error_stats_medium();
        medium.add(ACTIVE_GROUP_CLIENT_ID);

        let err = medium.add_mac_addr(ACTIVE_GROUP_CLIENT_ID, &[0xFF]).unwrap_err();

        assert!(matches!(err, WifiError::Client(_)));
    }

    #[test]
    fn test_add_mac_addr_missing_transmitter_returns_client_error() {
        use netsim_packets::HwsimAttrSet;

        let mut medium = new_error_stats_medium();
        medium.add(ACTIVE_GROUP_CLIENT_ID);
        let mut builder = HwsimAttrSet::builder();
        builder.receiver(&ACTIVE_GO_MAC);
        let attrs = builder.build().unwrap().attributes;

        let err = medium.add_mac_addr(ACTIVE_GROUP_CLIENT_ID, &attrs).unwrap_err();

        assert!(matches!(err, WifiError::Client(_)));
    }

    fn mac_addr_attrs(transmitter: [u8; 6], receiver: [u8; 6]) -> Vec<u8> {
        use netsim_packets::HwsimAttrSet;

        let mut builder = HwsimAttrSet::builder();
        builder.transmitter(&transmitter).receiver(&receiver);
        builder.build().unwrap().attributes
    }

    #[test]
    fn test_del_mac_addr_missing_client_returns_internal_error() {
        let mut medium = new_error_stats_medium();
        let attrs = mac_addr_attrs(STATION_MAC, ACTIVE_GO_MAC);

        let err = medium.del_mac_addr(MISSING_UPSERT_CLIENT_ID, &attrs).unwrap_err();

        assert!(matches!(err, WifiError::Internal(_)));
    }

    #[test]
    fn test_del_mac_addr_prunes_owned_station_and_active_p2p_group() {
        let mut medium = new_error_stats_medium();
        let active_beacon = p2p_go_beacon_hwsim_frame(ACTIVE_GO_MAC);
        let attrs = mac_addr_attrs(ACTIVE_GO_MAC, ACTIVE_GO_MAC);
        medium.add(ACTIVE_GROUP_CLIENT_ID);
        medium.add_mac_addr(ACTIVE_GROUP_CLIENT_ID, &attrs).unwrap();
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);

        medium.del_mac_addr(ACTIVE_GROUP_CLIENT_ID, &attrs).unwrap();

        assert!(!medium.contains_station(&MacAddress::new(ACTIVE_GO_MAC)));
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        assert_eq!(p2p_create_group_count(&medium), 2);
    }

    #[test]
    fn test_del_mac_addr_from_other_client_preserves_peer_station_and_p2p_group() {
        let mut medium = new_error_stats_medium();
        let active_beacon = p2p_go_beacon_hwsim_frame(ACTIVE_GO_MAC);
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        medium.add(PEER_GROUP_CLIENT_ID);
        let attrs = mac_addr_attrs(UNKNOWN_STATION_MAC, ACTIVE_GO_MAC);

        medium.del_mac_addr(PEER_GROUP_CLIENT_ID, &attrs).unwrap();

        assert!(medium.contains_station(&MacAddress::new(ACTIVE_GO_MAC)));
        medium.parse_action_frame(&active_beacon.ieee80211);
        assert_eq!(p2p_create_group_count(&medium), 1);
    }

    fn trigger_canceled_scan_eviction<K: KeyStore>(
        medium: &mut Medium<K>,
        client_id: u32,
        scan_hwsim_bytes: [u8; 6],
        scan_count: u8,
        mut on_first_scan: impl FnMut(&mut Medium<K>, MacAddress, MacAddress),
    ) -> (MacAddress, MacAddress) {
        use super::super::types::TxActivity::{HostedAp, ScanProbe};

        let station_mac = MacAddress::new(STATION_MAC);
        let scan_hwsim = MacAddress::new(scan_hwsim_bytes);
        medium.add_mac_addr(client_id, &mac_addr_attrs(STATION_MAC, STATION_MAC)).unwrap();
        medium.stations.insert(station_mac, Station::new(client_id, station_mac, station_mac));
        medium.clients.get_mut(&client_id).unwrap().record_tx(
            station_mac,
            HostedAp,
            2437,
            Duration::from_secs(1),
        );

        let first_scan = MacAddress::new([0x02, 0xAA, 0x00, 0x00, 0x00, 0x01]);
        for i in 1..=scan_count {
            let scan_bytes = [0x02, 0xAA, 0x00, 0x00, 0x00, i];
            let scan_mac = MacAddress::new(scan_bytes);
            medium.add_mac_addr(client_id, &mac_addr_attrs(scan_hwsim_bytes, scan_bytes)).unwrap();
            medium.stations.insert(scan_mac, Station::new(client_id, scan_mac, scan_hwsim));
            if i == 1 {
                on_first_scan(medium, station_mac, first_scan);
            }
            medium.clients.get_mut(&client_id).unwrap().record_tx(
                scan_mac,
                ScanProbe,
                2412,
                Duration::from_millis(1_000 + u64::from(i)),
            );
        }
        (station_mac, first_scan)
    }

    #[test]
    fn test_canceled_scan_add_mac_addr_eviction_prunes_stale_scan_station() {
        const CANCELED_SCAN_COUNT: u8 = 17;
        let mut medium = new_error_stats_medium();
        medium.add(ACTIVE_GROUP_CLIENT_ID);
        let (station_mac, first_scan) = trigger_canceled_scan_eviction(
            &mut medium,
            ACTIVE_GROUP_CLIENT_ID,
            STATION_MAC,
            CANCELED_SCAN_COUNT,
            |_, _, _| {},
        );

        assert!(medium.contains_station(&station_mac));
        assert!(!medium.contains_station(&first_scan));
        assert!(medium.resolve_station_target(first_scan).is_err());
    }

    fn add_mac(m: &mut Medium<TestKeyStore>, tx: [u8; 6], rx: [u8; 6]) {
        m.add_mac_addr(1, &mac_addr_attrs(tx, rx)).unwrap();
    }

    fn del_mac(m: &mut Medium<TestKeyStore>, tx: [u8; 6], rx: [u8; 6]) {
        m.del_mac_addr(1, &mac_addr_attrs(tx, rx)).unwrap();
    }

    fn add_vif_tx(m: &mut Medium<TestKeyStore>, tx: [u8; 6], rx: [u8; 6]) {
        add_mac(m, tx, rx);
        m.resolve_tx_packet_for_testing(
            1,
            &tx_hwsim_bytes(rx, MacAddress::new(tx)),
            Duration::ZERO,
        )
        .unwrap();
    }

    fn assert_vif_live(m: &Medium<TestKeyStore>, vif: [u8; 6]) {
        assert!(m.contains_station(&MacAddress::new(vif)));
        assert!(m.clients[&1].is_reachable_on_freq(Some(2437), Duration::ZERO));
    }

    fn medium_with_clients(ids: &[u32]) -> Medium<TestKeyStore> {
        let mut m = new_error_stats_medium();
        for &id in ids {
            m.add(id);
        }
        m
    }

    #[test]
    fn test_list_stations_deduplicates_multi_vif_guest_radio() {
        let mut m = medium_with_clients(&[1]);
        let p = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x00]);
        let sec = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x01, 0x01]);
        m.insert_guest_station(1, p, p);
        m.insert_guest_station(1, sec, p);
        let st = m.list_stations();
        assert_eq!((st.len(), st[0].addr, st[0].hwsim_addr), (1, p, p));
    }

    fn medium_with_hosted_ap() -> Medium<TestKeyStore> {
        let mut medium = new_error_stats_medium();
        medium.add(1);
        medium.key_store.add_ap_station(crate::ApStationInfo {
            id: 0,
            bssid: MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x00, 0x01]),
            position: Position { x: 1.0, y: 2.0, z: 3.0 },
            freq_mhz: 5180,
        });
        medium
    }

    #[test]
    fn test_hosted_ap_excluded_from_guest_lookups() {
        let mut m = medium_with_hosted_ap();
        let ap = MacAddress::new([0x42, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let st = m.list_stations();
        assert_eq!((st.len(), st[0].addr, st[0].is_ap), (1, ap, true));
        assert!(!m.contains_station(&ap) && m.get_station_chip_id(&ap).is_none());
    }

    #[test]
    fn test_hosted_ap_survives_client_reset() {
        let mut m = medium_with_hosted_ap();
        let _ = m.list_stations();
        m.reset(1);
        let st = m.list_stations();
        assert_eq!((st.len(), st[0].is_ap), (1, true));
    }

    #[test]
    fn test_guest_with_ap_perm_mac_coexists_with_hosted_ap_zero() {
        let mut m = medium_with_hosted_ap();
        let raw = [0x42, 0x00, 0x00, 0x00, 0x00, 0x00];
        let addr = MacAddress::new(raw);
        let _ = m.list_stations();
        add_mac(&mut m, raw, raw);
        assert_eq!(m.get_station_chip_id(&addr), None);
        let st = m.list_stations();
        assert_eq!(st.len(), 2);
        assert!(st.iter().any(|s| s.addr == addr && !s.is_ap));
        assert!(st.iter().any(|s| s.addr == addr && s.is_ap));
    }

    use netsim_packets::{FrameDirection, Ieee80211};

    fn tx_hwsim_bytes(src: [u8; 6], hwsim: MacAddress) -> bytes::Bytes {
        let ieee = from_ap_or_to_ap(FrameDirection::ToAp, BSSID_MAC, src);
        let bssid = MacAddress::new(BSSID_MAC);
        let msg = utils::create_hwsim_msg_from_frame(&ieee, &bssid, 2437, Some(&hwsim)).unwrap();
        bytes::Bytes::from(msg.encode_to_vec().unwrap())
    }

    fn from_ap_or_to_ap(dir: FrameDirection, dst: [u8; 6], src: [u8; 6]) -> Ieee80211 {
        let eth = [&dst[..], &src[..], &[0x08, 0x00]].concat();
        Ieee80211::from_ieee8023(&eth, MacAddress::new(BSSID_MAC), dir, 1).unwrap()
    }

    #[test]
    fn test_shared_hwsim_addr_eager_registration_and_tx_attribution_isolated_per_client() {
        let mut m = medium_with_clients(&[1, 2]);
        let raw = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
        let addr = MacAddress::new(raw);
        m.add_mac_addr(1, &mac_addr_attrs(raw, [0x02, 0, 0, 0, 0, 1])).unwrap();
        m.add_mac_addr(2, &mac_addr_attrs(raw, [0x02, 0, 0, 0, 0, 2])).unwrap();
        assert_eq!(m.list_stations().iter().filter(|s| s.addr == addr).count(), 2);
        m.resolve_tx_packet_for_testing(2, &tx_hwsim_bytes(raw, addr), Duration::ZERO).unwrap();
        assert_eq!((m.get_station_chip_id(&addr), m.list_stations().len()), (Some(2), 2));
    }

    #[test]
    fn test_eager_placeholder_does_not_receive_zero_freq_infra_frames() {
        let mut m = medium_with_clients(&[1]);
        add_mac(&mut m, [0x02, 0x15, 0xb2, 0, 4, 0], [0x02, 0x15, 0xb2, 0, 4, 1]);
        assert_eq!(route_freqs(&mut m, BROADCAST_MAC), []);
    }

    #[test]
    fn test_del_mac_addr_prunes_active_p2p_groups_and_restores_eager_radio() {
        let (mut m, cid) = (medium_with_clients(&[ACTIVE_GROUP_CLIENT_ID]), ACTIVE_GROUP_CLIENT_ID);
        let (perm, go) = ([0x02, 0x15, 0xb2, 0, 2, 0], ACTIVE_GO_MAC);
        let (perm_addr, go_addr, attrs) =
            (MacAddress::new(perm), MacAddress::new(go), mac_addr_attrs(perm, go));
        m.add_mac_addr(cid, &attrs).unwrap();
        let beacon = p2p_go_beacon_hwsim_frame(go);
        m.insert_guest_station(cid, go_addr, perm_addr);
        m.parse_action_frame(&beacon.ieee80211);
        assert_eq!(p2p_create_group_count(&m), 1);
        m.del_mac_addr(cid, &attrs).unwrap();
        assert!(!m.contains_station(&go_addr) && !m.contains_station(&perm_addr));
        assert!(m.list_stations().iter().any(|s| s.client_id == cid && s.addr == perm_addr));
        m.parse_action_frame(&beacon.ieee80211);
        assert_eq!(p2p_create_group_count(&m), 2);
    }

    fn setup_randomized_medium() -> (Medium<TestKeyStore>, [u8; 6], MacAddress, MacAddress) {
        let (mut m, perm, rand) =
            (medium_with_clients(&[1]), [0x02, 0x15, 0xb2, 0, 5, 0], [0xda, 0xa1, 0x19, 0, 5, 1]);
        add_vif_tx(&mut m, perm, rand);
        (m, perm, MacAddress::new(perm), MacAddress::new(rand))
    }

    fn route_freqs(medium: &mut Medium<TestKeyStore>, dst: [u8; 6]) -> Vec<Option<u32>> {
        let frame = from_ap_or_to_ap(FrameDirection::FromAp, dst, BSSID_MAC);
        medium.route_infra_packet(frame, None, Duration::ZERO).unwrap();
        medium
            .drain_guest_packets()
            .map(|(_, b)| netsim_packets::HwsimMsg::decode_full(&b).unwrap().attributes)
            .map(|a| netsim_packets::HwsimAttrSet::parse(&a).unwrap().freq)
            .collect()
    }

    #[test]
    fn test_randomized_mac_tx_replaces_eager_placeholder_without_zero_freq_duplicate() {
        let (mut m, _, perm, rand) = setup_randomized_medium();
        assert!(!m.contains_station(&perm));
        let st = m.list_stations();
        assert_eq!((st.len(), st[0].addr, st[0].hwsim_addr, st[0].freq), (1, rand, perm, 2437));
        assert_eq!(route_freqs(&mut m, BROADCAST_MAC), [Some(2437)]);
    }

    #[test]
    fn test_randomized_mac_tx_routes_unicast_to_perm_mac_on_active_freq() {
        let (mut medium, perm, _, _) = setup_randomized_medium();
        assert_eq!(route_freqs(&mut medium, perm), [Some(2437)]);
    }

    #[test]
    fn test_non_random_scan_del_mac_addr_preserves_live_vif_station() {
        let mut m = medium_with_clients(&[1]);
        let (perm, vif) = ([0x02, 0x15, 0xb2, 0, 6, 0], [0xda, 0xa1, 0x19, 0, 6, 1]);
        add_vif_tx(&mut m, perm, vif);
        add_mac(&mut m, perm, vif);
        del_mac(&mut m, perm, vif);
        assert!(m.contains_station(&MacAddress::new(vif)));
        assert_eq!(route_freqs(&mut m, vif), [Some(2437)]);
        del_mac(&mut m, perm, vif);
        assert!(!m.contains_station(&MacAddress::new(vif)));
        assert!(m.list_stations().iter().any(|s| s.addr == MacAddress::new(perm)));
    }

    fn ap_info(id: u32, bssid: MacAddress, freq_mhz: u32) -> crate::ApStationInfo {
        crate::ApStationInfo { id, bssid, position: Position::default(), freq_mhz }
    }

    #[test]
    fn test_resolve_station_target_aliases_and_vif_inherit() {
        let mut medium = medium_with_clients(&[1]);
        let perm = [0x42, 0x15, 0xb2, 0x00, 0x01, 0x00];
        let (perm_addr, vif_addr) =
            (MacAddress::new(perm), MacAddress::new([0x02, 0x15, 0xb2, 0, 1, 1]));
        medium.add_mac_addr(1, &mac_addr_attrs(perm, vif_addr.bytes)).unwrap();
        medium.insert_guest_station(1, MacAddress::new([0xda, 0x15, 0xb2, 0, 1, 2]), perm_addr);
        for mac in [perm_addr, vif_addr, MacAddress::new([0x02, 0x15, 0xb2, 0, 1, 0])] {
            assert_eq!(
                medium.resolve_station_target(mac).ok(),
                Some(StationTarget::Guest(1, perm_addr))
            );
        }
        medium.set_tx_power(vif_addr, 22).unwrap();
        medium.insert_guest_station(1, vif_addr, perm_addr);
        assert_eq!(medium.stations[&vif_addr].tx_power_dbm, 22);

        let (bssid, ap_perm) =
            (MacAddress::new([0x02, 0x15, 0xb2, 0, 0, 9]), MacAddress::new([0x42, 0, 0, 0, 7, 0]));
        medium.key_store.add_ap_station(ap_info(7, bssid, 5180));
        medium.sync_ap_stations();
        for mac in [ap_perm, bssid, MacAddress::new([0x02, 0, 0, 0, 7, 0])] {
            assert_eq!(medium.resolve_station_target(mac).ok(), Some(StationTarget::Ap(ap_perm)));
        }
        assert!(matches!(
            medium.resolve_station_target(MacAddress::new([0x02; 6])),
            Err(WifiError::Client(_))
        ));
    }

    #[test]
    fn test_del_mac_addr_retires_perm_mac_station_before_vif_switch() {
        let mut m = medium_with_clients(&[1]);
        let (perm, rand) = ([0x02, 0x15, 0xb2, 0, 7, 0], [0xda, 0xa1, 0x19, 0, 7, 1]);
        add_vif_tx(&mut m, perm, perm);
        del_mac(&mut m, perm, perm);
        add_vif_tx(&mut m, perm, rand);
        assert!(!m.contains_station(&MacAddress::new(perm)));
        let st = m.list_stations();
        assert_eq!((st.len(), st[0].addr), (1, MacAddress::new(rand)));
        assert_eq!(route_freqs(&mut m, BROADCAST_MAC), [Some(2437)]);
    }

    #[test]
    fn test_list_stations_keeps_distinct_clients_sharing_hwsim_addr() {
        let mut medium = medium_with_clients(&[1, 2]);
        let hwsim = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let [s1, s2] = [[0x02, 0, 0, 0, 0, 0x11], [0x02, 0, 0, 0, 0, 0x12]].map(MacAddress::new);
        medium.insert_guest_station(1, s1, hwsim);
        medium.insert_guest_station(2, s2, hwsim);
        let st = medium.list_stations();
        assert_eq!(st.len(), 2);
        assert!(st.iter().any(|s| s.client_id == 1 && s.addr == s1));
        assert!(st.iter().any(|s| s.client_id == 2 && s.addr == s2));
    }

    #[test]
    fn test_post_reset_tx_relearned_station_survives_non_random_scan() {
        let mut m = medium_with_clients(&[1]);
        let (perm, vif) = ([0x02, 0x15, 0xb2, 0, 8, 0], [0xda, 0xa1, 0x19, 0, 8, 1]);
        let (vif_addr, attrs) = (MacAddress::new(vif), mac_addr_attrs(perm, vif));
        m.add_mac_addr(1, &attrs).unwrap();
        m.reset(1);
        m.resolve_tx_packet_for_testing(
            1,
            &tx_hwsim_bytes(vif, MacAddress::new(perm)),
            Duration::ZERO,
        )
        .unwrap();
        m.add_mac_addr(1, &attrs).unwrap();
        m.del_mac_addr(1, &attrs).unwrap();
        assert!(m.contains_station(&vif_addr));
        m.del_mac_addr(1, &attrs).unwrap();
        assert!(!m.contains_station(&vif_addr));
    }

    #[test]
    fn test_del_mac_addr_retires_radio_station_and_channel_across_radios() {
        let mut m = medium_with_clients(&[1]);
        let (p1, p2) = ([0x02, 0x15, 0xb2, 0, 9, 0], [0x02, 0x15, 0xb2, 0, 9, 1]);
        let vif = [0xda, 0xa1, 0x19, 0, 9, 2];
        add_vif_tx(&mut m, p1, vif);
        add_mac(&mut m, p2, vif);
        del_mac(&mut m, p1, vif);
        assert!(!m.contains_station(&MacAddress::new(vif)));
        assert!(!m.clients[&1].is_reachable_on_freq(Some(2437), Duration::ZERO));
    }

    #[test]
    fn test_add_mac_addr_varying_transmitters_caps_eager_stations() {
        let mut m = medium_with_clients(&[1]);
        let (tracked, rx) = ([0x02, 0x15, 0xb2, 0, 10, 0], [0xda, 0xa1, 0x19, 0, 10, 1]);
        add_mac(&mut m, tracked, rx);
        for i in 1u8..=20 {
            add_mac(&mut m, [0x02, 0x15, 0xb2, 0, 10, i], rx);
            del_mac(&mut m, [0x02, 0x15, 0xb2, 0, 10, i], rx);
        }
        assert_eq!(m.eager_stations.len(), MAX_TRACKED_MAC_REFS);
        assert!(m.eager_stations.contains_key(&(1, MacAddress::new(tracked))));
    }

    #[test]
    fn test_varying_transmitter_overflow_preserves_active_radio_and_caps_eager() {
        let mut m = medium_with_clients(&[1]);
        let (p0, rx) = ([0x02, 0x15, 0xb2, 0, 13, 0], [0xda, 0xa1, 0x19, 0, 13, 9]);
        add_vif_tx(&mut m, p0, rx);
        for i in 1u8..=20 {
            add_mac(&mut m, [0x02, 0x15, 0xb2, 0, 13, i], rx);
        }
        assert_vif_live(&m, rx);
        assert_eq!(m.eager_stations.len(), MAX_TRACKED_MAC_REFS - 1);
    }

    #[test]
    fn test_post_reset_peer_radio_add_del_preserves_live_station() {
        let mut m = medium_with_clients(&[1]);
        let (p1, p2) = ([0x02, 0x15, 0xb2, 0, 15, 0], [0x02, 0x15, 0xb2, 0, 15, 1]);
        let vif = [0xda, 0xa1, 0x19, 0, 15, 2];
        m.resolve_tx_packet_for_testing(
            1,
            &tx_hwsim_bytes(vif, MacAddress::new(p1)),
            Duration::ZERO,
        )
        .unwrap();
        add_mac(&mut m, p2, vif);
        del_mac(&mut m, p2, vif);
        assert_vif_live(&m, vif);
    }

    #[test]
    fn test_post_reset_unmatched_del_retires_vif_and_allows_clean_readd() {
        let mut m = medium_with_clients(&[1]);
        let (perm, vif) = ([0x02, 0x15, 0xb2, 0, 11, 0], [0xda, 0xa1, 0x19, 0, 11, 1]);
        let vif_addr = MacAddress::new(vif);
        add_mac(&mut m, perm, vif);
        m.reset(1);
        m.resolve_tx_packet_for_testing(
            1,
            &tx_hwsim_bytes(vif, MacAddress::new(perm)),
            Duration::ZERO,
        )
        .unwrap();
        m.parse_action_frame(&p2p_go_beacon_hwsim_frame(vif).ieee80211);
        assert!(m.active_p2p_groups.contains(&vif_addr));
        del_mac(&mut m, perm, vif);
        assert!(!m.contains_station(&vif_addr) && !m.active_p2p_groups.contains(&vif_addr));
        assert!(!m.clients[&1].is_reachable_on_freq(Some(2437), Duration::ZERO));
        add_vif_tx(&mut m, perm, vif);
        del_mac(&mut m, perm, vif);
        assert!(!m.contains_station(&vif_addr));
    }

    #[test]
    fn test_unmatched_del_preserves_station_when_peer_radio_tracks_rx() {
        let mut m = medium_with_clients(&[1]);
        let (p1, p2) = ([0x02, 0x15, 0xb2, 0, 14, 0], [0x02, 0x15, 0xb2, 0, 14, 1]);
        let vif = [0xda, 0xa1, 0x19, 0, 14, 2];
        m.resolve_tx_packet_for_testing(
            1,
            &tx_hwsim_bytes(vif, MacAddress::new(p1)),
            Duration::ZERO,
        )
        .unwrap();
        add_mac(&mut m, p2, vif);
        del_mac(&mut m, p1, vif);
        assert_vif_live(&m, vif);
    }

    #[test]
    fn test_unmatched_peer_radio_del_mac_addr_preserves_other_radio_station() {
        let mut m = medium_with_clients(&[1]);
        let (p1, p2) = ([0x02, 0x15, 0xb2, 0, 12, 0], [0x02, 0x15, 0xb2, 0, 12, 1]);
        let vif = [0xda, 0xa1, 0x19, 0, 12, 2];
        add_vif_tx(&mut m, p1, vif);
        del_mac(&mut m, p2, vif);
        assert!(m.contains_station(&MacAddress::new(vif)));
    }

    #[test]
    fn test_set_position_rejects_non_finite_and_chip_position_seeds_eager() {
        let mut medium = medium_with_clients(&[1, 2]);
        let valid = Position { x: 3.0, y: 4.0, z: 0.0 };
        let nan = Position { x: f32::NAN, y: 0.0, z: 0.0 };
        medium.set_chip_position(1, valid);
        medium.set_chip_position(1, nan);
        let (p1, p2) = ([0x02, 0x15, 0xb2, 0, 1, 0], MacAddress::new([0x02, 0x15, 0xb2, 0, 2, 0]));
        medium.add_mac_addr(1, &mac_addr_attrs(p1, p1)).unwrap();
        medium.insert_guest_station(2, p2, p2);
        assert_eq!(medium.list_stations()[0].position, valid);
        assert!(matches!(medium.set_position(p2, nan), Err(WifiError::Client(_))));
        medium.set_snr(MacAddress::new(p1), p2, 42).unwrap();
        medium.set_chip_position(1, valid);
        let (tx, rx) = (&medium.eager_stations[&(1, MacAddress::new(p1))], &medium.stations[&p2]);
        assert_eq!(medium.compute_signal_dbm(tx, rx, 5180), -49);
    }

    #[test]
    fn test_ap_patch_and_recreate_sync_state_and_snr() {
        let mut medium = medium_with_clients(&[1]);
        let guest = MacAddress::new([0x02, 0x15, 0xb2, 0, 1, 0]);
        let (ap_bssid, ap_perm) =
            (MacAddress::new([0x02, 0x15, 0xb2, 0, 0, 1]), MacAddress::new([0x42, 0, 0, 0, 1, 0]));
        medium.insert_guest_station(1, guest, guest);
        medium.key_store.add_ap_station(ap_info(1, ap_bssid, 2437));
        medium.set_position(ap_perm, Position { x: 5.0, y: 0.0, z: 0.0 }).unwrap();
        medium.set_tx_power(ap_perm, 22).unwrap();
        medium.set_snr(ap_perm, guest, 42).unwrap();

        medium.key_store.remove_ap_station(1);
        medium.sync_ap_stations();
        medium.key_store.add_ap_station(ap_info(1, ap_bssid, 5180));
        medium.sync_ap_stations();
        assert_eq!(medium.ap_stations[&ap_perm].tx_power_dbm, 10);
        let (tx, rx) = (&medium.ap_stations[&ap_perm], &medium.stations[&guest]);
        assert_eq!(medium.compute_signal_dbm(tx, rx, 5180), -37);
    }

    #[test]
    fn test_sync_ap_stations_preserves_set_position_until_keystore_moves() {
        let mut medium = medium_with_hosted_ap();
        medium.add(1);
        let guest = MacAddress::new([0x02, 0x15, 0xb2, 0, 1, 0]);
        let (ap_bssid, ap_perm) =
            (MacAddress::new([0x02, 0x15, 0xb2, 0, 0, 1]), MacAddress::new([0x42, 0, 0, 0, 0, 0]));
        medium.insert_guest_station(1, guest, guest);
        medium.sync_ap_stations();
        let override_pos = Position { x: 5.0, y: 0.0, z: 0.0 };
        medium.set_position(ap_perm, override_pos).unwrap();
        medium.set_snr(ap_perm, guest, 42).unwrap();

        medium.key_store.add_ap_station(crate::ApStationInfo {
            position: Position { x: 1.0, y: 2.0, z: 3.0 },
            ..ap_info(0, ap_bssid, 5220)
        });
        medium.sync_ap_stations();
        assert_eq!(medium.ap_stations[&ap_perm].position, override_pos);
        assert_eq!(medium.snr_overrides.len(), 1);

        let moved_pos = Position { x: 10.0, y: 0.0, z: 0.0 };
        medium.key_store.add_ap_station(crate::ApStationInfo {
            position: moved_pos,
            ..ap_info(0, ap_bssid, 5220)
        });
        medium.sync_ap_stations();
        assert_eq!(medium.ap_stations[&ap_perm].position, moved_pos);
        assert!(medium.snr_overrides.is_empty());
    }

    fn two_guest_medium(
        c1: ([u8; 6], [u8; 6]),
        c2: ([u8; 6], [u8; 6]),
    ) -> (Medium<TestKeyStore>, MacAddress, MacAddress) {
        let mut medium = medium_with_clients(&[1, 2]);
        let (m1, m2) = (MacAddress::new(c1.1), MacAddress::new(c2.1));
        medium.insert_guest_station(1, m1, MacAddress::new(c1.0));
        medium.insert_guest_station(2, m2, MacAddress::new(c2.0));
        (medium, m1, m2)
    }

    #[test]
    fn test_reset_and_remove_clear_signal_overrides() {
        let (a, b) = ([0x02, 0x15, 0xb2, 0, 1, 0], [0x02, 0x15, 0xb2, 0, 2, 0]);
        let (mut medium, m1, m2) = two_guest_medium((a, a), (b, b));
        let sig = |m: &Medium<TestKeyStore>, x, y| {
            m.compute_signal_dbm(&m.stations[&x], &m.stations[&y], 5180)
        };
        medium.set_snr(m1, m2, 40).unwrap();
        medium.set_chip_links(1, [(2, -70)]);
        medium.set_chip_links(2, [(1, -75)]);
        medium.reset(1);
        medium.insert_guest_station(1, m1, m1);
        assert_eq!((sig(&medium, m1, m2), sig(&medium, m2, m1)), (-37, -75));

        medium.remove(1);
        medium.add(1);
        medium.insert_guest_station(1, m1, m1);
        assert_eq!(sig(&medium, m2, m1), -37);
    }

    #[test]
    fn test_shared_hwsim_addr_controls_and_snr_isolated_per_client() {
        let shared = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
        let (mut medium, sta1, sta2) = two_guest_medium(
            (shared, [0x02, 0, 0, 0, 0, 0x11]),
            (shared, [0x02, 0, 0, 0, 0, 0x12]),
        );
        medium.set_tx_power(sta1, 20).unwrap();
        medium.set_snr(sta1, sta2, 41).unwrap();
        assert_eq!(
            (medium.stations[&sta1].tx_power_dbm, medium.stations[&sta2].tx_power_dbm),
            (20, 10)
        );
        assert_eq!(
            medium.compute_signal_dbm(&medium.stations[&sta1], &medium.stations[&sta2], 5180),
            -50
        );
    }

    fn out_signal(out: &[(u32, bytes::Bytes)]) -> Option<u32> {
        let msg = netsim_packets::HwsimMsg::decode_full(&out[0].1).unwrap();
        netsim_packets::HwsimAttrSet::parse(&msg.attributes).unwrap().signal
    }

    #[test]
    fn test_route_infra_packet_non_from_ds_uses_addr2_station() {
        use netsim_packets::{FrameControl, FrameType, Ieee80211, MacHeader3Addr, SequenceControl};
        use zerocopy::IntoBytes;
        const FC_TYPE_SHIFT: u16 = 2;
        let (a, b) = ([0x02, 0, 0, 0, 1, 0], [0x02, 0, 0, 0, 2, 0]);
        let (mut medium, m1, m2) = two_guest_medium((a, a), (b, b));
        medium.key_store.add_ap_station(ap_info(1, MacAddress::new(BSSID_MAC), 5180));
        medium.set_chip_links(2, [(1, -63)]);
        let header = MacHeader3Addr::new(
            FrameControl::new((FrameType::Data as u16) << FC_TYPE_SHIFT),
            0,
            m1,
            m2,
            MacAddress::new(BSSID_MAC),
            SequenceControl::new(0),
        );
        let ibss = Ieee80211::decode(header.as_bytes()).unwrap();
        medium.route_infra_packet(ibss, None, Duration::ZERO).unwrap();
        let out: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(out_signal(&out), Some((-63_i32).cast_unsigned()));
    }

    #[test]
    fn test_route_infra_packet_from_ds_missing_ap_uses_default_fspl() {
        let (a, b) = ([0x02, 0, 0, 0, 1, 0], [0x02, 0, 0, 0, 2, 0]);
        let (mut medium, m1, m2) = two_guest_medium((a, a), (b, b));
        medium.set_chip_links(2, [(1, -63)]);
        let from_ds = from_ap_or_to_ap(netsim_packets::FrameDirection::FromAp, m1.bytes, m2.bytes);
        medium.route_infra_packet(from_ds, None, Duration::ZERO).unwrap();
        let out: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(out_signal(&out), Some((-30_i32).cast_unsigned()));
    }

    #[test]
    fn test_route_infra_packet_missing_ap_uses_ap_freq_for_fspl() {
        let (a, b) = ([0x02, 0, 0, 0, 1, 0], [0x02, 0, 0, 0, 2, 0]);
        let (mut medium, m1, m2) = two_guest_medium((a, a), (b, b));
        medium.key_store.add_bssid_with_freq(MacAddress::new(BSSID_MAC), 5180);
        let from_ds = from_ap_or_to_ap(netsim_packets::FrameDirection::FromAp, m1.bytes, m2.bytes);
        medium.route_infra_packet(from_ds, None, Duration::ZERO).unwrap();
        let out: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(out_signal(&out), Some((-37_i32).cast_unsigned()));
    }

    #[test]
    fn test_route_infra_packet_overrides_ap_station_freq_with_ap_freq() {
        let (a, b) = ([0x02, 0, 0, 0, 1, 0], [0x02, 0, 0, 0, 2, 0]);
        let (mut medium, m1, m2) = two_guest_medium((a, a), (b, b));
        let bssid = MacAddress::new(BSSID_MAC);
        medium.key_store.add_ap_station(ap_info(1, bssid, 2412));
        medium.key_store.add_bssid_with_freq(bssid, 5180);
        let from_ds = from_ap_or_to_ap(netsim_packets::FrameDirection::FromAp, m1.bytes, m2.bytes);
        medium.route_infra_packet(from_ds, None, Duration::ZERO).unwrap();
        let out: Vec<_> = medium.drain_guest_packets().collect();
        assert_eq!(out_signal(&out), Some((-37_i32).cast_unsigned()));
    }

    #[test]
    fn test_transmit_tx_radio_isolates_shared_hwsim_and_uses_addr2_for_from_ds() {
        use netsim_packets::{FrameDirection, Ieee80211};
        let shared = [0x02, 0, 0, 0, 0, 0];
        let (mut m, s1, s2) = two_guest_medium((shared, shared), (shared, [0x02, 0, 0, 0, 0, 2]));
        let dst = [0x02, 0, 0, 0, 0, 3];
        m.add(3);
        m.insert_guest_station(3, MacAddress::new(dst), MacAddress::new(dst));
        m.set_chip_links(2, [(3, -66)]);
        m.set_chip_links(1, [(3, -44)]);
        let frame = HwsimFrame::parse(
            &netsim_packets::HwsimMsg::decode_full(&tx_hwsim_bytes(
                s2.bytes,
                MacAddress::new(shared),
            ))
            .unwrap(),
        )
        .unwrap();
        let ibss = from_ap_or_to_ap(FrameDirection::ToAp, dst, s2.bytes);
        m.transmit(&frame, &ibss, Duration::ZERO).unwrap();
        let out: Vec<_> = m.drain_guest_packets().collect();
        assert_eq!(out_signal(&out), Some((-66_i32).cast_unsigned()));

        // FromDS=1, ToDS=0: Addr2=s2 (client 2), Addr3=s1 (client 1) -> must use Addr2 (client 2: -66).
        let eth_from_ds = [&dst[..], &s1.bytes[..], &[0x08, 0x00]].concat();
        let from_ds =
            Ieee80211::from_ieee8023(&eth_from_ds, s2, FrameDirection::FromAp, 1).unwrap();
        let mut from_ds_frame = frame;
        from_ds_frame.transmitter = None;
        m.transmit(&from_ds_frame, &from_ds, Duration::ZERO).unwrap();
        let out: Vec<_> = m.drain_guest_packets().collect();
        assert_eq!(out_signal(&out), Some((-66_i32).cast_unsigned()));
    }

    #[test]
    fn test_set_position_updates_all_radios_on_chip() {
        let mut m = medium_with_clients(&[1]);
        let (r1, r2) =
            (MacAddress::new([0x02, 0, 0, 0, 1, 1]), MacAddress::new([0x02, 0, 0, 0, 1, 2]));
        m.insert_guest_station(1, r1, r1);
        m.insert_guest_station(1, r2, r2);
        let pos = Position { x: 6.0, y: 8.0, z: 0.0 };
        assert_eq!(m.set_position(r1, pos).unwrap(), Some(1));
        assert_eq!((m.stations[&r1].position, m.stations[&r2].position), (pos, pos));
    }

    #[test]
    fn test_ap_reflected_frame_uses_hosted_ap_signal() {
        use netsim_packets::{FrameDirection, Ieee80211};
        let mut m = medium_with_hosted_ap();
        let ap_bssid = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x00, 0x01]);
        let ap_perm = MacAddress::new([0x42, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let (s1, s2) =
            (MacAddress::new([0x02, 0, 0, 0, 1, 0]), MacAddress::new([0x02, 0, 0, 0, 2, 0]));
        m.add(1);
        m.add(2);
        m.insert_guest_station(1, s1, s1);
        m.insert_guest_station(2, s2, s2);
        m.set_snr(ap_perm, s2, 71).unwrap();
        let eth = [&s2.bytes[..], &s1.bytes[..], &[0x08, 0x00]].concat();
        let ieee = Ieee80211::from_ieee8023(&eth, ap_bssid, FrameDirection::ToAp, 1).unwrap();
        let raw = utils::create_hwsim_msg_from_frame(&ieee, &s1, 5180, Some(&s1)).unwrap();
        let frame = HwsimFrame::parse(&raw).unwrap();
        m.transmit(&frame, &ieee, Duration::ZERO).unwrap();
        let out: Vec<_> = m.drain_guest_packets().collect();
        assert_eq!(out_signal(&out), Some((-20_i32).cast_unsigned()));
    }

    #[test]
    fn test_hosted_ap_resolution_not_shadowed_by_guest_station() {
        let mut m = medium_with_hosted_ap();
        m.add(1);
        let ap_bssid = MacAddress::new([0x02, 0x15, 0xb2, 0x00, 0x00, 0x01]);
        let ap_perm = MacAddress::new([0x42, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let guest_hwsim = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        m.insert_guest_station(1, ap_bssid, guest_hwsim);
        let pos = Position { x: 4.0, y: 5.0, z: 0.0 };
        assert_eq!(m.set_position(ap_bssid, pos).unwrap(), None);
        assert_eq!(m.ap_stations[&ap_perm].position, pos);
        assert_eq!(m.stations[&ap_bssid].position, Position::default());
    }

    #[test]
    fn test_find_ap_station_by_bssid_matches_lookup_ap_target_on_duplicate_bssid() {
        let mut m = new_error_stats_medium();
        let bssid = MacAddress::new([0x02, 0x15, 0xb2, 0, 0, 1]);
        for id in [5, 2, 7, 1, 9, 3, 8, 4] {
            m.key_store.add_ap_station(ap_info(id, bssid, 5180));
        }
        m.set_tx_power(bssid, 23).unwrap();
        let found = m.find_ap_station_by_bssid(&bssid).unwrap();
        assert_eq!(found.addr, ap_perm_mac(1));
        assert_eq!(found.tx_power_dbm, 23);
    }

    #[test]
    fn test_del_mac_addr_retires_vif_alias_target() {
        let mut m = medium_with_clients(&[1]);
        let (perm, vif) = ([0x02, 0x15, 0xb2, 0, 14, 0], [0xda, 0xa1, 0x19, 0, 14, 1]);
        let attrs = mac_addr_attrs(perm, vif);
        m.add_mac_addr(1, &attrs).unwrap();
        assert_eq!(
            m.resolve_station_target(MacAddress::new(vif)).unwrap(),
            StationTarget::Guest(1, MacAddress::new(perm))
        );
        m.del_mac_addr(1, &attrs).unwrap();
        assert!(m.resolve_station_target(MacAddress::new(vif)).is_err());
    }

    const HWSIM_MAC_1: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x33];
    const HWSIM_MAC_2: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x44];
    const PEER_STATION_MAC: [u8; 6] = [0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02];
    const CLIENT_ONE: u32 = 1;
    const CLIENT_TWO: u32 = 2;

    fn seed_station(
        medium: &mut Medium<TestKeyStore>,
        client_id: u32,
        sta_addr: MacAddress,
        hwsim_addr: MacAddress,
        bssid: MacAddress,
    ) {
        medium.key_store.set_station_bssid(sta_addr, bssid);
        medium.key_store.set_hwsim_alias(hwsim_addr, sta_addr);
        medium.add(client_id);
        medium.stations.insert(sta_addr, Station::new(client_id, sta_addr, hwsim_addr));
    }

    fn seeded_single_station_medium() -> (Medium<TestKeyStore>, MacAddress, MacAddress) {
        let mut medium = medium_with_clients(&[CLIENT_ONE]);
        let bssid = MacAddress::new(BSSID_MAC);
        let sta = MacAddress::new(STATION_MAC);
        let hwsim = MacAddress::new(HWSIM_MAC_1);
        medium.key_store.add_bssid(bssid);
        seed_station(&mut medium, CLIENT_ONE, sta, hwsim, bssid);
        (medium, sta, hwsim)
    }

    #[test]
    fn test_remove_clears_key_store_station_and_alias() {
        let (mut medium, sta, hwsim) = seeded_single_station_medium();

        medium.remove(CLIENT_ONE);

        assert_eq!(medium.key_store.get_station_bssid(&sta), None);
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), None);
    }

    #[test]
    fn test_reset_preserves_key_store_station_and_alias() {
        let (mut medium, sta, hwsim) = seeded_single_station_medium();

        medium.reset(CLIENT_ONE);

        assert_eq!(medium.key_store.get_station_bssid(&sta), Some(MacAddress::new(BSSID_MAC)));
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), Some(sta));
    }

    #[test]
    fn test_reset_then_remove_clears_detached_key_store_station_and_alias() {
        let (mut medium, sta, hwsim) = seeded_single_station_medium();
        let peer = MacAddress::new(PEER_STATION_MAC);
        let peer_hwsim = MacAddress::new(HWSIM_MAC_2);
        let bssid = MacAddress::new(BSSID_MAC);
        seed_station(&mut medium, CLIENT_TWO, peer, peer_hwsim, bssid);

        medium.reset(CLIENT_ONE);
        medium.reset(CLIENT_TWO);
        medium.remove(CLIENT_ONE);

        assert_eq!(medium.key_store.get_station_bssid(&sta), None);
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), None);
        assert_eq!(medium.key_store.get_station_bssid(&peer), Some(bssid));
        assert_eq!(medium.key_store.resolve_hwsim_alias(&peer_hwsim), Some(peer));
        assert!(medium.detached_stations.contains_key(&peer));
    }

    #[test]
    fn test_reset_then_del_mac_addr_clears_detached_key_store_station_and_alias() {
        let (mut medium, sta, hwsim) = seeded_single_station_medium();
        let attrs = mac_addr_attrs(HWSIM_MAC_1, STATION_MAC);

        medium.reset(CLIENT_ONE);
        medium.del_mac_addr(CLIENT_ONE, &attrs).unwrap();

        assert_eq!(medium.key_store.get_station_bssid(&sta), None);
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), None);
    }

    #[test]
    fn test_reset_then_scan_add_and_del_mac_addr_preserves_detached_station() {
        let (mut medium, sta, hwsim) = seeded_single_station_medium();
        let attrs = mac_addr_attrs(HWSIM_MAC_1, STATION_MAC);

        medium.reset(CLIENT_ONE);
        medium.add_mac_addr(CLIENT_ONE, &attrs).unwrap();
        medium.del_mac_addr(CLIENT_ONE, &attrs).unwrap();

        assert_eq!(medium.key_store.get_station_bssid(&sta), Some(MacAddress::new(BSSID_MAC)));
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), Some(sta));

        medium.del_mac_addr(CLIENT_ONE, &attrs).unwrap();

        assert_eq!(medium.key_store.get_station_bssid(&sta), None);
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), None);
    }

    #[test]
    fn test_reset_then_scan_after_external_key_clear_retires_detached_station() {
        let (mut medium, sta, _) = seeded_single_station_medium();
        let attrs = mac_addr_attrs(HWSIM_MAC_1, STATION_MAC);

        medium.reset(CLIENT_ONE);
        medium.key_store.remove_station(&sta);
        medium.add_mac_addr(CLIENT_ONE, &attrs).unwrap();
        medium.del_mac_addr(CLIENT_ONE, &attrs).unwrap();

        assert!(medium.detached_stations.is_empty());
    }

    #[test]
    fn test_reset_then_mismatched_hwsim_del_mac_addr_preserves_detached_station() {
        let (mut medium, sta, hwsim) = seeded_single_station_medium();
        let attrs = mac_addr_attrs(HWSIM_MAC_2, STATION_MAC);

        medium.reset(CLIENT_ONE);
        medium.del_mac_addr(CLIENT_ONE, &attrs).unwrap();

        assert_eq!(medium.key_store.get_station_bssid(&sta), Some(MacAddress::new(BSSID_MAC)));
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), Some(sta));
    }

    #[test]
    fn test_reset_then_peer_takeover_prevents_old_client_remove_clearing_key_store() {
        let (mut medium, sta, hwsim) = seeded_single_station_medium();
        medium.add(CLIENT_TWO);

        medium.reset(CLIENT_ONE);
        medium.insert_guest_station(CLIENT_TWO, sta, MacAddress::new(HWSIM_MAC_2));
        medium.remove(CLIENT_ONE);

        assert_eq!(medium.key_store.get_station_bssid(&sta), Some(MacAddress::new(BSSID_MAC)));
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), Some(sta));
    }

    #[test]
    fn test_repeated_resets_with_unassociated_macs_do_not_grow_detached_stations() {
        const RESET_COUNT: u8 = 20;
        let (mut medium, sta, hwsim) = seeded_single_station_medium();

        for i in 1..=RESET_COUNT {
            let scan_mac = MacAddress::new([0x02, 0xCC, 0x00, 0x00, 0x00, i]);
            medium.stations.insert(scan_mac, Station::new(CLIENT_ONE, scan_mac, scan_mac));
            medium.reset(CLIENT_ONE);
        }

        assert_eq!(medium.detached_stations.len(), 1);
        medium.remove(CLIENT_ONE);
        assert!(medium.detached_stations.is_empty());
        assert_eq!(medium.key_store.get_station_bssid(&sta), None);
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), None);
    }

    #[test]
    fn test_reset_prunes_detached_stations_cleared_from_key_store() {
        let (mut medium, sta, _) = seeded_single_station_medium();

        medium.reset(CLIENT_ONE);
        medium.key_store.remove_station(&sta);
        medium.reset(CLIENT_ONE);

        assert!(medium.detached_stations.is_empty());
    }

    #[test]
    fn test_del_mac_addr_clears_key_store_station_and_alias() {
        let mut medium = medium_with_clients(&[CLIENT_ONE]);
        let bssid = MacAddress::new(BSSID_MAC);
        let sta = MacAddress::new(STATION_MAC);
        let hwsim = MacAddress::new(HWSIM_MAC_1);
        let attrs = mac_addr_attrs(HWSIM_MAC_1, STATION_MAC);
        medium.key_store.add_bssid(bssid);
        medium.add_mac_addr(CLIENT_ONE, &attrs).unwrap();
        seed_station(&mut medium, CLIENT_ONE, sta, hwsim, bssid);

        medium.del_mac_addr(CLIENT_ONE, &attrs).unwrap();

        assert_eq!(medium.key_store.get_station_bssid(&sta), None);
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), None);
    }

    #[test]
    fn test_remove_preserves_surviving_peer_shared_hwsim_alias() {
        let mut medium = new_error_stats_medium();
        let bssid = MacAddress::new(BSSID_MAC);
        let sta = MacAddress::new(STATION_MAC);
        let peer = MacAddress::new(PEER_STATION_MAC);
        let hwsim = MacAddress::new(HWSIM_MAC_2);
        medium.key_store.add_bssid(bssid);
        seed_station(&mut medium, CLIENT_ONE, sta, hwsim, bssid);
        seed_station(&mut medium, CLIENT_TWO, peer, hwsim, bssid);

        medium.remove(CLIENT_ONE);

        assert_eq!(medium.key_store.get_station_bssid(&sta), None);
        assert_eq!(medium.key_store.resolve_hwsim_alias(&hwsim), Some(peer));
        assert_eq!(medium.key_store.get_station_bssid(&hwsim), Some(bssid));
    }

    #[test]
    fn test_add_mac_addr_eviction_clears_key_store_station_and_alias() {
        let mut medium = medium_with_clients(&[CLIENT_ONE]);
        let bssid = MacAddress::new(BSSID_MAC);
        let scan_hwsim = MacAddress::new(HWSIM_MAC_1);
        medium.key_store.add_bssid(bssid);
        let last_scan = u8::try_from(MAX_TRACKED_MAC_REFS).unwrap();
        let (station_mac, first_scan) = trigger_canceled_scan_eviction(
            &mut medium,
            CLIENT_ONE,
            HWSIM_MAC_1,
            last_scan,
            |m, sta, scan| {
                m.key_store.set_station_bssid(sta, bssid);
                m.key_store.set_station_bssid(scan, bssid);
                m.key_store.set_hwsim_alias(scan_hwsim, scan);
            },
        );

        assert_eq!(medium.key_store.get_station_bssid(&first_scan), None);
        assert_eq!(medium.key_store.resolve_hwsim_alias(&scan_hwsim), None);
        assert_eq!(medium.key_store.get_station_bssid(&station_mac), Some(bssid));
    }
}
