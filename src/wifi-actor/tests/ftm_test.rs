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
use wifi_actor::handle_ftm_request;
use zerocopy::IntoBytes;

use crate::world::{WIFI_CHANNEL_6_FREQ_MHZ, World, decode_ftm_response};

const INITIATOR_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
const RESPONDER_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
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
    let initiator_pos = Position::default();
    let responder_pos = Position { x: DISTANCE_M, y: 0.0, z: 0.0 };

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

    assert!(diff < RTT_TOLERANCE_PS, "RTT {} too far from expected {}", rtt, EXPECTED_300M_RTT_PS);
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
    let initiator_pos = Position::default();
    let responder_pos = Position { x: DISTANCE_M, y: 0.0, z: 0.0 };

    // And a station-to-station Data packet with Action subtype carrying FTM Request bytes
    let fc_val = ((FrameType::Data as u16) << FC_TYPE_SHIFT)
        | ((u8::from(DataSubType::QosCfAck) as u16) << FC_SUBTYPE_SHIFT);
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
