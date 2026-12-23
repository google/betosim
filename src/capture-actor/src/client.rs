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

//! Capture Client

use std::path::PathBuf;

use actor_framework::{FrameworkError, ResourceClient};
use bytes::Bytes;
use capture_api::{
    CaptureAction, CaptureActionResult, CaptureCreate, CaptureInfo, CaptureSender, Direction,
};
use futures::TryFutureExt;
use netsim_model::{ChipError, ChipId, ClientError};

use crate::{
    CaptureActor, CaptureActorAction, CaptureActorActionResult, CaptureError,
    file_writer::OpenResult, service::InternalCaptureInfo,
};

/// A client for interacting with the Capture Actor.
///
/// This client provides a type-safe API for managing packet captures.
#[derive(Clone, Debug)]
pub struct CaptureClient {
    pub(crate) inner: ResourceClient<CaptureActor>,
}

#[async_trait::async_trait]
impl CaptureSender for CaptureClient {
    async fn create_capture(
        &self,
        chip_id: ChipId,
        create: CaptureCreate,
    ) -> Result<(), ClientError> {
        self.inner.create_with_id(chip_id, create).err_into::<ClientError>().await.map(|_| ())
    }

    async fn packet_sender(
        &self,
        chip_id: ChipId,
    ) -> Result<
        tokio::sync::mpsc::UnboundedSender<(std::time::SystemTime, Direction, Bytes)>,
        ClientError,
    > {
        let result = self
            .inner
            .perform_action(Some(chip_id), CaptureActorAction::Api(CaptureAction::GetPacketSender))
            .err_into::<ClientError>()
            .await?;

        match result {
            CaptureActorActionResult::Api(CaptureActionResult::PacketSender(sender)) => Ok(sender),
            _ => Err(ClientError::Recv("Unexpected result from GetPacketSender".into())),
        }
    }

    async fn delete_capture(&self, chip_id: ChipId) -> Result<(), ClientError> {
        Self::delete_capture(self, chip_id).await
    }

    async fn detach_capture(&self, chip_id: ChipId) -> Result<(), ClientError> {
        self.inner
            .perform_action(Some(chip_id), CaptureActorAction::Api(CaptureAction::Detach))
            .err_into::<ClientError>()
            .await?;
        self.wait_for_close_handle(chip_id).await
    }

    async fn prune_detached_captures(&self) -> Result<(), ClientError> {
        self.inner
            .perform_action(None, CaptureActorAction::Api(CaptureAction::PruneDetached))
            .err_into::<ClientError>()
            .await
            .map(|_| ())
    }
}

impl CaptureClient {
    pub fn new(inner: ResourceClient<CaptureActor>) -> Self {
        Self { inner }
    }

    async fn wait_for_close_handle(&self, chip_id: ChipId) -> Result<(), ClientError> {
        let fut = self.inner.perform_action(Some(chip_id), CaptureActorAction::FileCloseHandle);
        match fut.err_into::<ClientError>().await? {
            CaptureActorActionResult::WaitClose(Some(mut rx)) => {
                let _ = rx.wait_for(|&done| done).await;
                Ok(())
            }
            CaptureActorActionResult::WaitClose(None) => Ok(()),
            res => Err(ClientError::Recv(format!("Unexpected FileCloseHandle: {res:?}"))),
        }
    }

    /// Sets the default capture output directory.
    pub async fn set_capture_directory(&self, path: PathBuf) -> Result<(), ClientError> {
        self.inner
            .perform_action(
                None,
                CaptureActorAction::Api(CaptureAction::SetCaptureDirectory { path }),
            )
            .err_into::<ClientError>()
            .await
            .map(|_| ())
    }

    /// Updates the capture state (enable/disable) for a chip, waiting off-loop for open or close.
    pub async fn update_capture(
        &self,
        chip_id: ChipId,
        enabled: bool,
    ) -> Result<CaptureInfo, ClientError> {
        let action = CaptureActorAction::UpdateAndWatch(enabled);
        let res =
            self.inner.perform_action(Some(chip_id), action).err_into::<ClientError>().await?;
        match res {
            CaptureActorActionResult::UpdatedEnabling {
                mut info,
                mut wait_open,
                prior_confirmed_timestamp,
                mut prior_pending_opens,
            } => match wait_open.wait().await {
                OpenResult::Opened => Ok(info),
                OpenResult::Failed(kind, msg) => {
                    let err = CaptureError::Io(std::io::Error::new(kind, msg));
                    Err(FrameworkError::ServiceError(err).into())
                }
                OpenResult::Cancelled | OpenResult::Pending => {
                    let Some(cur) = self.inner.get(chip_id).err_into::<ClientError>().await? else {
                        let err = CaptureError::Chip(ChipError::ChipNotFound(chip_id));
                        return Err(FrameworkError::ServiceError(err).into());
                    };
                    for (_, w) in prior_pending_opens.iter_mut().rev() {
                        if w.wait().await == OpenResult::Opened {
                            break;
                        }
                    }
                    info.enabled = false;
                    info.valid = cur.valid;
                    (info.seconds, info.nanos) = InternalCaptureInfo::resolve_timestamp(
                        prior_confirmed_timestamp,
                        prior_pending_opens.iter(),
                    );
                    Ok(info)
                }
            },
            CaptureActorActionResult::UpdatedDisabling {
                mut info,
                wait_close,
                confirmed_timestamp,
                pending_opens,
                detached_stats,
            } => {
                if let Some(mut close) = wait_close {
                    let _ = close.wait_for(|&done| done).await;
                }
                info.enabled = false;
                (info.seconds, info.nanos) = InternalCaptureInfo::resolve_timestamp(
                    confirmed_timestamp,
                    pending_opens.iter(),
                );
                if let Some(stats) = detached_stats {
                    (info.records_written, info.bytes_written) = stats.get();
                }
                Ok(info)
            }
            other => Err(ClientError::Recv(format!("Unexpected UpdateAndWatch: {other:?}"))),
        }
    }

    /// Gets capture info for a chip after pending file open or close work settles.
    pub async fn get_capture(&self, chip_id: ChipId) -> Result<Option<CaptureInfo>, ClientError> {
        loop {
            let fut = self.inner.perform_action(Some(chip_id), CaptureActorAction::GetWhenReady);
            match fut.err_into::<ClientError>().await? {
                CaptureActorActionResult::GetReady(info) => return Ok(info),
                CaptureActorActionResult::WaitOpen(mut open) => {
                    let _ = open.wait().await;
                }
                CaptureActorActionResult::WaitClose(Some(mut rx)) => {
                    let _ = rx.wait_for(|&done| done).await;
                }
                res => return Err(ClientError::Recv(format!("Unexpected GetWhenReady: {res:?}"))),
            }
        }
    }

    /// Deletes a capture session.
    pub async fn delete_capture(&self, chip_id: ChipId) -> Result<(), ClientError> {
        self.inner.delete(chip_id).err_into::<ClientError>().await?;
        self.wait_for_close_handle(chip_id).await
    }

    /// Lists all active captures.
    pub async fn list_captures(&self) -> Result<Vec<CaptureInfo>, ClientError> {
        self.inner.list().err_into::<ClientError>().await
    }

    /// Subscribes to a live PCAP stream of a chip's packets.
    ///
    /// The first message is the PCAP global header, then one message per
    /// record. Works whether or not file capture is enabled. The stream ends
    /// when the capture is detached or deleted; drop the receiver to unsubscribe.
    pub async fn stream_capture(
        &self,
        chip_id: ChipId,
    ) -> Result<tokio::sync::mpsc::Receiver<Bytes>, ClientError> {
        match self
            .inner
            .perform_action(Some(chip_id), CaptureActorAction::Api(CaptureAction::Subscribe))
            .err_into::<ClientError>()
            .await?
        {
            CaptureActorActionResult::Api(CaptureActionResult::Stream(receiver)) => Ok(receiver),
            res => Err(ClientError::Recv(format!("Unexpected result from Subscribe: {res:?}"))),
        }
    }

    pub async fn shutdown(&self) -> Result<(), ClientError> {
        self.inner.shutdown().err_into().await
    }
}
