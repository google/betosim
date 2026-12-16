// Copyright 2023-2025 The Android Open Source Project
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

use std::{collections::HashSet, io};

use actor_framework::{ActorLifecycle, FrameworkError};
use bluetooth_actor::BluetoothError;
use bytes::Bytes;
use common::util::{bluetooth_mac::is_valid_mac_address, netsim_logger::isolated_error_stats};
use netsim_model::{AvdMacSnapshot, ChipClient, ChipError, ChipId, DeviceId};
use netsim_packets::Reset;
use tokio::time::Duration;

use crate::world::{RecordingContext, World, given_actor_without_chips};

const ABSENT_CHIP_ID: ChipId = ChipId(7);

// Feature: Bluetooth Chip Lifecycle
//
//   As a client
//   I want to manage bluetooth chips
//   So that I can simulate bluetooth devices behavior

// Scenario: Perform HCI Reset
//
//   Given a bluetooth chip in device mode
//   When an HCI reset command is sent
//   Then the chip responds with Command Complete
#[tokio::test]
async fn test_hci_reset_command() {
    let mut world = World::new();

    // 1. Create a virtual device chip.
    world.given_device("A").await;

    // 2. Send an HCI Reset command.
    let hci_reset_cmd = Bytes::from(vec![0x01, 0x03, 0x0c, 0x00]);
    world.when_packet_sent("A", hci_reset_cmd).await;

    // 3. Wait for the HCI Command Complete event.
    // Expected: Command Complete for Reset, status OK.
    let expected_response = vec![0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00];
    world.then_packet_received("A", &expected_response).await;
}

// Scenario: Chip removal on packet stream error
//
//   Given a bluetooth chip
//   When the packet stream is closed unexpectedly
//   Then the chip is removed from the actor
#[tokio::test]
async fn test_chip_dies_on_packet_stream_error() {
    let mut world = World::new();

    // 1. Create a virtual device chip.
    world.given_device("A").await;

    // A small delay to ensure the chip is registered before we check the count.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let chip_count: usize = world.client.read_count_for_testing().await.expect("chip count");
    assert_eq!(chip_count, 1);

    // 2. Trigger a packet stream error by closing the channel.
    world.when_stream_dropped("A");

    // 4. Verify the chip has been removed.
    // A small delay is needed to ensure the actor has time to process the death
    // notice.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let chip_count: usize = world.client.read_count_for_testing().await.expect("chip count");
    assert_eq!(chip_count, 0);
}

// Scenario: Chip removal on explicit delete closes stream and aborts sink task without errors
#[tokio::test(flavor = "current_thread")]
async fn test_delete_chip_shuts_down_task() {
    // Given a bluetooth chip in device mode and isolated error stats
    netsim_testing::setup(None);
    let (table, _guard) = isolated_error_stats();
    let mut world = World::new();
    world.given_device("A").await;
    let chip_count: usize = world.client.read_count_for_testing().await.expect("chip count");
    assert_eq!(chip_count, 1);

    // When a delete command is sent
    world.when_delete_chip("A").await.expect("delete chip");

    // Then the chip is removed and the packet stream is closed immediately
    let chip_count: usize = world.client.read_count_for_testing().await.expect("chip count");
    assert_eq!(chip_count, 0);
    world.then_stream_is_closed("A");

    // When the packet stream is dropped and the actor settles
    world.when_stream_dropped("A");
    world.when_stream_drop_settles().await;

    // Then the packet sink is not closed and no error stats are recorded
    world.then_sink_is_not_closed("A");
    World::then_error_stats_are(&table, &[]);
}

// Scenario: Chip removal on packet sink error
//
//   Given a bluetooth chip
//   When the packet sink is closed unexpectedly
//   Then the chip is removed from the actor
#[tokio::test]
async fn test_chip_dies_on_packet_sink_error() {
    let mut world = World::new();

    // 1. Create a virtual device chip.
    world.given_device("A").await;

    // A small delay to ensure the chip is registered before we check the count.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let chip_count: usize = world.client.read_count_for_testing().await.expect("chip count");
    assert_eq!(chip_count, 1);

    // 2. Trigger a packet sink error by closing the receiver.
    world.when_sink_dropped("A");

    // 3. Send a packet to trigger the sink write (which will fail).
    // We send an HCI Reset command.
    let hci_reset_cmd = Bytes::from(vec![0x01, 0x03, 0x0c, 0x00]);
    world.when_packet_sent("A", hci_reset_cmd).await;

    // 4. Verify the chip has been removed.
    // A small delay is needed to ensure the actor has time to process the death
    // notice.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let chip_count: usize = world.client.read_count_for_testing().await.expect("chip count");
    assert_eq!(chip_count, 0);
}

// Scenario: Chip removal on broken SinkMapErr packet sink without panic
#[tokio::test(flavor = "current_thread")]
async fn test_chip_dies_on_broken_sink_map_err_without_panic() {
    // Given a bluetooth chip backed by a SinkMapErr-wrapped broken sink and isolated error stats
    netsim_testing::setup(None);
    let (table, _guard) = isolated_error_stats();
    let mut world = World::new();
    world.given_device_with_broken_sink("A").await;

    // When an HCI reset command triggers an outbound packet write failure
    world.when_command_sent("A", Reset {}).await;

    // Then the chip is removed from the actor without panicking
    world.then_chip_eventually_removed("A").await;

    // When the packet stream is dropped and the actor settles
    world.when_stream_dropped("A");
    world.when_stream_drop_settles().await;

    // Then no Bluetooth error stat is recorded for an expected BrokenPipe disconnect
    World::then_error_stats_are(&table, &[]);
}

// Scenario: Reset re-enables chip states
//
//   Given a disabled bluetooth chip
//   When a reset action is sent
//   Then the chip Classic and LE states are re-enabled
#[tokio::test]
async fn test_actor_reset_re_enables_chip() {
    let mut world = World::new();

    // 1. Create a virtual device chip.
    world.given_device("A").await;
    let id = *world.chips.get("A").unwrap();

    // 2. Disable the chip
    let update = netsim_model::ChipUpdate {
        variant: Some(netsim_model::ChipVariantUpdate::Bluetooth(netsim_model::BluetoothUpdate {
            low_energy: netsim_model::RadioUpdate { state: Some(false) },
            classic: netsim_model::RadioUpdate { state: Some(false) },
            ..Default::default()
        })),
        ..Default::default()
    };
    world.client.update(id, update).await.unwrap();

    // 3. Perform Reset Action
    world.client.reset(id).await.unwrap();

    // 4. Verify it is re-enabled!
    let chip = world.client.read(id).await.unwrap();
    if let Some(netsim_model::ChipVariant::Bluetooth(bt)) = &chip.variant {
        assert_eq!(bt.low_energy.state, Some(true), "LE should be re-enabled");
        assert_eq!(bt.classic.state, Some(true), "Classic should be re-enabled");
    } else {
        panic!("Not a Bluetooth chip");
    }
}

// Scenario: Create chip with Laird BL654 preset applies buffer size
#[tokio::test]
async fn test_create_chip_with_laird_bl654_preset_applies_buffer_size() {
    let mut world = World::new();

    let props = netsim_model::BtControllerProperties {
        preset: Some("laird_bl654".to_string()),
        ..Default::default()
    };
    world.given_created_device_chip_with_properties("A", props).await;

    world.when_packet_sent("A", Bytes::from(vec![0x01, 0x03, 0x0c, 0x00])).await;
    world.then_packet_received("A", &[0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).await;

    world.when_packet_sent("A", Bytes::from(vec![0x01, 0x02, 0x20, 0x00])).await;
    world
        .then_packet_received("A", &[0x04, 0x0e, 0x07, 0x01, 0x02, 0x20, 0x00, 0x00, 0x02, 0x04])
        .await;
}

// Scenario: Create chip with default config buffer size
#[tokio::test]
async fn test_create_chip_with_default_config_buffer_size() {
    let mut world = World::new();

    world.given_device("A").await;

    world.when_packet_sent("A", Bytes::from(vec![0x01, 0x03, 0x0c, 0x00])).await;
    world.then_packet_received("A", &[0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).await;

    world.when_packet_sent("A", Bytes::from(vec![0x01, 0x02, 0x20, 0x00])).await;
    world
        .then_packet_received("A", &[0x04, 0x0e, 0x07, 0x01, 0x02, 0x20, 0x00, 0x1b, 0x00, 0x14])
        .await;
}

// Scenario: Create chip disabling CIS feature clears feature bits
#[tokio::test]
async fn test_create_chip_disabling_cis_feature_clears_feature_bits() {
    let mut world = World::new();

    let props = netsim_model::BtControllerProperties {
        features: Some(netsim_model::BtControllerFeatures {
            le_connected_isochronous_stream: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    world.given_created_device_chip_with_properties("A", props).await;

    world.when_packet_sent("A", Bytes::from(vec![0x01, 0x03, 0x0c, 0x00])).await;
    world.then_packet_received("A", &[0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).await;

    world.when_packet_sent("A", Bytes::from(vec![0x01, 0x03, 0x20, 0x00])).await;
    let packet = world.receive_packet("A").await;
    assert_eq!(packet.len(), 15);
    assert_eq!(&packet[0..7], &[0x04, 0x0e, 0x0c, 0x01, 0x03, 0x20, 0x00]);
    // Feature byte 3 (index 10 with H4 prefix) has CIS bits 0x30 cleared:
    assert_eq!(packet[10] & 0x30, 0x00, "CIS feature bits should be cleared");
}

// Scenario: Stream closure for an absent chip ID skips delete without errors
#[tokio::test(flavor = "current_thread")]
async fn test_on_stream_closed_for_absent_chip_skips_delete_without_error_stats() {
    // Given a standalone bluetooth actor with no registered chips and isolated error stats
    netsim_testing::setup(None);
    let (table, _guard) = isolated_error_stats();
    let mut actor = given_actor_without_chips();
    let mut ctx = RecordingContext::default();

    // When a stream-closed lifecycle event arrives for an absent chip ID
    ActorLifecycle::on_stream_closed(&mut actor, ABSENT_CHIP_ID, &mut ctx).await;

    // Then the sink task for that chip ID is aborted and no error stats are recorded
    assert_eq!(ctx.aborted_tasks, [ABSENT_CHIP_ID]);
    World::then_error_stats_are(&table, &[]);
}

// Scenario: Sink task closure for an absent chip ID skips delete without errors
#[tokio::test(flavor = "current_thread")]
async fn test_on_task_closed_for_absent_chip_skips_delete_without_error_stats() {
    // Given a standalone bluetooth actor with no registered chips and isolated error stats
    netsim_testing::setup(None);
    let (table, _guard) = isolated_error_stats();
    let mut actor = given_actor_without_chips();
    let mut ctx = RecordingContext::default();

    // When a task-closed lifecycle event arrives for an absent chip ID
    ActorLifecycle::on_task_closed(&mut actor, ABSENT_CHIP_ID, &mut ctx).await;

    // Then the packet stream for that chip ID is removed and no error stats are recorded
    assert_eq!(ctx.removed_streams, [ABSENT_CHIP_ID]);
    World::then_error_stats_are(&table, &[]);
}

// Scenario: Overlapping emulators receive distinct MACs and reclaim on reboot
#[tokio::test]
async fn test_duplicate_in_memory_devices_assign_distinct_macs_and_reclaim() {
    // Given a BluetoothActor with address reuse disabled and device-action capture enabled
    let mut world = World::new_with_device_actions(false);
    // When two emulators with the same name are active together
    let (c1, m1) = world.when_create_stream_device_chip("", Some("Pixel_9")).await.unwrap();
    let (c2, m2) = world.when_create_stream_device_chip("", Some("Pixel_9")).await.unwrap();
    // Then both get distinct valid MACs and emit async NotifyChipAddress back-updates
    assert!(is_valid_mac_address(&m1), "invalid first MAC: {m1}");
    assert!(is_valid_mac_address(&m2), "invalid second MAC: {m2}");
    assert_ne!(m1, m2);
    let synced = HashSet::from([
        world.then_device_receives_chip_address().await,
        world.then_device_receives_chip_address().await,
    ]);
    assert_eq!(synced, HashSet::from([(DeviceId(1), c1, m1.clone()), (DeviceId(2), c2, m2)]));
    // When the first emulator disconnects and reconnects
    world.client.delete(c1).await.unwrap();
    // Then the reconnecting emulator reclaims its primary MAC
    assert_eq!(world.when_create_stream_device_chip("", Some("Pixel_9")).await.unwrap().1, m1);
}

// Scenario: Stream-backed duplicate emulator passing an active explicit MAC gets an ephemeral MAC
#[tokio::test]
async fn test_stream_backed_duplicate_explicit_mac_gets_distinct_ephemeral_mac() {
    // Given a BluetoothActor with address reuse disabled and one live emulator with an explicit MAC
    let mut world = World::new_with_device_actions(false);
    let persisted = "AA:BB:CC:DD:EE:01";
    let (c1, m1) = world.when_create_stream_device_chip(persisted, Some("Pixel_9")).await.unwrap();
    assert_eq!(m1, persisted);
    // When a second concurrent emulator connects with the same explicit MAC
    let (_, m2) =
        world.when_create_stream_device_chip("aa-bb-cc-dd-ee-01", Some("Pixel_9")).await.unwrap();
    // Then it receives a distinct valid MAC and the primary MAC remains reclaimable on reboot
    assert!(is_valid_mac_address(&m2), "invalid ephemeral MAC: {m2}");
    assert_ne!(m2, persisted);
    world.client.delete(c1).await.unwrap();
    assert_eq!(
        world.when_create_stream_device_chip("", Some("Pixel_9")).await.unwrap().1,
        persisted
    );
}

// Scenario: Ephemeral websocket-device-* and hci-server socket-* clients fall back to legacy MACs
#[tokio::test]
async fn test_ephemeral_stream_devices_leave_no_reservation() {
    // Given a BluetoothActor in default mode
    let mut world = World::new_with_device_actions(true);
    // When ephemeral synthesized websocket-device-* and socket-* clients connect without addresses
    let (_, ws) = world
        .when_create_stream_device_chip("", Some("websocket-device-127.0.0.1:40001"))
        .await
        .unwrap();
    let (_, sock) =
        world.when_create_stream_device_chip("", Some("socket-127.0.0.1:40002")).await.unwrap();
    // Then both bypass in-memory reservation and use distinct legacy chip-ID addresses
    assert!(ws.starts_with("00:00:00:00:"), "expected legacy MAC, got {ws}");
    assert!(sock.starts_with("00:00:00:00:"), "expected legacy MAC, got {sock}");
    assert_ne!(ws, sock);
}

// Scenario: Non-stream explicit duplicate MAC is rejected when address reuse is disabled
#[tokio::test]
async fn test_explicit_duplicate_mac_rejected_for_non_stream_when_reuse_disabled() {
    // Given a BluetoothActor with address reuse disabled and one non-stream chip with explicit MAC
    let mut world = World::new_with_device_actions(false);
    let explicit = "11:22:33:44:55:66";
    let (_, m1) = world.when_create_device_chip(explicit, Some("BtStrict1")).await.unwrap();
    assert_eq!(m1, explicit);
    // When a second non-stream chip requests the same explicit MAC
    let dup = world.when_create_device_chip(explicit, Some("BtStrict2")).await;
    // Then creation fails with AlreadyExists
    assert!(
        matches!(dup, Err(FrameworkError::ServiceError(BluetoothError::Chip(ChipError::Io(ref e)))) if e.kind() == io::ErrorKind::AlreadyExists),
        "got {dup:?}"
    );
}

// Scenario: Malformed explicit MAC on a stream-backed device chip fails with InvalidAddress
#[tokio::test]
async fn test_malformed_explicit_mac_returns_invalid_address() {
    // Given a BluetoothActor with address reuse disabled
    let mut world = World::new_with_device_actions(false);
    // When a stream-backed device chip is created with a malformed explicit MAC address
    let err = world.when_create_stream_device_chip("not-a-mac", Some("Pixel_9")).await;
    // Then the request fails with ChipError::InvalidAddress
    assert!(
        matches!(
            err,
            Err(FrameworkError::ServiceError(BluetoothError::Chip(ChipError::InvalidAddress(_))))
        ),
        "expected InvalidAddress, got {err:?}"
    );
}

// Scenario: AVD MAC persists on shutdown and colliding or duplicate creates skip writes
#[tokio::test]
async fn test_avd_mac_persists_on_shutdown_and_skips_colliding_or_duplicate_writes() {
    // Given two temporary AVD directories and a BluetoothActor with address reuse disabled
    let dir = tempfile::tempdir().unwrap();
    let avd = dir.path().join("Pixel_9.avd");
    let dup_avd = dir.path().join("Dup.avd");
    std::fs::create_dir_all(&avd).unwrap();
    std::fs::create_dir_all(&dup_avd).unwrap();
    let mut world = World::new_with_device_actions(false);
    let snap = AvdMacSnapshot { avd_dir: avd.clone(), ..Default::default() };

    // When two stream-backed chips share the same AVD snapshot concurrently
    let (c1, m1) = world
        .when_create_stream_device_chip_with_avd(None, "", Some("Pixel_9"), Some(snap.clone()))
        .await
        .unwrap();
    let (_, m2) = world
        .when_create_stream_device_chip_with_avd(None, "", Some("Pixel_9"), Some(snap))
        .await
        .unwrap();

    // Then the concurrent chips receive distinct MACs
    assert_ne!(m1, m2);

    // When a third create collides on an existing ChipId with another AVD snapshot
    let dup_snap = AvdMacSnapshot { avd_dir: dup_avd.clone(), ..Default::default() };
    let err = world
        .when_create_stream_device_chip_with_avd(Some(c1), "", Some("Dup"), Some(dup_snap))
        .await
        .unwrap_err();

    // Then creation fails with ChipExists
    assert!(matches!(
        err,
        FrameworkError::ServiceError(BluetoothError::Chip(ChipError::ChipExists(_)))
    ));

    // When the actor shuts down gracefully
    world.when_shutdown_actor().await;

    // Then only the first AVD MAC is persisted and the rejected duplicate leaves no netsim.ini
    assert_eq!(
        std::fs::read_to_string(avd.join("netsim.ini")).unwrap(),
        format!("bluetooth.address = {m1}\n")
    );
    assert!(!dup_avd.join("netsim.ini").exists());
}
