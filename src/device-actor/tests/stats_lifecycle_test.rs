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

use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use device_actor::err::Code;
use netsim_model::{ChipKind, Pose};

use crate::world::{FailingChipMode, World};

// Scenario: Stats are written to file on shutdown
//   Given a running Device Actor with a stats file path
//   When I add multiple devices
//   And I shut down the actor (drop World)
//   Then the global stats are written to the file
//   And the stats contain the correct device count, peak count, and version
#[tokio::test]
async fn test_stats_persistence_on_shutdown() {
    let (path, _) = World::temp_stats_path();
    {
        let mut world = World::new_with_stats(path.clone(), None).await;
        // Wait for Actor to fully start
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        world.when_add_chip("guid-1", "beacon").await;
        world.when_add_chip("guid-2", "beacon-2").await;
        world.detach_stats_cleanup();
        world.when_shutdown_actor().await;
    }
    World::verify_stats_file_content(&path, "0.0.0-test", 2, 2).await;
}

// Scenario: Peak concurrent devices are tracked correctly
//   Given a running Device Actor
//   When I add 5 devices
//   And I remove 2 devices
//   And I shut down the actor
//   Then the stats file shows 3 active devices and 5 peak concurrent devices
#[tokio::test]
async fn test_peak_concurrent_persistence() {
    let (path, _) = World::temp_stats_path();
    {
        let mut world = World::new_with_stats(path.clone(), None).await;

        let mut ids = Vec::new();
        for i in 0..5 {
            let name = format!("device-{}", i);
            let id = world.when_create_device(&name).await;
            ids.push(id);
            // Wait slightly for creating
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        world.when_delete_device(ids[3]).await;
        world.when_delete_device(ids[4]).await;
        world.detach_stats_cleanup();
        world.when_shutdown_actor().await;
    }
    // Note: device_count in proto is cumulative (legacy behavior)
    World::verify_stats_file_content(&path, "0.0.0-test", 5, 5).await;
}

// Scenario: Stats are saved periodically (every 100ms)
//   Given a running Device Actor with a stats file path and 100ms interval
//   When I wait for the stats tick (300ms)
//   Then the global stats are written to the file
#[tokio::test]
async fn test_stats_periodic_save() {
    let (path, _) = World::temp_stats_path();
    let _world =
        World::new_with_stats(path.clone(), Some(std::time::Duration::from_millis(100))).await;
    World::verify_stats_file_content(&path, "0.0.0-test", 0, 0).await;
}

// Scenario: Radio Stats are persisted for deleted chips
//   Given a running Device Actor
//   When I add a device and send packets
//   And I delete the device
//   Then the global stats file contains the radio stats for the deleted chip
#[tokio::test]
async fn test_radio_stats_persistence() {
    let (path, _) = World::temp_stats_path();
    {
        let mut world = World::new_with_stats(path.clone(), None).await;

        // Add device with transport stream
        world.given_device_with_transport_stream("guid-1", "chip-1").await;

        // Set to LE-only to avoid ambiguity drop
        let device_id = world.current_device_id.unwrap();
        world
            .when_update_device_chip(
                device_id,
                World::create_bluetooth_chip_update(Some(true), Some(false)),
            )
            .await;

        // Send Packets (Rx from transport perspective = Radio Tx)
        const PACKET_COUNT: usize = 10;
        const PACKET_SIZE: usize = 100;
        const EXPECTED_BYTES: u64 = (PACKET_COUNT * PACKET_SIZE) as u64;

        // 10 packets, 100 bytes each -> 1000 bytes
        world.when_send_packets_to_transport(PACKET_COUNT, PACKET_SIZE).await;

        // Wait for packets to flow through the stream (async processing)
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Remove device (triggers archive + save)
        let device_id = world.current_device_id.unwrap();
        world.when_delete_device(device_id).await;

        // Verify file content has archived stats
        world
            .verify_radio_stats_persisted(
                Some(EXPECTED_BYTES), // tx_bytes
                None,                 // rx_bytes
                Some(10),             // tx_count
                None,                 // rx_count
                Some("BLUETOOTH_LOW_ENERGY"),
            )
            .await;
    }
}

// Scenario: WiFi radio stats (generic) are persisted
//   Given I have a generic World
//   And I have a Wifi chip
//   And given generic radio stats for this chip are primed
//   When I wait for stats to settle
//   And I delete the device
//   Then the persisted radio stats should match the generic stats
#[tokio::test]
async fn test_wifi_radio_stats_persistence() {
    let (path, _) = World::temp_stats_path();
    {
        let mut world = World::new_with_stats(path.clone(), None).await;

        // Given I have a Wifi chip
        let device_id = world.given_wifi_chip("wifi").await;
        world.current_device_id = Some(device_id);

        // And given generic radio stats for this chip are primed
        world.given_radio_stats_primed(netsim_model::RadioKind::Wifi, 100, 200).await;

        // When I wait for stats to settle
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // And I delete the device
        world.when_delete_device(device_id).await;

        // Then the persisted radio stats should match the generic stats
        world.current_device_id = Some(device_id);
        world
            .verify_radio_stats_persisted(
                Some(100),    // tx_bytes
                Some(200),    // rx_bytes
                None,         // tx_count
                None,         // rx_count
                Some("WIFI"), // kind
            )
            .await;
    }
}

// Scenario: Detailed WiFi stats are persisted
//   Given I have a World with existing stats file path
//   And I have a Wifi chip
//   And given mock Wifi stats are primed
//   When I wait for stats to settle
//   And I shut down the actor (or delete the device)
//   Then the stats file should contain the expected Wifi stats
#[tokio::test]
async fn test_detailed_wifi_stats_persist_on_tick() {
    let (path, _) = World::temp_stats_path();

    {
        let mut world =
            World::new_with_stats(path.clone(), Some(std::time::Duration::from_millis(50))).await;

        // Given I have a Wifi chip
        let device_id = world.given_wifi_chip("wifi").await;

        // And given mock Wifi stats are primed
        {
            let device = world.client.get(device_id).await.unwrap().unwrap();
            let chip_id = device.chips[0].id;

            let mut stats = netsim_proto::stats::WifiStats::default();
            stats.hwsim_frames_rx = Some(42);
            stats.hwsim_frames_tx = Some(24);
            world.given_mock_wifi_stats_for_chip(chip_id, stats);
        }

        // When I wait for stats to settle
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Then the stats file should contain the expected Wifi stats
        world.current_device_id = Some(device_id);
        world
            .then_wifi_stats_should_match(|wifi_stats| {
                // "hwsim_frames_rx" is the proto field name.
                assert_eq!(wifi_stats["hwsim_frames_rx"].as_i64(), Some(42));
                assert_eq!(wifi_stats["hwsim_frames_tx"].as_i64(), Some(24));
            })
            .await;

        // When I delete the device
        world.when_delete_device(device_id).await;
    }
}

// Scenario: Wifi Stats Persistence (Mocked)
//   Given I have a generic World
//   And I have a Wifi chip
//   And given mock Wifi stats are primed
//   When I wait for stats to settle
//   And I shut down the actor
//   Then the stats file should contain the expected Wifi stats
#[tokio::test]
async fn test_detailed_wifi_stats_persist_on_shutdown() {
    let (path, _) = World::temp_stats_path();

    {
        let mut world =
            World::new_with_stats(path.clone(), Some(std::time::Duration::from_millis(50))).await;

        // Given I have a Wifi chip
        let device_id = world.given_wifi_chip("wifi").await;

        // And given mock Wifi stats are primed
        {
            let device = world.client.get(device_id).await.unwrap().unwrap();
            let chip_id = device.chips[0].id;

            let mut stats = netsim_proto::stats::WifiStats::new();
            stats.set_hostapd_errors(5);
            stats.set_hwsim_frames_tx(10);
            world.given_mock_wifi_stats_for_chip(chip_id, stats);
        }

        // When I wait for stats to settle
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // And I shut down the actor (triggering save)
        world.when_shutdown_actor().await;

        // Then the stats file should contain the expected Wifi stats
        world.current_device_id = Some(device_id);
        world
            .then_wifi_stats_should_match(|wifi_stats| {
                // Check fields existence (Strict snake_case)
                assert!(wifi_stats.get("hostapd_errors").is_some(), "hostapd_errors missing");
                assert!(wifi_stats.get("hwsim_frames_tx").is_some(), "hwsim_frames_tx missing");

                // Verify values
                if let Some(val) = wifi_stats.get("hostapd_errors").and_then(|v| v.as_i64()) {
                    assert_eq!(val, 5);
                }
                if let Some(val) = wifi_stats.get("hwsim_frames_tx").and_then(|v| v.as_i64()) {
                    assert_eq!(val, 10);
                }
            })
            .await;
    }
}

// Scenario: Bluetooth Dual Mode (BLE + Classic) stats are persisted
#[tokio::test]
async fn test_bluetooth_dual_mode_persistence() {
    let (path, _) = World::temp_stats_path();
    {
        let mut world =
            World::new_with_stats(path.clone(), Some(std::time::Duration::from_millis(100))).await;
        // Add Bluetooth chip (ChipKind::BLUETOOTH maps to default mock which reads from
        // shared stats)
        let device_id = world.when_add_chip("guid-bt", "bluetooth").await;

        // Fetch chip ID
        let device = world.client.get(device_id).await.unwrap().unwrap();
        let chip_id = device.chips[0].id;

        // Prime stats for this chip (Dual Mode)
        {
            let mut stats_vec = world.radio_stats.lock().unwrap();

            // BLE Stats
            let mut stats_ble = netsim_model::NetsimRadioStats::default();
            stats_ble.id = chip_id;
            stats_ble.kind = netsim_model::RadioKind::BluetoothLowEnergy;
            stats_ble.tx_bytes = 1000;
            stats_ble.rx_bytes = 2000;
            stats_vec.push(stats_ble);

            // Classic Stats
            let mut stats_classic = netsim_model::NetsimRadioStats::default();
            stats_classic.id = chip_id;
            stats_classic.kind = netsim_model::RadioKind::BluetoothClassic;
            stats_classic.tx_bytes = 3000;
            stats_classic.rx_bytes = 4000;
            stats_vec.push(stats_classic);
        }

        // Wait for stats to settle and valid periodic write
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Verify periodic stats (before deletion)
        world.current_device_id = Some(device_id);
        world
            .verify_radio_stats_persisted(
                Some(1000),
                Some(2000),
                None,
                None,
                Some("BLUETOOTH_LOW_ENERGY"),
            )
            .await;
        world
            .verify_radio_stats_persisted(
                Some(3000),
                Some(4000),
                None,
                None,
                Some("BLUETOOTH_CLASSIC"),
            )
            .await;

        // Delete device
        world.when_delete_device(device_id).await;

        // Verify archived stats (after deletion)
        world
            .verify_radio_stats_persisted(
                Some(1000),
                Some(2000),
                None,
                None,
                Some("BLUETOOTH_LOW_ENERGY"),
            )
            .await;
        world
            .verify_radio_stats_persisted(
                Some(3000),
                Some(4000),
                None,
                None,
                Some("BLUETOOTH_CLASSIC"),
            )
            .await;
    }
}

// Scenario: Bluetooth Fallback (Client returns no stats) archives Dual Mode
#[tokio::test]
async fn test_bluetooth_fallback_persistence() {
    let (path, _) = World::temp_stats_path();
    {
        let mut world = World::new_with_stats(path.clone(), None).await;

        // Add Bluetooth chip with transport stream
        let (device_id, tx) =
            world.when_add_chip_with_stream("guid-bt-fallback", "bt-fallback").await;

        // Fetch chip ID
        let device = world.client.get(device_id).await.unwrap().unwrap();
        let chip = &device.chips[0];
        // Ensure it is BLUETOOTH kind
        assert_eq!(chip.kind, netsim_model::ChipKind::BLUETOOTH);

        // Send Packets (to populate StreamStats)
        // We do NOT prime `radio_stats`, so client.read_statistics() returns empty vec.
        // This forces fallback to StreamStats.
        let packet = vec![0u8; 100];
        tx.send(bytes::Bytes::from(packet.clone())).unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Update chip to have ONLY LE enabled (to avoid ambiguity in fallback)
        world
            .when_update_device_chip(
                device_id,
                World::create_bluetooth_chip_update(Some(true), Some(false)),
            )
            .await;

        // Delete device (triggers archive)
        world.when_delete_device(device_id).await;

        // Verify archived stats contain BLE (Fallback logic maps to one if possible
        //    or drops if ambiguous)
        // In this case, we disabled Classic, so it maps to BLE.
        world.current_device_id = Some(device_id);
        world
            .verify_radio_stats_persisted(
                Some(100), // StreamStats bytes
                Some(0),   // Rx bytes 0
                None,
                None,
                Some("BLUETOOTH_LOW_ENERGY"),
            )
            .await;
    }
}

// Scenario: Dual Mode Fallback (Ambiguous) - Should drop stats
// When we have StreamStats but the chip is Dual Mode (BLE+Classic) and we
// deleted the device, we don't know if the traffic was BLE or Classic. To avoid
// guessing wrong, we drop it.
#[tokio::test]
async fn test_dual_mode_fallback_persistence() {
    let (path, _) = World::temp_stats_path();
    {
        let mut world = World::new_with_stats(path.clone(), None).await;

        // Add Bluetooth chip (Default is Dual Mode)
        let (device_id, tx) = world.when_add_chip_with_stream("guid-bt-dual", "bt-dual").await;

        let device = world.client.get(device_id).await.unwrap().unwrap();
        let chip = &device.chips[0];
        assert!(chip.is_le_enabled());
        assert!(chip.is_classic_enabled());

        // Send Packets
        tx.send(bytes::Bytes::from(vec![0u8; 50])).unwrap();
        tx.send(bytes::Bytes::from(vec![0u8; 50])).unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Delete device (Client has no stats, so falls back to StreamStats)
        world.when_delete_device(device_id).await;

        // Verify stats persisted (Should be dropped)
        world.current_device_id = Some(device_id);
        world.verify_radio_stats_absent().await;
    }
}

// Scenario: Bluetooth Beacon stats are persisted
#[tokio::test]
async fn test_beacon_stats_persistence() {
    let (path, _) = World::temp_stats_path();
    {
        let mut world = World::new_with_stats(path.clone(), None).await;

        // Add Beacon Chip

        let device_create = device_api::DeviceCreate {
            device_config: device_api::DeviceConfig::new(
                "beacon-device".to_string(),
                true,
                Pose::default(),
                false,
            ),
            chip: device_api::DeviceChipCreate {
                name: "beacon-1".to_string(),
                manufacturer: "Netsim".to_string(),
                product_name: "Beacon".to_string(),
                chip: device_api::ChipCreateVariant::Beacon(netsim_model::BleBeacon {
                    address: "00:00:00:00:00:01".to_string(),
                    settings: Some(netsim_model::AdvertiseSettings {
                        scannable: true,
                        timeout: 1000,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            },
        };

        let device_id = world.client.create_device(device_create).await.unwrap();
        world.current_device_id = Some(device_id);

        // Add Scanner Device

        let scanner_create = device_api::DeviceCreate {
            device_config: device_api::DeviceConfig::new(
                "scanner-device".to_string(),
                true,
                Pose::default(),
                false,
            ),
            chip: device_api::DeviceChipCreate {
                name: "scanner-1".to_string(),
                manufacturer: "Netsim".to_string(),
                product_name: "Scanner".to_string(),
                chip: device_api::ChipCreateVariant::Bluetooth(netsim_model::BluetoothCreate {
                    address: "00:00:00:00:00:02".to_string(),
                    bt_properties: Default::default(),
                    mode: netsim_model::BluetoothMode::Scanner(netsim_model::ScannerParams {
                        active: false,
                    }),
                }),
            },
        };
        let scanner_id = world.client.create_device(scanner_create).await.unwrap();

        // Prime Stats (Mock client doesn't run backend)
        let beacon_device = world.client.get(device_id).await.unwrap().unwrap();
        let beacon_chip_id = beacon_device.chips[0].id;

        let scanner_device = world.client.get(scanner_id).await.unwrap().unwrap();
        let scanner_chip_id = scanner_device.chips[0].id;

        {
            let mut stats_vec = world.radio_stats.lock().unwrap();

            let mut beacon_stats = netsim_model::NetsimRadioStats::default();
            beacon_stats.id = beacon_chip_id;
            beacon_stats.kind = netsim_model::RadioKind::BluetoothLowEnergy;
            beacon_stats.tx_count = 10;
            beacon_stats.tx_bytes = 100;
            stats_vec.push(beacon_stats);

            let mut scanner_stats = netsim_model::NetsimRadioStats::default();
            scanner_stats.id = scanner_chip_id;
            scanner_stats.kind = netsim_model::RadioKind::BluetoothLowEnergy;
            scanner_stats.rx_count = 10;
            scanner_stats.rx_bytes = 100;
            stats_vec.push(scanner_stats);
        }

        // Wait for stats to settle
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        // Delete Devices
        world.when_delete_device(device_id).await;
        world.when_delete_device(scanner_id).await;

        // Verify Stats
        // Beacon (Tx)
        world.current_device_id = Some(device_id);
        world
            .verify_radio_stats_persisted(
                Some(100), // tx_bytes
                None,
                Some(10), // tx_count
                None,
                Some("BLUETOOTH_LOW_ENERGY"),
            )
            .await;

        // Scanner (Rx)
        world.current_device_id = Some(scanner_id);
        world
            .verify_radio_stats_persisted(
                None,
                Some(100), // rx_bytes
                None,
                Some(10), // rx_count
                Some("BLUETOOTH_LOW_ENERGY"),
            )
            .await;
    }
}

// Scenario: Non-fatal runtime error statistics are persisted to the stats JSON file on shutdown
//   Given a running Device Actor with a stats file path
//   When a structured error code is recorded in the global ErrorStatsTable
//   And I shut down the actor
//   Then the persisted stats JSON file includes error_stats with the recorded error code
#[tokio::test]
async fn test_error_stats_persisted_on_shutdown() {
    let (path, _) = World::temp_stats_path();
    // Route a tagged `error!` through the global ErrorStatsLayer installed by init_for_test.
    common::util::netsim_logger::init_for_test();
    tracing::error!(code = 66001u32, "injected error for error_stats persistence test");
    {
        let mut world = World::new_with_stats(path.clone(), None).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        world.detach_stats_cleanup();
        world.when_shutdown_actor().await;
    }
    let content = std::fs::read_to_string(&path).expect("Failed to read stats file");
    let json: serde_json::Value = serde_json::from_str(&content).expect("Failed to parse JSON");
    let records = json["error_stats"].as_array().expect("error_stats array missing in stats JSON");
    assert!(
        records.iter().any(|r| r["error_code"] == 66001 && r["count"].as_u64().unwrap_or(0) >= 1),
        "Expected error_code 66001 in persisted error_stats, got: {records:?}"
    );
    let _ = std::fs::remove_file(&path);
}

// Scenario: Clean device lifecycle records zero error stats
#[tokio::test(flavor = "current_thread")]
async fn test_clean_device_lifecycle_records_zero_error_stats() {
    // Given a device with a Wifi chip on a running Device Actor with isolated error stats
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::builder().spawn().await;
    let id = world.given_device_created("clean-dev").await;
    let chip = world.given_chip_added_to_device(id, "clean-wifi", World::wifi_variant()).await;
    // When I delete the chip and device and shut down the actor
    world.when_delete_chip(chip).await;
    world.when_delete_device(id).await;
    world.when_shutdown_actor().await;
    // Then the stats file is written and zero error stats are recorded
    world.then_stats_file_written().await;
    World::then_error_stats_recorded(&table, &[]);
}

// Scenario: Failed stats file replace cleans up .tmp and records error on multi-thread runtime
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_stats_write_failure_cleans_up_tmp_file() {
    // Given isolated error stats and a non-empty directory at the target stats path
    let (table, _guard) = World::given_isolated_error_stats();
    let dir = tempfile::tempdir().expect("create temp dir");
    let stats_path = dir.path().join("stats_dir");
    std::fs::create_dir_all(stats_path.join("nested")).unwrap();
    let world = World::builder().stats_path(stats_path).spawn().await;
    // When the actor shuts down and flushes stats on a blocking worker thread
    world.when_shutdown_actor().await;
    // Then .tmp is cleaned up and the isolated error stats table records StatsFileReplaceFailed
    assert!(
        std::fs::read_dir(dir.path())
            .unwrap()
            .all(|e| e.unwrap().path().extension() != Some(std::ffi::OsStr::new("tmp"))),
        "Temporary file leaked on write failure!"
    );
    World::then_error_stats_recorded(&table, &[Code::StatsFileReplaceFailed as u32]);
}

// Scenario: Radio stats query failure records GlobalRadioStatsQueryFailed (24002)
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_global_radio_stats_query_failed() {
    // Given a WiFi chip client failing on get_global_stats
    let (table, _guard) = World::given_isolated_error_stats();
    let world =
        World::given_with_failing_chip_client(ChipKind::WIFI, FailingChipMode::GlobalStatsErr)
            .spawn()
            .await;
    // When I shut down the actor
    world.when_shutdown_actor().await;
    // Then GlobalRadioStatsQueryFailed is recorded once
    World::then_error_stats_recorded(&table, &[Code::GlobalRadioStatsQueryFailed as u32]);
}

// Scenario: Invalid radio stats bytes records RadioStatsParseFailed (26005)
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_radio_stats_parse_failed() {
    // Given a WiFi chip client returning malformed global stats bytes
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::given_with_failing_chip_client(
        ChipKind::WIFI,
        FailingChipMode::GlobalStatsInvalidBytes,
    )
    .spawn()
    .await;
    // When I shut down the actor
    world.when_shutdown_actor().await;
    // Then RadioStatsParseFailed is recorded once
    World::then_error_stats_recorded(&table, &[Code::RadioStatsParseFailed as u32]);
}

// Scenario: Chip deletion failure records ChipDeleteFailed (26007)
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_chip_delete_failed() {
    // Given a device whose WiFi chip client fails on delete
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::given_with_failing_chip_client(ChipKind::WIFI, FailingChipMode::Delete)
        .spawn()
        .await;
    let dev_id =
        world.given_device_with_chip("failing-del-dev", "wifi-chip", World::wifi_variant()).await;
    // When I delete the device
    world.when_delete_device(dev_id).await;
    // Then ChipDeleteFailed is recorded once
    World::then_error_stats_recorded(&table, &[Code::ChipDeleteFailed as u32]);
    world.when_shutdown_actor().await;
}

// Scenario: ChipNotFound on device delete records zero error stats
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_chip_delete_not_found_records_zero_error_stats() {
    // Given a device whose UWB chip was already removed in the chip actor
    let (table, _guard) = World::given_isolated_error_stats();
    let world =
        World::given_with_failing_chip_client(ChipKind::UWB, FailingChipMode::DeleteNotFound)
            .spawn()
            .await;
    let dev_id =
        world.given_device_with_chip("not-found-del-dev", "uwb-chip", World::uwb_variant()).await;
    // When I delete the device
    world.when_delete_device(dev_id).await;
    // Then zero error stats are recorded
    World::then_error_stats_recorded(&table, &[]);
    world.when_shutdown_actor().await;
}

// Scenario: Chip reset failure records ChipResetFailed (26008) and returns error
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_chip_reset_failed() {
    // Given a device whose UWB chip client fails on reset
    let (table, _guard) = World::given_isolated_error_stats();
    let world =
        World::given_with_failing_chip_client(ChipKind::UWB, FailingChipMode::Reset).spawn().await;
    let dev_id =
        world.given_device_with_chip("failing-reset-dev", "uwb-chip", World::uwb_variant()).await;
    // When I try to reset the device
    world.when_try_reset_device(dev_id).await;
    // Then reset fails with chip errors and records ChipResetFailed once
    world.then_reset_rejected_with_chip_errors();
    World::then_error_stats_recorded(&table, &[Code::ChipResetFailed as u32]);
    world.when_shutdown_actor().await;
}

// Scenario: ChipNotFound on chip reset returns error but records zero error stats
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_chip_reset_not_found_records_zero_error_stats() {
    // Given a device whose UWB chip was already removed in the chip actor
    let (table, _guard) = World::given_isolated_error_stats();
    let world =
        World::given_with_failing_chip_client(ChipKind::UWB, FailingChipMode::ResetNotFound)
            .spawn()
            .await;
    let dev_id =
        world.given_device_with_chip("not-found-reset-dev", "uwb-chip", World::uwb_variant()).await;
    // When I try to reset the device
    world.when_try_reset_device(dev_id).await;
    // Then reset still surfaces chip errors while recording zero error stats
    world.then_reset_rejected_with_chip_errors();
    World::then_error_stats_recorded(&table, &[]);
    world.when_shutdown_actor().await;
}

// Scenario: NFC service stats query failure records NfcServiceStatsQueryFailed (24008)
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_nfc_service_stats_query_failed() {
    // Given an NFC chip client failing on get_service_stats
    let (table, _guard) = World::given_isolated_error_stats();
    let world =
        World::given_with_failing_chip_client(ChipKind::NFC, FailingChipMode::ServiceStatsErr)
            .spawn()
            .await;
    // When I shut down the actor
    world.when_shutdown_actor().await;
    // Then NfcServiceStatsQueryFailed is recorded once
    World::then_error_stats_recorded(&table, &[Code::NfcServiceStatsQueryFailed as u32]);
}

// Scenario: Invalid NFC service stats bytes records NfcServiceStatsParseFailed (26006)
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_nfc_service_stats_parse_failed() {
    // Given an NFC chip client returning malformed service stats bytes
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::given_with_failing_chip_client(
        ChipKind::NFC,
        FailingChipMode::ServiceStatsInvalidBytes,
    )
    .spawn()
    .await;
    // When I shut down the actor
    world.when_shutdown_actor().await;
    // Then NfcServiceStatsParseFailed is recorded once
    World::then_error_stats_recorded(&table, &[Code::NfcServiceStatsParseFailed as u32]);
}

// Scenario: Missing self_client records startup (26000) and shutdown (26001) codes
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_without_self_client_startup_and_shutdown() {
    // Given a Device Actor started without self_client and a 20ms startup timeout
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::given_without_self_client_and_startup_timeout(20).spawn().await;
    // When no devices connect within the startup timeout
    // Then the actor shuts down and records both startup and shutdown error codes
    world.then_actor_should_shutdown().await;
    World::then_error_stats_recorded(
        &table,
        &[Code::StartedWithoutSelfClient as u32, Code::ShutdownWithoutSelfClient as u32],
    );
}

// Scenario: Deleting dual-mode BT chip with fallback traffic records no errors
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_ambiguous_dual_mode_chip_stats() {
    // Given a dual-mode Bluetooth chip with isolated error stats
    let (table, _guard) = World::given_isolated_error_stats();
    let mut world = World::new().await;
    world.given_device_with_transport_stream("guid-ambig-bt", "bt-ambig").await;
    // When I send fallback stream traffic and delete the device
    world.when_send_packets_to_transport(1, 16).await;
    world.when_delete_device(world.current_device_id()).await;
    // Then zero error stats are recorded
    World::then_error_stats_recorded(&table, &[]);
    world.when_shutdown_actor().await;
}

// Scenario: Failing LinkClient notification on chip add records 24007
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_link_notify_on_chip_add_failed() {
    // Given a Device Actor with a failing LinkClient
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::given_with_failing_link_client().await;
    // When I create a device (adding a chip)
    let _dev_id = world.when_create_device("link-add-dev").await;
    // Then LinkNotifyOnChipAddFailed is recorded once
    World::then_error_stats_recorded(&table, &[Code::LinkNotifyOnChipAddFailed as u32]);
    world.when_shutdown_actor().await;
}

// Scenario: Failing LinkClient notification on chip remove records 24006
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_link_notify_on_chip_remove_failed() {
    // Given a multi-chip device on a Device Actor with a failing LinkClient
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::given_with_failing_link_client().await;
    let id = world.given_device_created("link-remove-dev").await;
    let chip = world.given_chip_added_to_device(id, "wifi-extra", World::wifi_variant()).await;
    let before = table.snapshot();
    // When I delete one chip
    world.when_delete_chip(chip).await;
    // Then LinkNotifyOnChipRemoveFailed is recorded once
    World::then_isolated_error_stats_delta(
        &table,
        &before,
        &[Code::LinkNotifyOnChipRemoveFailed as u32],
    );
    world.when_shutdown_actor().await;
}

// Scenario: Failing LinkClient notification on device delete records 24004
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_link_notify_on_device_delete_failed() {
    // Given a device on a Device Actor with a failing LinkClient
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::given_with_failing_link_client().await;
    let dev_id = world.given_device_created("link-del-dev").await;
    let before = table.snapshot();
    // When I delete the device
    world.when_delete_device(dev_id).await;
    // Then LinkNotifyOnDeviceDeleteFailed is recorded once
    World::then_isolated_error_stats_delta(
        &table,
        &before,
        &[Code::LinkNotifyOnDeviceDeleteFailed as u32],
    );
    world.when_shutdown_actor().await;
}

// Scenario: Failing LinkClient reset records 24005
#[tokio::test(flavor = "current_thread")]
async fn test_error_path_link_reset_failed() {
    // Given a Device Actor with a failing LinkClient
    let (table, _guard) = World::given_isolated_error_stats();
    let world = World::given_with_failing_link_client().await;
    // When I call global reset
    world.when_reset_is_called().await;
    // Then LinkResetFailed is recorded once
    World::then_error_stats_recorded(&table, &[Code::LinkResetFailed as u32]);
    world.when_shutdown_actor().await;
}

// Scenario: Session stats JSON round-trips as NetsimStats with error, radio, WiFi, and frontend stats
#[tokio::test]
async fn test_session_stats_json_round_trips_as_netsim_stats() {
    const TEST_TYPED_ERROR_CODE: u32 = 36_999;

    // Given the global ErrorStatsLayer and a Device Actor with primed WiFi and frontend stats
    common::util::netsim_logger::init_for_test();
    let before: HashMap<u32, u32> =
        common::util::netsim_logger::snapshot_error_stats().into_iter().collect();
    let dir = tempfile::tempdir().expect("create temp dir");
    let stats_path = dir.path().join("netsim_session_stats.json");
    let frontend_stats = Arc::new(netsim_model::FrontendStats::default());
    frontend_stats.create_device.store(3, Ordering::Relaxed);
    let mut world = World::builder()
        .stats_path(stats_path.clone())
        .frontend_stats(frontend_stats)
        .spawn()
        .await;
    let device_id = world.given_wifi_chip("wifi-roundtrip").await;
    world.current_device_id = Some(device_id);
    world.given_radio_stats_primed(netsim_model::RadioKind::Wifi, 120, 240).await;
    world.given_wifi_tx_frames_primed(15).await;

    // When a typed error event fires before actor shutdown flushes stats to disk
    tracing::error!(target: "packet_stream", code = TEST_TYPED_ERROR_CODE, "round-trip test error");
    world.when_shutdown_actor().await;

    // Then persisted NetsimStats JSON round-trips error deltas and session stats intact
    let content = std::fs::read_to_string(&stats_path).expect("read stats JSON");
    let parsed: netsim_proto::stats::NetsimStats =
        protobuf_json_mapping::parse_from_str(&content).expect("parse NetsimStats JSON");

    let after: HashMap<u32, u32> =
        parsed.error_stats.iter().map(|rec| (rec.error_code(), rec.count())).collect();
    let delta = after
        .get(&TEST_TYPED_ERROR_CODE)
        .copied()
        .unwrap_or(0)
        .saturating_sub(before.get(&TEST_TYPED_ERROR_CODE).copied().unwrap_or(0));
    assert_eq!(delta, 1);

    assert_eq!(parsed.device_count(), 1);
    let wifi_radio = parsed
        .radio_stats
        .iter()
        .find(|s| s.device_id() == device_id.0)
        .expect("persisted radio_stats for WiFi device");
    assert_eq!(wifi_radio.kind(), netsim_proto::stats::netsim_radio_stats::Kind::WIFI);
    assert_eq!(wifi_radio.tx_bytes(), 120);
    assert_eq!(wifi_radio.rx_bytes(), 240);
    assert_eq!(parsed.wifi_stats.hwsim_frames_tx(), 15);
    assert_eq!(parsed.frontend_stats.create_device(), 3);
}

// Scenario: SaveStats does not block DeviceActor requests while chip-stats RPCs are pending
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_save_stats_does_not_block_actor_requests_while_chip_rpcs_are_pending() {
    const EXPECTED_WIFI_TX_FRAMES: i32 = 29;
    // Bounds only the failure path, where a blocked actor would never answer.
    const ACTOR_REPLY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

    // Given a DeviceActor with a WiFi device whose stats RPC blocks until released
    // (CreateDevice does not schedule a stats save, so only SaveStats below hits the gate)
    let (world, mut rpc_started, rpc_gate) =
        World::given_with_blocking_wifi_stats(EXPECTED_WIFI_TX_FRAMES).await;
    let device_id =
        world.given_device_with_chip("responsive-dev", "wifi-0", World::wifi_variant()).await;

    // When SaveStats runs and the chip-stats RPC is blocked in flight
    let save_client = world.client.clone();
    let save_task = tokio::spawn(async move { save_client.save_stats().await });
    rpc_started.wait_for(|&started| started).await.expect("stats RPC should start");
    let get_result = tokio::time::timeout(ACTOR_REPLY_DEADLINE, world.client.get(device_id)).await;
    rpc_gate.release();

    // Then DeviceActor::get answers while the chip-stats RPC is still in flight
    let device = get_result
        .expect("DeviceActor::get should not wait for the chip-stats RPC")
        .expect("get should succeed")
        .expect("device");
    assert_eq!(device.name, "responsive-dev");
    save_task.await.expect("save task join").expect("SaveStats should succeed");

    // And the released SaveStats persists the WiFi stats before shutdown
    world
        .then_wifi_stats_should_match(|wifi_stats| {
            assert_eq!(
                wifi_stats["hwsim_frames_tx"].as_i64(),
                Some(i64::from(EXPECTED_WIFI_TX_FRAMES))
            );
        })
        .await;
    world.when_shutdown_actor().await;
}

// Scenario: SaveStats starts all chip-stats RPC paths before any of them finishes
#[tokio::test(flavor = "current_thread")]
async fn test_save_stats_runs_chip_stats_rpcs_concurrently() {
    const CHIP_STATS_RPC_PATHS: usize = 6;
    const BT_TX_BYTES: u64 = 512;
    const WIFI_HWSIM_TX: i32 = 17;
    const UWB_OPEN_SESSIONS: i32 = 3;
    const NFC_NCI_ERRORS: i32 = 9;
    const NFC_SET_POWER: u32 = 4;

    // Given a DeviceActor whose 6 chip-stats RPC paths are probed for overlap
    let (world, probe) = World::given_with_concurrency_probed_chip_stats(
        BT_TX_BYTES,
        WIFI_HWSIM_TX,
        UWB_OPEN_SESSIONS,
        NFC_NCI_ERRORS,
        NFC_SET_POWER,
    )
    .await;
    let device_id = world.given_device_created("concurrent-bt-dev").await;

    // When the actor shuts down and runs its final stats save
    world.when_shutdown_actor().await;

    // Then every RPC path had started before any path finished, and all stats persist
    assert_eq!(probe.min_started_at_finish(), CHIP_STATS_RPC_PATHS);
    let parsed = world.read_persisted_stats();
    let bt_radio = parsed
        .radio_stats
        .iter()
        .find(|s| s.device_id() == device_id.0)
        .expect("persisted Bluetooth radio_stats");
    assert_eq!(bt_radio.tx_bytes(), i32::try_from(BT_TX_BYTES).unwrap());
    assert_eq!(parsed.wifi_stats.hwsim_frames_tx(), WIFI_HWSIM_TX);
    assert_eq!(parsed.api_stats.uwb.uwb_manager.open_ranging_session(), UWB_OPEN_SESSIONS);
    assert_eq!(parsed.nfc_stats.nci_errors(), NFC_NCI_ERRORS);
    assert_eq!(parsed.nfc_service_stats.set_power(), NFC_SET_POWER);
}

// Scenario: Background SaveStats refreshes last-known chip stats used as delete fallback
#[tokio::test(flavor = "current_thread")]
async fn test_save_stats_updates_last_known_stats_for_delete_fallback() {
    const EXPECTED_TX_BYTES: u64 = 777;
    const EXPECTED_RX_BYTES: u64 = 333;

    // Given a Bluetooth device with primed radio stats on a running DeviceActor
    let mut world = World::new().await;
    let device_id = world.given_device_created("lkg-bt-dev").await;
    world.current_device_id = Some(device_id);
    world
        .given_radio_stats_primed(
            netsim_model::RadioKind::BluetoothLowEnergy,
            EXPECTED_TX_BYTES,
            EXPECTED_RX_BYTES,
        )
        .await;

    // When SaveStats persists once without calling GetRadioStats, then chip stats become empty
    // and the device is deleted
    world.when_save_stats().await;
    world
        .verify_radio_stats_persisted(
            Some(EXPECTED_TX_BYTES),
            Some(EXPECTED_RX_BYTES),
            None,
            None,
            Some("BLUETOOTH_LOW_ENERGY"),
        )
        .await;
    world.radio_stats.lock().unwrap().clear();
    world.when_delete_device(device_id).await;
    world.when_shutdown_actor().await;

    // Then the deleted chip's archived stats retain the last-known values from SaveStats
    let parsed = world.read_persisted_stats();
    let bt_radio = parsed
        .radio_stats
        .iter()
        .find(|s| s.device_id() == device_id.0)
        .expect("archived Bluetooth radio_stats");
    assert_eq!(bt_radio.tx_bytes(), i32::try_from(EXPECTED_TX_BYTES).unwrap());
    assert_eq!(bt_radio.rx_bytes(), i32::try_from(EXPECTED_RX_BYTES).unwrap());
}
