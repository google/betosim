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

use netsim_model::Position;
use netsim_packets::{
    DataSubType, FRAME_CONTROL_ACTION, FrameControl, FrameType, Ieee80211, MacAddress,
    MacHeader3Addr, SIFS_DURATION_PICOSECONDS, SequenceControl, category, decode_timestamp_48bit,
    public_action,
};
use wifi_actor::{WifiPosition, handle_ftm_request};
use zerocopy::IntoBytes;

use crate::world::{WIFI_CHANNEL_6_FREQ_MHZ, World, decode_ftm_response};

const INITIATOR_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
const RESPONDER_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
const FTM_TRIGGER_STOP: u8 = 0;
const FTM_TRIGGER_START: u8 = 1;

fn build_ftm_frame(frame_control: FrameControl) -> Ieee80211 {
    let header = MacHeader3Addr {
        frame_control,
        duration_id: zerocopy::U16::new(0),
        addr1: MacAddress::from(RESPONDER_MAC),
        addr2: MacAddress::from(INITIATOR_MAC),
        addr3: MacAddress::from(RESPONDER_MAC),
        sequence_control: SequenceControl::new(0),
    };
    let body = [category::PUBLIC, public_action::FTM_REQUEST, FTM_TRIGGER_START];
    let frame_bytes = [header.as_bytes(), &body].concat();
    Ieee80211::decode(&frame_bytes).expect("Failed to decode Ieee80211")
}

// Scenario: Direct FTM request handling computes RTT from 300m distance
#[test]
fn test_handle_ftm_request() {
    // Given an initiator at the origin and a responder at (300.0, 0.0, 0.0)
    // c = 299,792,458 m/s -> 300m / c ~= 1.000692 us -> RTT ~= 2,001,384 ps.
    let initiator_pos = WifiPosition::default();
    let responder_pos = WifiPosition { x: DISTANCE_M, y: 0.0, z: 0.0 };

    // And a valid Public Action FTM Request frame with trigger 1
    let packet = build_ftm_frame(FrameControl::new(FRAME_CONTROL_ACTION));

    // When handle_ftm_request is called
    let responses = handle_ftm_request(&packet, &initiator_pos, &responder_pos)
        .expect("Should return responses");

    // Then two response frames (Initial + Measurement) are generated
    assert_eq!(responses.len(), 2);

    // And the second frame contains the Fine Timing Measurement action
    let (_mac, ftm) = decode_ftm_response(&responses[1], "FTM measurement");

    // And the timestamps in the measurement frame reflect the distance-based RTT
    let t1 = decode_timestamp_48bit(&ftm.tod);
    let t4 = decode_timestamp_48bit(&ftm.toa);

    // Per IEEE 802.11mc §11.24.6, RTT = (t4 - t1) - (t3 - t2)
    // where (t3 - t2) is SIFS.
    let rtt = (t4 - t1) - SIFS_DURATION_PICOSECONDS;
    let diff = rtt.abs_diff(EXPECTED_300M_RTT_PS);

    assert!(diff < RTT_TOLERANCE_PS, "RTT {rtt} too far from expected {EXPECTED_300M_RTT_PS}");
}

const STA_POS_X_M: f32 = 10.0;
const STA_POS_Y_M: f32 = 20.0;
const STA_POS_Z_M: f32 = 30.0;
const AP_POS_X_M: f32 = 40.0;
const AP_POS_Y_M: f32 = 60.0;
const AP_POS_Z_M: f32 = 150.0;
/// Expected two-way RTT in picoseconds for station at (10, 20, 30) and AP at (40, 60, 150):
/// sqrt(30^2 + 40^2 + 120^2) = 130.0 m
/// floor(d / c * 1e12) = 433_633 ps -> 2 * 433_633 ps = 867_266 ps
const EXPECTED_AP_RTT_PS: u64 = 867_266;
/// Integer picosecond truncation bound during one-way ToF conversion (<= 2 ps).
const FTM_TOF_TRUNCATION_TOLERANCE_PS: u64 = 2;

enum ApFtmSetup {
    ResponderEnabled,
    ResponderDisabled,
    ApDisabled,
    InitiatorDisabled,
}

async fn setup_station_and_ap(setup: ApFtmSetup) -> (World, [u8; 6]) {
    let mut world = World::new().await;
    let _chip0 = world.given_a_chip(1).await;
    world.then_chip_receives_tx_nack(0).await;
    world.given_chip_position(0, Position { x: STA_POS_X_M, y: STA_POS_Y_M, z: STA_POS_Z_M }).await;
    if matches!(setup, ApFtmSetup::InitiatorDisabled) {
        world.given_chip_is_disabled(0).await;
    }
    let ftm_responder_enabled = !matches!(setup, ApFtmSetup::ResponderDisabled);
    let ap_bssid = world
        .given_an_ap_with_ftm(
            ftm_responder_enabled,
            Position { x: AP_POS_X_M, y: AP_POS_Y_M, z: AP_POS_Z_M },
        )
        .await;
    if matches!(setup, ApFtmSetup::ApDisabled) {
        world.given_ftm_ap_is_disabled().await;
    }
    world.when_chip_rx_is_drained(0).await;
    world.when_global_stats_are_captured().await;
    (world, ap_bssid)
}

// Scenario: A station performs 802.11mc FTM ranging to an AP with responder enabled
#[tokio::test]
async fn test_station_ranging_to_ap_responder_enabled() {
    // Given a station at (10.0, 20.0, 30.0) and an AP with FTM responder enabled at (40.0, 60.0, 150.0)
    let (mut world, ap_bssid) = setup_station_and_ap(ApFtmSetup::ResponderEnabled).await;

    // When the station transmits an FTM Request frame with trigger 1 to the AP
    world.when_chip_transmits_ftm_request_to_ap(0, ap_bssid, FTM_TRIGGER_START).await;

    // Then the station receives an immediate TxInfoFrame ACK
    world.then_chip_receives_ap_tx_info_ack(0, ap_bssid).await;

    // And the station receives initial and measurement FTM response frames with accurate RTT
    world
        .then_chip_receives_ftm_responses_from_ap(
            0,
            ap_bssid,
            EXPECTED_AP_RTT_PS,
            FTM_TOF_TRUNCATION_TOLERANCE_PS,
        )
        .await;

    // And hostapd frames transmitted count is unchanged (FTM intercepted, not forwarded to AP)
    world.then_hostapd_frames_tx_increased_by(0).await;
}

// Scenario: A station attempts FTM ranging to an AP with responder disabled
#[tokio::test]
async fn test_station_ranging_to_ap_responder_disabled() {
    // Given a station at (10.0, 20.0, 30.0) and an AP with FTM responder disabled at (40.0, 60.0, 150.0)
    let (mut world, ap_bssid) = setup_station_and_ap(ApFtmSetup::ResponderDisabled).await;

    // When the station transmits an FTM Request frame with trigger 1 to the AP
    world.when_chip_transmits_ftm_request_to_ap(0, ap_bssid, FTM_TRIGGER_START).await;

    // Then the station receives an immediate TxInfoFrame ACK
    world.then_chip_receives_ap_tx_info_ack(0, ap_bssid).await;

    // And the station receives no subsequent FTM response frames
    world.then_chip_receives_nothing_except_ap_beacons(0, ap_bssid).await;

    // And hostapd frames transmitted count is unchanged
    world.then_hostapd_frames_tx_increased_by(0).await;
}

// Scenario: A station sends an FTM Request with trigger 0 to terminate ranging
#[tokio::test]
async fn test_station_ranging_to_ap_trigger_zero() {
    // Given a station at (10.0, 20.0, 30.0) and an AP with FTM responder enabled at (40.0, 60.0, 150.0)
    let (mut world, ap_bssid) = setup_station_and_ap(ApFtmSetup::ResponderEnabled).await;

    // When the station transmits an FTM Request frame with trigger 0 to the AP
    world.when_chip_transmits_ftm_request_to_ap(0, ap_bssid, FTM_TRIGGER_STOP).await;

    // Then the station receives an immediate TxInfoFrame ACK
    world.then_chip_receives_ap_tx_info_ack(0, ap_bssid).await;

    // And the station receives no subsequent FTM response frames
    world.then_chip_receives_nothing_except_ap_beacons(0, ap_bssid).await;

    // And hostapd frames transmitted count is unchanged
    world.then_hostapd_frames_tx_increased_by(0).await;
}

// Scenario: A station attempts FTM ranging to a disabled AP
#[tokio::test]
async fn test_station_ranging_to_disabled_ap() {
    // Given a station at (10.0, 20.0, 30.0) and a disabled AP at (40.0, 60.0, 150.0)
    let (mut world, ap_bssid) = setup_station_and_ap(ApFtmSetup::ApDisabled).await;

    // When the station transmits an FTM Request frame with trigger 1 to the AP
    world.when_chip_transmits_ftm_request_to_ap(0, ap_bssid, FTM_TRIGGER_START).await;

    // Then the station receives an unacked TxInfoFrame (NACK)
    world.then_chip_receives_ap_tx_info_nack(0, ap_bssid).await;

    // And the station receives no subsequent FTM response frames
    world.then_chip_receives_nothing_except_ap_beacons(0, ap_bssid).await;

    // And hostapd frames transmitted count is unchanged
    world.then_hostapd_frames_tx_increased_by(0).await;
}

// Scenario: A station transmits a truncated 26-byte FTM Request frame to an enabled FTM AP
#[tokio::test]
async fn test_station_truncated_ftm_request_to_ap_does_not_fall_through() {
    // Given a station at (10.0, 20.0, 30.0) and an AP with FTM responder enabled at (40.0, 60.0, 150.0)
    let (mut world, ap_bssid) = setup_station_and_ap(ApFtmSetup::ResponderEnabled).await;

    // When the station transmits a truncated 26-byte FTM Request without trigger byte to the AP
    world.when_chip_transmits_truncated_ftm_request_to_ap(0, ap_bssid).await;

    // Then the station receives an immediate TxInfoFrame ACK
    world.then_chip_receives_ap_tx_info_ack(0, ap_bssid).await;

    // And the station receives no subsequent FTM response frames
    world.then_chip_receives_nothing_except_ap_beacons(0, ap_bssid).await;

    // And hostapd frames transmitted count is unchanged
    world.then_hostapd_frames_tx_increased_by(0).await;
}

// Scenario: A disabled station attempts FTM ranging to an enabled AP
#[tokio::test]
async fn test_station_ranging_to_ap_initiator_chip_disabled() {
    // Given a disabled station at (10.0, 20.0, 30.0) and an AP with FTM responder enabled at (40.0, 60.0, 150.0)
    let (mut world, ap_bssid) = setup_station_and_ap(ApFtmSetup::InitiatorDisabled).await;

    // When the station transmits an FTM Request frame with trigger 1 to the AP
    world.when_chip_transmits_ftm_request_to_ap(0, ap_bssid, FTM_TRIGGER_START).await;

    // Then the station receives an unacked TxInfoFrame (NACK)
    world.then_chip_receives_tx_info_nack(0).await;

    // And the station receives no subsequent FTM response frames
    world.then_chip_receives_nothing(0).await;

    // And hostapd frames transmitted count is unchanged
    world.then_hostapd_frames_tx_increased_by(0).await;
}

// Scenario: An undecrypted Protected Management Action frame to an FTM AP is not answered with FTM
#[tokio::test]
async fn test_station_protected_action_frame_to_ap_emits_no_ftm_responses() {
    // Given a station at (10.0, 20.0, 30.0) and an AP with FTM responder enabled at (40.0, 60.0, 150.0)
    let (mut world, ap_bssid) = setup_station_and_ap(ApFtmSetup::ResponderEnabled).await;

    // When the station transmits an undecrypted Protected Management Action frame with FTM bytes
    world.when_chip_transmits_protected_action_frame_to_ap(0, ap_bssid).await;

    // Then the station receives an immediate TxInfoFrame ACK
    world.then_chip_receives_ap_tx_info_ack(0, ap_bssid).await;

    // And the station receives no FTM response frames
    world.then_chip_receives_nothing_except_ap_beacons(0, ap_bssid).await;

    // And the frame was forwarded to ApActor instead of intercepted in wifi-actor
    world.then_hostapd_frames_tx_increased_by(1).await;
}

async fn setup_two_stations_and_ap() -> (World, [u8; 6]) {
    let mut world = setup_two_stations(
        Position { x: STA_POS_X_M, y: STA_POS_Y_M, z: STA_POS_Z_M },
        Position { x: STA_POS_X_M + 10.0, y: STA_POS_Y_M + 15.0, z: STA_POS_Z_M + 20.0 },
    )
    .await;
    let ap_bssid = world
        .given_an_ap_with_ftm(true, Position { x: AP_POS_X_M, y: AP_POS_Y_M, z: AP_POS_Z_M })
        .await;
    world.when_chip_rx_is_drained(0).await;
    world.when_chip_rx_is_drained(1).await;
    world.when_global_stats_are_captured().await;
    (world, ap_bssid)
}

// Scenario: Broadcast FTM Request to AP BSSID is ACKed without forwarding or FTM responses
#[tokio::test]
async fn test_station_broadcast_ftm_request_emits_no_responses() {
    // Given a station and an AP with FTM responder enabled
    let (mut world, ap_bssid) = setup_station_and_ap(ApFtmSetup::ResponderEnabled).await;

    // When the station transmits a broadcast FTM Request (addr1=ff:ff:ff:ff:ff:ff, addr3=ap_bssid)
    world.when_chip_transmits_broadcast_ftm_request_to_ap(0, ap_bssid, FTM_TRIGGER_START).await;

    // Then the station receives an immediate TxInfoFrame ACK
    world.then_chip_receives_ap_tx_info_ack(0, ap_bssid).await;

    // And the station receives no FTM response frames
    world.then_chip_receives_nothing_except_ap_beacons(0, ap_bssid).await;

    // And hostapd frames transmitted count is unchanged (suppressed before ApActor forwarding)
    world.then_hostapd_frames_tx_increased_by(0).await;
}

// Scenario: Management Action FTM Request with FromDS=1 emits no FTM responses or unicast flooding
#[tokio::test]
async fn test_station_from_ds_ftm_request_emits_no_responses_or_flooding() {
    // Given two registered stations and an AP with FTM responder enabled
    let (mut world, ap_bssid) = setup_two_stations_and_ap().await;

    // When chip 0 transmits a FromDS=1 Action FTM Request (addr1=ap_bssid, addr2=ap_bssid, addr3=chip0_mac)
    world.when_chip_transmits_from_ds_ftm_request_to_ap(0, ap_bssid, FTM_TRIGGER_START).await;

    // Then chip 0 receives an immediate TxInfoFrame ACK
    world.then_chip_receives_ap_tx_info_ack(0, ap_bssid).await;

    // And neither chip 0 nor chip 1 receives any FTM response or flooded unicast frame
    world.then_chip_receives_nothing_except_ap_beacons(0, ap_bssid).await;
    world.then_chip_receives_nothing_except_ap_beacons(1, ap_bssid).await;

    // And the frame bypassed wifi-actor FTM interception and was rejected by ApActor
    world.then_hostapd_frames_tx_increased_by(1).await;
}

// Scenario: FTM Request to AP with spoofed source MAC belonging to another chip is NACKed with no responses
#[tokio::test]
async fn test_station_spoofed_source_mac_ftm_request_to_ap_emits_no_responses() {
    // Given two registered stations and an AP with FTM responder enabled
    let (mut world, ap_bssid) = setup_two_stations_and_ap().await;

    // When chip 0 transmits an FTM Request to ap_bssid spoofing chip 1's MAC in addr2
    world.when_chip_transmits_spoofed_ftm_request_to_ap(0, 1, ap_bssid, FTM_TRIGGER_START).await;

    // Then chip 0 receives an unacked TxInfoFrame (NACK)
    world.then_chip_receives_ap_tx_info_nack(0, ap_bssid).await;

    // And neither chip 0 nor victim chip 1 receives any injected FTM response frames
    world.then_chip_receives_nothing_except_ap_beacons(0, ap_bssid).await;
    world.then_chip_receives_nothing_except_ap_beacons(1, ap_bssid).await;

    // And hostapd frames transmitted count is unchanged
    world.then_hostapd_frames_tx_increased_by(0).await;
}

const DISTANCE_M: f32 = 300.0;
const FAR_DISTANCE_M: f32 = 600.0;
const EXPECTED_300M_RTT_PS: u64 = 2_001_384;
const EXPECTED_600M_RTT_PS: u64 = 4_002_769;
const RTT_TOLERANCE_PS: u64 = 100;
const FC_TYPE_SHIFT: u16 = 2;
const FC_SUBTYPE_SHIFT: u16 = 4;

// Scenario: handle_ftm_request ignores non-Management frames (e.g. Data frames)
// even when their subtype matches Action and payload begins with FTM Request bytes
#[test]
fn test_handle_ftm_request_ignores_non_mgmt_frame_with_action_subtype() {
    // Given an initiator at the origin and a responder at (300.0, 0.0, 0.0)
    let initiator_pos = WifiPosition::default();
    let responder_pos = WifiPosition { x: DISTANCE_M, y: 0.0, z: 0.0 };

    // And a station-to-station Data packet with Action subtype carrying FTM Request bytes
    let fc_val = ((FrameType::Data as u16) << FC_TYPE_SHIFT)
        | (u16::from(u8::from(DataSubType::QosCfAck)) << FC_SUBTYPE_SHIFT);
    let packet = build_ftm_frame(FrameControl::new(fc_val));

    // When handle_ftm_request is called on the non-Management frame
    let responses = handle_ftm_request(&packet, &initiator_pos, &responder_pos);

    // Then handle_ftm_request rejects the non-Management frame and returns None
    assert!(
        responses.is_none(),
        "handle_ftm_request should return None for non-management frame with Action subtype"
    );
}

async fn setup_two_stations(pos0: Position, pos1: Position) -> World {
    let mut world = World::new().await;
    let _chip0 = world.given_a_chip(1).await;
    let _chip1 = world.given_a_chip(2).await;
    world.then_chip_receives_tx_nack(0).await;
    world.then_chip_receives_tx_nack(1).await;
    world.given_chip_position(0, pos0).await;
    world.given_chip_position(1, pos1).await;
    world.when_chip_rx_is_drained(0).await;
    world.when_chip_rx_is_drained(1).await;
    world
}

async fn assert_ftm_disabled_chip_nacks_and_drops_responses(disabled_chip_idx: usize) {
    // Given two provisioned Wi-Fi stations separated by DISTANCE_M with streams cleared
    let mut world =
        setup_two_stations(Position::default(), Position { x: DISTANCE_M, y: 0.0, z: 0.0 }).await;

    // And the target station is disabled
    world.given_chip_is_disabled(disabled_chip_idx).await;

    // When the initiator station transmits an FTM Request to the peer station
    world.when_chip_transmits_ftm_request(0, 1).await;

    // Then the initiator receives an unacked TxInfoFrame (NACK)
    world.then_chip_receives_tx_info_nack(0).await;

    // And the initiator receives no subsequent FTM response frames
    world.then_chip_receives_nothing(0).await;

    // And the peer station receives nothing
    world.then_chip_receives_nothing(1).await;
}

// Scenario: WifiActor intercepts Management Action FTM Request between two chips
// and generates simulated FTM measurement responses without forwarding to responder
#[tokio::test]
async fn test_wifi_actor_ftm_request_interception() {
    // Given two provisioned Wi-Fi stations at origin and (300.0, 0.0, 0.0) with streams cleared
    let mut world =
        setup_two_stations(Position::default(), Position { x: DISTANCE_M, y: 0.0, z: 0.0 }).await;

    // When the initiator transmits an FTM Request to the responder
    world.when_chip_transmits_ftm_request(0, 1).await;

    // Then the initiator receives an immediate TxInfoFrame ACK
    world.then_chip_receives_tx_info_ack(0).await;

    // And the initiator receives simulated FTM measurement responses with ~2,001,384 ps RTT
    world
        .then_chip_receives_ftm_responses_from_peer(0, 1, EXPECTED_300M_RTT_PS, RTT_TOLERANCE_PS)
        .await;

    // And the responder receives nothing (interception suppressed forwarding)
    world.then_chip_receives_nothing(1).await;
}

// Scenario: A station attempts FTM ranging to a disabled peer station
#[tokio::test]
async fn test_ftm_request_peer_chip_disabled_nacks_and_drops_responses() {
    assert_ftm_disabled_chip_nacks_and_drops_responses(1).await;
}

// Scenario: A disabled initiator station attempts FTM ranging to an enabled peer station
#[tokio::test]
async fn test_ftm_request_initiator_chip_disabled_nacks_and_drops_responses() {
    assert_ftm_disabled_chip_nacks_and_drops_responses(0).await;
}

// Scenario: FTM Request to an off-channel peer station is NACKed with no responses
#[tokio::test]
async fn test_ftm_request_off_channel_peer_nacks_and_drops_responses() {
    // Given two provisioned Wi-Fi stations on channel 1 separated by DISTANCE_M
    let mut world =
        setup_two_stations(Position::default(), Position { x: DISTANCE_M, y: 0.0, z: 0.0 }).await;

    // And the responder station tunes its radio to channel 6
    world.when_chip_sends_beacon(1, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(1).await;
    world.then_chip_receives_beacon(0).await;
    world.then_chip_receives_beacon(1).await;

    // When the initiator station transmits an FTM Request to the responder on channel 1
    world.when_chip_transmits_ftm_request(0, 1).await;

    // Then the initiator receives an unacked TxInfoFrame (NACK)
    world.then_chip_receives_tx_info_nack(0).await;

    // And the initiator receives no subsequent FTM response frames
    world.then_chip_receives_nothing(0).await;

    // And the responder receives nothing
    world.then_chip_receives_nothing(1).await;
}

// Scenario: A station sends a Trigger=0 FTM stop request to terminate the burst
#[tokio::test]
async fn test_ftm_request_trigger_zero_acks_without_responses() {
    // Given two provisioned Wi-Fi stations separated by DISTANCE_M with streams cleared
    let mut world =
        setup_two_stations(Position::default(), Position { x: DISTANCE_M, y: 0.0, z: 0.0 }).await;

    // When the initiator station transmits a Trigger=0 FTM stop request
    world.when_chip_transmits_ftm_stop_request(0, 1).await;

    // Then the initiator receives an immediate TxInfoFrame ACK
    world.then_chip_receives_tx_info_ack(0).await;

    // And the initiator receives no FTM response frames
    world.then_chip_receives_nothing(0).await;

    // And the responder receives nothing
    world.then_chip_receives_nothing(1).await;
}

// Scenario: FTM RTT measurement scales accurately with chip distance (600m)
#[tokio::test]
async fn test_ftm_request_rtt_scales_with_distance() {
    // Given two provisioned Wi-Fi stations at origin and (0.0, 600.0, 0.0) with streams cleared
    let mut world =
        setup_two_stations(Position::default(), Position { x: 0.0, y: FAR_DISTANCE_M, z: 0.0 })
            .await;

    // When the initiator transmits an FTM Request to the responder
    world.when_chip_transmits_ftm_request(0, 1).await;

    // Then the initiator receives an immediate TxInfoFrame ACK
    world.then_chip_receives_tx_info_ack(0).await;

    // And the initiator receives simulated FTM measurement responses with ~4,002,769 ps RTT
    world
        .then_chip_receives_ftm_measurement_rtt_ps(0, EXPECTED_600M_RTT_PS, RTT_TOLERANCE_PS)
        .await;
}

// Scenario: FTM distance is zero (co-located chips) -> RTT is 0 ps
#[tokio::test]
async fn test_wifi_actor_ftm_zero_distance_returns_zero_rtt() {
    assert_ftm_rtt_zero_for_initiator(Position::default()).await;
}

// Scenario: FTM initiator position has NaN -> RTT is clamped to 0 ps
#[tokio::test]
async fn test_wifi_actor_ftm_nan_position_clamps_rtt_to_zero() {
    assert_ftm_rtt_zero_for_initiator(Position { x: f32::NAN, y: 0.0, z: 0.0 }).await;
}

// Scenario: FTM initiator position has positive Infinity -> RTT is clamped to 0 ps
#[tokio::test]
async fn test_wifi_actor_ftm_positive_infinity_position_clamps_rtt_to_zero() {
    assert_ftm_rtt_zero_for_initiator(Position { x: f32::INFINITY, y: 0.0, z: 0.0 }).await;
}

// Scenario: FTM initiator position has negative Infinity -> RTT is clamped to 0 ps
#[tokio::test]
async fn test_wifi_actor_ftm_negative_infinity_position_clamps_rtt_to_zero() {
    assert_ftm_rtt_zero_for_initiator(Position { x: f32::NEG_INFINITY, y: 0.0, z: 0.0 }).await;
}

async fn assert_ftm_rtt_zero_for_initiator(initiator_pos: Position) {
    // Given two provisioned Wi-Fi stations at initiator_pos and origin with streams cleared
    let mut world = setup_two_stations(initiator_pos, Position::default()).await;

    // When the initiator transmits an FTM Request to the responder
    world.when_chip_transmits_ftm_request(0, 1).await;

    // Then the initiator receives an immediate TxInfoFrame ACK
    world.then_chip_receives_tx_info_ack(0).await;

    // And the initiator receives FTM responses with 0 ps RTT
    world.then_chip_receives_ftm_measurement_rtt_ps(0, 0, 0).await;

    // And the responder receives nothing
    world.then_chip_receives_nothing(1).await;
}
