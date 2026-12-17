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

use std::net::Ipv6Addr;

use netsim_model::{ChipId, Position};
use netsim_packets::{
    FrameControl, FrameDirection, HwsimCmd, HwsimMsg, IP_P_ICMPV6, IP_P_UDP, Icmpv6Type, Ieee80211,
    MacAddress, MacHeader3Addr, NDP_HOP_LIMIT, PacketBuilder, RouterAdvertisement,
    RouterAdvertisementBuilder, category, ether_type, management_subtype, public_action,
};
use wifi::create_hwsim_msg_from_frame;
use zerocopy::FromBytes;

use crate::world::{
    ALL_NODES_MULTICAST_IPV6, ALL_NODES_MULTICAST_MAC, AP_BSSID, BROADCAST_MAC, FC_PROTECTED_BIT,
    WIFI_CHANNEL_1_FREQ_MHZ, WIFI_CHANNEL_6_FREQ_MHZ, World, build_p2p_mgmt_frame,
    is_ap_background_frame,
};

const FTM_TRIGGER_STOP: u8 = 0;
const FTM_TRIGGER_START: u8 = 1;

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
    world.then_chip_receives_nothing_except_ap_background(0, ap_bssid).await;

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
    world.then_chip_receives_nothing_except_ap_background(0, ap_bssid).await;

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

    // And the station receives no subsequent FTM response frames.
    // Stay beacon-only after the NACK so post-disable RAs still fail (b/597041821).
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
    world.then_chip_receives_nothing_except_ap_background(0, ap_bssid).await;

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
    world.then_chip_receives_nothing_except_ap_background(0, ap_bssid).await;

    // And the frame was forwarded to ApActor instead of intercepted in wifi-actor
    world.then_hostapd_frames_tx_increased_by(1).await;
}

async fn setup_two_stations_and_ap() -> (World, [u8; 6]) {
    let mut world = World::new().await;
    let ap_bssid = setup_two_stations_and_ap_in_world(&mut world, true).await;
    (world, ap_bssid)
}

async fn setup_two_stations_and_ap_in_world(
    world: &mut World,
    ftm_responder_enabled: bool,
) -> [u8; 6] {
    setup_two_stations_in_world(
        world,
        Position { x: STA_POS_X_M, y: STA_POS_Y_M, z: STA_POS_Z_M },
        Position { x: STA_POS_X_M + 10.0, y: STA_POS_Y_M + 15.0, z: STA_POS_Z_M + 20.0 },
    )
    .await;
    let ap_bssid = world
        .given_an_ap_with_ftm(
            ftm_responder_enabled,
            Position { x: AP_POS_X_M, y: AP_POS_Y_M, z: AP_POS_Z_M },
        )
        .await;
    world.when_chip_rx_is_drained(0).await;
    world.when_chip_rx_is_drained(1).await;
    world.when_global_stats_are_captured().await;
    ap_bssid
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
    world.then_chip_receives_nothing_except_ap_background(0, ap_bssid).await;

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
    world.then_chip_receives_nothing_except_ap_background(0, ap_bssid).await;
    world.then_chip_receives_nothing_except_ap_background(1, ap_bssid).await;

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
    world.then_chip_receives_nothing_except_ap_background(0, ap_bssid).await;
    world.then_chip_receives_nothing_except_ap_background(1, ap_bssid).await;

    // And hostapd frames transmitted count is unchanged
    world.then_hostapd_frames_tx_increased_by(0).await;
}

const DISTANCE_M: f32 = 300.0;
const FAR_DISTANCE_M: f32 = 600.0;
const EXPECTED_300M_RTT_PS: u64 = 2_001_384;
const EXPECTED_600M_RTT_PS: u64 = 4_002_769;
const RTT_TOLERANCE_PS: u64 = 100;

async fn setup_two_stations(pos0: Position, pos1: Position) -> World {
    let mut world = World::new().await;
    setup_two_stations_in_world(&mut world, pos0, pos1).await;
    world
}

async fn setup_two_stations_in_world(world: &mut World, pos0: Position, pos1: Position) {
    let _chip0 = world.given_a_chip(1).await;
    let _chip1 = world.given_a_chip(2).await;
    world.then_chip_receives_tx_nack(0).await;
    world.then_chip_receives_tx_nack(1).await;
    world.given_chip_position(0, pos0).await;
    world.given_chip_position(1, pos1).await;
    world.when_chip_rx_is_drained(0).await;
    world.when_chip_rx_is_drained(1).await;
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

// Scenario: Resetting a chip restores its non-default initial position in Medium for FTM
#[tokio::test]
async fn test_reset_restores_initial_position_for_ftm() {
    // Given a chip positioned 300m from a default-origin responder and moved to
    // the origin before resetting
    let mut world = World::new().await;
    world.given_a_chip_at_position(ChipId(1), Position { x: DISTANCE_M, y: 0.0, z: 0.0 }).await;
    world.given_a_chip(2).await;
    world.then_chip_receives_tx_nack(0).await;
    world.then_chip_receives_tx_nack(1).await;

    world.given_chip_position(0, Position::default()).await;
    world.when_chip_rx_is_drained(0).await;
    world.when_chip_rx_is_drained(1).await;

    // When the chip is reset and transmits an FTM request to chip 2
    world.when_chip_is_reset(world.chips[0].id).await;
    world.when_chip_transmits_ftm_request(0, 1).await;

    // Then the initial non-default position is restored for RTT measurement
    world.then_chip_receives_tx_info_ack(0).await;
    world
        .then_chip_receives_ftm_measurement_rtt_ps(0, EXPECTED_300M_RTT_PS, RTT_TOLERANCE_PS)
        .await;
}

const INITIATOR_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
const OTHER_AP_BSSID: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];
const GATEWAY_MAC: [u8; 6] = [0x52, 0x56, 0x00, 0x00, 0x00, 0x02];
const GATEWAY_LINK_LOCAL_IPV6: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
const STATION_LINK_LOCAL_IPV6: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 10);
const GLOBAL_DOC_IPV6: Ipv6Addr = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 2);
const RA_PREFIX_IPV6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0);
const RA_PREFIX_LEN: u8 = 64;
const RA_CUR_HOP_LIMIT: u8 = 64;
const RA_ROUTER_LIFETIME_SECS: u16 = 1800;
const RA_BODY_BUF_LEN: usize = 64;

#[derive(Clone, Copy, Debug)]
struct RaSpec {
    dst_mac: [u8; 6],
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    next_header: u8,
    hop_limit: u8,
    icmpv6_type: u8,
}

impl RaSpec {
    fn build_icmpv6_ethernet(&self, body: &[u8]) -> Vec<u8> {
        let [lifetime_hi, lifetime_lo] = RA_ROUTER_LIFETIME_SECS.to_be_bytes();
        PacketBuilder::new(self.dst_mac, GATEWAY_MAC, ether_type::IPV6)
            .ipv6(self.src_ip.octets(), self.dst_ip.octets(), self.next_header)
            .hop_limit(self.hop_limit)
            .icmpv6(self.icmpv6_type, 0, [RA_CUR_HOP_LIMIT, 0, lifetime_hi, lifetime_lo])
            .payload(body)
    }

    fn build_ra_ethernet(&self) -> Vec<u8> {
        let mut buf = [0u8; RA_BODY_BUF_LEN];
        let len = RouterAdvertisementBuilder::new(&mut buf)
            .expect("RA buffer large enough")
            .build(0, 0, GATEWAY_MAC, RA_PREFIX_IPV6.octets(), RA_PREFIX_LEN)
            .expect("Failed to build RA body");
        self.build_icmpv6_ethernet(&buf[..len])
    }
}

const VALID_RA: RaSpec = RaSpec {
    dst_mac: ALL_NODES_MULTICAST_MAC,
    src_ip: GATEWAY_LINK_LOCAL_IPV6,
    dst_ip: ALL_NODES_MULTICAST_IPV6,
    next_header: IP_P_ICMPV6,
    hop_limit: NDP_HOP_LIMIT,
    icmpv6_type: Icmpv6Type::RouterAdvertisement as u8,
};

fn eth_to_ieee80211(eth: &[u8], bssid: [u8; 6], direction: FrameDirection) -> Ieee80211 {
    Ieee80211::from_ieee8023_qos(eth, MacAddress::new(bssid), direction, true, 1)
        .expect("Failed to convert Ethernet frame to 802.11")
}

fn wrap_hwsim_frame(ieee: &Ieee80211) -> HwsimMsg {
    create_hwsim_msg_from_frame(
        ieee,
        &MacAddress::new(INITIATOR_MAC),
        WIFI_CHANNEL_1_FREQ_MHZ,
        None,
    )
    .expect("Failed to wrap 802.11 frame in HwsimMsg")
}

// Scenario: AP background filter matches only beacons and unsolicited IPv6 RAs from the target AP
#[test]
fn test_ap_background_frame_matches_only_beacons_and_unsolicited_ipv6_ras() {
    // Given candidate HwsimMsg frames covering beacons, a valid unsolicited RA, and near-misses
    let wrap_eth = |eth: &[u8], bssid: [u8; 6], dir: FrameDirection| {
        wrap_hwsim_frame(&eth_to_ieee80211(eth, bssid, dir))
    };
    let from_ap = |eth: &[u8]| wrap_eth(eth, AP_BSSID, FrameDirection::FromAp);
    let ra = |spec: RaSpec| from_ap(&spec.build_ra_ethernet());
    let valid_ra_eth = VALID_RA.build_ra_ethernet();
    let valid_ra_ieee = eth_to_ieee80211(&valid_ra_eth, AP_BSSID, FrameDirection::FromAp);

    let mut tx_info = wrap_hwsim_frame(&valid_ra_ieee);
    tx_info.hwsim_hdr.hwsim_cmd = HwsimCmd::TxInfoFrame;
    let mut protected_bytes = valid_ra_ieee.as_bytes().to_vec();
    let (hdr, _) =
        MacHeader3Addr::mut_from_prefix(&mut protected_bytes).expect("Valid 802.11 MAC header");
    hdr.frame_control = FrameControl::new(hdr.frame_control.get() | FC_PROTECTED_BIT);
    let protected_ra =
        wrap_hwsim_frame(&Ieee80211::decode(&protected_bytes).expect("Valid protected RA frame"));
    let mut truncated_ipv6_eth = valid_ra_eth.clone();
    truncated_ipv6_eth.pop();
    let truncated_ra_body_eth =
        VALID_RA.build_icmpv6_ethernet(&[0u8; size_of::<RouterAdvertisement>() - 1]);
    let ipv4_eth = World::create_ethernet_frame(&GATEWAY_MAC, &ALL_NODES_MULTICAST_MAC, b"ipv4");
    let ap_beacon = wrap_hwsim_frame(&build_p2p_mgmt_frame(
        management_subtype::BEACON,
        BROADCAST_MAC,
        AP_BSSID,
        AP_BSSID,
        &[],
    ));
    let ftm_action = wrap_hwsim_frame(&build_p2p_mgmt_frame(
        management_subtype::ACTION,
        INITIATOR_MAC,
        AP_BSSID,
        AP_BSSID,
        &[category::PUBLIC, public_action::FINE_TIMING_MEASUREMENT],
    ));
    let ns_type = Icmpv6Type::NeighborSolicitation as u8;

    let cases = [
        ("AP beacon", ap_beacon, true),
        ("unsolicited RA", wrap_hwsim_frame(&valid_ra_ieee), true),
        ("FTM Action frame from AP", ftm_action, false),
        ("TxInfoFrame", tx_info, false),
        ("other-BSSID RA", wrap_eth(&valid_ra_eth, OTHER_AP_BSSID, FrameDirection::FromAp), false),
        ("ToAp RA", wrap_eth(&valid_ra_eth, AP_BSSID, FrameDirection::ToAp), false),
        ("protected RA", protected_ra, false),
        ("unicast destination MAC RA", ra(RaSpec { dst_mac: INITIATOR_MAC, ..VALID_RA }), false),
        ("non-IPv6 ethertype to all-nodes MAC", from_ap(&ipv4_eth), false),
        ("truncated IPv6 payload", from_ap(&truncated_ipv6_eth), false),
        ("non-ICMPv6 next header", ra(RaSpec { next_header: IP_P_UDP, ..VALID_RA }), false),
        ("hop limit below 255", ra(RaSpec { hop_limit: NDP_HOP_LIMIT - 1, ..VALID_RA }), false),
        ("non-link-local source IPv6", ra(RaSpec { src_ip: GLOBAL_DOC_IPV6, ..VALID_RA }), false),
        (
            "unicast destination IPv6 RA",
            ra(RaSpec { dst_ip: STATION_LINK_LOCAL_IPV6, ..VALID_RA }),
            false,
        ),
        ("ICMPv6 Neighbor Solicitation", ra(RaSpec { icmpv6_type: ns_type, ..VALID_RA }), false),
        ("truncated RA body", from_ap(&truncated_ra_body_eth), false),
    ];

    // When each frame is classified against AP_BSSID
    // Then only target-AP beacons and valid unsolicited IPv6 RAs match
    for (label, msg, expected) in cases {
        assert_eq!(is_ap_background_frame(&msg, AP_BSSID), expected, "{label}");
    }
}

// Scenario: AP-backed FTM TxInfoFrame ACK check skips a queued unsolicited IPv6 RA
#[tokio::test]
async fn test_station_ranging_to_ap_ack_skips_unsolicited_ipv6_ra() {
    // Given an initiator, a witness station, and an AP with FTM responder disabled
    let mut world = World::new_with_mock_gateway().await;
    let ap_bssid = setup_two_stations_and_ap_in_world(&mut world, false).await;

    // When the gateway injects an unsolicited IPv6 RA and the witness observes it
    // (confirming WifiActor flushed the RA into chip 0's FIFO before the FTM request)
    let ra_eth = VALID_RA.build_ra_ethernet();
    world.when_gateway_injects_downlink_ethernet(ra_eth.clone());
    world.then_chip_receives_ethernet_frame(1, &ra_eth).await;

    // And the initiator transmits an FTM Request to the AP
    world.when_chip_transmits_ftm_request_to_ap(0, ap_bssid, FTM_TRIGGER_START).await;

    // Then the initiator receives its TxInfoFrame ACK past the queued RA
    world.then_chip_receives_ap_tx_info_ack(0, ap_bssid).await;
}

// Scenario: AP-backed FTM quiet window ignores an unsolicited IPv6 RA from the AP
#[tokio::test]
async fn test_station_ranging_to_ap_quiet_window_ignores_unsolicited_ipv6_ra() {
    // Given an initiator, a witness station, and an AP with FTM responder disabled
    let mut world = World::new_with_mock_gateway().await;
    let ap_bssid = setup_two_stations_and_ap_in_world(&mut world, false).await;

    // When the gateway injects an unsolicited IPv6 RA and the witness observes it
    let ra_eth = VALID_RA.build_ra_ethernet();
    world.when_gateway_injects_downlink_ethernet(ra_eth.clone());
    world.then_chip_receives_ethernet_frame(1, &ra_eth).await;

    // Then the initiator's AP-backed quiet window succeeds without failing on the RA
    world.then_chip_receives_nothing_except_ap_background(0, ap_bssid).await;
}
