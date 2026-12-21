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

//! Tier 2 Actor BDD integration tests for `GET /v1/events` push streaming.

use netsim_model::{ChipKind, DeviceId, Position};
use netsim_rest_api::RpcStatus;

use crate::world::World;

// Scenario: Connecting to /v1/events sends an initial snapshot of existing devices
#[tokio::test]
async fn test_bdd_events_stream_sends_initial_snapshot() {
    // Given a running REST server with Wi-Fi and Bluetooth devices
    let world = World::new().await;
    world.given_wifi_device(DeviceId(1), "pixel-wifi", Position::default()).await;
    world.given_bluetooth_device(DeviceId(2), "pixel-bt", Position::default()).await;

    // When a client connects to GET /v1/events
    let mut stream = world.connect_and_expect_events_stream("/v1/events", &[]).await;
    // Then the server immediately pushes a snapshot with both devices sorted by ID
    let snapshot = world.read_and_expect_events_snapshot(&mut stream).await;
    world.then_snapshot_device_ids_are(&snapshot, &[DeviceId(1), DeviceId(2)]);
}

// Scenario: /v1/events pushes live updates on device create, patch, and delete
#[tokio::test]
async fn test_bdd_events_stream_pushes_create_patch_and_delete() {
    // Given an active /v1/events stream with the initial snapshot already drained
    let world = World::new().await;
    let mut stream = world.given_connected_events_stream("/v1/events").await;

    // When a beacon device is created via REST
    let dev_id = world.when_create_beacon_via_rest("evt-beacon").await;
    // Then the stream pushes a snapshot containing the new device
    let created = world.read_and_expect_events_snapshot(&mut stream).await;
    world.then_snapshot_device_ids_are(&created, &[dev_id]);

    // When the device position is patched via REST
    world.when_patch_device_x(dev_id, 7.5).await;
    // Then the stream pushes the updated x coordinate
    let patched = world.read_and_expect_events_snapshot(&mut stream).await;
    world.then_snapshot_device_x_is(&patched, dev_id, 7.5);

    // When the device is deleted via REST
    world.when_delete_device_via_rest(dev_id).await;
    // Then the stream pushes an empty device snapshot
    let deleted = world.read_and_expect_events_snapshot(&mut stream).await;
    world.then_snapshot_device_ids_are(&deleted, &[]);
}

// Scenario: /v1/events filters by chip_kind at device level while accepting loopback Origin
#[tokio::test]
async fn test_bdd_events_stream_filters_by_chip_kind() {
    // Given a multi-chip (BT + Wi-Fi) device and a Bluetooth-only device
    let world = World::new().await;
    world.given_device_with_bt_and_wifi_chips(DeviceId(1), "multi-chip").await;
    world.given_bluetooth_device(DeviceId(2), "bt-only", Position::default()).await;

    // When a loopback Origin connects to /v1/events?chip_kind=WIFI
    let mut ws = world
        .connect_and_expect_events_stream(
            "/v1/events?chip_kind=WIFI",
            &[("Origin", "http://localhost:8080")],
        )
        .await;
    // Then only the matching device is returned with all of its chips intact
    let snap = world.read_and_expect_events_snapshot(&mut ws).await;
    world.then_snapshot_device_ids_are(&snap, &[DeviceId(1)]);
    world.then_snapshot_device_chip_kinds_are(
        &snap,
        DeviceId(1),
        &[ChipKind::BLUETOOTH, ChipKind::WIFI],
    );
}

// Scenario: Invalid /v1/events query returns 400 Bad Request
#[tokio::test]
async fn test_bdd_events_stream_rejects_invalid_query() {
    // Given a running REST server
    let mut world = World::new().await;
    // When a client requests /v1/events with chip_kind=UNSPECIFIED
    world.when_websocket_handshake("/v1/events?chip_kind=UNSPECIFIED", &[]).await;
    // Then the server responds with 400 InvalidArgument
    world.then_response_is_error(400, RpcStatus::InvalidArgument, "Invalid chip_kind");
}

// Scenario: /v1/events closes active streams cleanly when DeviceActor shuts down
#[tokio::test]
async fn test_bdd_events_stream_closes_on_device_actor_shutdown() {
    // Given an active /v1/events stream
    let mut world = World::new().await;
    let mut stream = world.given_connected_events_stream("/v1/events").await;

    // When DeviceActor shuts down
    world.when_shutdown_device_actor().await;
    // Then the server sends a normal WebSocket Close frame
    world.then_events_stream_closed(&mut stream).await;

    // When a new client attempts to connect to /v1/events after shutdown
    world.when_websocket_handshake("/v1/events", &[]).await;
    // Then the server rejects the upgrade with 500 Internal
    world.then_response_is_error(500, RpcStatus::Internal, "");
}
