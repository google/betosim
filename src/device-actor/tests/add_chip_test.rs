// Copyright (C) 2025 The Android Open Source Project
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

// Feature: Add Chip Integration
//
//   As a user
//   I want to add chips to devices via PacketStream
//   So that I can support multiple chips per device and dynamic attachment

use std::collections::HashMap;

use netsim_model::{ChipKind, MockChipClient};

use crate::world::{NON_FINITE_POSES, World, assert_invalid_input};

const CELL_NAME: &str = "CELLULAR";
const WIFI_NAME: &str = "WIFI";
const WIFI_A_NAME: &str = "wifi-a";
const CELL_A_NAME: &str = "cell-a";
const CELL_B_NAME: &str = "cell-b";
const CELL_PAYLOAD: &[u8] = b"cellular-packet";
const PACKET_COUNT: usize = 4;
const SIMULATED_CREATE_ERR: &str = "simulated create failure";

// Scenario: Add chip to new device
//   Given a running Device Actor
//   When I add a chip
//   Then a new device is created
//   And the device contains the chip
#[tokio::test]
async fn test_add_chip_creates_new_device() {
    // Given a running Device Actor
    let world = World::new().await;

    // When I add a chip
    let device_guid = "guid-1";
    let device_id = world.when_add_chip(device_guid, "beacon").await;

    // Then a new device is created (implied by ID return)

    // And the device contains the chip
    let device = world.client.get(device_id).await.unwrap().unwrap();
    assert_eq!(device.chips.len(), 1);
    assert_eq!(device.chips[0].name, "beacon");
}

// Scenario: Add chip to existing device
//   Given a running Device Actor
//   When I add a chip
//   And I add another chip with the same device GUID
//   Then the device contains both chips
#[tokio::test]
async fn test_add_chip_to_existing_device() {
    // Given a running Device Actor with expectation for multiple Create calls
    // on ChipClient
    let mut mock_chip_client = MockChipClient::new();
    mock_chip_client.expect_create().times(2).returning(|_, _| Ok(()));
    mock_chip_client.expect_read_statistics().returning(|| Ok(Box::from(Vec::new())));
    mock_chip_client.expect_read().returning(|id| {
        Ok(netsim_model::Chip {
            id: id.0,
            kind: netsim_model::ChipKind::BLUETOOTH,
            ..Default::default()
        })
    });

    let mut chip_clients = HashMap::new();
    chip_clients.insert(
        ChipKind::BLUETOOTH,
        Box::new(mock_chip_client) as Box<dyn netsim_model::ChipClient>,
    );

    let mut mock_link_client = link_api::MockLinkClient::new();
    mock_link_client.expect_action().returning(|_, _| Ok(()));
    mock_link_client.expect_create().returning(|_| Ok(link_api::LinkId(0)));
    mock_link_client.expect_notify_chip_added().returning(|_, _| Ok(()));

    let world = World::with_clients(chip_clients, mock_link_client).await;

    // When I add a chip
    let device_guid = "guid-shared";
    let device_id_1 = world.when_add_chip(device_guid, "beacon-1").await;

    // And I add another chip with the same device GUID
    let device_id_2 = world.when_add_chip(device_guid, "beacon-2").await;

    // Then the device contains both chips and IDs match
    assert_eq!(device_id_1, device_id_2);

    let device = world.client.get(device_id_1).await.unwrap().unwrap();
    assert_eq!(device.chips.len(), 2);

    // Verify names
    let names: Vec<String> = device.chips.iter().map(|c| c.name.clone()).collect();
    assert!(names.contains(&"beacon-1".to_string()));
    assert!(names.contains(&"beacon-2".to_string()));
}

// Scenario: Concurrent Add Chip Race Condition
//   Given a running Device Actor
//   When I add two chips with the same device GUID concurrently
//   Then only one device is created
//   And duplicate devices are prevented
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_add_chip_race_condition() {
    // Given a running Device Actor with expectation for multiple Create calls
    // on ChipClient We expect 2 chips to be created (one for each add_chip
    // call)
    let mut mock_chip_client = MockChipClient::new();
    mock_chip_client.expect_create().times(2).returning(|_, _| Ok(()));
    mock_chip_client.expect_read_statistics().returning(|| Ok(Box::from(Vec::new())));
    mock_chip_client.expect_read().returning(|id| {
        Ok(netsim_model::Chip {
            id: id.0,
            kind: netsim_model::ChipKind::BLUETOOTH,
            ..Default::default()
        })
    });
    // Allow cleanup deletions
    mock_chip_client.expect_delete().returning(|_| Ok(()));

    let mut chip_clients = HashMap::new();
    chip_clients.insert(
        ChipKind::BLUETOOTH,
        Box::new(mock_chip_client) as Box<dyn netsim_model::ChipClient>,
    );

    let mut mock_link_client = link_api::MockLinkClient::new();
    mock_link_client.expect_action().returning(|_, _| Ok(()));
    mock_link_client.expect_create().returning(|_| Ok(link_api::LinkId(0)));
    mock_link_client.expect_notify_chip_added().returning(|_, _| Ok(()));

    let world = World::with_clients(chip_clients, mock_link_client).await;

    // When I add two chips with the same device GUID concurrently
    let device_guid = "concurrent-guid";
    let (id1, id2) = world.when_concurrently_add_chips(device_guid, "beacon-1", "beacon-2").await;

    // Then only one device is created (IDs must match)
    assert_eq!(id1, id2, "Device IDs should match for the same GUID even with concurrent creation");
}

// Scenario: Position propagation during Add Chip
//   Given a running Device Actor
//   When I add a chip with a device config containing position
//   Then the chip creation is invoked with that position
#[tokio::test]
async fn test_add_chip_propagates_position() {
    let expected_pos = netsim_model::Position { x: 10.0, y: 20.0, z: 30.0 };
    let expected_orient = netsim_model::Orientation { yaw: 1.0, pitch: 2.0, roll: 3.0 };

    let mut mock_chip_client = MockChipClient::new();
    mock_chip_client.expect_create().times(1).returning(move |_, params| {
        assert_eq!(
            params.chip.pose.position, expected_pos,
            "Passed position should match device position"
        );
        assert_eq!(
            params.chip.pose.orientation, expected_orient,
            "Passed orientation should match device orientation"
        );
        Ok(())
    });
    mock_chip_client.expect_read_statistics().returning(|| Ok(Box::from(Vec::new())));
    mock_chip_client.expect_read().returning(|id| {
        Ok(netsim_model::Chip {
            id: id.0,
            kind: netsim_model::ChipKind::BLUETOOTH,
            ..Default::default()
        })
    });

    let mut chip_clients = HashMap::new();
    chip_clients.insert(
        ChipKind::BLUETOOTH,
        Box::new(mock_chip_client) as Box<dyn netsim_model::ChipClient>,
    );

    let mut mock_link_client = link_api::MockLinkClient::new();
    mock_link_client.expect_action().returning(|_, _| Ok(()));
    mock_link_client.expect_create().returning(|_| Ok(link_api::LinkId(0)));
    mock_link_client.expect_notify_chip_added().returning(|_, _| Ok(()));

    let world = World::with_clients(chip_clients, mock_link_client).await;

    world
        .when_add_chip_with_position("guid-with-pos", "beacon", expected_pos, expected_orient)
        .await;
}

// Scenario: Add chip with name matching device name
//   Given a running Device Actor
//   When I add a chip whose name matches the device name
//   Then the chip is added and device contains the chip
#[tokio::test]
async fn test_add_chip_with_matching_device_name() {
    let world = World::new().await;

    // device_config default name is "test-dev", so let chip_name also be
    // "test-dev"
    let device_guid = "guid-matching-name";
    let device_id = world.when_add_chip(device_guid, "test-dev").await;

    let device = world.client.get(device_id).await.unwrap().unwrap();
    assert_eq!(device.chips.len(), 1);
    assert_eq!(device.chips[0].name, "test-dev");
}

// Scenario: Add chip with empty name
//   Given a running Device Actor
//   When I add a chip with an empty name
//   Then the chip is added successfully
#[tokio::test]
async fn test_add_chip_with_empty_name() {
    let world = World::new().await;

    let device_guid = "guid-empty-name";
    let device_id = world.when_add_chip(device_guid, "").await;

    let device = world.client.get(device_id).await.unwrap().unwrap();
    assert_eq!(device.chips.len(), 1);
    assert_eq!(device.chips[0].name, "test-dev");
}

/// Scenario: Named cellular stream reconnect supersedes open chip and ignores late notify
#[tokio::test]
async fn test_named_cellular_stream_reconnect_supersedes_chip_and_ignores_late_notify() {
    const GUID: &str = "guid-cellular-reconnect";
    // Given an active stream-backed cellular chip on a device with transmitted packets
    let world = World::new_with_cellular().await;
    let (dev_id, old_id, tx1) = world.given_stream_chip(GUID, CELL_NAME, ChipKind::CELLULAR).await;
    world.given_tx(dev_id, &tx1, PACKET_COUNT, CELL_PAYLOAD).await;

    // When a replacement cellular stream with the same name connects and a late removal arrives
    let (reconn_id, _tx2) = world.when_add_stream_chip(GUID, CELL_NAME, ChipKind::CELLULAR).await;
    let baseline = world.when_record_last_modified().await;
    world.when_advance_modification_clock().await;
    world.when_notify_chip_removed(dev_id, old_id).await;

    // Then the stale chip is superseded on the same device ID and the late notify is ignored
    world.then_device_ids_match(dev_id, reconn_id);
    world.then_last_modified_is(baseline).await;
    world.then_chip_ok(dev_id, old_id, CELL_NAME, ChipKind::CELLULAR).await;

    // When the device actor shuts down
    world.when_shutdown_actor().await;

    // Then the superseded chip stats are archived alongside the active chip entry
    world.then_radio_stats_are(dev_id, PACKET_COUNT as u64, 0).await;
}

/// Scenario: Unnamed stream addition preserves existing named stream chip of same kind
#[tokio::test]
async fn test_unnamed_stream_preserves_existing_named_stream_chip_of_same_kind() {
    const GUID: &str = "guid-unnamed-preserves-named";
    // Given an active named Wi-Fi stream chip on a device
    let world = World::new().await;
    let (dev_id, named_id, _tx1) = world.given_stream_chip(GUID, WIFI_A_NAME, ChipKind::WIFI).await;

    // When an unnamed Wi-Fi stream connects for the same device GUID
    let (dev2_id, _tx2) = world.when_add_wifi_chip_with_stream(GUID, "").await;

    // Then both chips coexist on the same device ID and the named chip stays intact
    world.then_device_ids_match(dev_id, dev2_id);
    world.then_chip_count_is(dev_id, 2).await;
    world.then_mock_chip_present(named_id, true);
    world.then_device_has_chip(dev_id, named_id, WIFI_A_NAME, ChipKind::WIFI).await;
}

/// Scenario: Two unnamed streams of the same kind coexist on the same device GUID
#[tokio::test]
async fn test_two_unnamed_streams_coexist_on_same_guid() {
    const GUID: &str = "guid-two-unnamed-coexist";
    const DEVICE_NAME: &str = "shared-grpc-dev";
    // Given an unnamed Wi-Fi stream chip on an explicitly named device
    let world = World::new().await;
    let (dev_id, first_id, _tx1) =
        world.given_stream_chip_with_device_name(GUID, DEVICE_NAME, "", ChipKind::WIFI).await;

    // When a second unnamed Wi-Fi stream connects for the same device GUID
    let (dev2_id, _tx2) =
        world.when_add_stream_chip_with_device_name(GUID, DEVICE_NAME, "", ChipKind::WIFI).await;

    // Then both chips coexist on the same device and the first keeps the explicit device name
    world.then_device_ids_match(dev_id, dev2_id);
    world.then_chip_count_is(dev_id, 2).await;
    world.then_mock_chip_present(first_id, true);
    world.then_device_has_chip(dev_id, first_id, DEVICE_NAME, ChipKind::WIFI).await;
}

/// Scenario: Differently named same-kind stream chips coexist on the same device GUID
#[tokio::test]
async fn test_differently_named_same_kind_stream_chips_coexist() {
    const GUID: &str = "guid-different-names";
    // Given an active named cellular stream chip on a device
    let world = World::new_with_cellular().await;
    let (dev_id, chip_a, _tx1) =
        world.given_stream_chip(GUID, CELL_A_NAME, ChipKind::CELLULAR).await;

    // When a second cellular stream connects with a different name for the same GUID
    let (dev2_id, _tx2) = world.when_add_stream_chip(GUID, CELL_B_NAME, ChipKind::CELLULAR).await;

    // Then both cellular chips coexist on the same device ID
    world.then_device_ids_match(dev_id, dev2_id);
    world.then_chip_count_is(dev_id, 2).await;
    world.then_mock_chip_present(chip_a, true);
    world.then_device_has_chip(dev_id, chip_a, CELL_A_NAME, ChipKind::CELLULAR).await;
    world.then_coexists(dev_id, chip_a, CELL_B_NAME, ChipKind::CELLULAR).await;
}

/// Scenario: Sole-chip stream supersede rollback auto-deletes empty device on create error
#[tokio::test]
async fn test_sole_chip_stream_supersede_rollback_deletes_empty_device_on_create_error() {
    const GUID: &str = "guid-sole-chip-rollback";
    // Given a device with a sole stream-backed cellular chip and failing chip creation
    let world = World::new_with_cellular().await;
    let (dev_id, old_id, _tx1) = world.given_stream_chip(GUID, CELL_NAME, ChipKind::CELLULAR).await;
    world.given_cellular_create_will_fail();

    // When a replacement cellular stream with the same name fails during creation
    world.when_try_add_stream_chip(GUID, CELL_NAME, ChipKind::CELLULAR).await;

    // Then the create error surfaces, the old chip is removed, and the empty device is deleted
    world.then_error_is_actor_communication_with(SIMULATED_CREATE_ERR);
    world.then_mock_chip_present(old_id, false);
    world.then_device_get_is_none(dev_id).await;

    // When chip creation recovers and the same GUID and chip name reconnect
    world.when_restore_cellular_create();
    let (recreated_id, _tx2) =
        world.when_add_stream_chip(GUID, CELL_NAME, ChipKind::CELLULAR).await;

    // Then a fresh device is created cleanly with one chip
    world.then_chip_count_is(recreated_id, 1).await;
}

/// Scenario: Multi-chip stream supersede rollback keeps sibling chip and device on create error
#[tokio::test]
async fn test_multi_chip_stream_supersede_rollback_preserves_sibling_chip_and_device() {
    const GUID: &str = "guid-multi-chip-rollback";
    // Given a device with both Wi-Fi and cellular stream chips and failing cellular creation
    let world = World::new_with_cellular().await;
    let (dev_id, wifi_id, _wtx) = world.given_stream_chip(GUID, WIFI_NAME, ChipKind::WIFI).await;
    let (_, old_cell, _ctx) = world.given_stream_chip(GUID, CELL_NAME, ChipKind::CELLULAR).await;
    world.given_cellular_create_will_fail();

    // When a replacement cellular stream with the same name fails during creation
    world.when_try_add_stream_chip(GUID, CELL_NAME, ChipKind::CELLULAR).await;

    // Then the create error surfaces, the stale cellular chip is gone, and the Wi-Fi sibling stays
    world.then_error_is_actor_communication_with(SIMULATED_CREATE_ERR);
    world.then_mock_chip_present(old_cell, false);
    world.then_mock_chip_present(wifi_id, true);
    world.then_chip_count_is(dev_id, 1).await;
    world.then_device_has_chip(dev_id, wifi_id, WIFI_NAME, ChipKind::WIFI).await;
}

/// Scenario: Named stream add does not supersede a non-stream chip of the same kind and name
#[tokio::test]
async fn test_named_stream_reconnect_preserves_existing_non_stream_chip_of_same_kind() {
    const GUID: &str = "guid-named-non-stream-preserved";
    // Given a device with an existing non-stream Wi-Fi chip
    let world = World::new().await;
    let (dev_id, orig_id) = world.given_wifi_id(GUID, WIFI_A_NAME).await;

    // When a stream-backed Wi-Fi chip connects with the same name and GUID
    world.when_try_add_stream_chip(GUID, WIFI_A_NAME, ChipKind::WIFI).await;

    // Then DuplicateChip is returned and the existing non-stream chip remains intact
    world.then_error_is_duplicate_chip(WIFI_A_NAME);
    world.then_mock_chip_present(orig_id, true);
    world.then_chip_count_is(dev_id, 1).await;
    world.then_device_has_chip(dev_id, orig_id, WIFI_A_NAME, ChipKind::WIFI).await;
}

/// Scenario: Non-stream AddChipByGuid against existing same-kind same-name stream chip fails
#[tokio::test]
async fn test_non_stream_add_chip_against_existing_same_name_stream_chip_returns_duplicate_chip() {
    const GUID: &str = "guid-non-stream-dup-stream";
    // Given an active stream-backed cellular chip on a device
    let world = World::new_with_cellular().await;
    let (dev_id, orig_id, _tx1) =
        world.given_stream_chip(GUID, CELL_NAME, ChipKind::CELLULAR).await;

    // When a non-stream AddChipByGuid request arrives for the same kind and name
    world.when_try_add_chip_by_guid(GUID, CELL_NAME, ChipKind::CELLULAR).await;

    // Then DuplicateChip is returned for that kind and name while the stream chip stays intact
    world.then_error_is_duplicate_chip_of(ChipKind::CELLULAR, CELL_NAME);
    world.then_mock_chip_present(orig_id, true);
    world.then_chip_count_is(dev_id, 1).await;
    world.then_device_has_chip(dev_id, orig_id, CELL_NAME, ChipKind::CELLULAR).await;
}

/// Scenario: Named stream chip coexists with a different-kind stream chip of the same name
#[tokio::test]
async fn test_named_stream_chip_coexists_with_different_kind_same_name_stream_chip() {
    const GUID: &str = "guid-cross-kind-same-name";
    const SHARED_NAME: &str = "shared-chip";
    // Given an active stream-backed cellular chip with a shared name on a device
    let world = World::new_with_cellular().await;
    let (dev_id, cell_id, _tx1) =
        world.given_stream_chip(GUID, SHARED_NAME, ChipKind::CELLULAR).await;

    // When a stream-backed Wi-Fi chip connects with the same name on the same device GUID
    let (dev2_id, _tx2) = world.when_add_stream_chip(GUID, SHARED_NAME, ChipKind::WIFI).await;

    // Then both chips coexist on the same device ID
    world.then_device_ids_match(dev_id, dev2_id);
    world.then_chip_count_is(dev_id, 2).await;
    world.then_mock_chip_present(cell_id, true);
    world.then_device_has_chip(dev_id, cell_id, SHARED_NAME, ChipKind::CELLULAR).await;
    world.then_coexists(dev_id, cell_id, SHARED_NAME, ChipKind::WIFI).await;
}

/// Scenario: CELLULAR_DATA or ETHERNET arriving first creates that chip kind (not a BLE beacon)
/// with a populated variant, so a subsequent Bluetooth chip can be patched without a chip name
/// (b/585464987).
#[tokio::test]
async fn test_cellular_data_and_ethernet_first_chip_preserve_kind_and_allow_unnamed_bt_patch() {
    for (first_kind, guid, dev_name) in [
        (ChipKind::CELLULAR_DATA, "guid-cellular-data-first", "emu-cold-boot-cell"),
        (ChipKind::ETHERNET, "guid-ethernet-first", "emu-cold-boot-eth"),
    ] {
        let mut first_mock = MockChipClient::new();
        first_mock.expect_create().times(1).returning(move |_, params| {
            assert_eq!(params.chip.kind, first_kind);
            assert!(
                matches!(
                    (first_kind, &params.chip.variant),
                    (ChipKind::CELLULAR_DATA, Some(netsim_model::ChipVariant::CellularData(_)))
                        | (ChipKind::ETHERNET, Some(netsim_model::ChipVariant::Ethernet(_)))
                ),
                "expected populated variant for {first_kind:?}, got {:?}",
                params.chip.variant
            );
            Ok(())
        });
        first_mock.expect_read().returning(move |id| {
            Ok(netsim_model::Chip {
                id: id.0,
                kind: first_kind,
                variant: Some(netsim_model::ChipVariant::try_from(first_kind).unwrap()),
                ..Default::default()
            })
        });
        first_mock.expect_read_statistics().returning(|| Ok(Box::from(Vec::new())));

        let mut bt_mock = MockChipClient::new();
        bt_mock.expect_create().times(1).returning(|_, params| {
            assert_eq!(params.chip.kind, ChipKind::BLUETOOTH);
            Ok(())
        });
        bt_mock.expect_read().returning(|id| {
            Ok(netsim_model::Chip {
                id: id.0,
                kind: ChipKind::BLUETOOTH,
                variant: Some(netsim_model::ChipVariant::try_from(ChipKind::BLUETOOTH).unwrap()),
                ..Default::default()
            })
        });
        bt_mock.expect_update().times(1).returning(|_, _| Ok(netsim_model::Chip::default()));
        bt_mock.expect_read_statistics().returning(|| Ok(Box::from(Vec::new())));

        let mut chip_clients: HashMap<ChipKind, Box<dyn netsim_model::ChipClient>> = HashMap::new();
        chip_clients.insert(first_kind, Box::new(first_mock));
        chip_clients.insert(ChipKind::BLUETOOTH, Box::new(bt_mock));

        let mut link_mock = link_api::MockLinkClient::new();
        link_mock.expect_notify_chip_added().returning(|_, _| Ok(()));

        let world = World::with_clients(chip_clients, link_mock).await;

        // When CELLULAR_DATA/ETHERNET (even with variant: None) arrives first and creates the device
        let dev_id = world
            .client
            .add_chip(device_api::DeviceAddChip {
                device_guid: guid.to_string(),
                device_config: device_api::DeviceConfig {
                    name: dev_name.to_string(),
                    visible: true,
                    ..Default::default()
                },
                chip: netsim_model::Chip { kind: first_kind, variant: None, ..Default::default() },
                packet_stream: None,
                packet_sink: None,
                avd_mac: None,
            })
            .await
            .unwrap();

        // Then the device has that chip kind, not a fallback BLUETOOTH beacon
        let device = world.client.get(dev_id).await.unwrap().unwrap();
        assert_eq!(device.chips.len(), 1);
        assert_eq!(device.chips[0].kind, first_kind);

        // When the real Bluetooth controller attaches afterwards on the same device
        let bt_dev_id = world
            .client
            .add_chip(device_api::DeviceAddChip {
                device_guid: guid.to_string(),
                device_config: device_api::DeviceConfig {
                    name: dev_name.to_string(),
                    visible: true,
                    ..Default::default()
                },
                chip: netsim_model::Chip {
                    kind: ChipKind::BLUETOOTH,
                    variant: Some(
                        netsim_model::ChipVariant::try_from(ChipKind::BLUETOOTH).unwrap(),
                    ),
                    ..Default::default()
                },
                packet_stream: None,
                packet_sink: None,
                avd_mac: None,
            })
            .await
            .unwrap();
        assert_eq!(dev_id, bt_dev_id);

        // Then patching the Bluetooth chip without a chip name succeeds (no AmbiguousEmptyMatch)
        let update = device_api::DeviceUpdate {
            chips: Some(vec![netsim_model::ChipUpdate {
                kind: Some(ChipKind::BLUETOOTH),
                variant: Some(netsim_model::ChipVariantUpdate::Bluetooth(
                    netsim_model::BluetoothUpdate {
                        low_energy: netsim_model::RadioUpdate { state: Some(false) },
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }]),
            ..Default::default()
        };
        world.client.update(dev_id, update).await.unwrap();
    }
}

/// Scenario: First chip with ChipKind::UNSPECIFIED and variant: None is rejected rather than
/// falling back to a BLE beacon.
#[tokio::test]
async fn test_unspecified_first_chip_with_none_variant_returns_unsupported() {
    let chip_clients: HashMap<ChipKind, Box<dyn netsim_model::ChipClient>> = HashMap::new();
    let link_mock = link_api::MockLinkClient::new();
    let world = World::with_clients(chip_clients, link_mock).await;

    let err = world
        .client
        .add_chip(device_api::DeviceAddChip {
            device_guid: "guid-unspecified".to_string(),
            device_config: device_api::DeviceConfig {
                name: "emu-bad-chip".to_string(),
                visible: true,
                ..Default::default()
            },
            chip: netsim_model::Chip {
                kind: ChipKind::UNSPECIFIED,
                variant: None,
                ..Default::default()
            },
            packet_stream: None,
            packet_sink: None,
            avd_mac: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(
            device_actor::DeviceError::downcast_from(&err),
            Some(device_actor::DeviceError::ChipKindNotSupported(_))
        ),
        "expected ChipKindNotSupported, got {err:?}"
    );
}

/// Scenario: Emulator chip registration propagates adb_serial into capture creation
#[tokio::test]
async fn test_add_chip_propagates_emulator_adb_serial_to_capture() {
    // Given a running Device Actor connected to a recording capture client
    let capture_sender = std::sync::Arc::new(capture_api::RecordingCaptureSender::new());
    let world = World::new_with_capture(capture_sender.clone()).await;

    // When two Pixel_6 emulators connect with distinct ADB serials
    let _first_id = world
        .given_emulator_device("guid-1", "Pixel_6", "emulator-5554", "00:00:00:00:00:01")
        .await;
    let _second_id = world
        .given_emulator_device("guid-2", "Pixel_6", "emulator-5556", "00:00:00:00:00:02")
        .await;

    // Then each capture creation request carries its emulator's display name and ADB serial
    let created = capture_sender.created_captures();
    assert_eq!(created.len(), 2);
    assert_eq!(created[0].1.device_name, "Pixel_6");
    assert_eq!(created[0].1.adb_serial, "emulator-5554");
    assert_eq!(created[1].1.device_name, "Pixel_6");
    assert_eq!(created[1].1.adb_serial, "emulator-5556");
}

fn bt_addr(dev: &netsim_model::Device) -> &str {
    let Some(netsim_model::ChipVariant::Bluetooth(bt)) = &dev.chips[0].variant else {
        panic!("expected Bluetooth chip variant");
    };
    &bt.address
}

// Scenario: NotifyChipAddress updates Bluetooth MAC without echoing an Update to the chip actor
#[tokio::test]
async fn test_notify_chip_address_updates_bluetooth_mac_without_chip_update() {
    // Given a running DeviceActor with a Bluetooth device chip initially having an empty address
    let world = World::new().await;
    let id = world.given_emulator_device("guid-bt-1", "Pixel_9", "emulator-5554", "").await;
    let cid = netsim_model::ChipId(world.client.get(id).await.unwrap().unwrap().chips[0].id);
    let mut rx = world.given_event_subscriber().await;
    // When BluetoothActor sends a NotifyChipAddress back-update
    world.client.notify_chip_address(id, cid, "BB:BB:BB:00:00:01".into()).await.unwrap();
    // Then DeviceActor stores the MAC, notifies subscribers, and avoids echoing a chip Update
    assert_eq!(bt_addr(&world.client.get(id).await.unwrap().unwrap()), "BB:BB:BB:00:00:01");
    world.then_event_notified(&mut rx).await;
    world.then_chips_received_updates(&[]);
}

// Scenario: NotifyChipAddress returns DeviceNotFound for an unknown device ID
#[tokio::test]
async fn test_notify_chip_address_unknown_device_returns_device_not_found() {
    // Given a running DeviceActor with no device matching DeviceId(999)
    let world = World::new().await;
    // When NotifyChipAddress targets an unknown device ID
    let (d, c, a) =
        (device_api::DeviceId(999), netsim_model::ChipId(1), "BB:BB:BB:00:00:02".into());
    let err = world.client.notify_chip_address(d, c, a).await.unwrap_err();
    // Then DeviceActor returns DeviceNotFound
    let dev_err = device_actor::DeviceError::downcast_from(&err);
    assert!(matches!(dev_err, Some(device_actor::DeviceError::DeviceNotFound(_))));
}

// Scenario: GetRadioStats refreshes a Bluetooth device chip's address from chip_client.read
#[tokio::test]
async fn test_get_radio_stats_refreshes_bluetooth_device_address() {
    // Given a Bluetooth device chip whose chip actor assigned a MAC before NotifyChipAddress runs
    let world = World::new().await;
    let id = world.given_emulator_device("guid-bt-2", "Pixel_9", "emulator-5556", "").await;
    let cid = netsim_model::ChipId(world.client.get(id).await.unwrap().unwrap().chips[0].id);
    {
        let mut chips = world.mock_chips.lock().unwrap();
        let Some(netsim_model::ChipVariant::Bluetooth(bt)) =
            chips.get_mut(&cid).and_then(|c| c.variant.as_mut())
        else {
            panic!("expected Bluetooth chip in mock_chips");
        };
        bt.address = "BB:BB:BB:00:00:07".into();
    }
    let mut rx = world.given_event_subscriber().await;
    // When GetRadioStats runs (as performed by ListDevices)
    world.client.get_radio_stats().await.unwrap();
    // Then DeviceActor reflects the assigned MAC from BluetoothActor and notifies subscribers
    assert_eq!(bt_addr(&world.client.get(id).await.unwrap().unwrap()), "BB:BB:BB:00:00:07");
    world.then_event_notified(&mut rx).await;
}

// Scenario: NotifyChipAddress ignores an empty address and preserves the chip's MAC
#[tokio::test]
async fn test_notify_chip_address_ignores_empty_address() {
    // Given a Bluetooth device chip with an assigned MAC
    let world = World::new().await;
    let dev_id = world.given_emulator_device("guid-bt-3", "Pixel_9", "emulator-5558", "").await;
    let dev_cid =
        netsim_model::ChipId(world.client.get(dev_id).await.unwrap().unwrap().chips[0].id);
    world.client.notify_chip_address(dev_id, dev_cid, "BB:BB:BB:00:00:09".into()).await.unwrap();
    // When NotifyChipAddress sends an empty address
    world.client.notify_chip_address(dev_id, dev_cid, String::new()).await.unwrap();
    // Then the device chip retains its assigned MAC
    assert_eq!(bt_addr(&world.client.get(dev_id).await.unwrap().unwrap()), "BB:BB:BB:00:00:09");
}

// Scenario: NotifyChipAddress ignores a BLE beacon chip
#[tokio::test]
async fn test_notify_chip_address_ignores_ble_beacon_chip() {
    // Given a BLE beacon chip with its initial MAC
    let world = World::new().await;
    let beacon_id = world.when_create_device("beacon-1").await;
    let beacon_cid =
        netsim_model::ChipId(world.client.get(beacon_id).await.unwrap().unwrap().chips[0].id);
    let beacon_addr = bt_addr(&world.client.get(beacon_id).await.unwrap().unwrap()).to_string();
    // When NotifyChipAddress sends a MAC update targeting the beacon chip
    world
        .client
        .notify_chip_address(beacon_id, beacon_cid, "BB:BB:BB:00:00:0A".into())
        .await
        .unwrap();
    // Then the beacon chip's address is unchanged
    assert_eq!(bt_addr(&world.client.get(beacon_id).await.unwrap().unwrap()), beacon_addr);
}

// Scenario: AddChipByGuid rejects a non-finite pose when creating a new device
#[tokio::test]
async fn test_add_chip_by_guid_rejects_non_finite_pose_for_new_device() {
    // Given a running Device Actor
    let world = World::new().await;

    for (case, pose, expected_err) in NON_FINITE_POSES {
        // When I add a chip for a new GUID with a NaN or infinite pose component
        let mut params = World::create_device_add_chip_params(
            format!("guid-bad-pose-{case}"),
            "beacon".to_string(),
            "00:00:00:00:00:00".to_string(),
        );
        params.device_config.pose = pose;
        let err = world.client.add_chip(params).await.expect_err(case);
        // Then the request fails with InvalidInput
        assert_invalid_input(&err, expected_err, case);
    }

    // Then no device or chip is created
    assert!(world.client.list().await.unwrap().is_empty());
    assert!(world.mock_chips.lock().unwrap().is_empty());
}
