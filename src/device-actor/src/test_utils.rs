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

fn setup_closed_client_mock(
    mock: &mut actor_framework::MockActorClient<crate::DeviceActor>,
    notify: Option<std::sync::Arc<tokio::sync::Notify>>,
) {
    use actor_framework::{FrameworkError::ActorClosed, MockActorClient};
    let err = || ActorClosed(Box::new(crate::DeviceError::ShuttingDown));
    mock.expect_shutdown().returning(move || Err(err()));
    let perform_notify = notify.clone();
    mock.expect_perform_action().returning(move |_, _| {
        if let Some(n) = &perform_notify {
            n.notify_one();
        }
        Err(err())
    });
    mock.expect_clone_box().returning(move || {
        let mut cloned = MockActorClient::<crate::DeviceActor>::new();
        setup_closed_client_mock(&mut cloned, notify.clone());
        Box::new(cloned)
    });
}

pub(crate) fn closed_client_mock(
    notify: Option<std::sync::Arc<tokio::sync::Notify>>,
) -> crate::DeviceClient {
    let mut mock = actor_framework::MockActorClient::<crate::DeviceActor>::new();
    setup_closed_client_mock(&mut mock, notify);
    crate::DeviceClient::new(Box::new(mock))
}

pub(crate) async fn wait_for_error_stats(
    table: &common::util::netsim_logger::ErrorStatsTable,
    cond: impl Fn(&[(u32, u32)]) -> bool,
) -> Vec<(u32, u32)> {
    for _ in 0..200 {
        let snap = table.snapshot();
        if cond(&snap) {
            return snap;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    table.snapshot()
}

mod tests {
    use std::{sync::Arc, time::Duration};

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn test_closed_client_mock_notifies_and_returns_shutting_down() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let client = closed_client_mock(Some(Arc::clone(&notify)));
        let cloned = client.clone();
        let notified = notify.notified();
        let save_err = cloned.save_stats().await.unwrap_err();
        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("clone perform_action should notify");
        assert!(matches!(
            crate::DeviceError::downcast_from(&save_err),
            Some(crate::DeviceError::ShuttingDown)
        ));
    }
}
