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

//! Tier 2 Actor BDD tests for `DeviceActor` state change subscriptions.

use device_api::ChipCreateVariant::Wifi;

use crate::world::World;

// Scenario: Subscribing to DeviceActor events notifies on device create, update, and delete
#[tokio::test]
async fn test_subscribe_events_notifies_on_create_update_and_delete() {
    // Given a running DeviceActor with an active event subscriber
    let world = World::new().await;
    let mut rx = world.given_event_subscriber().await;

    // When a device is created
    let dev_id = world.when_create_device("sub-dev-1").await;
    // Then the subscriber receives a notification
    world.then_event_notified(&mut rx).await;

    // When the device is updated
    world.when_device_is_modified(dev_id).await;
    // Then the subscriber receives a notification
    world.then_event_notified(&mut rx).await;

    // When the device is deleted
    world.when_delete_api_device(dev_id).await;
    // Then the subscriber receives a notification
    world.then_event_notified(&mut rx).await;
}

// Scenario: Subscribing to DeviceActor events notifies on adding and deleting a chip
#[tokio::test]
async fn test_subscribe_events_notifies_on_add_and_delete_chip() {
    // Given a running DeviceActor with a device and an active event subscriber
    let world = World::new().await;
    let dev_id = world.given_device_created("sub-dev-2").await;
    let mut rx = world.given_event_subscriber().await;

    // When a Wi-Fi chip is added to the device
    let wifi_id =
        world.when_add_chip_variant(dev_id, "wlan-0", Wifi(Default::default())).await.unwrap();
    // Then the subscriber receives a notification
    world.then_event_notified(&mut rx).await;

    // When that Wi-Fi chip is deleted
    world.when_delete_chip(wifi_id).await;
    // Then the subscriber receives a notification
    world.then_event_notified(&mut rx).await;
}

// Scenario: Subscribing to DeviceActor events notifies on adding a chip to an existing GUID
#[tokio::test]
async fn test_subscribe_events_notifies_on_add_chip_by_guid() {
    // Given an existing GUID device with one Bluetooth chip and an active event subscriber
    let world = World::new().await;
    let _dev_id = world.when_add_chip("guid-multi", "bt-0").await;
    let mut rx = world.given_event_subscriber().await;

    // When a second chip is attached to the same GUID device
    let _dev_id = world.when_add_chip("guid-multi", "bt-1").await;
    // Then the subscriber receives a notification
    world.then_event_notified(&mut rx).await;
}

// Scenario: Subscribing to DeviceActor events notifies on in-place device reset
#[tokio::test]
async fn test_subscribe_events_notifies_on_reset() {
    // Given a GUID device with a chip and an active event subscriber
    let world = World::new().await;
    let dev_id = world.when_add_chip("guid-reset", "bt-0").await;
    let mut rx = world.given_event_subscriber().await;

    // When the device is reset in place
    world.when_reset_device_is_called(dev_id).await;
    // Then the subscriber receives a notification
    world.then_event_notified(&mut rx).await;
}

// Scenario: Active event subscription closes when the DeviceActor shuts down
#[tokio::test]
async fn test_subscribe_events_closes_on_actor_shutdown() {
    // Given a running DeviceActor with an active event subscriber
    let world = World::new().await;
    let mut rx = world.given_event_subscriber().await;

    // When the DeviceActor shuts down
    world.when_shutdown_actor().await;
    // Then the active event channel closes and new subscriptions fail
    world.then_event_channel_closed(&mut rx).await;
    world.then_subscribe_events_fails().await;
}

// Scenario: Subscribing to DeviceActor events notifies when a partial update fails on a chip
#[tokio::test]
async fn test_subscribe_events_notifies_on_partial_update_failure() {
    // Given a DeviceActor whose Bluetooth chip update fails, a device, and an event subscriber
    let world = World::given_with_failing_bluetooth_update_mock().await;
    let dev_id = world.given_device_created("sub-partial-dev").await;
    let mut rx = world.given_event_subscriber().await;

    // When an update renames the device and patches its Bluetooth chip
    world.when_try_patch_name_and_bluetooth_chip(dev_id, "renamed-partial").await;
    // Then the chip error is returned, the subscriber is notified, and the new name persists
    world.then_error_is_actor_communication();
    world.then_event_notified(&mut rx).await;
    world.then_device_name_is(dev_id, "renamed-partial").await;
}
