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

use netsim_model::{ChipClient, ChipError, ChipId, ChipUpdate};
use wifi_actor::WifiClient;

use crate::world::World;

// Feature: Chip Creation
// Scenario: Create a new chip
//
//   Given a new world
//   When we create a chip
//   Then the chip exists in the wifi actor
#[tokio::test]
async fn test_create_chip() {
    // Given
    let mut world = World::new().await;

    // When
    let chip_id = world.given_a_chip(1).await;
    assert_eq!(chip_id, 1);

    // Then
    let chip = world.wifi_client.read(ChipId(1)).await;
    assert!(chip.is_ok());
}

// Feature: Chip Deletion
// Scenario: Delete an existing chip
//
//   Given a world with a chip
//   When we delete the chip
//   Then the chip is removed from the wifi actor
//   And the sink task is aborted without close callbacks or false delete errors
#[tokio::test]
async fn test_delete_chip() {
    // Given
    let mut world = World::new().await;
    let chip_id = world.given_a_chip(3).await;

    // When
    world.wifi_client.delete(ChipId(chip_id)).await.expect("Failed to delete chip");

    // Then
    let chip = world.wifi_client.read(ChipId(chip_id)).await;
    assert!(chip.is_err());

    world.then_sink_task_is_aborted_without_close_log(chip_id).await;
}

// Feature: Non-Chip Stream Closure
// Scenario: Non-chip stream closes without false delete errors
//
//   Given a world with a mock gateway stream
//   When the mock gateway stream closes
//   Then no false delete error is logged
#[tokio::test]
async fn test_non_chip_stream_closure_without_delete_error() {
    let world = World::new_with_mock_gateway().await;
    world.when_mock_gateway_stream_closes().await;
    world.then_mock_gateway_stream_closes_without_delete_error().await;
}

/// Scenario: Deleting a chip aborts the sink task and removes the stream without error stats
#[tokio::test]
async fn test_chip_delete_aborts_task_and_removes_stream_without_error_stats() {
    // Given
    let mut world = World::with_error_stats().await;
    let chip_id = world.given_a_chip(5).await;

    // When
    world.when_chip_is_deleted_closing_test_channels(chip_id).await;

    // Then
    world.then_chip_is_not_found(chip_id).await;
    world.then_sink_task_is_aborted_without_close_log(chip_id).await;
    world.then_error_stats_are_empty();
}

/// Scenario: Closing a non-chip gateway stream emits no delete error stats
#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_non_chip_stream_closed_records_no_error_stats() {
    // Given
    let mut world = World::with_tap_gateway_error_stats().await;
    let chip_id = world.given_a_chip(6).await;

    // When
    world.when_gateway_downlink_stream_closed();

    // Then
    world.then_tap_gateway_stream_closes_without_delete_error(chip_id).await;
    world.then_error_stats_are_empty();
}

/// Scenario: Closing a non-chip mock gateway stream emits no delete error stats
#[tokio::test]
async fn test_mock_gateway_stream_closed_records_no_error_stats() {
    // Given
    let world = World::new_with_mock_gateway_error_stats().await;

    // When
    world.when_mock_gateway_stream_closes().await;

    // Then
    world.then_mock_gateway_stream_closes_without_delete_error().await;
    world.then_error_stats_are_empty();
}

// Feature: Sink Closure Notification
// Scenario: Notify DeviceActor when a chip's sink closes
//
//   Given a world with a chip
//   When the packet sink is closed (simulated by dropping the chip's channels)
//   Then the device actor receives a NotifyChipRemoved action
//   And the chip is removed from the WifiActor
#[tokio::test]
async fn test_sink_closure_notification() {
    // Given
    let mut world = World::new().await;
    let _chip_id = world.given_a_chip(2).await;

    // When
    world.chips.retain(|c| c.id != 2);

    // Then
    world.then_device_is_notified_chip_removed(2).await;
    world.then_chip_is_not_found(2).await;
    world.then_initial_chip_count_is(0).await;
}

#[test]
fn test_wifi_client_implements_chip_client() {
    fn assert_chip_client<T: netsim_model::ChipClient>() {}
    assert_chip_client::<WifiClient>();
}

// Feature: Chip State Update
// Scenario: Update chip wifi radio state
//
//   Given a world with a chip
//   When a chip is updated to state false
//   Then the chip radio state is updated to false
//   When a chip is updated to state true
//   Then the chip radio state is updated to true
#[tokio::test]
async fn test_update_chip_state() {
    // Given
    let mut world = World::new().await;
    let chip_id = world.given_a_chip(4).await;

    // When - Update to disabled
    let mut update = netsim_model::ChipUpdate {
        id: Some(ChipId(chip_id)),
        name: None,
        kind: None,
        manufacturer: None,
        product_name: None,
        pose: Default::default(),
        variant: Some(netsim_model::ChipVariantUpdate::Wifi(netsim_model::WifiUpdate {
            radio: netsim_model::RadioUpdate { state: Some(false) },
        })),
        links: None,
        enabled: Some(false),
    };
    world.wifi_client.update(ChipId(chip_id), update.clone()).await.expect("Failed to update chip");

    // Then
    let chip = world.wifi_client.read(ChipId(chip_id)).await.expect("Failed to read chip");
    assert_eq!(chip.enabled, false);
    if let Some(netsim_model::ChipVariant::Wifi(radio)) = chip.variant {
        assert_eq!(radio.radio.state, Some(false));
    } else {
        panic!("Expected Wifi variant");
    }

    // When - Update to enabled
    update.variant = Some(netsim_model::ChipVariantUpdate::Wifi(netsim_model::WifiUpdate {
        radio: netsim_model::RadioUpdate { state: Some(true) },
    }));
    update.enabled = Some(true);
    world.wifi_client.update(ChipId(chip_id), update).await.expect("Failed to update chip");

    // Then
    let chip = world.wifi_client.read(ChipId(chip_id)).await.expect("Failed to read chip");
    assert_eq!(chip.enabled, true);
    if let Some(netsim_model::ChipVariant::Wifi(radio)) = chip.variant {
        assert_eq!(radio.radio.state, Some(true));
    } else {
        panic!("Expected Wifi variant");
    }
}

// Feature: WifiClient List and RF State Control
// Scenario: List provisioned chips and toggle RF state via WifiClient::set_rf_state
//
//   Given a World with two provisioned Wi-Fi chips
//   When WifiClient::list is called
//   Then both chip IDs are returned
//   When WifiClient::set_rf_state disables Chip 1 and Chip 1 transmits a P2P frame to Chip 2
//   Then Chip 1's state is disabled and Chip 2 receives nothing
//   When WifiClient::set_rf_state re-enables Chip 1 and Chip 1 transmits a P2P frame to Chip 2
//   Then Chip 1's state is enabled and Chip 2 receives the frame
#[tokio::test]
async fn test_wifi_client_list_and_set_rf_state() {
    // Given
    let mut world = World::new().await;
    let chip1_id = world.given_a_chip(1).await;
    let chip2_id = world.given_a_chip(2).await;

    // When
    let mut listed = world.when_wifi_client_lists_chips().await;
    listed.sort_by_key(|c| c.0);

    // Then
    assert_eq!(listed, vec![ChipId(chip1_id), ChipId(chip2_id)]);

    // When: Disable Chip 1 via WifiClient::set_rf_state
    world.when_rf_state_is_set(chip1_id, false).await;
    world.when_chip_transmits_unicast(0, 1, "DroppedWhileRfDisabled").await;

    // Then: Chip 1 is disabled and P2P frame is dropped
    world.then_chip_rf_state_is(chip1_id, false).await;
    world.then_chip_receives_nothing(1).await;

    // When: Re-enable Chip 1 via WifiClient::set_rf_state
    world.when_rf_state_is_set(chip1_id, true).await;
    world.when_chip_transmits_unicast(0, 1, "DeliveredAfterRfEnabled").await;

    // Then: Chip 1 is enabled and P2P frame is delivered
    world.then_chip_rf_state_is(chip1_id, true).await;
    world.then_chip_receives_payload(1, "DeliveredAfterRfEnabled").await;
}

// Feature: Chip Reset
// Scenario: Resetting a disabled chip with non-zero traffic counters restores default state and
//   clears counters
//
//   Given a World with two chips that have exchanged bidirectional P2P traffic and Chip 1 disabled
//     via set_rf_state
//   When ChipClient::reset is called on Chip 1
//   Then Chip 1's enabled and radio states are restored to default and its TX/RX counters are
//     cleared to zero
#[tokio::test]
async fn test_chip_client_reset_restores_state_and_clears_stats() {
    // Given
    let mut world = World::new().await;
    let chip1_id = world.given_a_chip(1).await;
    let _chip2_id = world.given_a_chip(2).await;

    world.when_chip_transmits_unicast(0, 1, "TxBeforeReset").await;
    world.then_chip_receives_payload(1, "TxBeforeReset").await;
    world.when_chip_transmits_unicast(1, 0, "RxBeforeReset").await;
    world.then_chip_receives_payload(0, "RxBeforeReset").await;
    world.then_chip_counters_are_non_zero(chip1_id).await;
    world.when_rf_state_is_set(chip1_id, false).await;
    world.then_chip_rf_state_is(chip1_id, false).await;

    // When
    world.when_chip_is_reset(chip1_id).await;

    // Then
    world.then_chip_rf_state_is_default(chip1_id).await;
    world.then_chip_counters_are_zero(chip1_id).await;

    // And: Chip 1 can transmit P2P traffic again after reset
    world.when_chip_transmits_unicast(0, 1, "TrafficAfterReset").await;
    world.then_chip_receives_payload(1, "TrafficAfterReset").await;
}

// Feature: Sink Disconnect Error Handling
// Scenario: Broken SinkMapErr sink removes chip without re-poll panic
//
//   Given a world with a chip backed by a SinkMapErr-wrapped broken sink
//   When the chip transmits a frame so WifiActor sends a TX ack to the sink
//   Then the sink task closes cleanly without panicking
//   And the device actor receives NotifyChipRemoved and the chip is removed
#[tokio::test]
async fn test_broken_sink_map_err_disconnect_removes_chip_without_panic() {
    // Given
    let mut world = World::new().await;
    let chip_id = world.given_a_chip_with_broken_sink(7).await;

    // When
    world.when_chip_transmits_broadcast(0, "TriggerSinkSend").await;

    // Then
    world.then_sink_task_closed_without_delete_error(chip_id).await;
    world.then_device_is_notified_chip_removed(chip_id).await;
    world.then_chip_is_not_found(chip_id).await;
}

const VIF_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
const RANDOM_SCAN_MAC: [u8; 6] = [0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE];
const BARRIER_BEACON_FREQ_MHZ: u32 = 2412;

/// Scenario: Valid ADD_MAC_ADDR and DEL_MAC_ADDR commands emit no TxInfoFrame or errors
#[tokio::test]
async fn test_hwsim_add_and_del_mac_addr_commands_record_no_errors() {
    // Given an active Wi-Fi chip with baseline error stats captured
    let mut world = World::with_error_stats().await;
    let _chip_id = world.given_a_chip(1).await;
    world.then_chip_receives_tx_nack(0).await;
    world.when_global_stats_are_captured().await;

    // When the guest sends ADD_MAC_ADDR and DEL_MAC_ADDR followed by a barrier frame
    world.when_chip_sends_hwsim_add_mac_addr(0, VIF_MAC).await;
    world.when_chip_sends_hwsim_add_mac_addr(0, RANDOM_SCAN_MAC).await;
    world.when_chip_sends_hwsim_del_mac_addr(0, RANDOM_SCAN_MAC).await;
    world.when_chip_sends_hwsim_del_mac_addr(0, VIF_MAC).await;
    world.when_chip_sends_beacon(0, BARRIER_BEACON_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // Then no extra TxInfoFrame or error stats are recorded
    world.then_global_client_errors_increased_by(0).await;
    world.then_chip_has_no_pending_tx_info(0);
    world.then_error_stats_are_empty();
}

/// Scenario: Malformed ADD_MAC_ADDR missing receiver MAC increments client errors
#[tokio::test]
async fn test_malformed_hwsim_add_mac_addr_records_client_error() {
    // Given an active Wi-Fi chip with baseline error stats captured
    let mut world = World::with_error_stats().await;
    let _chip_id = world.given_a_chip(1).await;
    world.then_chip_receives_tx_nack(0).await;
    world.when_global_stats_are_captured().await;

    // When the guest sends HWSIM_CMD_ADD_MAC_ADDR without HWSIM_ATTR_ADDR_RECEIVER
    world.when_chip_sends_malformed_hwsim_add_mac_addr(0).await;
    world.when_chip_sends_beacon(0, BARRIER_BEACON_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // Then no TxInfoFrame is emitted and client_errors plus StatsClientError increment by 1
    world.then_global_client_errors_increased_by(1).await;
    world.then_chip_has_no_pending_tx_info(0);
    world.then_error_stats_equal(&[(wifi::err::Code::StatsClientError as u32, 1)]);
}

/// Scenario: Updating a non-existent Wi-Fi chip returns typed ChipNotFound
#[tokio::test]
async fn test_update_missing_chip_returns_chip_not_found() {
    // Given a World with no Wi-Fi chip matching the target ChipId
    let world = World::new().await;
    let missing_id = ChipId(99);

    // When WifiClient::update is called for the missing ChipId
    let err = world
        .wifi_client
        .update(missing_id, ChipUpdate { enabled: Some(true), ..Default::default() })
        .await
        .expect_err("updating a missing chip must fail");

    // Then the error preserves typed ChipError::ChipNotFound for that ChipId
    assert!(
        matches!(err.as_chip_error(), Some(ChipError::ChipNotFound(id)) if *id == missing_id),
        "expected ChipNotFound({missing_id}), got {err:?}",
    );
}

/// Scenario: Setting RF state on a non-existent Wi-Fi chip returns typed ChipNotFound
#[tokio::test]
async fn test_set_rf_state_missing_chip_returns_chip_not_found() {
    // Given a World with no Wi-Fi chip matching the target ChipId
    let world = World::new().await;
    let missing_id = ChipId(99);

    // When WifiClient::set_rf_state is called for the missing ChipId
    let err = world
        .wifi_client
        .set_rf_state(missing_id, false)
        .await
        .expect_err("setting RF state on a missing chip must fail");

    // Then the error preserves typed ChipError::ChipNotFound for that ChipId
    assert!(
        matches!(err.as_chip_error(), Some(ChipError::ChipNotFound(id)) if *id == missing_id),
        "expected ChipNotFound({missing_id}), got {err:?}",
    );
}

/// Scenario: Deleting a non-existent Wi-Fi chip returns typed ChipNotFound
#[tokio::test]
async fn test_delete_missing_chip_returns_chip_not_found() {
    // Given a World with no Wi-Fi chip matching the target ChipId
    let world = World::new().await;
    let missing_id = ChipId(99);

    // When WifiClient::delete is called for the missing ChipId
    let err =
        world.wifi_client.delete(missing_id).await.expect_err("deleting a missing chip must fail");

    // Then the error preserves typed ChipError::ChipNotFound for that ChipId
    assert!(
        matches!(err.as_chip_error(), Some(ChipError::ChipNotFound(id)) if *id == missing_id),
        "expected ChipNotFound({missing_id}), got {err:?}",
    );
}

/// Scenario: Resetting a non-existent Wi-Fi chip returns typed ChipNotFound
#[tokio::test]
async fn test_reset_missing_chip_returns_chip_not_found() {
    // Given a World with no Wi-Fi chip matching the target ChipId
    let world = World::new().await;
    let missing_id = ChipId(99);

    // When WifiClient::reset is called for the missing ChipId
    let err =
        world.wifi_client.reset(missing_id).await.expect_err("resetting a missing chip must fail");

    // Then the error preserves typed ChipError::ChipNotFound for that ChipId
    assert!(
        matches!(err.as_chip_error(), Some(ChipError::ChipNotFound(id)) if *id == missing_id),
        "expected ChipNotFound({missing_id}), got {err:?}",
    );
}

/// Scenario: Resetting a deleted Wi-Fi chip returns typed ChipNotFound
#[tokio::test]
async fn test_reset_deleted_chip_returns_chip_not_found() {
    // Given a World where a Wi-Fi chip was created and then deleted
    let mut world = World::new().await;
    let chip_id = ChipId(world.given_a_chip(1).await);
    world.wifi_client.delete(chip_id).await.expect("deleting an existing chip must succeed");

    // When WifiClient::reset is called for the deleted ChipId
    let err =
        world.wifi_client.reset(chip_id).await.expect_err("resetting a deleted chip must fail");

    // Then the error preserves typed ChipError::ChipNotFound for that ChipId
    assert!(
        matches!(err.as_chip_error(), Some(ChipError::ChipNotFound(id)) if *id == chip_id),
        "expected ChipNotFound({chip_id}), got {err:?}",
    );
}

/// Scenario: Deleting a Wi-Fi chip removes its initial snapshot without breaking survivor reset
#[tokio::test]
async fn test_delete_chip_cleans_up_initial_chips_across_reset() {
    // Given two provisioned Wi-Fi chips where the surviving chip is disabled
    let mut world = World::new().await;
    let deleted_id = world.given_a_chip(10).await;
    let survivor_id = world.given_a_chip(20).await;
    world.when_rf_state_is_set(survivor_id, false).await;

    // When the first chip is deleted and the surviving chip is reset
    world.when_chip_is_deleted_closing_test_channels(deleted_id).await;
    world.when_chip_is_reset(survivor_id).await;

    // Then only the surviving chip remains in initial_chips and its default RF state is restored
    world.then_initial_chip_count_is(1).await;
    world.then_chip_rf_state_is_default(survivor_id).await;
    world.then_chip_is_not_found(deleted_id).await;
}
