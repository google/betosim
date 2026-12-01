// Copyright 2024 The Android Open Source Project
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

// ============================================================================
// Feature: Fine Timing Measurement (FTM) Responder
// ============================================================================

use netsim_packets::SIFS_DURATION_PICOSECONDS;

use crate::world::ApWorld;

const FTM_TRIGGER_STOP: u8 = 0;
const FTM_TRIGGER_START: u8 = 1;
const FIRST_DIALOG_TOKEN: u8 = 1;
const FINAL_DIALOG_TOKEN: u8 = 0;

// Scenario: FTM Ranging Exchange
#[tokio::test]
async fn test_ftm_ranging_exchange() {
    let mut world = ApWorld::new().await;

    // Given a registered AP with FTM Responder enabled
    let station_mac = world.given_a_registered_ftm_ap(true).await;
    world.then_beacon_is_received("ftm_test_ap").await;

    // When a Station sends a Fine Timing Measurement (FTM) Request
    world.when_station_sends_ftm_request(station_mac, FTM_TRIGGER_START).await;

    // Then the AP responds with an FTM Initial Frame (Ack)
    world.then_station_receives_initial_ftm_frame(station_mac, FIRST_DIALOG_TOKEN).await;

    // And the AP follows up with an FTM Frame containing exact 0ps-fallback TOD/TOA timestamps
    world
        .then_station_receives_ftm_measurement(
            station_mac,
            FINAL_DIALOG_TOKEN,
            FIRST_DIALOG_TOKEN,
            SIFS_DURATION_PICOSECONDS,
        )
        .await;
}

// Scenario: FTM Request ignored when FTM responder is disabled
#[tokio::test]
async fn test_ftm_request_ignored_when_responder_disabled() {
    let mut world = ApWorld::new().await;

    // Given a registered AP with FTM Responder disabled
    let station_mac = world.given_a_registered_ftm_ap(false).await;
    world.then_beacon_is_received("ftm_test_ap").await;

    // When a Station sends an FTM Request with Trigger=1
    world.when_station_sends_ftm_request(station_mac, FTM_TRIGGER_START).await;

    // Then no FTM response frame is emitted
    world.then_no_ftm_frame_is_received().await;
}

// Scenario: FTM Request ignored when trigger is stop (0)
#[tokio::test]
async fn test_ftm_request_ignored_when_trigger_is_stop() {
    let mut world = ApWorld::new().await;

    // Given a registered AP with FTM Responder enabled
    let station_mac = world.given_a_registered_ftm_ap(true).await;
    world.then_beacon_is_received("ftm_test_ap").await;

    // When a Station sends an FTM Request with Trigger=0
    world.when_station_sends_ftm_request(station_mac, FTM_TRIGGER_STOP).await;

    // Then no FTM response frame is emitted
    world.then_no_ftm_frame_is_received().await;
}

// Scenario: Truncated FTM Request missing trigger byte is ignored
#[tokio::test]
async fn test_ftm_request_ignored_when_trigger_byte_missing() {
    let mut world = ApWorld::new().await;

    // Given a registered AP with FTM Responder enabled
    let station_mac = world.given_a_registered_ftm_ap(true).await;
    world.then_beacon_is_received("ftm_test_ap").await;

    // When a Station sends an FTM Request frame without a trigger byte
    world.when_station_sends_truncated_ftm_request(station_mac).await;

    // Then no FTM response frame is emitted
    world.then_no_ftm_frame_is_received().await;
}
