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

//! Tier 2 BDD tests for loopback `Origin` enforcement on the HTTP server.

use netsim_rest_api::RpcStatus;

use crate::world::World;

// Scenario: Loopback Origin is accepted on POST without emitting CORS headers
#[tokio::test]
async fn test_loopback_origin_allowed_without_cors_headers() {
    // Given a running REST server listening on loopback
    let mut world = World::new().await;

    // When a client sends POST /v1/devices:reset with a loopback Origin header
    world
        .when_http_request_with_headers(
            "POST",
            "/v1/devices:reset",
            Some("application/json"),
            &[("Origin", "http://localhost:8080")],
            b"{}",
        )
        .await;

    // Then the request succeeds with 200 OK `{}` and omits CORS headers
    world.then_response_is_empty_json_200();
    world.then_response_lacks_header("access-control-allow-origin");
    world.then_response_lacks_header("vary");
}

// Scenario: Untrusted Origin on POST returns 403 and blocks mutation
#[tokio::test]
async fn test_untrusted_origin_blocks_post_mutation() {
    // Given a running REST server with no devices
    let mut world = World::new().await;
    let body = br#"{"device_config":{"name":"rogue"}}"#;

    // When an untrusted Origin sends POST /v1/devices
    world
        .when_http_request_with_headers(
            "POST",
            "/v1/devices",
            Some("application/json"),
            &[("Origin", "https://evil.example")],
            body,
        )
        .await;

    // Then the server responds with 403 Forbidden, omits CORS headers, and creates no device
    world.then_response_is_error(403, RpcStatus::PermissionDenied, "Forbidden Origin");
    world.then_response_lacks_header("access-control-allow-origin");
    world.then_device_count_is(0).await;
}

// Scenario: Untrusted Origin on WebSocket upgrade returns 403 before creating a chip
#[tokio::test]
async fn test_untrusted_origin_blocks_websocket_upgrade() {
    // Given a running REST server with no devices
    let mut world = World::new().await;

    // When an untrusted Origin attempts a WebSocket upgrade on /v1/ble/scan
    world.when_websocket_handshake("/v1/ble/scan", &[("Origin", "https://evil.example")]).await;

    // Then the server rejects the upgrade with 403 Forbidden and creates no device
    world.then_response_is_error(403, RpcStatus::PermissionDenied, "Forbidden Origin");
    world.then_device_count_is(0).await;
}
