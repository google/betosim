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

//! Device Client
//!
//! Provides the [`DeviceClient`] struct for interacting with Device actors.

use std::{
    error::Error as StdError,
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use actor_framework::ActorClient;
use device_api::{DeviceAction, DeviceActionResult, DeviceCreate, DeviceId};
use futures::TryFutureExt;
use netsim_model::{ClientError, DeviceMatchError, select_device_by_name_or_serial};
use tracing::debug;

use crate::{DeviceActor, DeviceError};

#[derive(Clone)]
pub struct DeviceClient {
    pub(crate) inner: Box<dyn ActorClient<DeviceActor>>,
    shutting_down_calls: Arc<AtomicUsize>,
}

impl std::fmt::Debug for DeviceClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceClient").finish_non_exhaustive()
    }
}

impl DeviceClient {
    pub fn new(inner: Box<dyn ActorClient<DeviceActor>>) -> Self {
        Self { inner, shutting_down_calls: Arc::new(AtomicUsize::new(0)) }
    }
}

impl DeviceClient {
    /// Creates a new device with the given parameters.
    pub async fn create_device(&self, params: DeviceCreate) -> Result<DeviceId, ClientError> {
        debug!("Sending create device request");
        self.inner.create(params).err_into::<ClientError>().await
    }

    pub async fn get(&self, id: DeviceId) -> Result<Option<device_api::Device>, ClientError> {
        debug!("Sending get request for device {}", id);
        self.inner.get(id).err_into::<ClientError>().await
    }

    pub async fn list(&self) -> Result<Vec<device_api::Device>, ClientError> {
        debug!("Sending list devices request");
        self.inner.list().err_into::<ClientError>().await
    }

    /// Resolves a unique device ID from a display name or ADB serial.
    ///
    /// Exact display-name matches take precedence over ADB serial matches.
    /// Returns [`DeviceError::AmbiguousMatch`] when multiple devices match the
    /// selected field, and [`DeviceError::NotFound`] when none match.
    pub async fn resolve_id_by_name(&self, name: &str) -> Result<DeviceId, ClientError> {
        debug!("Resolving device ID for selector: {}", name);
        let devices = self.list().await?;
        match select_device_by_name_or_serial(&devices, name) {
            Ok(device) => Ok(DeviceId(device.id)),
            Err(DeviceMatchError::AmbiguousName | DeviceMatchError::AmbiguousAdbSerial) => {
                Err(ClientError::Framework(Box::new(DeviceError::AmbiguousMatch(name.to_string()))))
            }
            Err(DeviceMatchError::NotFound) => {
                Err(ClientError::Framework(Box::new(DeviceError::NotFound(name.to_string()))))
            }
        }
    }

    /// Patches a device by ID or by display name / ADB serial.
    ///
    /// If `id` is provided (non-zero), it is used.
    /// Otherwise, `name` is resolved via [`Self::resolve_id_by_name`], and a
    /// matching `update.name` selector is cleared so patching by ADB serial
    /// does not overwrite the device's canonical display name.
    pub async fn patch(
        &self,
        id: Option<u32>,
        name: Option<&str>,
        mut update: device_api::DeviceUpdate,
    ) -> Result<(), ClientError> {
        let device_id = if let Some(id) = id.filter(|&v| v != 0) {
            DeviceId(id)
        } else if let Some(name) = name {
            let device_id = self.resolve_id_by_name(name).await?;
            if update.name.as_deref() == Some(name) {
                update.name = None;
            }
            device_id
        } else {
            return Err(ClientError::Send("Device ID or Name must be provided".to_string()));
        };
        update.id = device_id.0;
        self.update(device_id, update).await.map(|_| ())
    }

    /// Updates an existing device's properties.
    pub async fn update(
        &self,
        id: DeviceId,
        update: device_api::DeviceUpdate,
    ) -> Result<device_api::Device, ClientError> {
        debug!("Sending update request for device {}", id);
        self.inner.update(id, update).err_into::<ClientError>().await
    }

    /// Resets a device to its default state. If `id` is `None`, performs a
    /// global reset.
    pub async fn reset(&self, id: Option<DeviceId>) -> Result<(), ClientError> {
        debug!("Sending reset request for device {:?}", id);
        match self.inner.perform_action(id, DeviceAction::Reset).err_into::<ClientError>().await? {
            DeviceActionResult::Success => Ok(()),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Acquires a control-plane keepalive lease, returning its lease ID.
    pub async fn acquire_keepalive(&self) -> Result<u64, ClientError> {
        debug!("Sending acquire keepalive request");
        match self
            .inner
            .perform_action(None, DeviceAction::AcquireKeepalive)
            .err_into::<ClientError>()
            .await?
        {
            DeviceActionResult::KeepaliveId(id) => Ok(id),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Releases a previously acquired control-plane keepalive lease.
    pub async fn release_keepalive(&self, id: u64) -> Result<(), ClientError> {
        debug!("Sending release keepalive request for id {}", id);
        match self
            .inner
            .perform_action(None, DeviceAction::ReleaseKeepalive(id))
            .err_into::<ClientError>()
            .await?
        {
            DeviceActionResult::Success => Ok(()),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Notifies the device that one of its chips has been removed.
    ///
    /// This is used to maintain consistency between the device and its chips.
    pub async fn notify_chip_removed(
        &self,
        id: DeviceId,
        chip_id: netsim_model::ChipId,
    ) -> Result<(), ClientError> {
        debug!("Sending notify_chip_removed request for device {} chip {}", id, chip_id);
        match self
            .inner
            .perform_action(Some(id), DeviceAction::NotifyChipRemoved(id, chip_id))
            .err_into::<ClientError>()
            .await?
        {
            DeviceActionResult::Success => Ok(()),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Updates the assigned Bluetooth MAC address stored for a chip on its device.
    pub async fn notify_chip_address(
        &self,
        id: DeviceId,
        chip_id: netsim_model::ChipId,
        address: String,
    ) -> Result<(), ClientError> {
        let action = DeviceAction::NotifyChipAddress(id, chip_id, address);
        match self.inner.perform_action(Some(id), action).err_into::<ClientError>().await? {
            DeviceActionResult::Success => Ok(()),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Fetches the latest radio statistics from all associated chip clients.
    pub async fn get_radio_stats(
        &self,
    ) -> Result<Vec<netsim_model::NetsimRadioStats>, ClientError> {
        self.inner
            .perform_action(None, DeviceAction::GetRadioStats)
            .err_into::<ClientError>()
            .await
            .map(|res| match res {
                DeviceActionResult::Statistics(stats) => stats,
                _ => vec![],
            })
    }

    /// Fetches the timestamp when device or chip state was last modified.
    pub async fn get_last_modified(&self) -> Result<std::time::SystemTime, ClientError> {
        match self
            .inner
            .perform_action(None, DeviceAction::GetLastModified)
            .err_into::<ClientError>()
            .await?
        {
            DeviceActionResult::LastModified(ts) => Ok(ts),
            _ => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Subscribes to device and chip state mutation notifications.
    pub async fn subscribe_events(
        &self,
    ) -> Result<tokio::sync::watch::Receiver<std::time::SystemTime>, ClientError> {
        debug!("Sending subscribe events request");
        match self
            .inner
            .perform_action(None, DeviceAction::SubscribeEvents)
            .err_into::<ClientError>()
            .await?
        {
            DeviceActionResult::EventsSubscription(rx) => Ok(rx),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Deletes a device (restricted to internal devices).
    pub async fn delete_device(&self, id: DeviceId) -> Result<(), ClientError> {
        debug!("Sending DeleteDevice request for device {}", id);
        match self
            .inner
            .perform_action(None, DeviceAction::DeleteDevice(id))
            .err_into::<ClientError>()
            .await?
        {
            DeviceActionResult::Success => Ok(()),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Deletes a chip by ID, auto-deleting the parent device if no chips remain.
    pub async fn delete_chip(&self, chip_id: netsim_model::ChipId) -> Result<(), ClientError> {
        debug!("Sending DeleteChip request for chip {chip_id}");
        match self
            .inner
            .perform_action(None, DeviceAction::DeleteChip(chip_id))
            .err_into::<ClientError>()
            .await?
        {
            DeviceActionResult::Success => Ok(()),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Adds a chip to an existing device by ID.
    pub async fn add_chip_to_device(
        &self,
        id: DeviceId,
        chip_config: device_api::DeviceChipCreate,
    ) -> Result<netsim_model::ChipId, ClientError> {
        match self
            .inner
            .perform_action(
                Some(id),
                DeviceAction::AddChip {
                    chip_config: Box::new(chip_config),
                    packet_stream: None,
                    packet_sink: None,
                },
            )
            .err_into::<ClientError>()
            .await?
        {
            DeviceActionResult::ChipId(chip_id) => Ok(chip_id),
            _other => Err(ClientError::Recv("Unexpected action result".to_string())),
        }
    }

    /// Deletes a device (unrestricted, for cleanup).
    pub async fn delete(&self, id: DeviceId) -> Result<(), ClientError> {
        debug!("Sending delete request for device {}", id);
        self.inner.delete(id).err_into::<ClientError>().await
    }

    /// Creates or updates a device based on PacketStream parameters and returns
    /// both the device ID and the newly assigned chip ID.
    ///
    /// Uses `AddChipByGuid` to atomically find/create a device by GUID.
    pub async fn add_chip_with_id(
        &self,
        params: netsim_model::DeviceAddChip,
    ) -> Result<(DeviceId, netsim_model::ChipId), ClientError> {
        let result = self
            .inner
            .perform_action(
                None, // Global action
                DeviceAction::AddChipByGuid { params: Box::new(params) },
            )
            .err_into::<ClientError>()
            .await?;

        match result {
            DeviceActionResult::AddChipByGuidSuccess { device_id, chip_id } => {
                Ok((device_id, chip_id))
            }
            _ => Err(ClientError::Recv("Unexpected action result for AddChipByGuid".to_string())),
        }
    }

    /// Creates or updates a device based on PacketStream parameters.
    ///
    /// Uses `AddChipByGuid` to atomically find/create a device by GUID.
    pub async fn add_chip(
        &self,
        params: netsim_model::DeviceAddChip,
    ) -> Result<DeviceId, ClientError> {
        self.add_chip_with_id(params).await.map(|(device_id, _)| device_id)
    }

    /// Shuts down the device actor.
    pub async fn shutdown(&self) -> Result<(), ClientError> {
        debug!("Sending shutdown request");
        self.shutting_down_calls.fetch_add(1, Ordering::AcqRel);
        self.inner.shutdown().err_into::<ClientError>().await
    }

    /// Returns true once a normal [`Self::shutdown`] has been initiated.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down_calls.load(Ordering::Acquire) > 0
    }

    /// Returns whether `shutdown()` has been requested more than once across
    /// cloned clients.
    pub(crate) fn has_concurrent_shutdown(&self) -> bool {
        self.shutting_down_calls.load(Ordering::Acquire) > 1
    }

    /// Returns true when a packet-sink write error is an unexpected failure
    /// rather than a normal guest disconnect or [`Self::shutdown`].
    pub fn should_record_sink_error(&self, err: &io::Error) -> bool {
        !self.is_shutting_down()
            && !matches!(
                leaf_io_error_kind(err),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
            )
    }

    /// Returns true when a background [`DeviceClient`] error is expected
    /// because the target device was removed or [`Self::shutdown`] started.
    pub fn is_expected_teardown_error(&self, err: &ClientError) -> bool {
        matches!(DeviceError::downcast_from(err), Some(DeviceError::DeviceNotFound(_)))
            || crate::err::is_expected_shutdown_actor_error(err, self.is_shutting_down())
    }

    /// Triggers a persistence of the current statistics to disk.
    pub async fn save_stats(&self) -> Result<(), ClientError> {
        self.inner
            .perform_action(None, DeviceAction::SaveStats)
            .err_into::<ClientError>()
            .await
            .map(|_| ())
    }
}

fn leaf_io_error_kind(err: &io::Error) -> io::ErrorKind {
    let mut kind = err.kind();
    let mut curr: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(err_ref) = curr {
        if let Some(io_err) = err_ref.downcast_ref::<io::Error>() {
            if io_err.kind() != io::ErrorKind::Other {
                kind = io_err.kind();
            }
            curr = io_err
                .get_ref()
                .map(|inner| inner as &(dyn StdError + 'static))
                .or_else(|| io_err.source());
        } else {
            curr = err_ref.source();
        }
    }
    kind
}
