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

use link_actor::err::Code;
use link_api::LinkId;
use netsim_model::ChipId;

use crate::world::World;

// Feature: Link Update
//
//   As a client
//   I want to update link properties (e.g. RSSI)
//   So that simulation state reflects changes

// Scenario: Successfully update link RSSI
//
//   Given a link exists
//   When request to update the link's RSSI
//   Then the link reflects the new RSSI value
#[tokio::test]
async fn test_update_link_rssi() {
    // Given
    let world = World::new().await;
    world.given_default_chips().await;
    let link_id = world.when_create_link(ChipId(1), ChipId(2), -50).await.unwrap();

    // When
    let update_result = world.when_update_link(link_id, -70).await;

    // Then
    assert!(update_result.is_ok());
    let links = world.client.list().await.unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].id, link_id);
    assert_eq!(links[0].rssi, -70);
}

// Scenario: Fail to update non-existent link
//
//   Given the link actor is running
//   When request to update a non-existent link
//   Then the update fails
#[tokio::test]
async fn test_update_missing_link_fails() {
    // Given
    let world = World::new().await;
    let missing_id = LinkId(999);

    // When
    let result = world.when_update_link(missing_id, -70).await;

    // Then
    assert!(result.is_err());
}

// Scenario: Chip client update failure records LinkUpdateFailed
//
//   Given a Link Actor with a mock chip client failing on update
//   And an isolated ErrorStatsTable attached to the current thread
//   And default chips are added
//   When a link is created triggering propagation updates to the chips
//   Then link creation succeeds and LinkUpdateFailed (26800) is recorded
#[tokio::test(flavor = "current_thread")]
async fn test_link_update_failure_records_error_code() {
    // Given
    let world = World::new_with_failing_update().await;
    let (table, _guard) = world.given_isolated_error_stats();
    world.given_default_chips().await;

    // When
    let create_result = world.when_create_link(ChipId(1), ChipId(2), -50).await;

    // Then
    world.then_link_created(create_result);
    world.then_error_stats_recorded_once(&table, Code::LinkUpdateFailed as u32);
    world.teardown().await;
}

// Scenario: Disconnect race with ChipNotFound records no error stats
//
//   Given a Link Actor with a mock chip client returning
//     ServiceError(MockChipServiceError(ChipNotFound))
//   And an isolated ErrorStatsTable attached to the current thread
//   And default chips and a link from ChipId(1) to ChipId(2) exist
//   When NotifyChipRemoved is dispatched for receiver ChipId(2)
//   Then ChipId(1) link update is attempted and 0 error stats are recorded
#[tokio::test(flavor = "current_thread")]
async fn test_link_update_disconnect_race_records_no_error_stats() {
    // Given
    let world = World::new_with_disconnect_update().await;
    let (table, _guard) = world.given_isolated_error_stats();
    world.given_default_chips().await;
    world.given_link(ChipId(1), ChipId(2), -50).await;

    // When
    world.when_notify_chip_removed(ChipId(2)).await;

    // Then
    world.then_update_attempted();
    world.then_no_error_stats_recorded(&table);
    world.teardown().await;
}

// Scenario: Mid-session ActorClosed without shutdown records LinkUpdateFailed
//
//   Given a Link Actor with a mock chip client returning ActorClosed
//   And an isolated ErrorStatsTable attached to the current thread
//   And default chips are added
//   When a link is created while the actor is running (not shutting down)
//   Then link creation succeeds, update is attempted, and LinkUpdateFailed
//     (26800) is recorded
#[tokio::test(flavor = "current_thread")]
async fn test_link_update_mid_session_actor_closed_records_error_code() {
    // Given
    let world = World::new_with_actor_closed_update().await;
    let (table, _guard) = world.given_isolated_error_stats();
    world.given_default_chips().await;

    // When
    let create_result = world.when_create_link(ChipId(1), ChipId(2), -50).await;

    // Then
    world.then_link_created(create_result);
    world.then_update_attempted();
    world.then_error_stats_recorded_once(&table, Code::LinkUpdateFailed as u32);
    world.teardown().await;
}

// Scenario: Shutdown race with ActorClosed records no error stats
//
//   Given a Link Actor whose chip update waits for shutdown and returns
//     ActorClosed
//   And an isolated ErrorStatsTable attached to the current thread
//   And default chips are added
//   When a link is created and LinkClient::shutdown() starts during the chip
//     update
//   Then link creation succeeds, update is attempted, and 0 error stats are
//     recorded
#[tokio::test(flavor = "current_thread")]
async fn test_link_update_shutdown_race_records_no_error_stats() {
    // Given
    let world = World::new_with_blocking_shutdown_update().await;
    let (table, _guard) = world.given_isolated_error_stats();
    world.given_default_chips().await;

    // When
    let create_result = world.when_create_link_during_shutdown(ChipId(1), ChipId(2), -50).await;

    // Then
    world.then_link_created(create_result);
    world.then_update_attempted();
    world.then_no_error_stats_recorded(&table);
    world.await_actor_exit().await;
}
