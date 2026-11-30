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

//! Link Client
//!
//! This module provides the [`LinkClient`] struct, which is a type-safe wrapper
//! around the generic [`ResourceClient`]. It provides a convenient API for
//! interacting with Link actors.

use std::{
    ops::Deref,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use actor_framework::ResourceClient;
use futures::TryFutureExt;
use link_api::{Link, LinkAction, LinkCreate, LinkId, LinkUpdate};
use netsim_model::{ChipId, ChipKind, ClientError};

use crate::LinkActor;

/// A client for interacting with the Link Actor.
///
/// This client provides a type-safe API for managing chip-to-chip links.
///
/// # Design Philosophy: Stateless Client
///
/// To keep the implementation lightweight, this client is stateless and
/// non-atomic. It does not internally track the existence of links or combine
/// "check-and-create" operations into a single step.
///
/// # Recommended Usage Pattern
///
/// To ensure a link exists with the correct configuration, consumers should use
/// the **Look-then-Act** approach:
///
/// 1. **Find**: Query `list()` for an existing connection.
/// 2. **Path A (Exists)**: Use `update()` with the existing ID.
/// 3. **Path B (Missing)**: Use `create()` with your parameters.
///
/// # Handling Race Conditions
///
/// In environments where multiple scripts or processes may be acting on the
/// same hardware simultaneously, your "Find" results may become stale before
/// you can "Act."
///
/// If you attempt to `create()` a link that was just created by another
/// process, the server will return an `AlreadyExists` error. Robust
/// applications should catch this error and treat it as a signal to re-fetch
/// the link ID and perform an `update()` instead.
#[derive(Clone, Debug)]
pub struct LinkClient {
    inner: ResourceClient<LinkActor>,
    shutting_down: Arc<AtomicBool>,
}

impl LinkClient {
    /// Wraps a raw [`ResourceClient`] without a paired [`crate::LinkRunner`].
    ///
    /// Production callers should construct paired actor and client instances
    /// via [`crate::new`] so [`Self::shutdown`] shares its shutdown flag with
    /// the running [`LinkActor`].
    pub fn new(inner: ResourceClient<LinkActor>) -> Self {
        Self::with_shutting_down(inner, Arc::new(AtomicBool::new(false)))
    }

    pub(crate) fn with_shutting_down(
        inner: ResourceClient<LinkActor>,
        shutting_down: Arc<AtomicBool>,
    ) -> Self {
        Self { inner, shutting_down }
    }

    /// Marks this client's shutdown flag (shared with [`LinkActor`] when
    /// created via [`crate::new`]) so in-flight chip updates suppress
    /// expected shutdown errors, then stops the actor task.
    ///
    /// # Errors
    /// Returns [`ClientError`] if sending the shutdown request or waiting for
    /// acknowledgment fails.
    pub async fn shutdown(&self) -> Result<(), ClientError> {
        self.shutting_down.store(true, Ordering::Release);
        self.inner.shutdown().err_into().await
    }

    /// Returns true once a normal [`Self::shutdown`] has been initiated.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }
}

#[async_trait::async_trait]
impl link_api::LinkClient for LinkClient {
    async fn list(&self) -> Result<Vec<Link>, ClientError> {
        self.inner.list().err_into().await
    }

    async fn create(&self, params: LinkCreate) -> Result<LinkId, ClientError> {
        self.inner.create(params).err_into().await
    }

    async fn update(&self, id: LinkId, patch: LinkUpdate) -> Result<(), ClientError> {
        self.inner.update(id, patch).err_into().await.map(|_| ())
    }

    async fn delete(&self, id: LinkId) -> Result<(), ClientError> {
        self.inner.delete(id).err_into().await
    }

    async fn action(&self, id: Option<LinkId>, action: LinkAction) -> Result<(), ClientError> {
        self.inner.perform_action(id, action).err_into().await
    }

    async fn notify_chip_added(&self, chip_id: ChipId, kind: ChipKind) -> Result<(), ClientError> {
        self.inner.perform_action(None, LinkAction::NotifyChipAdded(chip_id, kind)).err_into().await
    }

    async fn notify_chip_removed(&self, chip_id: ChipId) -> Result<(), ClientError> {
        self.inner.perform_action(None, LinkAction::NotifyChipRemoved(chip_id)).err_into().await
    }

    async fn reset(&self) -> Result<(), ClientError> {
        self.inner.perform_action(None, LinkAction::Reset).err_into().await
    }

    async fn shutdown(&self) -> Result<(), ClientError> {
        Self::shutdown(self).await
    }
}

impl Deref for LinkClient {
    type Target = ResourceClient<LinkActor>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_initializes_not_shutting_down() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let client = LinkClient::new(ResourceClient::new(tx));
        assert!(!client.is_shutting_down());
    }

    #[tokio::test]
    async fn test_shutdown_sets_is_shutting_down_across_clones() {
        let (runner, client) = crate::new();
        let actor_task = tokio::spawn(runner.run(LinkActor::default()));
        let cloned = client.clone();

        assert!(!client.is_shutting_down());
        assert!(!cloned.is_shutting_down());

        client.shutdown().await.expect("link actor shutdown should succeed");
        assert!(client.is_shutting_down());
        assert!(cloned.is_shutting_down());

        actor_task.await.expect("link actor task should not panic");
    }

    #[tokio::test]
    async fn test_trait_shutdown_sets_is_shutting_down_across_clones() {
        let (runner, client) = crate::new();
        let actor_task = tokio::spawn(runner.run(LinkActor::default()));
        let cloned = client.clone();

        link_api::LinkClient::shutdown(&client)
            .await
            .expect("trait link actor shutdown should succeed");
        assert!(client.is_shutting_down());
        assert!(cloned.is_shutting_down());

        actor_task.await.expect("link actor task should not panic");
    }
}
