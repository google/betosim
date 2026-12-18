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

use crate::world::World;

const ORDERED_BT_PACKETS: &[&[u8]] =
    &[&[0x01, 0x10], &[0x02, 0x20, 0x21], &[0x03, 0x30, 0x31, 0x32]];

// Feature: Capture Flushes
//
//   As a client
//   I want capture buffers to be flushed to disk
//   So that PCAP files contain recent packets even if the system crashes or
// stops

// Scenario: Capture flushes packet records on periodic tick
#[tokio::test]
async fn test_capture_flushes_on_tick() {
    let world = World::new().await;
    let chip_id = 6;

    // Given: an enabled Bluetooth capture with a packet enqueued
    let filepath = world
        .when_bt_capture_with_enqueued_packets(chip_id, "test_device_tick", &[&[0x01, 0x10]])
        .await;

    // When / Then: the 500ms periodic tick flushes the enqueued packet record to disk
    world.then_pcap_file_eventually_contains_bt_payloads(&filepath, &[&[0x01, 0x10]]).await;
}

// Scenario: Capture drains and flushes all records in order on disable
#[tokio::test]
async fn test_capture_flushes_on_disable() {
    let world = World::new().await;
    let chip_id = 8;

    // Given: an enabled Bluetooth capture with three ordered packets enqueued
    let filepath = world
        .when_bt_capture_with_enqueued_packets(chip_id, "test_device_disable", ORDERED_BT_PACKETS)
        .await;

    // When: disabling capture
    world.when_update_capture(chip_id, false).await.unwrap();

    // Then: reading the PCAP file immediately returns all records in exact order without truncation
    world.then_pcap_file_immediately_contains_bt_payloads(&filepath, ORDERED_BT_PACKETS);
}

// Scenario: Capture drains and flushes all records in order on delete
#[tokio::test]
async fn test_capture_flushes_on_delete() {
    let world = World::new().await;
    let chip_id = 9;

    // Given: an enabled Bluetooth capture with three ordered packets enqueued
    let filepath = world
        .when_bt_capture_with_enqueued_packets(chip_id, "test_device_delete", ORDERED_BT_PACKETS)
        .await;

    // When: deleting capture
    world.when_delete_capture(chip_id).await.unwrap();

    // Then: reading the PCAP file immediately returns all records in exact order without truncation
    world.then_pcap_file_immediately_contains_bt_payloads(&filepath, ORDERED_BT_PACKETS);
}

// Scenario: Capture drains and flushes all records in order on shutdown
#[tokio::test]
async fn test_capture_flushes_on_shutdown() {
    let mut world = World::new().await;
    let chip_id = 10;

    // Given: an enabled Bluetooth capture with three ordered packets enqueued
    let filepath = world
        .when_bt_capture_with_enqueued_packets(chip_id, "test_device_shutdown", ORDERED_BT_PACKETS)
        .await;

    // When: shutting down the capture actor and waiting for on_shutdown to complete
    world.when_shutdown_and_join().await;

    // Then: reading the PCAP file immediately returns all records in exact order without truncation
    world.then_pcap_file_immediately_contains_bt_payloads(&filepath, ORDERED_BT_PACKETS);
}
