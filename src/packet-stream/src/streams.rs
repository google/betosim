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
//=============================================================================
// src/streams.rs - Multi-transport connection manager
//=============================================================================

use std::collections::HashMap;

use bytes::Bytes;
use futures::SinkExt;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{broadcast, mpsc},
    task::JoinHandle,
};
use tracing::{debug, error, info, warn};

use crate::{
    err,
    error::{PacketStreamError, Result},
    transport::{
        ListenerConfig, TransportType,
        traits::{PacketSink, PacketStream, TransportListener},
    },
    types::{ChipInfo, StreamAddress},
};

const LISTENER_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Init info message for transport handshake.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitInfo {
    pub chip_info: ChipInfo,
    pub transport_type: String,
}

/// Manages multiple transport listeners and stream connections.
#[derive(Debug)]
pub struct Streams {
    listener_tasks: HashMap<String, JoinHandle<()>>,
    listener_addresses: HashMap<String, StreamAddress>,
    shutdown_tx: broadcast::Sender<()>,
    connection_rx: mpsc::UnboundedReceiver<(String, (PacketStream, PacketSink, ChipInfo, String))>,
    connection_tx: mpsc::UnboundedSender<(String, (PacketStream, PacketSink, ChipInfo, String))>,
}

impl Default for Streams {
    fn default() -> Self {
        Self::new()
    }
}

impl Streams {
    pub fn new() -> Self {
        let (shutdown_tx, _) = broadcast::channel(16);
        let (connection_tx, connection_rx) = mpsc::unbounded_channel();

        Self {
            listener_tasks: HashMap::new(),
            listener_addresses: HashMap::new(),
            shutdown_tx,
            connection_rx,
            connection_tx,
        }
    }

    pub fn listener_address(&self, name: &str) -> Option<&StreamAddress> {
        self.listener_addresses.get(name)
    }

    pub async fn start_listener(
        &mut self,
        name: impl Into<String>,
        transport_type: TransportType,
    ) -> Result<()> {
        if !transport_type.supports_listener() {
            return Err(crate::error::PacketStreamError::InvalidConfig(format!(
                "Stream type {} does not support listeners",
                transport_type.description()
            )));
        }

        let name = name.into();
        let listener = transport_type.create_listener().await?;
        let addr = listener.local_addr()?;
        info!("Starting {name} listener on {addr}");
        self.register_listener(name, addr, Box::new(listener));
        Ok(())
    }

    pub fn add_listener(
        &mut self,
        name: impl Into<String>,
        listener: Box<dyn TransportListener + Send>,
    ) -> Result<()> {
        let name = name.into();
        let addr = listener.local_addr()?;
        info!("Adding {name} listener on {addr}");
        self.register_listener(name, addr, listener);
        Ok(())
    }

    fn register_listener(
        &mut self,
        name: String,
        addr: StreamAddress,
        mut listener: Box<dyn TransportListener + Send>,
    ) {
        self.listener_addresses.insert(name.clone(), addr);

        let listener_name = name.clone();
        let connection_tx = self.connection_tx.clone();
        let mut shutdown_rx = self.shutdown_tx.subscribe();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => {
                        info!("Shutting down {listener_name} listener");
                        let _ = listener.shutdown().await;
                        break;
                    }
                    result = listener.accept() => {
                        match result {
                            Ok(stream_tuple) => {
                                if connection_tx.send((listener_name.clone(), stream_tuple)).is_err() {
                                    break;
                                }
                            }
                            Err(PacketStreamError::ConnectionClosed) => {
                                debug!("Listener {listener_name} closed");
                                let _ = listener.shutdown().await;
                                break;
                            }
                            Err(PacketStreamError::Timeout) => {
                                debug!("Listener {listener_name} accept timed out");
                            }
                            Err(
                                error @ (PacketStreamError::Protocol(_)
                                | PacketStreamError::InvalidConfig(_)),
                            ) => {
                                error!(
                                    code = err::Code::ListenerHandshakeInvalid as u32,
                                    %error,
                                    "Listener {listener_name} accept error"
                                );
                            }
                            Err(error @ (PacketStreamError::Socket(_) | PacketStreamError::Io(_))) => {
                                error!(
                                    code = err::Code::ListenerAcceptFailed as u32,
                                    %error,
                                    "Listener {listener_name} accept error"
                                );
                            }
                        }
                    }
                }
            }
        });

        self.listener_tasks.insert(name, task);
    }

    pub async fn start_from_config(&mut self, config: &ListenerConfig) -> Result<()> {
        for (name, transport) in &config.listeners {
            self.start_listener(name, transport.clone()).await?;
        }
        Ok(())
    }

    pub async fn accept_any(
        &mut self,
    ) -> Result<(String, (PacketStream, PacketSink, ChipInfo, String))> {
        match self.connection_rx.recv().await {
            Some((listener_name, stream_tuple)) => Ok((listener_name, stream_tuple)),
            None => Err(crate::error::PacketStreamError::ConnectionClosed),
        }
    }

    pub fn listener_names(&self) -> Vec<String> {
        self.listener_tasks
            .iter()
            .filter(|(_, task)| !task.is_finished())
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn is_listener_running(&self, name: impl AsRef<str>) -> bool {
        self.listener_tasks.get(name.as_ref()).is_some_and(|task| !task.is_finished())
    }

    pub fn stop_listener(&mut self, name: impl AsRef<str>) -> Result<()> {
        let name = name.as_ref();
        if let Some(task) = self.listener_tasks.remove(name) {
            task.abort();
            info!("Stopped {name} listener");
        }
        Ok(())
    }

    pub async fn shutdown_all(&mut self) -> Result<()> {
        self.shutdown_all_with_timeout(LISTENER_SHUTDOWN_TIMEOUT).await
    }

    async fn shutdown_all_with_timeout(&mut self, timeout: std::time::Duration) -> Result<()> {
        info!("Shutting down all listeners...");
        let _ = self.shutdown_tx.send(());
        let tasks: Vec<_> = self.listener_tasks.drain().collect();
        for (name, mut task) in tasks {
            if tokio::time::timeout(timeout, &mut task).await.is_ok() {
                info!("Listener {name} shutdown complete");
            } else {
                warn!(
                    code = err::Code::ListenerShutdownTimeout as u32,
                    "Listener {name} shutdown timed out, aborting"
                );
                task.abort();
                let _ = task.await;
            }
        }
        Ok(())
    }

    pub async fn connect(
        &self,
        transport_type: TransportType,
        chip_info: ChipInfo,
    ) -> Result<(PacketStream, PacketSink)> {
        let (stream, mut sink) = transport_type.create_stream().await?;
        let is_dual_fd = matches!(transport_type, TransportType::Fd { .. });

        if !is_dual_fd {
            let init_info = InitInfo { chip_info, transport_type: transport_type.description() };
            let init_json = serde_json::to_vec(&init_info).map_err(|e| {
                PacketStreamError::Protocol(crate::error::ProtocolError::InvalidFormat(format!(
                    "Failed to serialize init_info: {e}"
                )))
            })?;
            sink.send(Bytes::from(init_json)).await?;
        }

        Ok((stream, sink))
    }
}

impl Drop for Streams {
    fn drop(&mut self) {
        for (_, task) in self.listener_tasks.drain() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use tokio::sync::Notify;

    use super::*;

    #[tokio::test]
    async fn test_streams_creation() {
        let streams = Streams::new();
        assert_eq!(streams.listener_names().len(), 0);
        assert!(!streams.is_listener_running("tcp"));
    }

    #[derive(Default)]
    struct DropTracker {
        dropped: AtomicBool,
        notify: Notify,
    }

    struct MockListener {
        accept_error: Option<PacketStreamError>,
        hang_shutdown: bool,
        accept_notified: Option<Arc<Notify>>,
        shutdown_calls: Option<Arc<AtomicUsize>>,
        drop_tracker: Option<Arc<DropTracker>>,
    }

    impl Drop for MockListener {
        fn drop(&mut self) {
            if let Some(tracker) = &self.drop_tracker {
                tracker.dropped.store(true, Ordering::Release);
                tracker.notify.notify_one();
            }
        }
    }

    #[async_trait]
    impl TransportListener for MockListener {
        async fn accept(&mut self) -> Result<(PacketStream, PacketSink, ChipInfo, String)> {
            if let Some(err) = self.accept_error.take() {
                return Err(err);
            }
            if let Some(notified) = &self.accept_notified {
                notified.notify_one();
            }
            std::future::pending().await
        }

        fn local_addr(&self) -> Result<StreamAddress> {
            Ok(StreamAddress::Fd { in_fd: 0, out_fd: None })
        }

        async fn shutdown(&mut self) -> Result<()> {
            if let Some(calls) = &self.shutdown_calls {
                calls.fetch_add(1, Ordering::Relaxed);
            }
            if self.hang_shutdown {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    async fn run_mock_listener_once(error: PacketStreamError) -> Vec<(u32, u32)> {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();

        let notified = Arc::new(Notify::new());
        let waiter = notified.notified();
        let mut streams = Streams::new();
        streams
            .add_listener(
                "mock",
                Box::new(MockListener {
                    accept_error: Some(error),
                    hang_shutdown: false,
                    accept_notified: Some(Arc::clone(&notified)),
                    shutdown_calls: None,
                    drop_tracker: None,
                }),
            )
            .unwrap();

        waiter.await;
        streams.shutdown_all().await.unwrap();

        table.snapshot()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_register_listener_accept_io_error_records_code() {
        let snapshot =
            run_mock_listener_once(PacketStreamError::Io(std::io::Error::other("accept failed")))
                .await;
        assert_eq!(snapshot, vec![(err::Code::ListenerAcceptFailed as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_register_listener_accept_protocol_error_records_code() {
        let snapshot = run_mock_listener_once(PacketStreamError::Protocol(
            crate::error::ProtocolError::InvalidFormat("bad init_info".to_string()),
        ))
        .await;
        assert_eq!(snapshot, vec![(err::Code::ListenerHandshakeInvalid as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_register_listener_accept_timeout_keeps_running_without_error_code() {
        let snapshot = run_mock_listener_once(PacketStreamError::Timeout).await;
        assert!(snapshot.is_empty(), "expected no error stats on timeout, got {snapshot:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_register_listener_accept_closed_exits_without_error_code() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();

        let shutdown_calls = Arc::new(AtomicUsize::new(0));
        let mut streams = Streams::new();
        streams
            .add_listener(
                "closed",
                Box::new(MockListener {
                    accept_error: Some(PacketStreamError::ConnectionClosed),
                    hang_shutdown: false,
                    accept_notified: None,
                    shutdown_calls: Some(Arc::clone(&shutdown_calls)),
                    drop_tracker: None,
                }),
            )
            .unwrap();

        let task = streams.listener_tasks.remove("closed").expect("registered listener task");
        tokio::time::timeout(LISTENER_SHUTDOWN_TIMEOUT, task)
            .await
            .expect("closed listener task should exit without shutdown_all")
            .unwrap();

        assert_eq!(shutdown_calls.load(Ordering::Relaxed), 1);
        assert!(table.snapshot().is_empty(), "unexpected error stats: {:?}", table.snapshot());
    }

    async fn send_tcp_handshake_bytes_then_accept_valid_client(bytes: &[u8]) -> Vec<(u32, u32)> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();

        let mut streams = Streams::new();
        streams.start_listener("tcp", TransportType::tcp("127.0.0.1", 0)).await.unwrap();
        let StreamAddress::Tcp(addr) = *streams.listener_address("tcp").unwrap() else {
            panic!("expected TCP listener address");
        };

        let mut bad_client = tokio::net::TcpStream::connect(addr).await.unwrap();
        if !bytes.is_empty() {
            bad_client.write_all(bytes).await.unwrap();
        }
        bad_client.shutdown().await.unwrap();
        let mut eof = [0u8; 1];
        assert_eq!(bad_client.read(&mut eof).await.unwrap(), 0);

        let _good_client = streams
            .connect(TransportType::tcp("127.0.0.1", addr.port()), ChipInfo::default())
            .await
            .unwrap();
        let (listener_name, _) = streams.accept_any().await.unwrap();
        assert_eq!(listener_name, "tcp");
        streams.shutdown_all().await.unwrap();

        table.snapshot()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_tcp_oversized_init_info_records_handshake_invalid_code() {
        let payload = 100_000_000u32.to_be_bytes();
        let snapshot = send_tcp_handshake_bytes_then_accept_valid_client(&payload).await;
        assert_eq!(snapshot, vec![(err::Code::ListenerHandshakeInvalid as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_tcp_empty_probe_keeps_listener_open_without_error_code() {
        let snapshot = send_tcp_handshake_bytes_then_accept_valid_client(&[]).await;
        assert!(snapshot.is_empty(), "expected 0 error stats on empty TCP probe, got {snapshot:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_tcp_truncated_init_info_keeps_listener_open_without_error_code() {
        let mut payload = 100u32.to_be_bytes().to_vec();
        payload.extend_from_slice(b"part");
        let snapshot = send_tcp_handshake_bytes_then_accept_valid_client(&payload).await;
        assert!(
            snapshot.is_empty(),
            "expected 0 error stats on truncated init_info disconnect, got {snapshot:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_shutdown_all_timeout_records_error_code() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();

        let mut streams = Streams::new();
        streams
            .add_listener(
                "hanging",
                Box::new(MockListener {
                    accept_error: None,
                    hang_shutdown: true,
                    accept_notified: None,
                    shutdown_calls: None,
                    drop_tracker: None,
                }),
            )
            .unwrap();

        streams.shutdown_all_with_timeout(std::time::Duration::from_millis(1)).await.unwrap();

        assert_eq!(table.snapshot(), vec![(err::Code::ListenerShutdownTimeout as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_shutdown_all_timeout_aborts_hanging_listener() {
        let accepted = Arc::new(Notify::new());
        let accepted_waiter = accepted.notified();
        let drop_tracker = Arc::new(DropTracker::default());
        let mut streams = Streams::new();
        streams
            .add_listener(
                "hanging",
                Box::new(MockListener {
                    accept_error: None,
                    hang_shutdown: true,
                    accept_notified: Some(Arc::clone(&accepted)),
                    shutdown_calls: None,
                    drop_tracker: Some(Arc::clone(&drop_tracker)),
                }),
            )
            .unwrap();

        accepted_waiter.await;
        streams.shutdown_all_with_timeout(std::time::Duration::from_millis(1)).await.unwrap();

        assert!(
            drop_tracker.dropped.load(Ordering::Acquire),
            "timed-out listener task should be aborted and dropped"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_exited_listener_not_reported_as_running() {
        let active_accepted = Arc::new(Notify::new());
        let active_waiter = active_accepted.notified();
        let closed_dropped = Arc::new(DropTracker::default());
        let mut streams = Streams::new();
        streams
            .add_listener(
                "active",
                Box::new(MockListener {
                    accept_error: None,
                    hang_shutdown: false,
                    accept_notified: Some(Arc::clone(&active_accepted)),
                    shutdown_calls: None,
                    drop_tracker: None,
                }),
            )
            .unwrap();
        streams
            .add_listener(
                "closed",
                Box::new(MockListener {
                    accept_error: Some(PacketStreamError::ConnectionClosed),
                    hang_shutdown: false,
                    accept_notified: None,
                    shutdown_calls: None,
                    drop_tracker: Some(Arc::clone(&closed_dropped)),
                }),
            )
            .unwrap();

        active_waiter.await;
        tokio::time::timeout(LISTENER_SHUTDOWN_TIMEOUT, closed_dropped.notify.notified())
            .await
            .expect("closed listener task should exit");

        assert!(!streams.is_listener_running("closed"));
        assert!(streams.is_listener_running("active"));
        assert_eq!(streams.listener_names(), vec!["active".to_string()]);

        streams.shutdown_all().await.unwrap();
    }
}
