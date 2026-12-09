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

use actor_framework::{ActorLifecycle, DynContext};
use tracing::{debug, info, instrument::WithSubscriber, warn};

use crate::{device_actor::DeviceActor, err};

impl DeviceActor {
    async fn await_stats_write_task(&mut self, description: &str) {
        if let Some(task) = self.stats_write_task.take() {
            info!("DeviceActor: Awaiting {description}");
            if let Err(error) = task.await {
                warn!(
                    code = err::Code::StatsShutdownFlushFailed as u32,
                    %error,
                    "DeviceActor: Stats write failed during shutdown flush"
                );
            }
        }
    }
}

impl ActorLifecycle for DeviceActor {
    async fn on_start(&mut self, ctx: &mut DynContext<Self>) {
        if let Some(client) = self.self_client.clone() {
            let interval = self.stats_interval;
            let fut = async move {
                loop {
                    tokio::time::sleep(interval).await;
                    if let Err(error) = client.save_stats().await {
                        if err::is_expected_shutdown_actor_error(&error, client.is_shutting_down())
                        {
                            debug!(
                                %error,
                                "DeviceActor: Expected actor shutdown during stats autosave",
                            );
                        } else {
                            warn!(
                                code = err::Code::StatsAutosaveFailed as u32,
                                %error,
                                "Failed to auto-save stats"
                            );
                        }
                    }
                }
                #[allow(unreachable_code)]
                device_api::DeviceId(0)
            };
            // Propagate the actor's active dispatcher so isolated error stats
            // capture autosave.
            ctx.spawn(device_api::DeviceId(0), Box::pin(fut.with_current_subscriber()));
        } else {
            warn!(
                code = err::Code::StartedWithoutSelfClient as u32,
                "DeviceActor started without self_client! Stats will not be auto-saved."
            );
        }

        let Some(timeout) = self.startup_timeout else {
            return;
        };

        info!("DeviceActor: Scheduling startup timeout for {:?}", timeout);
        let key = ctx.run_later(timeout, Box::new(Self::on_startup_timeout));
        self.startup_timer = Some(key);
    }

    async fn on_shutdown(&mut self) {
        // Ensure any pending detached background write finishes safely.
        self.await_stats_write_task("pending background stats write prior to shutdown").await;

        // Schedule and await the final stats save
        self.schedule_stats_save();
        self.await_stats_write_task("final stats write").await;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, atomic::AtomicU32},
        time::Duration,
    };

    use common::util::netsim_logger::isolated_error_stats;

    use super::*;
    use crate::test_utils::{closed_client_mock, wait_for_error_stats};

    fn spawn_lifecycle_actor(
        self_client: crate::DeviceClient,
    ) -> (tempfile::TempDir, crate::DeviceClient, tokio::task::JoinHandle<()>) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let (runner, client) = crate::new();
        let mut actor = DeviceActor::new(
            HashMap::new(),
            Arc::new(AtomicU32::new(1)),
            None,
            Box::new(link_api::MockLinkClient::new()),
            None,
            None,
            "test".to_string(),
            Some(dir.path().join("stats.json")),
            Some(Duration::from_millis(5)),
            Arc::new(netsim_model::FrontendStats::default()),
        );
        actor.set_self_client(self_client);
        let handle = tokio::spawn(runner.run(actor).with_current_subscriber());
        (dir, client, handle)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_on_start_autosave_failure_records_stats_autosave_failed() {
        let (table, _guard) = isolated_error_stats();
        let (_dir, client, handle) = spawn_lifecycle_actor(closed_client_mock(None));
        let snap = wait_for_error_stats(&table, |snap| !snap.is_empty()).await;
        let _ = client.shutdown().await;
        let _ = handle.await;
        let expected = err::Code::StatsAutosaveFailed as u32;
        assert!(matches!(snap.as_slice(), &[(c, n)] if c == expected && n >= 1), "got: {snap:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_on_start_autosave_suppressed_when_shutting_down() {
        let (table, _guard) = isolated_error_stats();
        let notify = Arc::new(tokio::sync::Notify::new());
        let closed_client = closed_client_mock(Some(Arc::clone(&notify)));
        let _ = closed_client.shutdown().await;
        let notified = notify.notified();
        let (_dir, client, handle) = spawn_lifecycle_actor(closed_client);
        notified.await;
        tokio::task::yield_now().await;
        assert!(table.snapshot().is_empty());
        let _ = client.shutdown().await;
        let _ = handle.await;
    }
}
