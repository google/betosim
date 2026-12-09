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
    collections::{HashMap, HashSet},
    sync::Arc,
};

use ap_actor::SharedKeyStore;
use netsim_model::ChipId;
use netsim_packets::{HwsimCmd, HwsimFrame, MacAddress};
use tracing::{info, warn};

use crate::{
    DebugArgs,
    error::WifiError,
    medium::types::{Client, Station, WifiResult},
    stats::{Clock, WifiStats},
};

pub struct Medium {
    pub stations: HashMap<MacAddress, Station>,
    pub clients: HashMap<u32, Client>,
    /// If true, the Medium reflects `ToDS` frames as `FromDS` frames when
    /// deliverying to other stations. This allows peer-to-peer
    /// communication via the AP without passing through a full AP stack.
    pub(crate) simulate_ap_reflection: bool,
    pub(crate) key_store: Arc<SharedKeyStore>,
    pub wifi_stats: WifiStats,
    pub(super) clock: Arc<dyn Clock>,
    pub(crate) debug: Arc<DebugArgs>,
    pub(crate) seq: std::sync::atomic::AtomicU16,
    pub(crate) active_p2p_groups: HashSet<MacAddress>,
}

impl std::fmt::Debug for Medium {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Medium")
            .field("stations", &self.stations)
            .field("clients", &self.clients)
            .field("simulate_ap_reflection", &self.simulate_ap_reflection)
            .field("key_store", &self.key_store)
            .field("wifi_stats", &self.wifi_stats)
            .field("clock", &self.clock)
            .field("debug", &self.debug)
            .field("seq", &self.seq)
            .field("active_p2p_groups", &self.active_p2p_groups)
            .finish()
    }
}

impl Medium {
    // Data Flow Documentation:
    // ...
    pub fn new(
        key_store: Arc<SharedKeyStore>,
        wifi_stats: WifiStats,
        clock: Arc<dyn Clock>,
        debug: Arc<DebugArgs>,
    ) -> Medium {
        Self {
            stations: HashMap::new(),
            clients: HashMap::new(),
            simulate_ap_reflection: true,
            key_store,
            wifi_stats,
            clock,
            debug,
            seq: std::sync::atomic::AtomicU16::new(100),
            active_p2p_groups: HashSet::new(),
        }
    }

    pub fn add(&mut self, client_id: u32) {
        let _ = self.clients.entry(client_id).or_insert_with(|| {
            info!("Insert client {client_id}");
            Client::new()
        });
    }

    fn prune_client_stations(&mut self, client_id: u32) {
        self.stations.retain(|_, s| {
            if s.client_id == client_id {
                self.active_p2p_groups.remove(&s.addr);
                false
            } else {
                true
            }
        });
    }

    pub fn remove(&mut self, client_id: u32) {
        self.prune_client_stations(client_id);
        self.clients.remove(&client_id);
    }

    pub fn reset(&mut self, client_id: u32) {
        self.prune_client_stations(client_id);
        if let Some(client) = self.clients.get_mut(&client_id) {
            *client = Client::new();
        }
    }

    pub fn add_mac_addr(&mut self, chip_id: ChipId, raw_attrs: &[u8]) -> WifiResult<()> {
        let (client, mac) = self.resolve_mac_addr_cmd(chip_id, HwsimCmd::AddMacAddr, raw_attrs)?;
        if let Some(evicted) = client.add_mac_addr(mac)
            && let std::collections::hash_map::Entry::Occupied(entry) = self.stations.entry(evicted)
            && entry.get().client_id == chip_id.0
        {
            entry.remove();
            self.active_p2p_groups.remove(&evicted);
        }
        Ok(())
    }

    pub fn del_mac_addr(&mut self, chip_id: ChipId, raw_attrs: &[u8]) -> WifiResult<()> {
        let (client, mac) = self.resolve_mac_addr_cmd(chip_id, HwsimCmd::DelMacAddr, raw_attrs)?;
        if client.del_mac_addr(mac)
            && let std::collections::hash_map::Entry::Occupied(entry) = self.stations.entry(mac)
            && entry.get().client_id == chip_id.0
        {
            entry.remove();
            self.active_p2p_groups.remove(&mac);
        }
        Ok(())
    }

    fn resolve_mac_addr_cmd(
        &mut self,
        chip_id: ChipId,
        cmd: HwsimCmd,
        raw_attrs: &[u8],
    ) -> WifiResult<(&mut Client, MacAddress)> {
        let mac = super::utils::parse_mac_addr_attrs(cmd, raw_attrs, chip_id)?;
        let client = self.clients.get_mut(&chip_id.0).ok_or_else(|| {
            WifiError::Internal(Box::from(format!("client {chip_id} is missing for {cmd:?}")))
        })?;
        Ok((client, mac))
    }

    pub fn contains_client(&self, client_id: u32) -> bool {
        self.clients.contains_key(&client_id)
    }

    pub fn contains_station(&self, addr: &MacAddress) -> bool {
        self.stations.contains_key(addr)
    }

    pub fn get_station_chip_id(&self, addr: &MacAddress) -> Option<u32> {
        self.stations.get(addr).map(|s| s.client_id)
    }

    pub(crate) fn get_station(&self, addr: &MacAddress) -> WifiResult<&Station> {
        self.stations.get(addr).ok_or_else(|| {
            WifiError::Internal(Box::from(format!("Station not found for address: {addr}")))
        })
    }

    pub(crate) fn get_station_mut(&mut self, addr: &MacAddress) -> WifiResult<&mut Station> {
        self.stations.get_mut(addr).ok_or_else(|| {
            WifiError::Internal(Box::from(format!("Station not found for address: {addr}")))
        })
    }

    pub(crate) fn upsert_station(&mut self, client_id: u32, frame: &HwsimFrame) -> WifiResult<()> {
        let src_addr = frame.ieee80211.get_source();
        let hwsim_addr = frame.transmitter.ok_or(WifiError::Internal(Box::from(format!(
            "Missing transmitter attribute in frame for client: {client_id}"
        ))))?;
        self.stations.entry(src_addr).or_insert_with(|| {
            info!(
                "Insert station with client id {client_id}, hwsimaddr: {hwsim_addr}, \
                Ieee80211 addr: {src_addr}"
            );
            Station::new(client_id, src_addr, hwsim_addr)
        });
        if !self.contains_client(client_id) {
            warn!(
                code = crate::err::Code::MediumClientMissing as u32,
                "Client {client_id} is missing"
            );
            self.add(client_id);
        }
        Ok(())
    }

    pub fn set_enabled(&mut self, client_id: u32, enabled: bool) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.enabled = enabled;
        }
    }

    pub(crate) fn enabled(&self, client_id: u32) -> WifiResult<bool> {
        self.clients
            .get(&client_id)
            .map(|c| c.enabled)
            .ok_or_else(|| WifiError::Internal(Box::from(format!("client {client_id} is missing"))))
    }

    pub(crate) fn is_client_reachable_on_freq(
        &self,
        client_id: ChipId,
        tx_freq: Option<u32>,
    ) -> bool {
        let now_ms = self.clock.now_millis();
        self.clients.get(&client_id.0).is_some_and(|c| c.is_reachable_on_freq(tx_freq, now_ms))
    }

    pub(crate) fn incr_tx(&mut self, client_id: u32) -> WifiResult<()> {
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

    pub(crate) fn incr_rx(&mut self, client_id: u32) -> WifiResult<()> {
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

    pub(crate) fn incr_p2p_tx(&mut self, client_id: u32) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.p2p_tx_count += 1;
        } else {
            warn!(
                code = crate::err::Code::MediumP2pTxClientMissing as u32,
                "client {client_id} is missing for incr_p2p_tx"
            );
        }
    }

    pub(crate) fn incr_p2p_rx(&mut self, client_id: u32) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.p2p_rx_count += 1;
        } else {
            warn!(
                code = crate::err::Code::MediumP2pRxClientMissing as u32,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_p2p_telemetry_counters() {
        use std::sync::Arc;

        use ap_actor::SharedKeyStore;

        use crate::{
            DebugArgs,
            stats::{SystemClock, WifiStats},
        };

        let key_store = Arc::new(SharedKeyStore::new());
        let clock = Arc::new(SystemClock);
        let wifi_stats = WifiStats::new(Arc::clone(&clock) as Arc<dyn Clock>);
        let debug = Arc::new(DebugArgs::default());

        let mut medium = Medium::new(key_store, wifi_stats, clock, debug);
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
        use std::sync::Arc;

        use bytes::Bytes;
        use netsim_packets::{FrameType, HwsimFrame, Ieee80211, Ieee80211ToAp, MacAddress};

        use crate::{
            DebugArgs,
            medium::{types::Station, utils::create_hwsim_msg_from_frame},
            stats::{SystemClock, WifiStats},
        };

        let key_store = Arc::new(ap_actor::SharedKeyStore::new());
        let clock = Arc::new(SystemClock);
        let wifi_stats = WifiStats::new(Arc::clone(&clock) as Arc<dyn Clock>);
        let debug = Arc::new(DebugArgs::default());

        let mut medium = Medium::new(key_store, wifi_stats, clock, debug);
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

        let mut out_queue: Vec<(u32, Bytes)> = Vec::new();
        let res = medium.transmit(&frame, &ieee80211, &mut out_queue);

        assert!(!res.unwrap());
        assert!(out_queue.is_empty());
    }

    #[test]
    fn test_parse_action_frame() {
        use std::sync::Arc;

        use netsim_packets::{
            FrameControl, Ieee80211, MacAddr, MacHeader3Addr, SequenceControl, category,
            public_action,
        };
        use zerocopy::IntoBytes;

        use crate::{
            DebugArgs,
            stats::{SystemClock, WifiStats},
        };

        let key_store = Arc::new(ap_actor::SharedKeyStore::new());
        let clock = Arc::new(SystemClock);
        let wifi_stats = WifiStats::new(Arc::clone(&clock) as Arc<dyn Clock>);
        let debug = Arc::new(DebugArgs::default());

        let mut medium = Medium::new(key_store, wifi_stats, clock, debug);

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

        let proto_stats = medium.wifi_stats.to_proto();
        let wifi_api_stats = proto_stats.wifi_api_stats.unwrap();
        let rtt_stats = wifi_api_stats.wifi_rtt_manager.unwrap();
        assert_eq!(rtt_stats.start_ranging, Some(1));
    }

    const MISSING_UPSERT_CLIENT_ID: u32 = 77;
    const MISSING_P2P_TX_CLIENT_ID: u32 = 88;
    const MISSING_P2P_RX_CLIENT_ID: u32 = 89;
    const STATION_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x11];
    const UNKNOWN_STATION_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x22];
    const BSSID_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

    fn new_error_stats_medium() -> Medium {
        use crate::stats::SystemClock;

        let key_store = Arc::new(SharedKeyStore::new());
        let clock = Arc::new(SystemClock);
        let wifi_stats = WifiStats::new(Arc::clone(&clock) as Arc<dyn Clock>);
        let debug = Arc::new(DebugArgs::default());
        Medium::new(key_store, wifi_stats, clock, debug)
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
        use crate::err::Code;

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
        use crate::err::Code;

        let mut medium = new_error_stats_medium();

        let snapshot = record_error_stats(|| medium.incr_p2p_tx(MISSING_P2P_TX_CLIENT_ID));

        assert_eq!(snapshot, vec![(Code::MediumP2pTxClientMissing as u32, 1)]);
    }

    #[test]
    fn test_incr_p2p_rx_for_missing_client_records_medium_p2p_rx_client_missing() {
        use crate::err::Code;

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

    fn p2p_create_group_count(medium: &Medium) -> Option<i32> {
        medium.wifi_stats.to_proto().wifi_api_stats.unwrap().wifi_p2p_manager.unwrap().create_group
    }

    fn register_p2p_go(medium: &mut Medium, client_id: u32, go_beacon: &HwsimFrame) {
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

        assert_eq!(p2p_create_group_count(&medium), Some(4));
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

        assert_eq!(p2p_create_group_count(&medium), Some(4));
    }

    #[test]
    fn test_add_mac_addr_truncated_attrs_returns_client_error() {
        let mut medium = new_error_stats_medium();
        medium.add(ACTIVE_GROUP_CLIENT_ID);

        let err = medium.add_mac_addr(ChipId(ACTIVE_GROUP_CLIENT_ID), &[0xFF]).unwrap_err();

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

        let err = medium.add_mac_addr(ChipId(ACTIVE_GROUP_CLIENT_ID), &attrs).unwrap_err();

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

        let err = medium.del_mac_addr(ChipId(MISSING_UPSERT_CLIENT_ID), &attrs).unwrap_err();

        assert!(matches!(err, WifiError::Internal(_)));
    }

    #[test]
    fn test_del_mac_addr_prunes_owned_station_and_active_p2p_group() {
        let mut medium = new_error_stats_medium();
        let active_beacon = p2p_go_beacon_hwsim_frame(ACTIVE_GO_MAC);
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        let attrs = mac_addr_attrs(STATION_MAC, ACTIVE_GO_MAC);
        medium.add_mac_addr(ChipId(ACTIVE_GROUP_CLIENT_ID), &attrs).unwrap();

        medium.del_mac_addr(ChipId(ACTIVE_GROUP_CLIENT_ID), &attrs).unwrap();

        assert!(!medium.contains_station(&MacAddress::new(ACTIVE_GO_MAC)));
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        assert_eq!(p2p_create_group_count(&medium), Some(2));
    }

    #[test]
    fn test_del_mac_addr_from_other_client_preserves_peer_station_and_p2p_group() {
        let mut medium = new_error_stats_medium();
        let active_beacon = p2p_go_beacon_hwsim_frame(ACTIVE_GO_MAC);
        register_p2p_go(&mut medium, ACTIVE_GROUP_CLIENT_ID, &active_beacon);
        medium.add(PEER_GROUP_CLIENT_ID);
        let attrs = mac_addr_attrs(UNKNOWN_STATION_MAC, ACTIVE_GO_MAC);

        medium.del_mac_addr(ChipId(PEER_GROUP_CLIENT_ID), &attrs).unwrap();

        assert!(medium.contains_station(&MacAddress::new(ACTIVE_GO_MAC)));
        medium.parse_action_frame(&active_beacon.ieee80211);
        assert_eq!(p2p_create_group_count(&medium), Some(1));
    }

    #[test]
    fn test_canceled_scan_add_mac_addr_eviction_prunes_stale_scan_station() {
        const CANCELED_SCAN_COUNT: u8 = 17;
        let mut medium = new_error_stats_medium();
        medium.add(ACTIVE_GROUP_CLIENT_ID);
        let station_mac = MacAddress::new(STATION_MAC);
        medium
            .add_mac_addr(ChipId(ACTIVE_GROUP_CLIENT_ID), &mac_addr_attrs(STATION_MAC, STATION_MAC))
            .unwrap();
        medium
            .stations
            .insert(station_mac, Station::new(ACTIVE_GROUP_CLIENT_ID, station_mac, station_mac));
        medium.clients.get_mut(&ACTIVE_GROUP_CLIENT_ID).unwrap().record_tx(
            station_mac,
            super::super::types::TxActivity::HostedAp,
            2437,
            1_000,
        );

        let first_scan = [0x02, 0xAA, 0x00, 0x00, 0x00, 0x01];
        for i in 1..=CANCELED_SCAN_COUNT {
            let scan_bytes = [0x02, 0xAA, 0x00, 0x00, 0x00, i];
            let scan_mac = MacAddress::new(scan_bytes);
            let attrs = mac_addr_attrs(STATION_MAC, scan_bytes);
            medium.add_mac_addr(ChipId(ACTIVE_GROUP_CLIENT_ID), &attrs).unwrap();
            medium
                .stations
                .insert(scan_mac, Station::new(ACTIVE_GROUP_CLIENT_ID, scan_mac, station_mac));
            medium.clients.get_mut(&ACTIVE_GROUP_CLIENT_ID).unwrap().record_tx(
                scan_mac,
                super::super::types::TxActivity::ScanProbe,
                2412,
                1_000 + u64::from(i),
            );
        }

        assert!(medium.contains_station(&station_mac));
        assert!(!medium.contains_station(&MacAddress::new(first_scan)));
    }
}
