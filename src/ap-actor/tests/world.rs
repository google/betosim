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

use std::{collections::HashSet, sync::Arc, time::Duration};

use actor_framework::ResourceActor;
use ap_actor::{
    ApActor, ApClient, ApConfig, ApDownlinkFrame, DownlinkPortAction, Position, SharedKeyStore,
    WifiMode,
};
use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
use netsim_packets::{
    ActionHeader, AssociationRequestFixedFields, AssociationResponseFixedFields, BeaconFixedFields,
    BeaconFrameHeader, EAPOL_TYPE_KEY, EAPOL_VERSION, FRAME_CONTROL_ACTION, FineTimingMeasurement,
    FrameControl, FtmRequest, Ieee80211, MacAddr, MacHeader3Addr, SequenceControl, category,
    decode_timestamp_48bit, management_subtype, public_action, tags, write_ie,
};
use rand::prelude::*;
use tokio::sync::mpsc;
use tracing::info;
use tracing_subscriber::{Layer, layer::SubscriberExt};
use zerocopy::{FromBytes, IntoBytes, Ref, U16};

const MGMT_AUTH_FC: u16 = 0x00B0;
const EAPOL_M1_DELAY: Duration = Duration::from_millis(150);
const DELAYED_FRAME_READY_WAIT: Duration = EAPOL_M1_DELAY.saturating_add(Duration::from_millis(10));

pub const DEFAULT_AP_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
const FC_MGMT_ASSOC_REQ: u16 = 0x0000;
const FC_MGMT_REASSOC_REQ: u16 = 0x0020;
const FC_MGMT_PROBE_REQ: u16 = 0x0040;
const FC_MGMT_DISASSOC: u16 = 0x00A0;
const FC_MGMT_DEAUTH: u16 = 0x00C0;
pub const FC_DATA_TO_DS: u16 = 0x0108;
const AUTH_ALG_OPEN_SYSTEM: u16 = 0;
pub const DEAUTH_REASON_STA_LEAVING: u16 = 3;
const DISASSOC_REASON_STA_LEAVING: u16 = 8;
const BARRIER_TIMEOUT_SECS: u64 = 2;
const ASSOC_REQ_CAPABILITIES: u16 = 0x0100;
const ASSOC_REQ_LISTEN_INTERVAL: u16 = 0x000A;
pub const ASSOC_STATUS_SUCCESS: u16 = 0;
const MGMT_HEADER_LEN: usize = 24;

pub fn generate_random_mac() -> [u8; 6] {
    let mut rng = rand::rng();
    [0x02, 0x00, 0x00, 0x00, rng.random(), rng.random()]
}

pub fn create_downlink_data_frame(sta_addr: MacAddr, bssid: MacAddr) -> Ieee80211 {
    use netsim_packets::{EthernetFrame, FrameDirection, ether_type};
    const MIN_ETHERNET_LEN: usize = 60;
    const DEFAULT_SEQ_NUM: u16 = 1;
    let mut eth = EthernetFrame::new(sta_addr, sta_addr, ether_type::IPV4).as_bytes().to_vec();
    eth.resize(MIN_ETHERNET_LEN, 0);
    Ieee80211::from_ieee8023(&eth, bssid, FrameDirection::FromAp, DEFAULT_SEQ_NUM).unwrap()
}

#[derive(Clone, Copy, Debug)]
pub struct TestApId(u32);

pub struct ApWorld {
    pub client: ApClient,
    pub tx_to_ap: Option<mpsc::UnboundedSender<bytes::Bytes>>,
    pub rx_from_ap: Option<mpsc::UnboundedReceiver<ApDownlinkFrame>>,
    pub ap_id: Option<u32>,
    pub ap_bssid: MacAddr,
    pub actor_handle: Option<tokio::task::JoinHandle<()>>,
    pub next_ap_id: u32,
    pub shared_keys: Arc<SharedKeyStore>,
    pub error_stats: Arc<ErrorStatsTable>,
}

impl ApWorld {
    pub async fn new() -> Self {
        Self::build(false)
    }

    pub async fn with_error_stats() -> Self {
        Self::build(true)
    }

    fn build(record_error_stats: bool) -> Self {
        netsim_testing::setup(None);
        let shared_keys = Arc::new(SharedKeyStore::new());
        let error_stats = Arc::new(ErrorStatsTable::new());
        let ap_actor_impl = ApActor::new(Arc::clone(&shared_keys));
        let (runner, client_base) = ResourceActor::new(32);
        let client = ApClient::new(client_base);

        let handle = if record_error_stats {
            let test_layer = tracing_subscriber::fmt::layer()
                .with_test_writer()
                .with_filter(tracing_subscriber::filter::LevelFilter::WARN);
            let subscriber = tracing_subscriber::registry()
                .with(test_layer)
                .with(ErrorStatsLayer::with_table(Arc::clone(&error_stats)));
            tokio::spawn(tracing::instrument::WithSubscriber::with_subscriber(
                runner.run(ap_actor_impl),
                subscriber,
            ))
        } else {
            tokio::spawn(runner.run(ap_actor_impl))
        };

        Self {
            client,
            tx_to_ap: None,
            rx_from_ap: None,
            ap_id: None,
            ap_bssid: MacAddr::new(DEFAULT_AP_MAC),
            actor_handle: Some(handle),
            next_ap_id: 1001,
            shared_keys,
            error_stats,
        }
    }

    pub fn base_config(ssid: &str, bssid: &str) -> ApConfig {
        ApConfig {
            ssid: ssid.to_string(),
            bssid: bssid.parse().expect("Invalid BSSID"),
            channel: 36,
            hw_mode: WifiMode::Ax,
            wpa_passphrase: None,
            beacon_interval: 100,
            country_code: None,
            dtim_period: 2,
            hidden_ssid: false,
            sae: false,
            wmm_enabled: true,
            enterprise_enabled: false,
            mac_acl_mode: 0,
            mac_acl_list: vec![],
            ftm_responder_enabled: true,
            position: Position::default(),
        }
    }

    async fn register_ap_channels(&mut self, id: u32, bssid: MacAddr) {
        self.register_ap_channels_with_interval(id, bssid, Duration::from_millis(100)).await;
    }

    async fn register_ap_channels_with_interval(
        &mut self,
        id: u32,
        bssid: MacAddr,
        beacon_interval: Duration,
    ) {
        self.ap_bssid = bssid;
        self.ap_id = Some(id);

        if self.tx_to_ap.is_none() {
            let (tx_to_ap, rx_for_ap) = mpsc::unbounded_channel::<bytes::Bytes>();
            let (tx_from_ap, rx_from_ap) = mpsc::unbounded_channel();

            let stream = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx_for_ap));
            self.client
                .register(stream, tx_from_ap, self.shared_keys.clone(), beacon_interval)
                .await
                .expect("Failed to register");
            self.tx_to_ap = Some(tx_to_ap);
            self.rx_from_ap = Some(rx_from_ap);
        }
    }

    pub async fn create_default_ap(&mut self, config: ApConfig) {
        const DEFAULT_AP_ID: u32 = 0;
        let bssid = config.bssid;
        self.client
            .create_ap(Some(DEFAULT_AP_ID), config)
            .await
            .expect("Failed to create default AP");
        self.register_ap_channels(DEFAULT_AP_ID, bssid).await;
    }

    pub async fn given_a_registered_ap_with_config(&mut self, config: ApConfig) {
        info!("Given a registered AP '{}'", config.ssid);
        let bssid = config.bssid;
        let id = self.given_extra_ap(config).await;
        self.register_ap_channels(id.0, bssid).await;
    }

    pub async fn given_a_registered_ap(&mut self, ssid: &str) {
        self.given_a_registered_ap_with_wpa(ssid, "").await;
    }

    pub async fn given_a_registered_ap_with_wpa(&mut self, ssid: &str, passphrase: &str) {
        self.given_a_registered_ap_with_wpa_and_interval(
            ssid,
            passphrase,
            Duration::from_millis(100),
        )
        .await;
    }

    pub async fn given_a_registered_ap_with_wpa_and_interval(
        &mut self,
        ssid: &str,
        passphrase: &str,
        beacon_interval: Duration,
    ) {
        info!("Given a registered AP '{}' with WPA", ssid);
        let wpa_passphrase =
            if passphrase.is_empty() { None } else { Some(passphrase.to_string()) };
        let config = ApConfig {
            channel: 6,
            hw_mode: WifiMode::G,
            wpa_passphrase,
            ..Self::base_config(ssid, "02:00:00:00:00:01")
        };
        let bssid = config.bssid;
        let id = self.given_extra_ap(config).await;
        self.register_ap_channels_with_interval(id.0, bssid, beacon_interval).await;
    }

    pub async fn then_station_receives_eapol_before(
        &mut self,
        sta_mac: MacAddr,
        deadline: tokio::time::Instant,
    ) {
        let rx = self.rx_from_ap.as_mut().expect("AP registered");
        loop {
            let downlink = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("expected EAPOL frame before deadline")
                .expect("downlink channel closed");
            if Ieee80211::decode(&downlink.frame).is_ok_and(|f| {
                f.is_data() && f.get_addr1() == sta_mac && f.is_eapol().unwrap_or(false)
            }) {
                break;
            }
        }
    }

    pub fn then_single_queued_deauth_has_freq(&mut self, expected_freq_mhz: u32) {
        let rx = self.rx_from_ap.as_mut().expect("AP registered");
        let mut deauths = Vec::new();
        while let Ok(downlink) = rx.try_recv() {
            if Ieee80211::decode(&downlink.frame)
                .is_ok_and(|f| f.is_mgmt() && f.stype() == management_subtype::DEAUTHENTICATION)
            {
                deauths.push(downlink);
            }
        }
        let [deauth] = deauths.try_into().expect("expected 1 queued deauth frame");
        assert_eq!(deauth.freq_mhz, Some(expected_freq_mhz));
    }

    pub async fn given_a_wifi6_ap(&mut self, ssid: &str) {
        info!("Given a WiFi 6 AP '{}'", ssid);
        let config = ApConfig {
            bssid: MacAddr::new(generate_random_mac()),
            ..Self::base_config(ssid, "02:00:00:00:00:01")
        };
        self.given_a_registered_ap_with_config(config).await;
    }

    pub async fn given_a_sae_ap(&mut self, ssid: &str, passphrase: &str) -> MacAddr {
        let config = ApConfig {
            wpa_passphrase: Some(passphrase.to_string()),
            sae: true,
            ..Self::base_config(ssid, "02:00:00:00:00:01")
        };
        let bssid = config.bssid;
        self.given_a_registered_ap_with_config(config).await;
        bssid
    }

    pub async fn given_an_enterprise_ap(&mut self, ssid: &str) {
        let config =
            ApConfig { enterprise_enabled: true, ..Self::base_config(ssid, "02:00:00:00:00:10") };
        self.given_a_registered_ap_with_config(config).await;
    }

    pub async fn given_an_ap_with_acl(&mut self, ssid: &str, mode: u8, list: Vec<MacAddr>) {
        let config = ApConfig {
            mac_acl_mode: mode,
            mac_acl_list: list,
            ..Self::base_config(ssid, "02:00:00:00:00:10")
        };
        self.given_a_registered_ap_with_config(config).await;
    }

    pub async fn given_a_registered_ftm_ap(&mut self, ftm_responder_enabled: bool) -> MacAddr {
        let config = ApConfig {
            channel: 6,
            hw_mode: WifiMode::G,
            ftm_responder_enabled,
            ..Self::base_config("ftm_test_ap", "02:00:00:00:00:01")
        };
        self.given_a_registered_ap_with_config(config).await;
        MacAddr::new(generate_random_mac())
    }

    fn header_to_bssid(&self, fc: u16, src_mac: MacAddr, bssid: MacAddr) -> MacHeader3Addr {
        MacHeader3Addr::new(
            FrameControl::new(fc),
            0,
            bssid,
            src_mac,
            bssid,
            SequenceControl::new(0),
        )
    }

    fn header_to_ap(&self, fc: u16, src_mac: MacAddr) -> MacHeader3Addr {
        self.header_to_bssid(fc, src_mac, self.ap_bssid)
    }
    pub async fn then_beacon_is_received(&mut self, ssid: &str) {
        info!("Then the World receives a Beacon for '{}'", ssid);
        let rx = self.rx_from_ap.as_mut().expect("AP not registered");
        // Drain until we find a beacon or timeout
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            else {
                continue;
            };
            let msg = msg.frame;

            // Parse Beacon Header
            let Ok((header, rest)) = Ref::<&[u8], BeaconFrameHeader>::from_prefix(&msg) else {
                continue;
            };

            // Check Frame Control (Mgmt=0, Beacon=8)
            if header.frame_control.frame_type() != 0 || header.frame_control.frame_subtype() != 8 {
                continue;
            }

            // Parse Fixed Fields (Timestamp, Interval, Caps)
            let Ok((_fixed, rest)) = Ref::<&[u8], BeaconFixedFields>::from_prefix(rest) else {
                continue;
            };

            // Parse SSID IE (Tag 0)
            if rest.len() < 2 || rest[0] != 0 {
                continue;
            }
            let len = rest[1] as usize;
            if rest.len() < 2 + len {
                continue;
            }

            let received_ssid = String::from_utf8_lossy(&rest[2..2 + len]);
            if received_ssid == ssid {
                return; // Found it
            }
        }
        panic!("Did not receive beacon for SSID: {ssid}");
    }

    pub async fn when_station_sends_assoc_req<M>(&mut self, src_mac: M)
    where
        M: TryInto<MacAddr>,
        M::Error: std::fmt::Debug,
    {
        self.when_station_sends_assoc_req_to_bssid(src_mac, self.ap_bssid).await;
    }

    fn send_assoc_req_frame(&mut self, fc: u16, src_mac: MacAddr, bssid: MacAddr, trailer: &[u8]) {
        let header = self.header_to_bssid(fc, src_mac, bssid);
        let fixed = AssociationRequestFixedFields {
            capabilities: U16::new(ASSOC_REQ_CAPABILITIES),
            listen_interval: U16::new(ASSOC_REQ_LISTEN_INTERVAL),
        };
        let frame = [header.as_bytes(), fixed.as_bytes(), trailer].concat();
        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::from(frame)).expect("Failed to send Assoc/Reassoc Req");
    }

    pub async fn when_station_sends_assoc_req_to_bssid<M>(&mut self, src_mac: M, bssid: MacAddr)
    where
        M: TryInto<MacAddr>,
        M::Error: std::fmt::Debug,
    {
        let src_mac = src_mac.try_into().expect("Invalid MAC address");
        info!("When a Station sends an Association Request from {}", src_mac);
        self.send_assoc_req_frame(FC_MGMT_ASSOC_REQ, src_mac, bssid, &[]);
    }

    pub async fn when_station_sends_reassoc_req_to_bssid<M>(
        &mut self,
        src_mac: M,
        bssid: MacAddr,
        current_ap: MacAddr,
    ) where
        M: TryInto<MacAddr>,
        M::Error: std::fmt::Debug,
    {
        let src_mac = src_mac.try_into().expect("Invalid MAC address");
        info!(
            "When a Station sends a Reassociation Request from {src_mac} to {bssid} (current_ap \
             {current_ap})"
        );
        self.send_assoc_req_frame(FC_MGMT_REASSOC_REQ, src_mac, bssid, &current_ap.bytes);
    }

    pub async fn then_station_receives_assoc_resp<M>(&mut self, dst_mac: M)
    where
        M: TryInto<MacAddr>,
        M::Error: std::fmt::Debug,
    {
        self.then_station_receives_assoc_resp_status(dst_mac, ASSOC_STATUS_SUCCESS).await;
    }

    async fn then_station_receives_mgmt_assoc_resp<M>(
        &mut self,
        dst_mac: M,
        expected_subtype: u8,
        expected_status: u16,
    ) where
        M: TryInto<MacAddr>,
        M::Error: std::fmt::Debug,
    {
        let dst_mac = dst_mac.try_into().expect("Invalid MAC address");
        info!(
            "Then the Station receives management subtype {expected_subtype} at {dst_mac} with \
             status {expected_status}"
        );
        let msg = self
            .recv_frame(|frame, _| {
                frame.is_mgmt() && frame.stype() == expected_subtype && frame.get_addr1() == dst_mac
            })
            .await;
        let payload = msg.get(MGMT_HEADER_LEN..).expect("Assoc/Reassoc Resp missing fixed fields");
        let (fixed, _) = AssociationResponseFixedFields::read_from_prefix(payload)
            .expect("Invalid Assoc/Reassoc Resp fixed fields");
        assert_eq!(fixed.status.get(), expected_status);
    }

    pub async fn then_station_receives_assoc_resp_status<M>(
        &mut self,
        dst_mac: M,
        expected_status: u16,
    ) where
        M: TryInto<MacAddr>,
        M::Error: std::fmt::Debug,
    {
        self.then_station_receives_mgmt_assoc_resp(
            dst_mac,
            management_subtype::ASSOCIATION_RESPONSE,
            expected_status,
        )
        .await;
    }

    pub async fn then_station_receives_reassoc_resp_status<M>(
        &mut self,
        dst_mac: M,
        expected_status: u16,
    ) where
        M: TryInto<MacAddr>,
        M::Error: std::fmt::Debug,
    {
        self.then_station_receives_mgmt_assoc_resp(
            dst_mac,
            management_subtype::REASSOCIATION_RESPONSE,
            expected_status,
        )
        .await;
    }

    fn send_open_auth(&mut self, src_mac: MacAddr, bssid: MacAddr) {
        use netsim_packets::AuthenticationFixedFields;

        info!("When a Station sends an Authentication Request from {} to {}", src_mac, bssid);
        let hdr = self.header_to_bssid(MGMT_AUTH_FC, src_mac, bssid);
        let fixed = AuthenticationFixedFields {
            algorithm: U16::new(AUTH_ALG_OPEN_SYSTEM),
            sequence: U16::new(1),
            status: U16::new(0),
        };
        let frame = [hdr.as_bytes(), fixed.as_bytes()].concat();
        self.tx_to_ap.as_mut().expect("AP not registered").send(frame.into()).expect("send auth");
    }

    pub async fn when_station_sends_open_auth(&mut self, src_mac: MacAddr) {
        self.send_open_auth(src_mac, self.ap_bssid);
    }

    pub async fn when_station_sends_open_auth_to_bssid(&mut self, src_mac: &str, bssid: MacAddr) {
        let src: MacAddr = src_mac.parse().expect("Invalid MAC address");
        self.send_open_auth(src, bssid);
        self.await_probe_barrier(src, true).await;
    }

    pub async fn when_station_sends_sae_auth(
        &mut self,
        client_mac: MacAddr,
        sequence: u16,
        status: u16,
        body: &[u8],
    ) {
        use netsim_packets::AuthenticationFixedFields;

        let header = self.header_to_ap(0x00B0, client_mac);
        let fixed = AuthenticationFixedFields {
            algorithm: U16::new(3), // SAE
            sequence: U16::new(sequence),
            status: U16::new(status),
        };

        let mut auth_frame = Vec::new();
        auth_frame.extend_from_slice(header.as_bytes());
        auth_frame.extend_from_slice(fixed.as_bytes());
        auth_frame.extend_from_slice(body);

        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::from(auth_frame)).expect("Failed to send SAE Auth frame");
    }

    fn send_mgmt_reason_frame(&mut self, fc: u16, src: MacAddr, bssid: MacAddr, reason: u16) {
        let hdr = self.header_to_bssid(fc, src, bssid);
        let frame = [hdr.as_bytes(), &reason.to_le_bytes()].concat();
        self.tx_to_ap
            .as_mut()
            .expect("AP not registered")
            .send(frame.into())
            .expect("send mgmt frame");
    }

    pub async fn when_station_sends_deauth(&mut self, station_mac: MacAddr, reason_code: u16) {
        self.send_mgmt_reason_frame(FC_MGMT_DEAUTH, station_mac, self.ap_bssid, reason_code);
    }

    pub async fn when_station_deauthenticates(&mut self, mac: &str) {
        self.when_station_deauthenticates_from_bssid(mac, self.ap_bssid).await;
    }

    pub async fn when_station_deauthenticates_from_bssid(&mut self, mac: &str, bssid: MacAddr) {
        let src: MacAddr = mac.parse().expect("valid MAC");
        self.send_mgmt_reason_frame(FC_MGMT_DEAUTH, src, bssid, DEAUTH_REASON_STA_LEAVING);
        self.await_probe_barrier(src, true).await;
    }

    pub async fn when_station_disassociates(&mut self, mac: &str) {
        let src: MacAddr = mac.parse().expect("valid MAC");
        self.send_mgmt_reason_frame(
            FC_MGMT_DISASSOC,
            src,
            self.ap_bssid,
            DISASSOC_REASON_STA_LEAVING,
        );
        self.await_probe_barrier(src, true).await;
    }

    pub async fn await_probe_barrier(&mut self, sta: MacAddr, allow_eapol: bool) {
        let mut req =
            self.header_to_bssid(FC_MGMT_PROBE_REQ, sta, self.ap_bssid).as_bytes().to_vec();
        write_ie(&mut req, tags::SSID, &[]).unwrap();
        self.tx_to_ap.as_mut().expect("AP").send(bytes::Bytes::from(req)).expect("send");
        let rx = self.rx_from_ap.as_mut().expect("AP registered");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(BARRIER_TIMEOUT_SECS);
        loop {
            let msg = tokio::time::timeout_at(deadline, rx.recv()).await.unwrap().unwrap().frame;
            if let Ok(f) = Ieee80211::decode(&msg) {
                assert!(allow_eapol || !f.is_eapol().unwrap_or(false), "Unexpected EAPOL frame");
                if f.is_mgmt()
                    && f.stype() == management_subtype::PROBE_RESPONSE
                    && f.get_addr1() == sta
                {
                    return;
                }
            }
        }
    }

    fn build_eapol_frame(
        &self,
        client_mac: MacAddr,
        frame_control: u16,
        version: u8,
        packet_type: u8,
        body: &[u8],
    ) -> Vec<u8> {
        self.build_eapol_frame_with_bssid(
            self.ap_bssid,
            client_mac,
            frame_control,
            version,
            packet_type,
            body,
        )
    }

    pub fn build_eapol_frame_with_header(
        &self,
        header: MacHeader3Addr,
        version: u8,
        packet_type: u8,
        body: &[u8],
    ) -> Vec<u8> {
        use netsim_packets::{EapolHeader, LlcSnapHeader, control_field, sap};

        let llc = LlcSnapHeader::new(
            sap::SNAP,
            sap::SNAP,
            control_field::UI,
            [0x00, 0x00, 0x00],
            netsim_packets::ether_type::EAPOL,
        );
        let eapol = EapolHeader::new(version, packet_type, body.len() as u16);
        [header.as_bytes(), llc.as_bytes(), eapol.as_bytes(), body].concat()
    }

    pub fn build_eapol_frame_with_bssid(
        &self,
        bssid: MacAddr,
        client_mac: MacAddr,
        frame_control: u16,
        version: u8,
        packet_type: u8,
        body: &[u8],
    ) -> Vec<u8> {
        let header = self.header_to_bssid(frame_control, client_mac, bssid);
        self.build_eapol_frame_with_header(header, version, packet_type, body)
    }

    pub async fn when_station_sends_eapol_start(&mut self, client_mac: MacAddr) {
        use netsim_packets::EAPOL_TYPE_START;

        let start_frame =
            self.build_eapol_frame(client_mac, FC_DATA_TO_DS, 1, EAPOL_TYPE_START, &[]);
        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::from(start_frame)).expect("Failed to send EAPOL-Start");
    }

    pub async fn when_station_sends_eap_response_identity(
        &mut self,
        client_mac: MacAddr,
        id: u8,
        identity: &[u8],
    ) {
        use netsim_packets::{EAP_CODE_RESPONSE, EAP_TYPE_IDENTITY};

        let mut type_and_data = Vec::with_capacity(1 + identity.len());
        type_and_data.push(EAP_TYPE_IDENTITY);
        type_and_data.extend_from_slice(identity);
        self.when_station_sends_eap_packet(client_mac, EAP_CODE_RESPONSE, id, &type_and_data).await;
    }

    pub async fn when_station_sends_eap_packet(
        &mut self,
        client_mac: MacAddr,
        code: u8,
        id: u8,
        eap_type_and_data: &[u8],
    ) {
        use netsim_packets::{EAPOL_TYPE_PACKET, EapHeader};

        let total_len = (4 + eap_type_and_data.len()) as u16;
        let eap_header = EapHeader::new(code, id, total_len);
        let mut body = Vec::with_capacity(total_len as usize);
        body.extend_from_slice(eap_header.as_bytes());
        body.extend_from_slice(eap_type_and_data);

        let frame = self.build_eapol_frame(client_mac, FC_DATA_TO_DS, 1, EAPOL_TYPE_PACKET, &body);
        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::from(frame)).expect("Failed to send EAP packet");
    }

    pub async fn when_station_sends_raw_eapol_packet(
        &mut self,
        client_mac: MacAddr,
        raw_body: &[u8],
    ) {
        use netsim_packets::EAPOL_TYPE_PACKET;

        let frame =
            self.build_eapol_frame(client_mac, FC_DATA_TO_DS, 1, EAPOL_TYPE_PACKET, raw_body);
        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::from(frame)).expect("Failed to send raw EAPOL packet");
    }

    async fn recv_eap_packet_frame(&mut self) -> Vec<u8> {
        use netsim_packets::{EAPOL_TYPE_PACKET, EapolHeader};

        self.recv_frame(|frame, msg| {
            frame.stype() != management_subtype::BEACON
                && msg.len() > 32
                && msg[30] == 0x88
                && msg[31] == 0x8E
                && Ref::<&[u8], EapolHeader>::from_prefix(&msg[32..])
                    .is_ok_and(|(header, _)| header.packet_type == EAPOL_TYPE_PACKET)
        })
        .await
    }

    async fn send_ftm_request_payload(&mut self, station_mac: MacAddr, payload: &[u8]) {
        let header = self.header_to_ap(FRAME_CONTROL_ACTION, station_mac);
        let action_header =
            ActionHeader { category: category::PUBLIC, action: public_action::FTM_REQUEST };
        let frame = [header.as_bytes(), action_header.as_bytes(), payload].concat();
        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::from(frame)).expect("Failed to send FTM Request frame");
    }

    pub async fn when_station_sends_ftm_request(&mut self, station_mac: MacAddr, trigger: u8) {
        let ftm_req = FtmRequest { trigger };
        self.send_ftm_request_payload(station_mac, ftm_req.as_bytes()).await;
    }

    pub async fn when_station_sends_truncated_ftm_request(&mut self, station_mac: MacAddr) {
        self.send_ftm_request_payload(station_mac, &[]).await;
    }

    pub async fn then_station_receives_eap_request_identity(&mut self) -> u8 {
        use netsim_packets::{
            EAP_CODE_REQUEST, EAP_TYPE_IDENTITY, EAPOL_TYPE_PACKET, EapHeader, EapolHeader,
        };

        let msg = self.recv_eap_packet_frame().await;

        let payload = &msg[32..];
        let eapol_header = Ref::<&[u8], EapolHeader>::from_prefix(payload).unwrap().0;
        assert_eq!(eapol_header.packet_type, EAPOL_TYPE_PACKET);

        let eap_packet = &payload[4..];
        let eap_header = Ref::<&[u8], EapHeader>::from_prefix(eap_packet).unwrap().0;
        assert_eq!(eap_header.code, EAP_CODE_REQUEST);
        assert_eq!(eap_packet[4], EAP_TYPE_IDENTITY);
        eap_header.id
    }

    pub async fn then_station_receives_eap_success(&mut self, expected_id: u8) -> u16 {
        use netsim_packets::{EAP_CODE_SUCCESS, EapHeader};

        let msg = self.recv_eap_packet_frame().await;

        let payload = &msg[32..];
        let eap_packet = &payload[4..];
        let eap_header = Ref::<&[u8], EapHeader>::from_prefix(eap_packet).unwrap().0;
        assert_eq!(eap_header.code, EAP_CODE_SUCCESS);
        assert_eq!(eap_header.id, expected_id);
        let header = Ref::<&[u8], MacHeader3Addr>::from_prefix(&msg).unwrap().0;
        header.sequence_control.get()
    }

    async fn assert_no_frame_within(
        &mut self,
        window: Duration,
        is_unexpected: impl Fn(&Ieee80211, &[u8]) -> bool,
        label: &str,
    ) {
        let rx = self.rx_from_ap.as_mut().expect("AP not registered");
        let start = std::time::Instant::now();
        while start.elapsed() < window {
            match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
                Err(_) => {}
                Ok(None) => panic!("AP output stream closed unexpectedly"),
                Ok(Some(msg)) => {
                    let msg = msg.frame;
                    if let Ok(frame) = Ieee80211::decode(&msg) {
                        if frame.stype() == management_subtype::BEACON {
                            continue;
                        }
                        assert!(!is_unexpected(&frame, &msg), "Unexpected {label} frame received");
                    }
                }
            }
        }
    }

    pub async fn then_no_eap_or_auth_frame_is_received(&mut self) {
        self.assert_no_frame_within(
            Duration::from_millis(250),
            |frame, msg| {
                frame.stype() == management_subtype::AUTHENTICATION
                    || (msg.len() > 32 && msg[30] == 0x88 && msg[31] == 0x8E)
            },
            "EAPOL or Authentication",
        )
        .await;
    }

    async fn receive_ftm_measurement(&mut self, station_mac: MacAddr) -> FineTimingMeasurement {
        let msg = self.recv_frame(is_ftm_measurement_frame).await;

        let ftm_parsed = Ieee80211::decode(&msg).expect("Failed to decode 802.11 frame");
        assert!(ftm_parsed.is_mgmt());
        assert_eq!(ftm_parsed.stype(), management_subtype::ACTION);

        let (mac, action_payload) =
            MacHeader3Addr::ref_from_prefix(&msg).expect("Failed to parse MacHeader3Addr");
        assert_eq!(mac.addr1, station_mac);
        assert_eq!(mac.addr2, self.ap_bssid);
        assert_eq!(mac.addr3, self.ap_bssid);

        let (action_hdr, rest) =
            ActionHeader::ref_from_prefix(action_payload).expect("Failed to parse ActionHeader");
        assert_eq!(action_hdr.category, category::PUBLIC);
        assert_eq!(action_hdr.action, public_action::FINE_TIMING_MEASUREMENT);

        let (ftm_meas, trailing) =
            FineTimingMeasurement::ref_from_prefix(rest).expect("Failed to parse FTM measurement");
        assert!(trailing.is_empty());

        *ftm_meas
    }

    pub async fn then_station_receives_initial_ftm_frame(
        &mut self,
        station_mac: MacAddr,
        expected_dialog_token: u8,
    ) {
        let ftm_meas = self.receive_ftm_measurement(station_mac).await;

        assert_eq!(ftm_meas.dialog_token, expected_dialog_token);
        assert_eq!(ftm_meas.follow_up_dialog_token, 0);
        assert_eq!(decode_timestamp_48bit(&ftm_meas.tod), 0);
        assert_eq!(decode_timestamp_48bit(&ftm_meas.toa), 0);
    }

    pub async fn then_station_receives_ftm_measurement(
        &mut self,
        station_mac: MacAddr,
        expected_dialog_token: u8,
        expected_follow_up_token: u8,
        expected_elapsed_ps: u64,
    ) {
        let ftm_meas = self.receive_ftm_measurement(station_mac).await;

        assert_eq!(ftm_meas.dialog_token, expected_dialog_token);
        assert_eq!(ftm_meas.follow_up_dialog_token, expected_follow_up_token);
        let tod = decode_timestamp_48bit(&ftm_meas.tod);
        let toa = decode_timestamp_48bit(&ftm_meas.toa);
        assert!(tod > 0);
        assert_eq!(toa.checked_sub(tod), Some(expected_elapsed_ps));
    }

    pub async fn then_no_ftm_frame_is_received(&mut self) {
        self.assert_no_frame_within(
            Duration::from_millis(250),
            is_ftm_measurement_frame,
            "FTM measurement",
        )
        .await;
    }

    pub fn primary_ap_id(&self) -> TestApId {
        TestApId(self.ap_id.expect("AP not registered"))
    }

    pub async fn when_force_disconnect_is_requested_for(&mut self, mac: &str) {
        let id = self.primary_ap_id();
        self.when_force_disconnect_is_requested_on(id, mac).await;
    }

    async fn when_force_disconnect_is_requested_on(&mut self, ap_id: TestApId, mac: &str) {
        info!("When a force disconnect is requested for '{}' on AP {}", mac, ap_id.0);
        self.client
            .update_ap_config(ap_id.0, None, None, Some(vec![mac.to_string()]), None)
            .await
            .expect("Force disconnect failed");
    }

    pub async fn when_station_sends_auth_frame_truncated_after_addr2<M>(&mut self, src_mac: M)
    where
        M: TryInto<MacAddr>,
        M::Error: std::fmt::Debug,
    {
        let src_mac = src_mac.try_into().expect("Invalid MAC address");
        info!("When a Station sends an Auth frame truncated after Addr2 from {}", src_mac);
        let header = self.header_to_ap(MGMT_AUTH_FC, src_mac);
        // FC(2) + Duration(2) + Addr1(6) + Addr2(6), without Addr3 and
        // Sequence Control.
        let truncated = header.as_bytes().get(..16).expect("header shorter than 16 bytes");
        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::copy_from_slice(truncated)).expect("Failed to send Auth frame");
    }

    pub async fn given_station_is_associated(&mut self, src_mac: &str) {
        self.when_station_sends_assoc_req(src_mac).await;
        self.then_station_receives_assoc_resp(src_mac).await;
    }

    pub async fn given_ap_beacons_disabled(&mut self) {
        let id = self.primary_ap_id().0;
        self.client
            .update_ap_config(id, None, None, None, Some(false))
            .await
            .expect("Failed to disable AP beacons");
    }

    pub async fn when_ap_enabled_after_delayed_frame_ready(&mut self) {
        tokio::time::sleep(DELAYED_FRAME_READY_WAIT).await;
        let id = self.primary_ap_id().0;
        self.client
            .update_ap_config(id, None, None, None, Some(true))
            .await
            .expect("Failed to enable AP beacons");
    }

    pub async fn when_non_existent_ap_is_deleted(&mut self, id: u32) {
        self.client.destroy_ap(id).await.expect("Failed to invoke destroy_ap");
    }

    pub async fn when_disconnect_is_requested_for(&mut self, mac: &str) {
        let id = self.primary_ap_id();
        self.when_disconnect_is_requested_on(id, mac).await;
    }

    async fn when_disconnect_is_requested_on(&mut self, ap_id: TestApId, mac: &str) {
        self.client
            .disconnect(ap_id.0, mac.to_string())
            .await
            .expect("Failed to disconnect station");
    }

    pub async fn when_ap_service_is_reset(&mut self) {
        self.client.reset().await.expect("Failed to reset AP service");
    }

    pub async fn given_extra_ap(&mut self, config: ApConfig) -> TestApId {
        let id = self.next_ap_id;
        self.next_ap_id += 1;
        self.client.create_ap(Some(id), config).await.expect("Failed to create AP");
        TestApId(id)
    }

    pub async fn then_ap_associations_are(&self, ap_id: TestApId, expected: &[&str]) {
        let expected_set: HashSet<MacAddr> =
            expected.iter().map(|m| m.parse().expect("valid MAC")).collect();
        let ap = self.client.get_ap(ap_id.0).await.expect("get_ap").expect("AP exists");
        assert_eq!(ap.associations, expected_set);
    }

    pub fn then_station_buffered_frame_count_is(&self, sta_mac: &str, expected: usize) {
        let sta = sta_mac.parse().expect("valid MAC");
        assert_eq!(self.shared_keys.buffered_frame_count(&sta), expected);
    }

    pub fn then_station_state_is(&self, sta: &str, expected_bssid: MacAddr) {
        let mac: MacAddr = sta.parse().expect("valid MAC");
        assert!(self.shared_keys.has_station(&mac));
        assert_eq!(self.shared_keys.get_station_bssid(&mac), Some(expected_bssid));
    }

    pub fn then_station_port_state_is(&self, sta: &str, bssid: MacAddr, blocked: bool) {
        self.then_station_state_is(sta, bssid);
        let mac: MacAddr = sta.parse().expect("valid MAC");
        assert_eq!(self.shared_keys.is_uplink_port_blocked(&mac, &bssid), blocked);
    }

    pub async fn given_station_completed_eap_auth(&mut self, sta_addr: &str) -> u16 {
        let client_mac: MacAddr = sta_addr.try_into().expect("valid MAC");
        self.given_station_is_associated(sta_addr).await;
        self.when_station_sends_eapol_start(client_mac).await;
        let req_id = self.then_station_receives_eap_request_identity().await;
        self.when_station_sends_eap_response_identity(client_mac, req_id, b"User").await;
        self.then_station_receives_eap_success(req_id.wrapping_add(1)).await
    }

    pub fn when_downlink_frame_is_gated(&self, sta_addr: &str) -> DownlinkPortAction {
        let mac: MacAddr = sta_addr.parse().expect("valid MAC");
        let frame = create_downlink_data_frame(mac, self.ap_bssid);
        self.shared_keys.gate_downlink_frame(mac, &self.ap_bssid, &frame)
    }

    pub fn when_station_flushes_eap_success_buffer(&self, sta_addr: &str, seq_ctrl: u16) -> usize {
        let mac: MacAddr = sta_addr.parse().expect("valid MAC");
        let epoch =
            self.shared_keys.take_eap_success_epoch(&mac, &self.ap_bssid, seq_ctrl).unwrap();
        self.shared_keys.take_authorized_buffered_frames(&mac, &self.ap_bssid, epoch).len()
    }

    pub fn then_eap_flush_drained_frames(&self, drained: usize, expected: usize) {
        assert_eq!(drained, expected);
    }

    pub fn then_downlink_action_is_buffered(&self, action: &DownlinkPortAction) {
        assert!(matches!(action, DownlinkPortAction::Buffered));
    }

    pub fn then_downlink_action_delivers_empty(&self, action: &DownlinkPortAction) {
        assert!(matches!(action, DownlinkPortAction::Deliver(queue) if queue.is_empty()));
    }

    pub async fn when_malformed_raw_bytes_sent(&mut self, raw: &[u8]) {
        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::copy_from_slice(raw)).expect("Failed to send malformed frame");
    }

    pub async fn when_station_sends_auth_frame_with_truncated_fixed_fields(
        &mut self,
        src_mac: &str,
    ) {
        const TRUNCATED_AUTH_FIXED_BYTES: [u8; 2] = [0x00, 0x00];
        let src_mac: MacAddr = src_mac.parse().expect("Invalid MAC address");
        let header = self.header_to_ap(MGMT_AUTH_FC, src_mac);
        let mut frame = header.as_bytes().to_vec();
        frame.extend_from_slice(&TRUNCATED_AUTH_FIXED_BYTES);
        let tx = self.tx_to_ap.as_mut().expect("AP not registered");
        tx.send(bytes::Bytes::from(frame)).expect("Failed to send Auth frame");
    }

    pub async fn when_station_sends_truncated_eapol_key(&mut self, src_mac: MacAddr) {
        let frame =
            self.build_eapol_frame(src_mac, FC_DATA_TO_DS, EAPOL_VERSION, EAPOL_TYPE_KEY, &[]);
        self.tx_to_ap
            .as_mut()
            .expect("AP not registered")
            .send(bytes::Bytes::from(frame))
            .expect("Failed to send EAPOL data frame");
    }

    /// Waits up to 2s for the recorded error stats to equal `expected`.
    pub async fn then_error_stats_are(&mut self, expected: &[(u32, u32)]) {
        info!("Then the error stats are {:?}", expected);
        let start = std::time::Instant::now();
        while self.error_stats.snapshot() != expected && start.elapsed() < Duration::from_secs(2) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(self.error_stats.snapshot(), expected);
    }

    pub async fn when_ap_is_deleted(&mut self) {
        info!("When the AP is deleted");
        if let Some(id) = self.ap_id {
            self.client.destroy_ap(id).await.expect("Failed to destroy AP");
            self.ap_id = None;
        }
    }

    pub async fn then_no_beacons_are_received(&mut self) {
        info!("Then no more beacons are received");
        let rx = self.rx_from_ap.as_mut().expect("AP not registered");
        // Drain
        while rx.try_recv().is_ok() {}

        let result = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
        if result.is_ok() {
            panic!("Received packet (likely beacon) after AP deletion");
        }
    }

    pub async fn when_input_stream_closed(&mut self) {
        // Drop tx_to_ap
        self.tx_to_ap = None;
    }

    pub async fn when_sink_closed(&mut self) {
        // Drop rx_from_ap
        self.rx_from_ap = None;
    }

    pub async fn then_actor_shuts_down(&mut self) {
        if let Some(handle) = self.actor_handle.take() {
            match tokio::time::timeout(Duration::from_secs(2), handle).await {
                Ok(Ok(())) => {} // Success
                Ok(Err(e)) => panic!("Actor joined with error: {e:?}"),
                Err(e) => panic!("Actor did not shut down in time: {e}"),
            }
        }
    }
    pub async fn recv_frame<F>(&mut self, filter: F) -> Vec<u8>
    where
        F: Fn(&Ieee80211, &[u8]) -> bool,
    {
        self.recv_downlink(filter).await.frame.to_vec()
    }

    pub async fn recv_downlink<F>(&mut self, filter: F) -> ApDownlinkFrame
    where
        F: Fn(&Ieee80211, &[u8]) -> bool,
    {
        let rx = self.rx_from_ap.as_mut().expect("AP not registered");
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            else {
                continue;
            };

            if let Ok(frame) = Ieee80211::decode(&msg.frame)
                && filter(&frame, &msg.frame)
            {
                // Let the filter decide whether to accept the frame (including Beacons)
                return msg;
            }
        }
        panic!("Timed out waiting for frame");
    }
}

fn is_ftm_measurement_frame(frame: &Ieee80211, msg: &[u8]) -> bool {
    if !frame.is_mgmt() || frame.stype() != management_subtype::ACTION {
        return false;
    }
    let Ok((_, action_payload)) = MacHeader3Addr::ref_from_prefix(msg) else {
        return false;
    };
    let Ok((action_hdr, _)) = ActionHeader::ref_from_prefix(action_payload) else {
        return false;
    };
    action_hdr.category == category::PUBLIC
        && action_hdr.action == public_action::FINE_TIMING_MEASUREMENT
}
