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

//! Device Client Logic Tests.
//!
//! This module uses a mock actor client to verify the `DeviceClient` wrapper
//! logic, ensuring correct serialization and state management without a full
//! actor runtime.

use std::io;

use actor_framework::FrameworkError;
use device_actor::{DeviceActor, DeviceClient, DeviceError};
use device_api::{
    ChipCreateVariant, DeviceActionResult, DeviceChipCreate, DeviceConfig, DeviceCreate, DeviceId,
};
use futures::FutureExt;
use netsim_model::{BleBeacon, ChipId, ClientError, Pose};

// Feature: Device Client Logic
//
//   As a developer
//   I want to verify the implementation of the Device Client
//   So that I can ensure it correctly communicates with the actor
//
// Scenario: Client correctly serializes Create requests
//   Given a mock Actor Client expecting a Create call
//   When I call create_device on the client
//   Then the mock receives the Create request
#[tokio::test]
async fn test_device_client_create() {
    let mut mock = actor_framework::MockActorClient::<DeviceActor>::new();
    let device_id = DeviceId(1);

    mock.expect_create().returning(move |_| Ok(device_id));

    let client = DeviceClient::new(Box::new(mock));

    let params = DeviceCreate {
        device_config: DeviceConfig::new("test".to_string(), true, Pose::default(), false),
        chip: DeviceChipCreate {
            name: "beacon".to_string(),
            manufacturer: "Netsim".to_string(),
            product_name: "NetsimBeacon".to_string(),
            chip: ChipCreateVariant::Beacon(BleBeacon::default()),
        },
    };
    let id = client.create_device(params).await.unwrap();
    assert_eq!(id, device_id);
}

// Scenario: Client correctly serializes Reset requests
//   Given a mock Actor Client expecting a PerformAction(Reset) call with a
// specific ID   When I call reset on the client with a device ID
//   Then the mock receives the PerformAction(Reset) request with that ID
#[tokio::test]
async fn test_device_client_reset() {
    let mut mock = actor_framework::MockActorClient::<DeviceActor>::new();
    let device_id = DeviceId(1);

    mock.expect_perform_action()
        .withf(move |id, action| {
            *id == Some(device_id) && matches!(action, device_api::DeviceAction::Reset)
        })
        .returning(|_, _| Ok(DeviceActionResult::Success));

    let client = DeviceClient::new(Box::new(mock));
    client.reset(Some(device_id)).await.unwrap();
}

// Scenario: Client correctly serializes Global Reset requests
//   Given a mock Actor Client expecting a PerformAction(Reset) call with None
// ID   When I call reset on the client with None
//   Then the mock receives the PerformAction(Reset) request with None
#[tokio::test]
async fn test_device_client_global_reset() {
    let mut mock = actor_framework::MockActorClient::<DeviceActor>::new();

    mock.expect_perform_action()
        .withf(move |id, action| id.is_none() && matches!(action, device_api::DeviceAction::Reset))
        .returning(|_, _| Ok(DeviceActionResult::Success));

    let client = DeviceClient::new(Box::new(mock));
    client.reset(None).await.unwrap();
}

// Scenario: client.add_chip calls AddChipByGuid on the actor
//   Given a mock Actor Client expecting a AddChipByGuid call
//   When I call add_chip
//   Then the client calls PerformAction(AddChipByGuid) on the actor
#[tokio::test]
async fn test_device_client_add_chip() {
    let mut mock = actor_framework::MockActorClient::<DeviceActor>::new();
    let device_id = DeviceId(1);
    let chip_id = ChipId(0);

    mock.expect_perform_action()
        .withf(|id, action| {
            id.is_none() && matches!(action, device_api::DeviceAction::AddChipByGuid { .. })
        })
        .returning(move |_, _| Ok(DeviceActionResult::AddChipByGuidSuccess { device_id, chip_id }));

    let client = DeviceClient::new(Box::new(mock));
    let params = create_add_chip_params("guid-1", "chip-1");

    let result_id = client.add_chip(params).await.unwrap();
    assert_eq!(result_id, device_id);
}

// Scenario: client.add_chip handles repeated calls by sending AddChipByGuid
// each time   (The logic of "existing vs new" is handled by the actor, client
// just delegates)
#[tokio::test]
async fn test_device_client_add_chip_repeated() {
    let mut mock = actor_framework::MockActorClient::<DeviceActor>::new();
    let device_id = DeviceId(1);
    let chip_id1 = ChipId(0);
    let chip_id2 = ChipId(1);

    // Expect 2 calls
    mock.expect_perform_action()
        .withf(|id, action| {
            id.is_none() && matches!(action, device_api::DeviceAction::AddChipByGuid { .. })
        })
        .times(2)
        .returning(move |_, _| {
            Ok(DeviceActionResult::AddChipByGuidSuccess { device_id, chip_id: chip_id1 })
        });

    let client = DeviceClient::new(Box::new(mock));

    let params1 = create_add_chip_params("guid-1", "chip-1");
    client.add_chip(params1).await.unwrap();

    let params2 = create_add_chip_params("guid-1", "chip-2");
    client.add_chip(params2).await.unwrap();
}

// Scenario: Client shares shutting_down state across clones on shutdown
//   Given a DeviceClient and a cloned handle backed by a mock ActorClient
//   When shutdown is called on the original client
//   Then is_shutting_down transitions from false to true on both handles
#[tokio::test]
async fn test_device_client_shutdown_updates_cloned_state() {
    // Given
    let mut mock = actor_framework::MockActorClient::<DeviceActor>::new();
    mock.expect_clone_box()
        .once()
        .returning(|| Box::new(actor_framework::MockActorClient::<DeviceActor>::new()));
    mock.expect_shutdown().once().returning(|| Ok(()));

    let client = DeviceClient::new(Box::new(mock));
    let cloned = client.clone();
    assert!(!client.is_shutting_down());
    assert!(!cloned.is_shutting_down());

    // When
    client.shutdown().await.unwrap();

    // Then
    assert!(client.is_shutting_down());
    assert!(cloned.is_shutting_down());
}

#[derive(Debug, thiserror::Error)]
#[error("wrapped transport io: {0}")]
struct WrappedTransportError(#[from] io::Error);

fn new_idle_client() -> DeviceClient {
    DeviceClient::new(Box::new(actor_framework::MockActorClient::<DeviceActor>::new()))
}

async fn new_shutting_down_client() -> DeviceClient {
    let mut mock = actor_framework::MockActorClient::<DeviceActor>::new();
    mock.expect_shutdown().once().returning(|| Ok(()));
    let client = DeviceClient::new(Box::new(mock));
    client.shutdown().await.unwrap();
    client
}

fn service_client_error(err: DeviceError) -> ClientError {
    ClientError::from(FrameworkError::ServiceError(err))
}

fn actor_closed_client_error() -> ClientError {
    ClientError::from(FrameworkError::<DeviceError>::ActorClosed(Box::new(io::Error::from(
        io::ErrorKind::BrokenPipe,
    ))))
}

fn actor_dropped_client_error() -> ClientError {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    drop(tx);
    let recv_err = rx.now_or_never().unwrap().unwrap_err();
    ClientError::from(FrameworkError::<DeviceError>::ActorDropped(recv_err))
}

// Scenario: Expected disconnect io::ErrorKinds are suppressed while running
#[test]
fn test_should_record_sink_error_false_on_expected_disconnect_kinds() {
    // Given an active DeviceClient
    let client = new_idle_client();

    // When / Then should_record_sink_error suppresses expected disconnects
    for kind in [
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::NotConnected,
        io::ErrorKind::UnexpectedEof,
    ] {
        let err = io::Error::from(kind);
        assert!(
            !client.should_record_sink_error(&err),
            "expected disconnect {kind:?} should be suppressed",
        );
    }
}

// Scenario: Nested io::Error::other disconnect is unwrapped and suppressed
#[test]
fn test_should_record_sink_error_false_on_nested_io_disconnect() {
    // Given an active DeviceClient and an Other-wrapped ConnectionReset error
    let client = new_idle_client();
    let err = io::Error::other(io::Error::new(io::ErrorKind::ConnectionReset, "Remote is stopped"));

    // When / Then should_record_sink_error unwraps and suppresses it
    assert!(!client.should_record_sink_error(&err));
}

// Scenario: Chained std::error::Error source disconnect is unwrapped
#[test]
fn test_should_record_sink_error_false_on_chained_thiserror_disconnect() {
    // Given an active DeviceClient and a thiserror-chained BrokenPipe error
    let client = new_idle_client();
    let err = io::Error::other(WrappedTransportError(io::Error::from(io::ErrorKind::BrokenPipe)));

    // When / Then should_record_sink_error unwraps source() and suppresses it
    assert!(!client.should_record_sink_error(&err));
}

// Scenario: Wrapped non-disconnect io::ErrorKind is recorded while running
#[test]
fn test_should_record_sink_error_true_on_wrapped_invalid_data() {
    // Given an active DeviceClient and an Other-wrapped InvalidData error
    let client = new_idle_client();
    let err = io::Error::other(io::Error::from(io::ErrorKind::InvalidData));

    // When / Then should_record_sink_error reports it as unexpected
    assert!(client.should_record_sink_error(&err));
}

// Scenario: Opaque non-disconnect ErrorKind::Other is recorded while running
#[test]
fn test_should_record_sink_error_true_on_other_rpc_failure() {
    // Given an active DeviceClient and an opaque RPC failure
    let client = new_idle_client();
    let err = io::Error::other("RpcFailure(INTERNAL)");

    // When / Then should_record_sink_error reports it as unexpected
    assert!(client.should_record_sink_error(&err));
}

// Scenario: Unexpected sink error is suppressed once DeviceClient shuts down
#[tokio::test]
async fn test_should_record_sink_error_false_when_device_shutting_down() {
    // Given a DeviceClient that has initiated shutdown
    let client = new_shutting_down_client().await;
    let err = io::Error::from(io::ErrorKind::InvalidData);

    // When / Then should_record_sink_error suppresses errors during shutdown
    assert!(!client.should_record_sink_error(&err));
}

// Scenario: DeviceNotFound is an expected teardown error while active
#[test]
fn test_is_expected_teardown_error_accepts_device_not_found() {
    // Given an active DeviceClient and a DeviceNotFound service error
    let client = new_idle_client();
    let err = service_client_error(DeviceError::DeviceNotFound("dev-1".to_string()));

    // When / Then is_expected_teardown_error returns true
    assert!(client.is_expected_teardown_error(&err));
}

// Scenario: Non-DeviceNotFound service errors remain unexpected during shutdown
#[tokio::test]
async fn test_is_expected_teardown_error_rejects_other_device_error_during_shutdown() {
    // Given a shutting-down DeviceClient and a generic NotFound DeviceError
    let client = new_shutting_down_client().await;
    let err = service_client_error(DeviceError::NotFound("dev-1".to_string()));

    // When / Then is_expected_teardown_error returns false
    assert!(!client.is_expected_teardown_error(&err));
}

// Scenario: ActorClosed and ActorDropped are expected during shutdown
#[tokio::test]
async fn test_is_expected_teardown_error_accepts_closed_or_dropped_during_shutdown() {
    // Given a shutting-down DeviceClient
    let client = new_shutting_down_client().await;

    // When / Then ActorClosed and ActorDropped are treated as expected
    for (label, err) in [
        ("ActorClosed", actor_closed_client_error()),
        ("ActorDropped", actor_dropped_client_error()),
    ] {
        assert!(
            client.is_expected_teardown_error(&err),
            "{label} should be expected during shutdown",
        );
    }
}

// Scenario: ActorClosed and ActorDropped are unexpected while active
#[test]
fn test_is_expected_teardown_error_rejects_closed_or_dropped_while_active() {
    // Given an active DeviceClient
    let client = new_idle_client();

    // When / Then ActorClosed and ActorDropped remain unexpected errors
    for (label, err) in [
        ("ActorClosed", actor_closed_client_error()),
        ("ActorDropped", actor_dropped_client_error()),
    ] {
        assert!(
            !client.is_expected_teardown_error(&err),
            "{label} should be unexpected while active",
        );
    }
}

fn create_add_chip_params(guid: &str, chip_name: &str) -> device_api::DeviceAddChip {
    device_api::DeviceAddChip {
        device_guid: guid.to_string(),
        packet_stream: None,
        packet_sink: None,
        device_config: DeviceConfig::default(),
        chip: netsim_model::Chip {
            name: chip_name.to_string(),
            manufacturer: "man-1".to_string(),
            product_name: "prod-1".to_string(),
            kind: netsim_model::ChipKind::BLUETOOTH,
            variant: Some(netsim_model::ChipVariant::Bluetooth(Box::new(
                netsim_model::Bluetooth {
                    address: "00:00:00:00:00:00".to_string(),
                    mode: netsim_model::BluetoothMode::Device(Default::default()),
                    bt_properties: Default::default(),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        },
        avd_mac: None,
    }
}
