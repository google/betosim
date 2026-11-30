// Copyright 2025 The Android Open Source Project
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
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use actor_framework::FrameworkError;
use link_actor::{LinkActor, LinkClient, testing::MockChipServiceError};
use link_api::{Link, LinkCreate, LinkError, LinkId, LinkUpdate};
use netsim_model::{
    Chip, ChipClient, ChipCreate, ChipError, ChipId, ChipKind, ChipUpdate, ClientError,
    MockChipClient, NetsimRadioStats,
};
use tokio::sync::Notify;

fn actor_closed_error() -> ClientError {
    ClientError::Send(
        FrameworkError::<ChipError>::ActorClosed(Box::new(std::io::Error::other("channel closed")))
            .to_string(),
    )
}

#[derive(Clone, Copy, Debug)]
enum UpdateMockMode {
    Success,
    UnexpectedFailure,
    DisconnectChipNotFound,
    ActorClosed,
}

#[derive(Clone, Debug)]
struct ShutdownGate {
    update_entered: Arc<Notify>,
    shutdown_initiated: Arc<Notify>,
}

#[derive(Clone, Debug)]
struct BlockingActorClosedChipClient {
    update_attempts: Arc<AtomicUsize>,
    gate: ShutdownGate,
}

#[async_trait::async_trait]
impl ChipClient for BlockingActorClosedChipClient {
    async fn create(&self, _id: ChipId, _params: ChipCreate) -> Result<(), ClientError> {
        Ok(())
    }

    async fn read(&self, _id: ChipId) -> Result<Chip, ClientError> {
        Ok(Chip::default())
    }

    async fn update(&self, _id: ChipId, _patch: ChipUpdate) -> Result<Chip, ClientError> {
        self.update_attempts.fetch_add(1, Ordering::SeqCst);
        self.gate.update_entered.notify_one();
        self.gate.shutdown_initiated.notified().await;
        Err(actor_closed_error())
    }

    async fn delete(&self, _id: ChipId) -> Result<(), ClientError> {
        Ok(())
    }

    async fn read_statistics(&self) -> Result<Box<[NetsimRadioStats]>, ClientError> {
        Ok(Box::from([]))
    }

    async fn read_count_for_testing(&self) -> Result<usize, ClientError> {
        Ok(0)
    }

    async fn shutdown(&self) -> Result<(), ClientError> {
        Ok(())
    }

    async fn reset(&self, _id: ChipId) -> Result<Chip, ClientError> {
        Ok(Chip::default())
    }

    fn clone_box(&self) -> Box<dyn ChipClient> {
        Box::new(self.clone())
    }
}

/// The BDD World for Link Actor tests.
///
/// Encapsulates the actor runtime, the client interaction, and the mock chip
/// clients. Dropping this struct terminates the actor task.
pub(crate) struct World {
    pub(crate) client: LinkClient,
    update_attempts: Arc<AtomicUsize>,
    shutdown_gate: Option<ShutdownGate>,
    actor_task: tokio::task::JoinHandle<()>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.actor_task.abort();
    }
}

impl World {
    /// Creates a new World with default mock clients.
    pub(crate) async fn new() -> Self {
        Self::build_world(UpdateMockMode::Success).await
    }

    /// Creates a World whose chip clients fail update with an unexpected
    /// transport error.
    pub(crate) async fn new_with_failing_update() -> Self {
        Self::build_world(UpdateMockMode::UnexpectedFailure).await
    }

    /// Creates a World whose chip clients fail update with expected
    /// ChipNotFound.
    pub(crate) async fn new_with_disconnect_update() -> Self {
        Self::build_world(UpdateMockMode::DisconnectChipNotFound).await
    }

    /// Creates a World whose chip clients fail update with ActorClosed while
    /// running.
    pub(crate) async fn new_with_actor_closed_update() -> Self {
        Self::build_world(UpdateMockMode::ActorClosed).await
    }

    /// Creates a World whose chip update waits for shutdown to begin before
    /// returning ActorClosed.
    pub(crate) async fn new_with_blocking_shutdown_update() -> Self {
        let gate = ShutdownGate {
            update_entered: Arc::new(Notify::new()),
            shutdown_initiated: Arc::new(Notify::new()),
        };
        let gate_for_clients = gate.clone();
        Self::build_world_with(Some(gate), move |_, update_attempts| {
            Box::new(BlockingActorClosedChipClient {
                update_attempts,
                gate: gate_for_clients.clone(),
            })
        })
        .await
    }

    async fn build_world(mode: UpdateMockMode) -> Self {
        Self::build_world_with(None, move |_, update_attempts| {
            Box::new(Self::create_mock(mode, update_attempts))
        })
        .await
    }

    async fn build_world_with(
        shutdown_gate: Option<ShutdownGate>,
        mut make_client: impl FnMut(ChipKind, Arc<AtomicUsize>) -> Box<dyn ChipClient>,
    ) -> Self {
        let update_attempts = Arc::new(AtomicUsize::new(0));
        let clients = [ChipKind::BLUETOOTH, ChipKind::WIFI, ChipKind::UWB]
            .into_iter()
            .map(|kind| (kind, make_client(kind, Arc::clone(&update_attempts))))
            .collect();
        Self::with_clients_and_state(clients, update_attempts, shutdown_gate).await
    }

    /// Creates a new World with injected custom mock clients.
    pub(crate) async fn with_clients(clients: HashMap<ChipKind, Box<dyn ChipClient>>) -> Self {
        Self::with_clients_and_state(clients, Arc::new(AtomicUsize::new(0)), None).await
    }

    async fn with_clients_and_state(
        clients: HashMap<ChipKind, Box<dyn ChipClient>>,
        update_attempts: Arc<AtomicUsize>,
        shutdown_gate: Option<ShutdownGate>,
    ) -> Self {
        let (actor, client) = link_actor::new();
        let link_actor_state = LinkActor::new(clients);
        let actor_task = tokio::spawn(actor.run(link_actor_state));
        World { client, update_attempts, shutdown_gate, actor_task }
    }

    pub(crate) async fn teardown(mut self) {
        self.client.shutdown().await.expect("link actor shutdown should succeed");
        (&mut self.actor_task).await.expect("link actor task should not panic");
    }

    pub(crate) async fn await_actor_exit(mut self) {
        (&mut self.actor_task).await.expect("link actor task should not panic");
    }

    // TODO: move this to a common place for Link and Device actors
    fn create_mock(mode: UpdateMockMode, update_attempts: Arc<AtomicUsize>) -> MockChipClient {
        let mut mock = MockChipClient::new();
        Self::configure_mock_chip(&mut mock, mode, update_attempts);
        mock
    }

    /// BDD Step: Given default chips are added to the actor.
    pub(crate) async fn given_default_chips(&self) {
        link_api::LinkClient::notify_chip_added(&self.client, ChipId(1), ChipKind::BLUETOOTH)
            .await
            .unwrap();
        link_api::LinkClient::notify_chip_added(&self.client, ChipId(2), ChipKind::BLUETOOTH)
            .await
            .unwrap();
        link_api::LinkClient::notify_chip_added(&self.client, ChipId(3), ChipKind::WIFI)
            .await
            .unwrap();
    }

    /// BDD Step: Given an existing link between two chips with setup update
    /// attempts cleared.
    pub(crate) async fn given_link(&self, sender: ChipId, receiver: ChipId, rssi: i8) {
        self.when_create_link(sender, receiver, rssi).await.expect("setup link should succeed");
        let setup_attempts = self.update_attempts.swap(0, Ordering::SeqCst);
        assert!(setup_attempts > 0, "Expected setup link creation to attempt chip update");
    }

    /// BDD Step: When a link is created.
    pub(crate) async fn when_create_link(
        &self,
        sender: ChipId,
        receiver: ChipId,
        rssi: i8,
    ) -> Result<LinkId, FrameworkError<LinkError>> {
        let params = LinkCreate { sender, receiver, rssi };
        self.client.create(params).await
    }

    /// BDD Step: When a link is created while shutdown starts during the chip
    /// update.
    pub(crate) async fn when_create_link_during_shutdown(
        &self,
        sender: ChipId,
        receiver: ChipId,
        rssi: i8,
    ) -> Result<LinkId, FrameworkError<LinkError>> {
        let gate = self
            .shutdown_gate
            .as_ref()
            .expect("when_create_link_during_shutdown requires blocking shutdown world")
            .clone();
        let client = self.client.clone();
        let (create_result, shutdown_result) =
            tokio::join!(self.when_create_link(sender, receiver, rssi), async move {
                gate.update_entered.notified().await;
                let shutdown_handle = tokio::spawn({
                    let shutdown_client = client.clone();
                    async move { shutdown_client.shutdown().await }
                });
                while !client.is_shutting_down() {
                    tokio::task::yield_now().await;
                }
                gate.shutdown_initiated.notify_one();
                shutdown_handle.await.expect("shutdown task should not panic")
            });
        assert!(shutdown_result.is_ok(), "Expected shutdown to succeed, got: {shutdown_result:?}");
        create_result
    }

    /// BDD Step: When a chip is added (notification).
    pub(crate) async fn when_notify_chip_added(&self, chip_id: ChipId, kind: ChipKind) {
        link_api::LinkClient::notify_chip_added(&self.client, chip_id, kind).await.unwrap();
    }

    /// BDD Step: When a chip is removed (notification).
    pub(crate) async fn when_notify_chip_removed(&self, chip_id: ChipId) {
        link_api::LinkClient::notify_chip_removed(&self.client, chip_id).await.unwrap();
    }

    /// BDD Step: When a link is updated.
    pub(crate) async fn when_update_link(
        &self,
        id: LinkId,
        rssi: i8,
    ) -> Result<Link, FrameworkError<LinkError>> {
        self.client.update(id, LinkUpdate { rssi: Some(rssi) }).await?;
        self.client.get(id).await.map(|opt| opt.expect("link exists"))
    }

    fn configure_mock_chip(
        mock: &mut MockChipClient,
        mode: UpdateMockMode,
        update_attempts: Arc<AtomicUsize>,
    ) {
        mock.expect_read().returning(|_| Ok(netsim_model::Chip::default()));
        let attempts_for_update = Arc::clone(&update_attempts);
        mock.expect_update().returning(move |id, _| {
            attempts_for_update.fetch_add(1, Ordering::SeqCst);
            match mode {
                UpdateMockMode::Success => Ok(netsim_model::Chip::default()),
                UpdateMockMode::UnexpectedFailure => Err(netsim_model::ClientError::Send(
                    "transport write error: connection broken".to_string(),
                )),
                UpdateMockMode::DisconnectChipNotFound => Err(ClientError::Framework(Box::new(
                    FrameworkError::ServiceError(MockChipServiceError(ChipError::ChipNotFound(id))),
                ))),
                UpdateMockMode::ActorClosed => Err(actor_closed_error()),
            }
        });
        mock.expect_create().returning(|_, _| Ok(()));
        mock.expect_delete().returning(|_| Ok(()));
        mock.expect_read_statistics().returning(|| Ok(Box::from([])));
        mock.expect_reset().returning(|_| Ok(netsim_model::Chip::default()));
        mock.expect_clone_box()
            .returning(move || Box::new(Self::create_mock(mode, Arc::clone(&update_attempts))));
    }

    /// BDD Step: Given an isolated error stats table on the current thread.
    ///
    /// The returned guard keeps the table attached and is `!Send`, so the test
    /// holds it instead of `World`.
    pub(crate) fn given_isolated_error_stats(
        &self,
    ) -> (
        Arc<common::util::netsim_logger::ErrorStatsTable>,
        common::util::netsim_logger::IsolatedErrorStatsGuard,
    ) {
        common::util::netsim_logger::isolated_error_stats()
    }

    /// BDD Step: Then link creation succeeded.
    pub(crate) fn then_link_created(&self, result: Result<LinkId, FrameworkError<LinkError>>) {
        assert!(result.is_ok(), "Expected link creation to succeed, got: {result:?}");
    }

    /// BDD Step: Then at least one chip update was attempted.
    pub(crate) fn then_update_attempted(&self) {
        let attempts = self.update_attempts.load(Ordering::SeqCst);
        assert!(attempts > 0, "Expected at least 1 chip update attempt, got 0");
    }

    /// BDD Step: Then the error stats table has recorded the code once.
    pub(crate) fn then_error_stats_recorded_once(
        &self,
        table: &common::util::netsim_logger::ErrorStatsTable,
        expected_code: u32,
    ) {
        assert_eq!(table.snapshot(), vec![(expected_code, 1)]);
    }

    /// BDD Step: Then no error stats have been recorded.
    pub(crate) fn then_no_error_stats_recorded(
        &self,
        table: &common::util::netsim_logger::ErrorStatsTable,
    ) {
        assert!(table.snapshot().is_empty(), "Expected 0 error stats, got: {:?}", table.snapshot());
    }
}
