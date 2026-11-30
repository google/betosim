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
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use link_api::{Link, LinkId};
use netsim_model::{ChipClient, ChipError, ChipId, ChipKind, ChipUpdate, ClientError};
use tracing::{debug, error};

use crate::{err, error::LinkError};

/// Context for LinkActor.
///
/// Holds the global state shared across all Link entities.
pub struct LinkActor {
    /// Index for fast lookup/upsert: (Sender, Receiver) -> LinkId
    chip_pairs: HashMap<(ChipId, ChipId), LinkId>,
    /// Map of ChipId to ChipKind for validation
    chip_kind_map: HashMap<ChipId, ChipKind>,
    /// Map of ChipKind to ChipClient for forwarding updates
    chip_clients: HashMap<ChipKind, Box<dyn ChipClient>>,
    links: HashMap<LinkId, Link>,
    next_id: u32,
    shutting_down: Arc<AtomicBool>,
}

impl Default for LinkActor {
    fn default() -> Self {
        Self::new(HashMap::new())
    }
}

impl LinkActor {
    const INITIAL_LINK_ID: u32 = 1;

    pub fn new(chip_clients: HashMap<ChipKind, Box<dyn ChipClient>>) -> Self {
        Self {
            chip_pairs: HashMap::new(),
            chip_kind_map: HashMap::new(),
            chip_clients,
            links: HashMap::new(),
            next_id: Self::INITIAL_LINK_ID,
            shutting_down: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn set_shutting_down(&mut self, shutting_down: Arc<AtomicBool>) {
        self.shutting_down = shutting_down;
    }

    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    fn wrapping_next_id(id: u32) -> u32 {
        id.checked_add(1).unwrap_or(Self::INITIAL_LINK_ID)
    }

    pub(crate) fn allocate_link_id(&mut self) -> Result<LinkId, LinkError> {
        let start = self.next_id;
        while self.links.contains_key(&LinkId(self.next_id)) {
            self.next_id = Self::wrapping_next_id(self.next_id);
            if self.next_id == start {
                return Err(LinkError::Internal("link ID space exhausted".into()));
            }
        }
        let id = LinkId(self.next_id);
        self.next_id = Self::wrapping_next_id(self.next_id);
        Ok(id)
    }

    pub(crate) fn chip_kind(&self, chip_id: ChipId) -> Option<ChipKind> {
        self.chip_kind_map.get(&chip_id).copied()
    }

    pub(crate) fn register_chip(&mut self, chip_id: ChipId, kind: ChipKind) {
        self.chip_kind_map.insert(chip_id, kind);
    }

    pub(crate) fn unregister_chip(&mut self, chip_id: ChipId) {
        self.chip_kind_map.remove(&chip_id);
    }

    pub(crate) fn has_link_pair(&self, sender: ChipId, receiver: ChipId) -> bool {
        self.chip_pairs.contains_key(&(sender, receiver))
    }

    pub(crate) fn insert_link(&mut self, link: Link) {
        self.chip_pairs.insert((link.sender, link.receiver), link.id);
        self.links.insert(link.id, link);
    }

    pub(crate) fn get_link(&self, id: LinkId) -> Option<&Link> {
        self.links.get(&id)
    }

    pub(crate) fn get_link_mut(&mut self, id: LinkId) -> Option<&mut Link> {
        self.links.get_mut(&id)
    }

    pub(crate) fn remove_link(&mut self, id: LinkId) -> Option<Link> {
        self.links.remove(&id).inspect(|link| {
            self.chip_pairs.remove(&(link.sender, link.receiver));
        })
    }

    pub(crate) fn remove_chip_links(&mut self, chip_id: ChipId) -> (usize, HashSet<ChipId>) {
        let initial_count = self.links.len();
        let mut deleted_senders = HashSet::new();
        let chip_pairs = &mut self.chip_pairs;
        self.links.retain(|_, link| {
            let should_remove = link.sender == chip_id || link.receiver == chip_id;
            if should_remove {
                chip_pairs.remove(&(link.sender, link.receiver));
                if link.sender != chip_id {
                    deleted_senders.insert(link.sender);
                }
            }
            !should_remove
        });
        (initial_count - self.links.len(), deleted_senders)
    }

    pub(crate) fn clear(&mut self) {
        self.links.clear();
        self.chip_pairs.clear();
        self.next_id = Self::INITIAL_LINK_ID;
    }

    pub(crate) fn all_links(&self) -> Vec<Link> {
        self.links.values().cloned().collect()
    }

    pub(crate) fn unique_senders(&self) -> HashSet<ChipId> {
        self.links.values().map(|l| l.sender).collect()
    }

    pub(crate) async fn update_chip_links(&self, chip_id: ChipId) {
        let Some(kind) = self.chip_kind(chip_id) else {
            return;
        };

        let Some(client) = self.chip_clients.get(&kind) else {
            return;
        };

        let links: Vec<_> = self
            .links
            .values()
            .filter_map(|l| (l.sender == chip_id).then_some((l.receiver, l.rssi)))
            .collect();

        let update = ChipUpdate { links: Some(links), ..Default::default() };

        if let Err(error) = client.update(chip_id, update).await {
            if is_expected_chip_update_error(&error, chip_id, self.is_shutting_down()) {
                debug!(
                    %error,
                    %chip_id,
                    "Expected chip disconnect or shutdown during link update; skipping telemetry"
                );
            } else {
                error!(
                    code = err::Code::LinkUpdateFailed as u32,
                    %error,
                    %chip_id,
                    "Failed to update links for chip"
                );
            }
        }
    }
}

const ACTOR_CLOSED_MSG: &str = "Actor send channel closed";
const ACTOR_DROPPED_MSG: &str = "Actor dropped response channel";

fn is_actor_shutdown_message(msg: &str) -> bool {
    matches!(msg, ACTOR_CLOSED_MSG | ACTOR_DROPPED_MSG)
}

fn is_expected_chip_update_error(err: &ClientError, chip_id: ChipId, shutting_down: bool) -> bool {
    if matches!(err.as_chip_error(), Some(ChipError::ChipNotFound(id)) if *id == chip_id) {
        return true;
    }
    match err {
        ClientError::Chip(_) | ClientError::Recv(_) => false,
        ClientError::Framework(fw) => shutting_down && is_actor_shutdown_message(&fw.to_string()),
        ClientError::Send(msg) => {
            (shutting_down && is_actor_shutdown_message(msg))
                || msg.ends_with(&format!("Chip {chip_id} not found"))
                || msg.ends_with(&ChipError::ChipNotFound(chip_id).to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use actor_framework::FrameworkError;

    use super::*;
    use crate::testing::MockChipServiceError;

    fn link(id: u32, sender: u32, receiver: u32, rssi: i8) -> Link {
        Link {
            id: LinkId(id),
            sender: ChipId(sender),
            receiver: ChipId(receiver),
            rssi,
            kind: ChipKind::BLUETOOTH,
        }
    }

    #[test]
    fn test_default_initializes_next_id_to_initial_link_id() {
        let mut actor = LinkActor::default();
        assert_eq!(actor.allocate_link_id().expect("first allocation succeeds"), LinkId(1));
    }

    #[test]
    fn test_allocate_link_id_wraparound_to_initial_id() {
        let mut actor = LinkActor::new(HashMap::new());
        actor.next_id = u32::MAX;

        let first = actor.allocate_link_id().expect("first allocation succeeds");
        assert_eq!(first, LinkId(u32::MAX));

        let second = actor.allocate_link_id().expect("second allocation wraps to initial id");
        assert_eq!(second, LinkId(LinkActor::INITIAL_LINK_ID));
    }

    #[test]
    fn test_allocate_link_id_skips_occupied_ids() {
        let mut actor = LinkActor::new(HashMap::new());
        actor.insert_link(link(1, 10, 20, -50));
        actor.insert_link(link(2, 10, 21, -50));
        actor.insert_link(link(4, 10, 22, -50));
        actor.next_id = 1;

        let first = actor.allocate_link_id().expect("allocation skips 1 and 2");
        assert_eq!(first, LinkId(3));
        assert_eq!(actor.next_id, 4);

        let second = actor.allocate_link_id().expect("allocation skips 4");
        assert_eq!(second, LinkId(5));
        assert_eq!(actor.next_id, 6);
    }

    #[test]
    fn test_remove_chip_links_bidirectional_and_deleted_senders() {
        let mut actor = LinkActor::new(HashMap::new());
        actor.insert_link(link(1, 1, 2, -50));
        actor.insert_link(link(2, 2, 1, -60));
        actor.insert_link(link(3, 3, 1, -70));
        actor.insert_link(link(4, 3, 4, -80));

        let (removed_count, deleted_senders) = actor.remove_chip_links(ChipId(1));
        assert_eq!(removed_count, 3);
        assert_eq!(deleted_senders, HashSet::from([ChipId(2), ChipId(3)]));

        assert!(actor.has_link_pair(ChipId(3), ChipId(4)));
        assert_eq!(actor.links.len(), 1);
        assert!(actor.links.contains_key(&LinkId(4)));
        assert!(!actor.has_link_pair(ChipId(1), ChipId(2)));
        assert!(!actor.has_link_pair(ChipId(2), ChipId(1)));
        assert!(!actor.has_link_pair(ChipId(3), ChipId(1)));
    }

    #[test]
    fn test_remove_link_purges_chip_pairs() {
        let mut actor = LinkActor::new(HashMap::new());
        let link_id = LinkId(42);
        actor.insert_link(link(42, 10, 20, -50));
        assert!(actor.has_link_pair(ChipId(10), ChipId(20)));
        let removed = actor.remove_link(link_id);
        assert_eq!(removed.map(|l| l.id), Some(link_id));
        assert!(!actor.has_link_pair(ChipId(10), ChipId(20)));
        assert_eq!(actor.get_link(link_id), None);
    }

    fn actor_closed_and_dropped_errors() -> Vec<ClientError> {
        let closed_err = FrameworkError::<ChipError>::ActorClosed(Box::new(std::io::Error::other(
            "channel closed",
        )));
        let closed_msg = closed_err.to_string();

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        drop(tx);
        let recv_err = futures::FutureExt::now_or_never(rx)
            .expect("dropped sender resolves immediately")
            .expect_err("dropped sender yields RecvError");
        let dropped_err = FrameworkError::<ChipError>::ActorDropped(recv_err);
        let dropped_msg = dropped_err.to_string();

        vec![
            ClientError::Framework(Box::new(closed_err)),
            ClientError::Send(closed_msg),
            ClientError::Framework(Box::new(dropped_err)),
            ClientError::Send(dropped_msg),
        ]
    }

    #[test]
    fn test_is_expected_chip_update_error_target_chip_not_found() {
        let chip_id = ChipId(1);

        assert!(is_expected_chip_update_error(
            &ClientError::Chip(ChipError::ChipNotFound(chip_id)),
            chip_id,
            false,
        ));
        let fw_chip_not_found = ClientError::Framework(Box::new(FrameworkError::ServiceError(
            MockChipServiceError(ChipError::ChipNotFound(chip_id)),
        )));
        assert!(is_expected_chip_update_error(&fw_chip_not_found, chip_id, false));
        assert!(is_expected_chip_update_error(
            &ClientError::Send(format!("Service error: Internal error: Chip {chip_id} not found")),
            chip_id,
            false,
        ));
        assert!(is_expected_chip_update_error(
            &ClientError::Send(ChipError::ChipNotFound(chip_id).to_string()),
            chip_id,
            false,
        ));
    }

    #[test]
    fn test_is_expected_chip_update_error_actor_shutdown_when_shutting_down() {
        let chip_id = ChipId(1);
        for err in actor_closed_and_dropped_errors() {
            assert!(is_expected_chip_update_error(&err, chip_id, true), "expected {err:?}");
        }
    }

    #[test]
    fn test_is_expected_chip_update_error_actor_closed_unexpected_when_running() {
        let chip_id = ChipId(1);
        for err in actor_closed_and_dropped_errors() {
            assert!(!is_expected_chip_update_error(&err, chip_id, false), "unexpected {err:?}");
        }
    }

    #[test]
    fn test_is_expected_chip_update_error_rejects_non_shutdown_errors_when_shutting_down() {
        let chip_id = ChipId(1);
        let fw_unexpected = ClientError::Framework(Box::new(FrameworkError::ServiceError(
            ChipError::WrongVariantError,
        )));
        let send_unexpected =
            ClientError::Send("transport write error: connection broken".to_string());

        assert!(!is_expected_chip_update_error(&fw_unexpected, chip_id, true));
        assert!(!is_expected_chip_update_error(&send_unexpected, chip_id, true));
    }

    #[test]
    fn test_is_expected_chip_update_error_rejects_unexpected_errors() {
        let chip_id = ChipId(1);

        assert!(!is_expected_chip_update_error(
            &ClientError::Chip(ChipError::WrongVariantError),
            chip_id,
            false,
        ));
        let fw_io_not_found = ClientError::Framework(Box::new(FrameworkError::ServiceError(
            ChipError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "entity not found")),
        )));
        assert!(!is_expected_chip_update_error(&fw_io_not_found, chip_id, false));
        let fw_unexpected =
            ClientError::Framework(Box::new(std::io::Error::other("unexpected framework error")));
        assert!(!is_expected_chip_update_error(&fw_unexpected, chip_id, false));
        assert!(!is_expected_chip_update_error(
            &ClientError::Send(
                "Service error: Internal error: Station not found for address".to_string()
            ),
            chip_id,
            false,
        ));
        assert!(!is_expected_chip_update_error(
            &ClientError::Chip(ChipError::ChipNotFound(ChipId(2))),
            chip_id,
            false,
        ));
        let fw_mismatched_chip = ClientError::Framework(Box::new(FrameworkError::ServiceError(
            MockChipServiceError(ChipError::ChipNotFound(ChipId(2))),
        )));
        assert!(!is_expected_chip_update_error(&fw_mismatched_chip, chip_id, false));
        assert!(!is_expected_chip_update_error(
            &ClientError::Send("Service error: Internal error: Chip 10 not found".to_string()),
            chip_id,
            false,
        ));
        assert!(!is_expected_chip_update_error(
            &ClientError::Send(ChipError::ChipNotFound(ChipId(10)).to_string()),
            chip_id,
            false,
        ));
        assert!(!is_expected_chip_update_error(
            &ClientError::Send("transport write error: connection broken".to_string()),
            chip_id,
            false,
        ));
        assert!(!is_expected_chip_update_error(
            &ClientError::Recv("channel closed".to_string()),
            chip_id,
            false,
        ));
    }
}
