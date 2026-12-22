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

use std::collections::HashSet;

use ap_actor::{
    ApConfig, SaeStateMachine,
    ffi::{DigestType, Hmac, Pbkdf2HmacSha1},
};
use netsim_packets::{
    AuthenticationFixedFields, EAPOL_KEY_DESC_TYPE_RSN, EAPOL_TYPE_KEY, EAPOL_TYPE_START,
    EAPOL_VERSION, EapolHeader, EapolKeyFrame, FrameControl, Ieee80211, LlcSnapHeader, MacAddr,
    MacHeader3Addr, SequenceControl, management_subtype,
};
use tracing::info;
use zerocopy::{FromBytes, IntoBytes};

use crate::world::{
    ASSOC_STATUS_SUCCESS, ApWorld, DEAUTH_REASON_STA_LEAVING, FC_DATA_TO_DS, TestApId,
    create_downlink_data_frame,
};

// Helper: Calculate MIC (from wpa_auth.rs logic reversed/reused)
fn calc_mic(kck: &[u8], frame: &[u8]) -> Vec<u8> {
    let mic = Hmac(DigestType::SHA1, kck, frame);
    mic[0..16].to_vec()
}

// Helper: PRF (from wpa_auth.rs)
fn prf(key: &[u8], label: &[u8], data: &[u8], bit_len: usize) -> Vec<u8> {
    let mut result = Vec::new();
    let bytes_len = bit_len / 8;
    let mut i = 0u8;
    while result.len() < bytes_len {
        let mut input = Vec::new();
        input.extend_from_slice(label);
        input.push(0);
        input.extend_from_slice(data);
        input.push(i);
        let hmac = Hmac(DigestType::SHA1, key, &input);
        result.extend_from_slice(&hmac);
        i += 1;
    }
    result.truncate(bytes_len);
    result
}

// Helper: Calculate PTK (Supplicant side)
fn calc_ptk(pmk: &[u8], bssid: &[u8], sta: &[u8], anonce: &[u8], snonce: &[u8]) -> Vec<u8> {
    let label = b"Pairwise key expansion";
    let mut data = Vec::new();
    let (min_addr, max_addr) = if bssid < sta { (bssid, sta) } else { (sta, bssid) };
    let (min_nonce, max_nonce) = if anonce < snonce { (anonce, snonce) } else { (snonce, anonce) };
    data.extend_from_slice(min_addr);
    data.extend_from_slice(max_addr);
    data.extend_from_slice(min_nonce);
    data.extend_from_slice(max_nonce);
    prf(pmk, label, &data, 384)
}

// ============================================================================
// Feature: AP Connectivity
// ============================================================================

// Scenario: Station Association
// Given a registered AP "AssocAP"
// When a Station sends an Association Request
// Then the Station receives an Association Response
#[tokio::test]
async fn test_station_association_flow() {
    info!("Scenario: Station Association");
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap("AssocAP").await;

    let station_mac = "02:00:00:00:00:99";

    // When
    world.when_station_sends_assoc_req(station_mac).await;

    // Then
    world.then_station_receives_assoc_resp(station_mac).await;
    world.then_station_port_state_is(station_mac, world.ap_bssid, false);
}

const FC_DATA_FROM_DS: u16 = 0x0208;
const OLD_BSSID: MacAddr = MacAddr::new([2, 0, 0, 0, 0, 0x22]);
const ENTERPRISE_BSSID: MacAddr = MacAddr::new([2, 0, 0, 0, 0, 0x33]);
const TEST_STA_93: &str = "02:00:00:00:00:93";
const TEST_STA_94: &str = "02:00:00:00:00:94";
const TEST_STA_95: &str = "02:00:00:00:00:95";
const TEST_STA_96: &str = "02:00:00:00:00:96";
const TEST_STA_99: &str = "02:00:00:00:00:99";
const KEY_INFO_M1: u16 = 0x008A;
const KEY_INFO_M2: u16 = 0x010A;
const KEY_INFO_M4: u16 = 0x030A;
const EAPOL_KEY_BODY_LEN: u16 = 95;
const PBKDF2_ITERATIONS: u32 = 4096;
const PMK_LEN: usize = 32;
const KCK_LEN: usize = 16;
const TEST_SNONCE: [u8; 32] = [0x55; 32];
const WRONG_PMK_BYTE: u8 = 0xEE;
const MAC_ACL_DENY_MODE: u8 = 1;
const ASSOC_STATUS_UNSPECIFIED_FAILURE: u16 = 1;
const SAE_AUTH_SEQ_COMMIT: u16 = 1;
const SAE_AUTH_SEQ_CONFIRM: u16 = 2;
const AUTH_STATUS_SUCCESS: u16 = 0;
const SAE_AUTH_PAYLOAD_OFFSET: usize =
    std::mem::size_of::<MacHeader3Addr>() + std::mem::size_of::<AuthenticationFixedFields>();

#[derive(Debug)]
struct DeauthFrame {
    da: MacAddr,
    sa: MacAddr,
    bssid: MacAddr,
    reason: u16,
}

fn decode_deauth(raw_msg: &[u8]) -> Option<DeauthFrame> {
    let frame = Ieee80211::decode(raw_msg).ok()?;
    if !frame.is_mgmt() || frame.stype() != management_subtype::DEAUTHENTICATION {
        return None;
    }
    let (hdr, rest) = MacHeader3Addr::read_from_prefix(raw_msg).expect("deauth MAC header");
    let reason = u16::from_le_bytes(rest.try_into().expect("2-byte deauth reason code"));
    Some(DeauthFrame { da: hdr.addr1, sa: hdr.addr2, bssid: hdr.addr3, reason })
}

fn then_deauths_match(
    deauths: &[DeauthFrame],
    expected_bssid: MacAddr,
    expected_stas: &[&str],
    expected_reason: u16,
) {
    let expected: HashSet<MacAddr> = expected_stas.iter().map(|mac| parse_mac(mac)).collect();
    assert_eq!(deauths.len(), expected.len(), "unexpected deauth frames: {deauths:?}");
    let mut actual = HashSet::with_capacity(deauths.len());
    for frame in deauths {
        assert_eq!(frame.sa, expected_bssid);
        assert_eq!(frame.bssid, expected_bssid);
        assert_eq!(frame.reason, expected_reason);
        actual.insert(frame.da);
    }
    assert_eq!(actual, expected);
}

fn parse_mac(mac: &str) -> MacAddr {
    mac.try_into().expect("valid MAC")
}

fn sta_ptk(pmk: &[u8], bssid: MacAddr, sta: MacAddr, anonce: &[u8; 32]) -> Vec<u8> {
    calc_ptk(pmk, &bssid.bytes, &sta.bytes, anonce, &TEST_SNONCE)
}

fn decode_eapol_key(raw_msg: &[u8]) -> EapolKeyFrame {
    let payload = Ieee80211::decode(raw_msg).expect("802.11 EAPOL").get_payload();
    let (_, eapol) = LlcSnapHeader::read_from_prefix(&payload).expect("LLC/SNAP");
    let (hdr, body) = EapolHeader::read_from_prefix(eapol).expect("EAPOL header");
    assert_eq!(hdr.packet_type, EAPOL_TYPE_KEY);
    EapolKeyFrame::read_from_prefix(body).expect("EAPOL-Key body").0
}

impl ApWorld {
    fn build_eapol_key_frame(&self, sta: MacAddr, info: u16, rc: [u8; 8], ptk: &[u8]) -> Vec<u8> {
        let eapol = EapolHeader::new(EAPOL_VERSION, EAPOL_TYPE_KEY, EAPOL_KEY_BODY_LEN);
        let key_nonce = if info == KEY_INFO_M2 { TEST_SNONCE } else { [0; 32] };
        let mut kf = EapolKeyFrame {
            descriptor_type: EAPOL_KEY_DESC_TYPE_RSN,
            key_info: info.to_be_bytes(),
            replay_counter: rc,
            key_nonce,
            ..Default::default()
        };
        let mut unsigned = eapol.as_bytes().to_vec();
        unsigned.extend_from_slice(kf.as_bytes());
        kf.mic = calc_mic(&ptk[..KCK_LEN], &unsigned).try_into().expect("16-byte MIC");
        self.build_eapol_frame_with_bssid(
            self.ap_bssid,
            sta,
            FC_DATA_TO_DS,
            EAPOL_VERSION,
            EAPOL_TYPE_KEY,
            kf.as_bytes(),
        )
    }

    async fn recv_eapol_key_with_freq(&mut self, sta: MacAddr) -> (EapolKeyFrame, Option<u32>) {
        let msg = self
            .recv_downlink(|f, _| f.is_eapol().unwrap_or(false) && f.get_destination() == sta)
            .await;
        (decode_eapol_key(&msg.frame), msg.freq_mhz)
    }

    async fn recv_eapol_key_for(&mut self, sta: MacAddr) -> EapolKeyFrame {
        self.recv_eapol_key_with_freq(sta).await.0
    }

    async fn given_wpa_ap_on_channel(&mut self, channel: u8) {
        let cfg =
            ApConfig { channel, ..Self::ap_cfg("WpaAP", self.ap_bssid, Some("CorrectPassword")) };
        self.given_a_registered_ap_with_config(cfg).await;
    }

    async fn given_default_wpa_ap(&mut self, ssid: &str, pass: &str) {
        self.create_default_ap(Self::ap_cfg(ssid, self.ap_bssid, Some(pass))).await;
    }

    fn ap_cfg(ssid: &str, bssid: MacAddr, passphrase: Option<&str>) -> ApConfig {
        ApConfig {
            ssid: ssid.into(),
            bssid,
            wpa_passphrase: passphrase.map(str::to_string),
            ..ApConfig::default()
        }
    }

    async fn given_old_wpa_ap(&mut self) -> TestApId {
        let cfg = Self::ap_cfg("OldWpaAP", OLD_BSSID, Some("OldPassword"));
        self.given_a_registered_ap_with_config(cfg).await;
        self.primary_ap_id()
    }

    async fn given_extra_open_ap(&mut self, ssid: &str, bssid: MacAddr) -> TestApId {
        self.given_extra_ap(Self::ap_cfg(ssid, bssid, None)).await
    }

    async fn given_extra_enterprise_ap(&mut self, ssid: &str, bssid: MacAddr) -> TestApId {
        let mut cfg = Self::ap_cfg(ssid, bssid, None);
        cfg.enterprise_enabled = true;
        self.given_extra_ap(cfg).await
    }

    async fn given_station_associated_to_bssid(&mut self, sta: &str, bssid: MacAddr) {
        self.when_station_sends_assoc_req_to_bssid(sta, bssid).await;
        self.then_station_receives_assoc_resp(sta).await;
    }

    async fn given_authorized_wpa_station(&mut self, sta: &str, ssid: &str, pass: &str) {
        self.given_station_is_associated(sta).await;
        self.when_station_completes_wpa_handshake(sta, ssid, pass).await;
    }

    async fn given_captured_eapol_m4(&mut self, sta: &str, ssid: &str, pass: &str) -> Vec<u8> {
        let sta = parse_mac(sta);
        let m1 = self.recv_eapol_key_for(sta).await;
        let pmk = Pbkdf2HmacSha1(pass.as_bytes(), ssid.as_bytes(), PBKDF2_ITERATIONS, PMK_LEN);
        let ptk = sta_ptk(&pmk, self.ap_bssid, sta, &m1.key_nonce);
        self.send_to_ap(self.build_eapol_key_frame(sta, KEY_INFO_M2, m1.replay_counter, &ptk));
        let m3 = self.recv_eapol_key_for(sta).await;
        assert!(u16::from_be_bytes(m3.key_data_len) > 0, "M3 must contain RSN IE + GTK");
        self.build_eapol_key_frame(sta, KEY_INFO_M4, m3.replay_counter, &ptk)
    }

    async fn recv_eapol_pair(&mut self, a: MacAddr, b: MacAddr) -> (EapolKeyFrame, EapolKeyFrame) {
        let (mut fa, mut fb) = (None, None);
        while fa.is_none() || fb.is_none() {
            let msg = self.recv_frame(|f, _| f.is_eapol().unwrap_or(false)).await;
            let dst = Ieee80211::decode(&msg).expect("802.11").get_destination();
            if dst == a {
                fa = Some(decode_eapol_key(&msg));
            } else if dst == b {
                fb = Some(decode_eapol_key(&msg));
            }
        }
        (fa.expect("EAPOL A"), fb.expect("EAPOL B"))
    }

    fn given_frame_encrypted_with_current_ptk(&self, station_mac: &str) -> Ieee80211 {
        let plain = create_downlink_data_frame(parse_mac(station_mac), self.ap_bssid);
        let enc = self.shared_keys.try_encrypt(&plain).expect("encrypt with active PTK");
        let frame = Ieee80211::decode(&enc).expect("valid CCMP frame");
        assert!(self.shared_keys.try_decrypt(&frame).is_some(), "active PTK must decrypt");
        frame
    }

    async fn given_station_has_pending_wpa_handshake(&mut self, mac: &str) {
        self.given_station_is_associated(mac).await;
        let _ = self.recv_eapol_key_for(parse_mac(mac)).await;
    }

    async fn when_unassociated_station_sends_eapol_key(&mut self, mac: &str) {
        let sta = parse_mac(mac);
        self.send_to_ap(self.build_eapol_key_frame(sta, KEY_INFO_M2, [0; 8], &[0; KCK_LEN]));
        self.await_probe_barrier(sta, false).await;
    }

    async fn when_station_sends_invalid_m2(&mut self, station_mac: &str) {
        let sta = parse_mac(station_mac);
        let m1 = self.recv_eapol_key_for(sta).await;
        let ptk = sta_ptk(&[WRONG_PMK_BYTE; PMK_LEN], self.ap_bssid, sta, &m1.key_nonce);
        self.send_to_ap(self.build_eapol_key_frame(sta, KEY_INFO_M2, m1.replay_counter, &ptk));
    }

    async fn when_station_completes_wpa_handshake(
        &mut self,
        station_mac: &str,
        ssid: &str,
        pass: &str,
    ) {
        let m4 = self.given_captured_eapol_m4(station_mac, ssid, pass).await;
        self.send_to_ap(m4);
        self.await_probe_barrier(parse_mac(station_mac), false).await;
    }

    async fn when_two_stations_complete_wpa(
        &mut self,
        sta_a_str: &str,
        sta_b_str: &str,
        ssid: &str,
        pass: &str,
    ) {
        let (sta_a, sta_b) = (parse_mac(sta_a_str), parse_mac(sta_b_str));
        let pmk = Pbkdf2HmacSha1(pass.as_bytes(), ssid.as_bytes(), PBKDF2_ITERATIONS, PMK_LEN);

        let (m1_a, m1_b) = self.recv_eapol_pair(sta_a, sta_b).await;
        let ptk_a = sta_ptk(&pmk, self.ap_bssid, sta_a, &m1_a.key_nonce);
        let ptk_b = sta_ptk(&pmk, self.ap_bssid, sta_b, &m1_b.key_nonce);
        self.send_to_ap(self.build_eapol_key_frame(
            sta_a,
            KEY_INFO_M2,
            m1_a.replay_counter,
            &ptk_a,
        ));
        self.send_to_ap(self.build_eapol_key_frame(
            sta_b,
            KEY_INFO_M2,
            m1_b.replay_counter,
            &ptk_b,
        ));

        let (m3_a, m3_b) = self.recv_eapol_pair(sta_a, sta_b).await;
        self.send_to_ap(self.build_eapol_key_frame(
            sta_a,
            KEY_INFO_M4,
            m3_a.replay_counter,
            &ptk_a,
        ));
        self.send_to_ap(self.build_eapol_key_frame(
            sta_b,
            KEY_INFO_M4,
            m3_b.replay_counter,
            &ptk_b,
        ));

        self.await_probe_barrier(sta_a, false).await;
    }

    async fn when_ap_is_deleted_capturing_deauths(&mut self) -> Vec<DeauthFrame> {
        self.when_ap_is_deleted().await;
        let rx = self.rx_from_ap.as_mut().expect("AP not registered");
        let mut deauths = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Some(deauth) = decode_deauth(&msg.frame) {
                deauths.push(deauth);
            }
        }
        deauths
    }

    async fn when_station_deauths_immediately(&mut self, mac: &str) {
        let sta = parse_mac(mac);
        self.when_station_sends_deauth(sta, DEAUTH_REASON_STA_LEAVING).await;
        self.await_probe_barrier(sta, false).await;
    }

    async fn when_station_sends_eapol_start_to_bssid(&mut self, sta_mac: &str, bssid: MacAddr) {
        let frame = self.build_eapol_frame_with_bssid(
            bssid,
            parse_mac(sta_mac),
            FC_DATA_TO_DS,
            EAPOL_VERSION,
            EAPOL_TYPE_START,
            &[],
        );
        self.send_to_ap(frame);
    }

    async fn when_station_sends_from_ds_eapol_start(&mut self, sta_mac: &str) {
        let bssid = self.ap_bssid;
        let header = MacHeader3Addr::new(
            FrameControl::new(FC_DATA_FROM_DS),
            0,
            bssid,
            bssid,
            parse_mac(sta_mac),
            SequenceControl::new(0),
        );
        self.send_to_ap(self.build_eapol_frame_with_header(
            header,
            EAPOL_VERSION,
            EAPOL_TYPE_START,
            &[],
        ));
    }

    async fn when_station_replays_eapol_frame(&mut self, mac: &str, frame: Vec<u8>) {
        self.send_to_ap(frame);
        self.await_probe_barrier(parse_mac(mac), true).await;
    }

    async fn recv_sae_auth_for(&mut self, sta: MacAddr) -> Vec<u8> {
        self.recv_frame(|frame, _| {
            frame.is_mgmt()
                && frame.stype() == management_subtype::AUTHENTICATION
                && frame.get_destination() == sta
        })
        .await
    }

    async fn when_station_completes_sae_auth(&mut self, sta_mac: &str, passphrase: &str) {
        let sta = parse_mac(sta_mac);
        let mut client_sae =
            SaeStateMachine::new(&sta.bytes, &self.ap_bssid.bytes, passphrase.as_bytes());
        let commit = client_sae.build_commit().expect("Client SAE Commit");
        self.when_station_sends_sae_auth(sta, SAE_AUTH_SEQ_COMMIT, AUTH_STATUS_SUCCESS, &commit)
            .await;
        let ap_commit = self.recv_sae_auth_for(sta).await;
        client_sae
            .parse_commit(&ap_commit[SAE_AUTH_PAYLOAD_OFFSET..])
            .expect("Parse AP SAE Commit");

        let confirm = client_sae.build_confirm().expect("Client SAE Confirm");
        self.when_station_sends_sae_auth(sta, SAE_AUTH_SEQ_CONFIRM, AUTH_STATUS_SUCCESS, &confirm)
            .await;
        let ap_confirm = self.recv_sae_auth_for(sta).await;
        client_sae
            .parse_confirm(&ap_confirm[SAE_AUTH_PAYLOAD_OFFSET..])
            .expect("Parse AP SAE Confirm");
    }

    fn then_station_has_ptk_session(&self, station_mac: &str, expected: bool) {
        self.then_station_has_ptk_session_on_bssid(station_mac, self.ap_bssid, expected);
    }

    fn then_station_has_ptk_session_on_bssid(&self, sta: &str, bssid: MacAddr, expected: bool) {
        let frame = create_downlink_data_frame(parse_mac(sta), bssid);
        assert_eq!(self.shared_keys.try_encrypt(&frame).is_some(), expected);
    }

    fn then_encrypted_frame_fails_decryption(&self, frame: &Ieee80211) {
        assert!(self.shared_keys.try_decrypt(frame).is_none());
    }

    async fn then_station_stays_blocked_without_eapol(&mut self, sta: &str) {
        self.await_probe_barrier(parse_mac(sta), false).await;
        self.then_station_port_state_is(sta, self.ap_bssid, true);
    }

    fn then_unassociated_station_is_cleared(&self, station_mac: &str) {
        let sta = parse_mac(station_mac);
        assert!(!self.shared_keys.has_station(&sta));
        self.then_station_has_ptk_session(station_mac, false);
    }

    fn then_default_ap_requires_controlled_port(&self) {
        assert!(self.shared_keys.requires_controlled_port(&self.ap_bssid));
    }

    async fn then_station_receives_eapol_m1_with_freq(
        &mut self,
        sta_mac: &str,
        expected_freq_mhz: u32,
    ) {
        let (m1, freq_mhz) = self.recv_eapol_key_with_freq(parse_mac(sta_mac)).await;
        assert_eq!(u16::from_be_bytes(m1.key_info), KEY_INFO_M1);
        assert_eq!(freq_mhz, Some(expected_freq_mhz));
    }
}

// Scenario: WPA Handshake Failure (Wrong Password)
#[tokio::test]
async fn test_wpa_handshake_failure_wrong_password() {
    // Given
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let sta = "02:00:00:00:00:99";
    world.given_station_is_associated(sta).await;
    let buffered = world.when_downlink_frame_is_gated(sta);
    world.then_downlink_action_is_buffered(&buffered);
    // When
    world.when_station_sends_invalid_m2(sta).await;
    // Then
    world.then_no_eap_or_auth_frame_is_received().await;
    world.then_station_port_state_is(sta, world.ap_bssid, true);
    world.then_station_buffered_frame_count_is(sta, 1);
}

// Scenario: WPA Handshake Success
#[tokio::test]
async fn test_wpa_handshake_success() {
    // Given
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let sta = "02:00:00:00:00:99";
    world.given_station_is_associated(sta).await;
    // When
    world.when_station_completes_wpa_handshake(sta, "WpaAP", "CorrectPassword").await;
    // Then
    world.then_station_has_ptk_session(sta, true);
}

// Scenario: Delayed EAPOL M1 carries the AP's configured channel frequency.
#[tokio::test]
async fn test_delayed_eapol_m1_carries_ap_channel_freq() {
    const CH_11: u8 = 11;
    const FREQ_2462: u32 = 2462;

    // Given a registered WPA2 AP on non-default channel 11
    let mut world = ApWorld::new().await;
    world.given_wpa_ap_on_channel(CH_11).await;

    // When a station associates so the AP queues a delayed EAPOL M1
    world.when_station_sends_assoc_req(TEST_STA_99).await;

    // Then the emitted EAPOL M1 carries channel 11's frequency (2462 MHz)
    world.then_station_receives_assoc_resp(TEST_STA_99).await;
    world.then_station_receives_eapol_m1_with_freq(TEST_STA_99, FREQ_2462).await;
}

// Scenario: Unassociated station without an active WPA session sending EAPOL-Key
// is dropped without invoking a peer station's WPA session, emitting frames,
// or installing a PTK session.
#[tokio::test]
async fn test_unassociated_station_eapol_key_is_dropped() {
    // Given a WPA2 AP with a peer station holding an active WPA session and an unassociated station
    let mut world = ApWorld::with_error_stats().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    world.given_station_has_pending_wpa_handshake("22:33:44:55:66:77").await;
    let sta = "02:00:00:00:11:12";
    // When the unassociated station sends an EAPOL-Key M2 frame with an all-zero KCK
    world.when_unassociated_station_sends_eapol_key(sta).await;
    // Then no WPA MIC error is recorded on the peer session, no EAP/Auth frames are emitted,
    // and no PTK session is installed
    world.then_error_stats_are(&[]).await;
    world.then_no_eap_or_auth_frame_is_received().await;
    world.then_station_has_ptk_session(sta, false);
}

// Scenario: Re-associating an authorized WPA2 station without Auth seq 1
// immediately clears its stale PTK session in SharedKeyStore.
#[tokio::test]
async fn test_reassociation_without_auth_clears_stale_ptk_session() {
    // Given an authorized WPA2 station and a frame encrypted under its PTK
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let sta = "02:00:00:00:11:14";
    world.given_station_is_associated(sta).await;
    world.when_station_completes_wpa_handshake(sta, "WpaAP", "CorrectPassword").await;
    let stale_frame = world.given_frame_encrypted_with_current_ptk(sta);
    // When the station re-associates via AssocReq without sending Auth seq 1
    world.when_station_sends_assoc_req(sta).await;
    world.then_station_receives_assoc_resp(sta).await;
    // Then SharedKeyStore rejects decryption under the stale PTK immediately
    world.then_encrypted_frame_fails_decryption(&stale_frame);
}

// Scenario: Two stations associating concurrently to the same WPA2 AP each keep
// independent WPA authenticator sessions and both install PTK sessions cleanly.
#[tokio::test]
async fn test_concurrent_two_station_wpa_handshakes_both_authorize() {
    // Given a WPA2 AP and two stations associated prior to either handshake
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let (sta_a, sta_b) = ("02:00:00:00:00:91", "02:00:00:00:00:92");
    world.given_station_is_associated(sta_a).await;
    world.given_station_is_associated(sta_b).await;

    // When both stations complete their interleaved 4-way handshakes
    world.when_two_stations_complete_wpa(sta_a, sta_b, "WpaAP", "CorrectPassword").await;

    // Then both stations have installed PTK sessions
    world.then_station_has_ptk_session(sta_a, true);
    world.then_station_has_ptk_session(sta_b, true);
}

// Scenario: Re-associating or deauthenticating inside EAPOL_M1_DELAY cancels
// the superseded delayed M1 frame.
#[tokio::test]
async fn test_reassoc_and_deauth_purge_delayed_m1() {
    // Given a WPA2 AP and a station that just associated (queuing M1 #1)
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let sta = "02:00:00:00:11:15";
    world.given_station_is_associated(sta).await;

    // When the station immediately re-associates inside the 150ms M1 delay window
    world.given_station_is_associated(sta).await;

    // Then only the second association's M1 arrives and completes the handshake
    world.when_station_completes_wpa_handshake(sta, "WpaAP", "CorrectPassword").await;
    world.then_station_has_ptk_session(sta, true);

    // When another station associates and immediately deauthenticates inside 150ms
    let sta2 = "02:00:00:00:11:16";
    world.given_station_is_associated(sta2).await;
    world.when_station_deauths_immediately(sta2).await;

    // Then no delayed M1 frame is emitted past the 150ms delay window
    world.then_no_eap_or_auth_frame_is_received().await;
}

// Scenario: Deauthenticating an authorized WPA2 station clears its station
// state and PTK session.
#[tokio::test]
async fn test_deauthentication_clears_station_state_and_session() {
    // Given an authorized WPA2 station
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    world.given_authorized_wpa_station(TEST_STA_99, "WpaAP", "CorrectPassword").await;

    // When the station deauthenticates from the AP
    world.when_station_deauthenticates(TEST_STA_99).await;

    // Then the station is unassociated and has no PTK session
    world.then_unassociated_station_is_cleared(TEST_STA_99);
}

// Scenario: A late deauth frame sent to a prior AP does not clear the roamed
// station's authorized state on the current WPA2 AP.
#[tokio::test]
async fn test_deauth_to_prior_ap_does_not_clear_roamed_station_state() {
    // Given a station that associated to an old AP and then roamed and authorized on a new WPA2 AP
    let mut world = ApWorld::new().await;
    world.given_extra_open_ap("OldAP", OLD_BSSID).await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    world.given_station_associated_to_bssid(TEST_STA_94, OLD_BSSID).await;
    world.given_authorized_wpa_station(TEST_STA_94, "WpaAP", "CorrectPassword").await;

    // When the station sends a deauth frame to the prior AP's BSSID
    world.when_station_deauthenticates_from_bssid(TEST_STA_94, OLD_BSSID).await;

    // Then the station remains associated with an active PTK session on the new WPA2 AP
    world.then_station_state_is(TEST_STA_94, world.ap_bssid);
    world.then_station_has_ptk_session(TEST_STA_94, true);
}

// Scenario: Disconnecting and force-disconnecting stations on their current
// WPA2 AP clears each station's association state and PTK session.
#[tokio::test]
async fn test_current_ap_disconnect_and_force_disconnect_clear_station_state() {
    // Given two authorized WPA2 stations on the current AP
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    world.given_authorized_wpa_station(TEST_STA_95, "WpaAP", "CorrectPassword").await;
    world.given_authorized_wpa_station(TEST_STA_96, "WpaAP", "CorrectPassword").await;

    // When one station is force-disconnected and the other is disconnected on the current AP
    world.when_force_disconnect_is_requested_for(TEST_STA_95).await;
    world.when_disconnect_is_requested_for(TEST_STA_96).await;

    // Then both stations are unassociated and have no PTK session
    world.then_unassociated_station_is_cleared(TEST_STA_95);
    world.then_unassociated_station_is_cleared(TEST_STA_96);
}

// Scenario: Deleting an AP sends Deauthentication frames only to its associated stations.
#[tokio::test]
async fn test_delete_ap_sends_deauth_to_associated_stations_only() {
    // Given two stations associated to a WPA2 AP and a third station on another AP
    let mut world = ApWorld::new().await;
    let other_ap = world.given_extra_open_ap("OtherAP", OLD_BSSID).await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let deleted_bssid = world.ap_bssid;
    world.given_station_associated_to_bssid(TEST_STA_94, OLD_BSSID).await;
    world.given_station_is_associated(TEST_STA_95).await;
    world.given_station_is_associated(TEST_STA_96).await;

    // When the WPA2 AP is deleted
    let deauths = world.when_ap_is_deleted_capturing_deauths().await;

    // Then only the deleted AP's stations are deauthenticated and cleared
    then_deauths_match(
        &deauths,
        deleted_bssid,
        &[TEST_STA_95, TEST_STA_96],
        DEAUTH_REASON_STA_LEAVING,
    );
    assert!(!world.shared_keys.has_bssid(&deleted_bssid));
    world.then_unassociated_station_is_cleared(TEST_STA_95);
    world.then_unassociated_station_is_cleared(TEST_STA_96);
    world.then_ap_associations_are(other_ap, &[TEST_STA_94]).await;
    world.then_station_state_is(TEST_STA_94, OLD_BSSID);
}

// Scenario: Deleting and recreating a WPA2 AP with the same SSID deauthenticates the station and
// rotates its PTK on reconnect.
#[tokio::test]
async fn test_recreated_same_ssid_wpa_ap_deauths_and_reauthorizes_station() {
    // Given an authorized WPA2 station and a frame encrypted under its initial PTK
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let bssid = world.ap_bssid;
    world.given_authorized_wpa_station(TEST_STA_99, "WpaAP", "CorrectPassword").await;
    let stale_frame = world.given_frame_encrypted_with_current_ptk(TEST_STA_99);

    // When the AP is deleted, recreated with the same SSID and passphrase, and the station completes
    // a new 4-way handshake
    let deauths = world.when_ap_is_deleted_capturing_deauths().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    world.given_station_is_associated(TEST_STA_99).await;
    let blocked_before_handshake =
        world.shared_keys.is_uplink_port_blocked(&parse_mac(TEST_STA_99), &bssid);
    world.when_station_completes_wpa_handshake(TEST_STA_99, "WpaAP", "CorrectPassword").await;

    // Then deletion emitted Deauthentication, re-association started blocked, the prior PTK frame
    // fails decryption, and the fresh session is authorized
    then_deauths_match(&deauths, bssid, &[TEST_STA_99], DEAUTH_REASON_STA_LEAVING);
    assert!(blocked_before_handshake);
    world.then_encrypted_frame_fails_decryption(&stale_frame);
    world.then_station_port_state_is(TEST_STA_99, bssid, false);
    world.then_station_has_ptk_session(TEST_STA_99, true);
}

// Scenario: Open System Auth seq 1 to a target AP preserves the prior AP's
// association and PTK session before association succeeds.
#[tokio::test]
async fn test_roam_open_auth_seq1_preserves_prior_ap_and_session() {
    // Given a station authorized on OldWpaAP and a second WPA2 AP
    let mut world = ApWorld::new().await;
    let old_id = world.given_old_wpa_ap().await;
    world.given_authorized_wpa_station(TEST_STA_95, "OldWpaAP", "OldPassword").await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let new_bssid = world.ap_bssid;

    // When the station sends Open System Auth seq 1 to the target AP
    world.when_station_sends_open_auth_to_bssid(TEST_STA_95, new_bssid).await;

    // Then OldWpaAP keeps the station's association, BSSID binding, and PTK session
    world.then_ap_associations_are(old_id, &[TEST_STA_95]).await;
    world.then_station_state_is(TEST_STA_95, OLD_BSSID);
    world.then_station_has_ptk_session_on_bssid(TEST_STA_95, OLD_BSSID, true);
}

// Scenario: Completing WPA3-SAE Commit and Confirm authentication with a
// candidate SAE AP preserves the prior AP's association and PTK before Association Request.
#[tokio::test]
async fn test_roam_sae_auth_preserves_prior_ap_and_session() {
    // Given a station authorized on OldWpaAP and a candidate WPA3-SAE AP
    let mut world = ApWorld::new().await;
    let old_id = world.given_old_wpa_ap().await;
    world.given_authorized_wpa_station(TEST_STA_95, "OldWpaAP", "OldPassword").await;
    world.given_a_sae_ap("SaeAP", "SaePassword").await;
    let sae_id = world.primary_ap_id();

    // When the station completes SAE Commit and Confirm authentication on the candidate AP
    world.when_station_completes_sae_auth(TEST_STA_95, "SaePassword").await;

    // Then the candidate AP remains unassociated while OldWpaAP keeps association, open port, and PTK
    world.then_ap_associations_are(sae_id, &[]).await;
    world.then_ap_associations_are(old_id, &[TEST_STA_95]).await;
    world.then_station_port_state_is(TEST_STA_95, OLD_BSSID, false);
    world.then_station_has_ptk_session_on_bssid(TEST_STA_95, OLD_BSSID, true);
}

// Scenario: A MAC-ACL-rejected roam attempt to a target AP preserves the prior
// AP's association and PTK session.
#[tokio::test]
async fn test_roam_acl_rejected_assoc_preserves_prior_ap_and_session() {
    // Given a station authorized on OldWpaAP and a target AP denying its MAC
    let mut world = ApWorld::new().await;
    let old_id = world.given_old_wpa_ap().await;
    world.given_authorized_wpa_station(TEST_STA_95, "OldWpaAP", "OldPassword").await;
    world.given_an_ap_with_acl("DenyAP", MAC_ACL_DENY_MODE, vec![parse_mac(TEST_STA_95)]).await;
    let (deny_id, deny_bssid) = (world.primary_ap_id(), world.ap_bssid);

    // When the station attempts Auth seq 1 and Association Request to the denying AP
    world.when_station_sends_open_auth_to_bssid(TEST_STA_95, deny_bssid).await;
    world.when_station_sends_assoc_req(TEST_STA_95).await;

    // Then the target AP rejects association while OldWpaAP keeps association and PTK
    world
        .then_station_receives_assoc_resp_status(TEST_STA_95, ASSOC_STATUS_UNSPECIFIED_FAILURE)
        .await;
    world.then_ap_associations_are(deny_id, &[]).await;
    world.then_ap_associations_are(old_id, &[TEST_STA_95]).await;
    world.then_station_state_is(TEST_STA_95, OLD_BSSID);
    world.then_station_has_ptk_session_on_bssid(TEST_STA_95, OLD_BSSID, true);
}

// Scenario: Roaming with an accepted Association Request and WPA2 handshake on
// a target AP clears the prior AP's state and installs a PTK on the target AP.
#[tokio::test]
async fn test_roam_accepted_assoc_clears_prior_ap_and_session() {
    // Given a station authorized on OldWpaAP and a second WPA2 AP
    let mut world = ApWorld::new().await;
    let old_id = world.given_old_wpa_ap().await;
    world.given_authorized_wpa_station(TEST_STA_95, "OldWpaAP", "OldPassword").await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let (new_id, new_bssid) = (world.primary_ap_id(), world.ap_bssid);

    // When the station associates to the target AP and completes the WPA2 4-way handshake
    world.given_authorized_wpa_station(TEST_STA_95, "WpaAP", "CorrectPassword").await;

    // Then OldWpaAP's state and PTK are cleared and the station holds an active PTK on WpaAP
    world.then_ap_associations_are(old_id, &[]).await;
    world.then_ap_associations_are(new_id, &[TEST_STA_95]).await;
    world.then_station_port_state_is(TEST_STA_95, new_bssid, false);
    world.then_station_has_ptk_session_on_bssid(TEST_STA_95, OLD_BSSID, false);
    world.then_station_has_ptk_session_on_bssid(TEST_STA_95, new_bssid, true);
}

// Scenario: Roaming via an accepted Association Request while the prior AP's
// 150ms buffered EAPOL M1 is still pending purges the stale queued M1.
#[tokio::test]
async fn test_roam_accepted_assoc_purges_prior_ap_delayed_m1() {
    // Given OldWpaAP, TargetOpenAP, and a station associated to OldWpaAP (queuing a 150ms M1)
    let mut world = ApWorld::new().await;
    let old_id = world.given_old_wpa_ap().await;
    world.given_a_registered_ap("TargetOpenAP").await;
    let (new_id, new_bssid) = (world.primary_ap_id(), world.ap_bssid);
    world.given_station_associated_to_bssid(TEST_STA_95, OLD_BSSID).await;

    // When the station immediately associates to TargetOpenAP inside the 150ms M1 delay window
    world.given_station_is_associated(TEST_STA_95).await;

    // Then OldWpaAP's pending M1 is purged and never transmitted while TargetOpenAP binds the STA
    world.then_no_eap_or_auth_frame_is_received().await;
    world.then_ap_associations_are(old_id, &[]).await;
    world.then_ap_associations_are(new_id, &[TEST_STA_95]).await;
    world.then_station_port_state_is(TEST_STA_95, new_bssid, false);
}

// Scenario: Roaming with an accepted Reassociation Request and WPA2 handshake on
// a target AP replies with Reassociation Response, clears the prior AP's state,
// and installs a PTK on the target AP.
#[tokio::test]
async fn test_roam_accepted_reassoc_clears_prior_ap_and_session() {
    // Given a station authorized on OldWpaAP and a target WPA2 AP (WpaAP)
    let mut world = ApWorld::new().await;
    let old_id = world.given_old_wpa_ap().await;
    world.given_authorized_wpa_station(TEST_STA_95, "OldWpaAP", "OldPassword").await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let (new_id, new_bssid) = (world.primary_ap_id(), world.ap_bssid);

    // When the station reassociates to WpaAP and completes the WPA2 4-way handshake
    world.when_station_sends_reassoc_req_to_bssid(TEST_STA_95, new_bssid, OLD_BSSID).await;
    world.then_station_receives_reassoc_resp_status(TEST_STA_95, ASSOC_STATUS_SUCCESS).await;
    world.when_station_completes_wpa_handshake(TEST_STA_95, "WpaAP", "CorrectPassword").await;

    // Then OldWpaAP's state and PTK are cleared and the station holds an active PTK on WpaAP
    world.then_ap_associations_are(old_id, &[]).await;
    world.then_ap_associations_are(new_id, &[TEST_STA_95]).await;
    world.then_station_port_state_is(TEST_STA_95, new_bssid, false);
    world.then_station_has_ptk_session_on_bssid(TEST_STA_95, OLD_BSSID, false);
    world.then_station_has_ptk_session_on_bssid(TEST_STA_95, new_bssid, true);
}

// Scenario: A MAC-ACL-rejected Reassociation Request replies with a rejected
// Reassociation Response and preserves the prior AP's association and PTK session.
#[tokio::test]
async fn test_roam_acl_rejected_reassoc_preserves_prior_ap_and_session() {
    // Given a station authorized on OldWpaAP and a target AP denying its MAC
    let mut world = ApWorld::new().await;
    let old_id = world.given_old_wpa_ap().await;
    world.given_authorized_wpa_station(TEST_STA_95, "OldWpaAP", "OldPassword").await;
    world.given_an_ap_with_acl("DenyAP", MAC_ACL_DENY_MODE, vec![parse_mac(TEST_STA_95)]).await;
    let (deny_id, deny_bssid) = (world.primary_ap_id(), world.ap_bssid);

    // When the station sends a Reassociation Request to the denying AP
    world.when_station_sends_reassoc_req_to_bssid(TEST_STA_95, deny_bssid, OLD_BSSID).await;

    // Then the target AP rejects reassociation while OldWpaAP keeps association and PTK
    world
        .then_station_receives_reassoc_resp_status(TEST_STA_95, ASSOC_STATUS_UNSPECIFIED_FAILURE)
        .await;
    world.then_ap_associations_are(deny_id, &[]).await;
    world.then_ap_associations_are(old_id, &[TEST_STA_95]).await;
    world.then_station_state_is(TEST_STA_95, OLD_BSSID);
    world.then_station_has_ptk_session_on_bssid(TEST_STA_95, OLD_BSSID, true);
}

// Scenario: Disassociating an authorized WPA2 station clears its AP association,
// SharedKeyStore binding, and PTK session.
#[tokio::test]
async fn test_disassociation_clears_station_state_and_session() {
    // Given an authorized WPA2 station on the current AP
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    let ap_id = world.primary_ap_id();
    world.given_authorized_wpa_station(TEST_STA_99, "WpaAP", "CorrectPassword").await;

    // When the station sends a Disassociation frame to the AP
    world.when_station_disassociates(TEST_STA_99).await;

    // Then the AP association and SharedKeyStore station state are cleared
    world.then_ap_associations_are(ap_id, &[]).await;
    world.then_unassociated_station_is_cleared(TEST_STA_99);
}

// Scenario: Unassociated EAPOL-Start on another Enterprise AP is ignored and keeps port blocked.
#[tokio::test]
async fn test_unassociated_enterprise_eapol_start_keeps_other_ap_blocked() {
    // Given a blocked WPA2 station with M1 drained and an Enterprise AP it is not associated to
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    world.given_station_has_pending_wpa_handshake(TEST_STA_94).await;
    world.given_extra_enterprise_ap("EntAP", ENTERPRISE_BSSID).await;
    // When the unassociated station sends EAPOL-Start to the Enterprise AP's BSSID
    world.when_station_sends_eapol_start_to_bssid(TEST_STA_94, ENTERPRISE_BSSID).await;
    // Then no EAP frame is emitted and the station remains blocked on its associated WPA2 AP
    world.then_station_stays_blocked_without_eapol(TEST_STA_94).await;
}

// Scenario: Broadcast-addr1 EAPOL-Start is ignored and keeps Enterprise port blocked.
#[tokio::test]
async fn test_broadcast_eapol_start_keeps_enterprise_port_blocked() {
    // Given a blocked station associated to an Enterprise AP
    let mut world = ApWorld::new().await;
    world.given_an_enterprise_ap("EntAP").await;
    world.given_station_is_associated(TEST_STA_93).await;
    // When the station sends a broadcast-addr1 EAPOL-Start frame
    world.when_station_sends_eapol_start_to_bssid(TEST_STA_93, [0xff; 6].into()).await;
    // Then no EAP frame is emitted and the controlled port stays blocked
    world.then_station_stays_blocked_without_eapol(TEST_STA_93).await;
}

// Scenario: FromDS=1 EAPOL-Start is ignored and keeps Enterprise port blocked.
#[tokio::test]
async fn test_from_ds_eapol_start_keeps_enterprise_port_blocked() {
    // Given a blocked station associated to an Enterprise AP
    let mut world = ApWorld::new().await;
    world.given_an_enterprise_ap("EntAP").await;
    world.given_station_is_associated(TEST_STA_93).await;
    // When the station sends an EAPOL-Start frame with FromDS=1
    world.when_station_sends_from_ds_eapol_start(TEST_STA_93).await;
    // Then no EAP frame is emitted and the controlled port stays blocked
    world.then_station_stays_blocked_without_eapol(TEST_STA_93).await;
}

// Scenario: Replaying an old AP M4 after roaming does not authorize the new AP.
#[tokio::test]
async fn test_stale_old_ap_m4_after_roam_does_not_authorize_new_ap() {
    // Given a station capturing M4 on OldWpaAP before associating to a new WPA2 AP
    let mut world = ApWorld::new().await;
    world.given_old_wpa_ap().await;
    world.given_station_is_associated(TEST_STA_95).await;
    let old_m4 = world.given_captured_eapol_m4(TEST_STA_95, "OldWpaAP", "OldPassword").await;
    world.given_a_registered_ap_with_wpa("WpaAP", "CorrectPassword").await;
    world.given_station_is_associated(TEST_STA_95).await;
    // When the station replays the stale M4 frame (Addr1 = OLD_BSSID)
    world.when_station_replays_eapol_frame(TEST_STA_95, old_m4).await;
    // Then the new AP keeps the controlled port blocked without installing a PTK session
    world.then_station_port_state_is(TEST_STA_95, world.ap_bssid, true);
    world.then_station_has_ptk_session(TEST_STA_95, false);
}

// Scenario: Creating a WPA2 AP registers its controlled-port flag in SharedKeyStore.
#[tokio::test]
async fn test_wpa_ap_creation_registers_controlled_port_flag() {
    // Given an initialized AP world
    let mut world = ApWorld::new().await;
    // When the default WPA2 AP is created
    world.given_default_wpa_ap("WpaAP", "CorrectPassword").await;
    // Then the default AP requires a controlled port
    world.then_default_ap_requires_controlled_port();
}

// Scenario: Resetting the AP service preserves the default WPA2 AP controlled-port flag.
#[tokio::test]
async fn test_reset_preserves_default_ap_controlled_port_flag() {
    // Given the default WPA2 AP
    let mut world = ApWorld::new().await;
    world.given_default_wpa_ap("WpaAP", "CorrectPassword").await;
    // When the AP service is reset
    world.when_ap_service_is_reset().await;
    // Then the default AP still requires a controlled port
    world.then_default_ap_requires_controlled_port();
}

// Scenario: Resetting the AP service keeps re-associated stations blocked on the default WPA2 AP.
#[tokio::test]
async fn test_reset_blocks_reassociated_station_on_default_wpa_ap() {
    // Given the default WPA2 AP has been reset
    let mut world = ApWorld::new().await;
    world.given_default_wpa_ap("WpaAP", "CorrectPassword").await;
    world.when_ap_service_is_reset().await;
    // When a station authenticates and associates to the default WPA2 AP
    world.when_station_sends_open_auth(parse_mac(TEST_STA_99)).await;
    world.given_station_is_associated(TEST_STA_99).await;
    // Then the station starts with a blocked controlled port
    world.then_station_port_state_is(TEST_STA_99, world.ap_bssid, true);
}

// Scenario: Broadcast and mismatched-BSSID Association Requests do not promote
// a bogus hwsim alias, while a matching unicast request does.
#[tokio::test]
async fn test_assoc_req_hwsim_alias_staging_guards() {
    // Given a registered AP and three association request cases
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap("AssocAP").await;
    let ap_bssid = world.ap_bssid;
    let sta_bcast = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x81]);
    let hw_bcast = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x82]);
    let sta_mismatch = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x83]);
    let hw_mismatch = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x84]);
    let sta_ok = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x86]);
    let hw_ok = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x87]);

    let cases = [
        ("broadcast_addr1", MacAddr::BROADCAST, sta_bcast, ap_bssid, hw_bcast, None),
        ("mismatched_addr3", ap_bssid, sta_mismatch, OLD_BSSID, hw_mismatch, None),
        ("matching_unicast", ap_bssid, sta_ok, ap_bssid, hw_ok, Some(sta_ok)),
    ];
    for (label, addr1, sta, bssid, hwsim, expected) in cases {
        // When the station sends an association request with an hwsim address
        world.when_station_sends_assoc_req_with_hwsim(addr1, sta, bssid, Some(hwsim));
        // Then only the matching unicast request promotes an hwsim alias
        world.then_station_receives_assoc_resp(sta).await;
        assert_eq!(world.shared_keys.resolve_hwsim_alias(&hwsim), expected, "{label}");
    }
}
