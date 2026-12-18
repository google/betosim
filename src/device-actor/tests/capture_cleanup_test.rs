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

use std::{sync::Arc, time::SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use capture_api::{
    CaptureCleanupCall, CaptureCreate, CaptureSender, Direction, RecordingCaptureSender,
};
use device_actor::err::Code;
use device_api::{DeviceAddChip, DeviceConfig};
use netsim_model::{Chip, ChipError, ChipId, ChipKind, ClientError};
use tokio::sync::mpsc::UnboundedSender;

use crate::world::{FailingChipMode, World};

enum FailingCleanupSender {
    NotFound,
    Closed,
}

impl FailingCleanupSender {
    fn error(&self, chip_id: ChipId) -> ClientError {
        match self {
            Self::NotFound => ClientError::from(actor_framework::FrameworkError::ServiceError(
                ChipError::ChipNotFound(chip_id),
            )),
            Self::Closed => ClientError::Send("capture closed".into()),
        }
    }
}

#[async_trait]
impl CaptureSender for FailingCleanupSender {
    async fn create_capture(&self, _: ChipId, _: CaptureCreate) -> Result<(), ClientError> {
        Ok(())
    }

    async fn packet_sender(
        &self,
        _: ChipId,
    ) -> Result<UnboundedSender<(SystemTime, Direction, Bytes)>, ClientError> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        Ok(tx)
    }

    async fn delete_capture(&self, chip_id: ChipId) -> Result<(), ClientError> {
        Err(self.error(chip_id))
    }

    async fn detach_capture(&self, chip_id: ChipId) -> Result<(), ClientError> {
        Err(self.error(chip_id))
    }

    async fn prune_detached_captures(&self) -> Result<(), ClientError> {
        Err(ClientError::Send("capture closed".into()))
    }
}

// Scenario: Adding an unsupported chip kind does not create a capture entry
#[tokio::test]
async fn test_unsupported_chip_kind_does_not_create_capture() {
    // Given a DeviceActor missing the UWB chip client and wired to a recording capture sender
    let capture_sender = Arc::new(RecordingCaptureSender::new());
    let world = World::builder()
        .without_chip_client(ChipKind::UWB)
        .capture_sender(capture_sender.clone())
        .spawn()
        .await;

    // When adding a UWB chip
    let err = world
        .client
        .add_chip(DeviceAddChip {
            device_guid: "guid-uwb-unsupported".to_string(),
            device_config: DeviceConfig::default(),
            chip: Chip {
                kind: ChipKind::UWB,
                variant: Some(netsim_model::ChipVariant::Uwb(Default::default())),
                ..Default::default()
            },
            packet_stream: None,
            packet_sink: None,
            avd_mac: None,
        })
        .await
        .unwrap_err();

    // Then chip creation fails as unsupported without creating a capture entry
    assert!(matches!(
        device_actor::DeviceError::downcast_from(&err),
        Some(device_actor::DeviceError::ChipKindNotSupported(_))
    ));
    assert!(capture_sender.created_captures().is_empty());
}

async fn given_failing_wifi_world(sender: Arc<dyn CaptureSender>) -> (World, device_api::DeviceId) {
    let world = World::given_with_failing_chip_client(ChipKind::WIFI, FailingChipMode::Create)
        .capture_sender(sender)
        .spawn()
        .await;
    let dev_id = world.given_device_created("dev-wifi-fail").await;
    (world, dev_id)
}

// Scenario: Failing chip creation deletes the newly created capture entry instead of detaching it
#[tokio::test]
async fn test_failing_chip_create_deletes_capture() {
    // Given a device on a DeviceActor whose Wi-Fi chip client rejects create
    let capture_sender = Arc::new(RecordingCaptureSender::new());
    let (world, device_id) = given_failing_wifi_world(capture_sender.clone()).await;
    let initial_chip_id = world.given_first_chip_id(device_id).await;

    // When adding a Wi-Fi chip fails
    world.when_add_chip_variant(device_id, "wifi-0", World::wifi_variant()).await.unwrap_err();

    // Then the failed chip's capture is deleted while the initial chip's capture stays intact
    let created = capture_sender.created_captures();
    assert_eq!(created.len(), 2);
    assert_eq!(created[0].0, initial_chip_id);
    assert_eq!(capture_sender.cleanup_calls(), vec![CaptureCleanupCall::Delete(created[1].0)]);
}

// Scenario: Chip removal and device deletion detach each chip's capture exactly once
#[tokio::test]
async fn test_chip_remove_and_device_delete_detach_captures() {
    // Given devices with single and multiple chips wired to a recording capture sender
    let capture_sender = Arc::new(RecordingCaptureSender::new());
    let world = World::new_with_capture(capture_sender.clone()).await;
    let multi_dev = world.given_device_created("dev-multi").await;
    let first_chip = world.given_first_chip_id(multi_dev).await;
    let second_chip =
        world.given_chip_added_to_device(multi_dev, "wifi-0", World::wifi_variant()).await;
    let deleted_chip = world.given_first_chip_id(world.given_device_created("dev-dc").await).await;
    let delete_dev = world.given_device_created("dev-del").await;
    let deleted_dev_chip = world.given_first_chip_id(delete_dev).await;
    // When removing chips via NotifyChipRemoved (including last chip), DeleteChip, and DeleteDevice
    world.when_notify_chip_removed(multi_dev, first_chip).await;
    world.when_notify_chip_removed(multi_dev, second_chip).await;
    world.when_delete_chip(deleted_chip).await;
    world.when_delete_api_device(delete_dev).await;
    // Then each chip is detached once and never deleted directly
    assert_eq!(
        capture_sender.cleanup_calls(),
        [first_chip, second_chip, deleted_chip, deleted_dev_chip].map(CaptureCleanupCall::Detach)
    );
}

// Scenario: Single-device reset neither detaches nor prunes captures
#[tokio::test]
async fn test_single_device_reset_keeps_captures() {
    // Given one GUID emulator device and one non-GUID device
    let capture_sender = Arc::new(RecordingCaptureSender::new());
    let world = World::new_with_capture(capture_sender.clone()).await;
    let emu_id = world.given_emulator_device("guid-emu", "Pixel_9", "emulator-5554", "").await;
    world.given_device_created("temp-beacon").await;
    // When resetting only the emulator device
    world.when_reset_device_is_called(emu_id).await;
    // Then no captures are detached or pruned
    assert_eq!(capture_sender.cleanup_calls(), vec![]);
}

// Scenario: Global reset detaches deleted devices' captures before pruning detached entries
#[tokio::test]
async fn test_global_reset_detaches_deleted_before_pruning() {
    // Given one surviving GUID emulator device and one non-GUID device
    let capture_sender = Arc::new(RecordingCaptureSender::new());
    let world = World::new_with_capture(capture_sender.clone()).await;
    world.given_emulator_device("guid-emu", "Pixel_9", "emulator-5554", "").await;
    let temp_chip =
        world.given_first_chip_id(world.given_device_created("temp-beacon").await).await;
    // When resetting all devices
    world.when_reset_is_called().await;
    // Then the deleted non-GUID device's chip is detached before detached captures are pruned
    assert_eq!(
        capture_sender.cleanup_calls(),
        [CaptureCleanupCall::Detach(temp_chip), CaptureCleanupCall::PruneDetached]
    );
}

// Scenario: Non-ChipNotFound capture cleanup failures record path-specific codes
#[tokio::test(flavor = "current_thread")]
async fn test_capture_cleanup_error_records_code() {
    // Given a DeviceActor with failing Wi-Fi create and failing capture cleanup
    let (table, _guard) = World::given_isolated_error_stats();
    let (world, dev_id) = given_failing_wifi_world(Arc::new(FailingCleanupSender::Closed)).await;
    let before = table.snapshot();
    // When failed chip create deletes, device delete detaches, and reset prunes
    world.when_add_chip_variant(dev_id, "wifi-0", World::wifi_variant()).await.unwrap_err();
    world.when_delete_api_device(dev_id).await;
    world.when_reset_is_called().await;
    // Then path-specific cleanup failure codes are recorded once per failed call
    World::then_isolated_error_stats_delta(
        &table,
        &before,
        &[
            Code::CaptureDeleteFailed as u32,
            Code::CaptureDetachFailed as u32,
            Code::CapturePruneFailed as u32,
        ],
    );
    world.when_shutdown_actor().await;
}

// Scenario: ChipNotFound during capture delete or detach does not record cleanup error codes
#[tokio::test(flavor = "current_thread")]
async fn test_capture_cleanup_not_found_is_ignored() {
    // Given a DeviceActor whose capture client reports ChipNotFound on delete and detach
    let (table, _guard) = World::given_isolated_error_stats();
    let (world, dev_id) = given_failing_wifi_world(Arc::new(FailingCleanupSender::NotFound)).await;
    let before = table.snapshot();
    // When failed chip create deletes and device delete detaches missing captures
    world.when_add_chip_variant(dev_id, "wifi-0", World::wifi_variant()).await.unwrap_err();
    world.when_delete_api_device(dev_id).await;
    // Then no error code is recorded
    World::then_isolated_error_stats_delta(&table, &before, &[]);
    world.when_shutdown_actor().await;
}
