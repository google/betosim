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

//! Cuttlefish (AOSP Soong) platform initialization policy.

use std::{collections::HashMap, io, time::Duration};

use bytes::Bytes;
use common::util::net::bind_tcp_loopback_with_ephemeral_fallback;
use device_actor::DeviceClient;
use futures::{SinkExt, StreamExt};
use packet_stream::{
    ChipInfo as PsChipInfo, DualFdConfig, DualFdListener, InitInfo as PsInitInfo, StreamAddress,
    Streams,
    transport::traits::{PacketSink, PacketStream, TransportListener},
};
use tokio::{
    net::TcpStream,
    select,
    task::{JoinHandle, JoinSet},
};
use tokio_util::codec::{Framed, LengthDelimitedCodec};
#[cfg(unix)]
use tracing::error;
use tracing::{debug, info, warn};

#[cfg(unix)]
use crate::err;
use crate::{args::Args, netsimd::RunResult};

const DEFAULT_ROOTCANAL_TEST_PORT: u16 = 7500;
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConnectorTarget {
    WebSocket(String),
    Tcp(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NonTransientConnectError {
    WsHttpParse,
    WsRejected(u16),
    WsInvalidAccept,
    WsResponseTooLarge,
    Io(io::ErrorKind),
}

impl NonTransientConnectError {
    fn from_ws(error: &websocket_server::client::ClientError) -> Option<Self> {
        use websocket_server::client::ClientError;
        match error {
            ClientError::Io(io_err) => Self::from_io(io_err),
            ClientError::HttpParse(_) => Some(Self::WsHttpParse),
            ClientError::Rejected(status) => Some(Self::WsRejected(*status)),
            ClientError::InvalidAccept => Some(Self::WsInvalidAccept),
            ClientError::ResponseTooLarge => Some(Self::WsResponseTooLarge),
        }
    }

    fn from_io(error: &io::Error) -> Option<Self> {
        use io::ErrorKind::{ConnectionRefused, Interrupted, TimedOut};
        if packet_stream::error::is_expected_disconnect_io(error)
            || matches!(error.kind(), ConnectionRefused | TimedOut | Interrupted)
        {
            None
        } else {
            Some(Self::Io(error.kind()))
        }
    }
}

/// Deduplicates repeated identical non-transient connect failures across 1s
/// retries until a primary connection succeeds or the failure kind changes.
#[derive(Debug, Default)]
struct ConnectWarnTracker {
    last_warned: Option<NonTransientConnectError>,
}

impl ConnectWarnTracker {
    fn should_warn(&mut self, error: Option<NonTransientConnectError>) -> bool {
        match error {
            None => false,
            Some(key) if self.last_warned == Some(key) => false,
            Some(key) => {
                self.last_warned = Some(key);
                true
            }
        }
    }

    fn reset(&mut self) {
        self.last_warned = None;
    }
}

#[derive(Debug, Default)]
pub struct PlatformTasks {
    test_task: Option<JoinHandle<()>>,
}

impl PlatformTasks {
    pub fn abort(&self) {
        if let Some(task) = &self.test_task {
            task.abort();
        }
    }
}

impl Drop for PlatformTasks {
    fn drop(&mut self) {
        self.abort();
    }
}

pub fn preflight_check(_args: &Args) -> Result<(), RunResult> {
    Ok(())
}

pub fn init_transport_listeners(args: &Args, streams: &mut Streams) -> std::future::Ready<()> {
    #[cfg(unix)]
    if let Some(fd_startup_str) = &args.fd_startup_str {
        init_dualfd_listener(fd_startup_str, streams);
    }
    #[cfg(not(unix))]
    let _ = (args, streams);
    std::future::ready(())
}

#[cfg(unix)]
fn init_dualfd_listener(fd_startup_str: &str, streams: &mut Streams) {
    if fd_startup_str.is_empty() {
        return;
    }
    match serde_json::from_str::<DualFdConfig>(fd_startup_str) {
        Ok(config) => match DualFdListener::new(config) {
            Ok(listener) => {
                if let Err(error) = streams.add_listener("netsim_dualfd", Box::new(listener)) {
                    error!(
                        code = err::Code::DualFdListenerAddFailed as u32,
                        %error,
                        "Failed to add DualFdListener"
                    );
                } else {
                    info!("Added DualFdListener");
                }
            }
            Err(error) => {
                error!(
                    code = err::Code::DualFdListenerCreateFailed as u32,
                    %error,
                    "Failed to create DualFdListener"
                );
            }
        },
        Err(error) => {
            error!(
                code = err::Code::InvalidFdStartup as u32,
                %error,
                "Failed to parse fd_startup_str JSON"
            );
        }
    }
}

pub fn start_servers(
    args: &Args,
    instance_num: u16,
    device_client: &DeviceClient,
    listener_addresses: &mut HashMap<String, StreamAddress>,
    ini_data: &mut HashMap<String, String>,
) -> Result<PlatformTasks, RunResult> {
    let mut test_task = None;
    let is_explicit_test = args.test_port.is_some();
    let test_port =
        args.test_port.unwrap_or_else(|| DEFAULT_ROOTCANAL_TEST_PORT + instance_num - 1);
    if let Some(listener) = bind_tcp_loopback_with_ephemeral_fallback(
        test_port,
        is_explicit_test,
        "Rootcanal control server",
    )
    .map_err(|error| {
        crate::netsimd::init_error(format!(
            "Failed to bind requested Rootcanal control server port {test_port}: {error}"
        ))
    })? {
        let local_addr = listener.local_addr().map_err(crate::netsimd::init_error)?;
        listener_addresses.insert("netsim_rootcanal".to_string(), StreamAddress::Tcp(local_addr));
        ini_data.insert("test.port".to_string(), local_addr.port().to_string());
        // Spawn legacy Rootcanal control server for host-side test
        // runners (like pts-bot/mmi2grpc).
        test_task = Some(tokio::spawn(rootcanal_server::run(listener, device_client.clone())));
    }
    Ok(PlatformTasks { test_task })
}

#[must_use]
pub const fn should_start_tcp_listener(_resolved_tcp_port: Option<u16>) -> bool {
    true
}

#[must_use]
pub const fn default_test_beacons() -> bool {
    true
}

/// Runs connector/forwarder mode on Cuttlefish if requested by `--connector_instance`.
///
/// Connector/forwarder mode is Cuttlefish-only and is selected when
/// `--connector_instance` is passed.
///
/// Returns:
/// - `None`: Not running in connector mode; the caller should continue normal
///   `NetsimDaemon` startup.
/// - `Some(result)`: Connector mode ran to completion; the caller must return
///   `result` immediately without starting the primary daemon.
///
/// As a side effect on Cuttlefish, this redirects daemon logs for the connector
/// instance before establishing packet bridges. Connector mode does not run
/// `DeviceActor` or export `ErrorStats`, so unexpected connector-only failures
/// log at untyped `warn!` rather than `error!`.
pub async fn run_connector_mode_if_requested(args: &Args) -> Option<RunResult> {
    let connector_instance = args.connector_instance?;
    crate::netsimd::NetsimDaemon::redirect_daemon_logs(args, Some(connector_instance));
    info!("netsim startup (Connector mode)");
    #[cfg(unix)]
    if let Some(path) = args.casimir_rf_path.as_deref() {
        warn!(path, "Ignoring --casimir-rf-path in connector mode (--connector_instance)");
    }
    Some(match run_netsimd_connector(args, connector_instance).await {
        Ok(()) => RunResult::ExitedNormally,
        Err(err) => RunResult::InitializationError(err),
    })
}

fn resolve_connector_target(
    ws_addr: Option<String>,
    tcp_addr: Option<String>,
) -> Option<ConnectorTarget> {
    ws_addr.map(ConnectorTarget::WebSocket).or_else(|| tcp_addr.map(ConnectorTarget::Tcp))
}

async fn bridge_packets<S, K>(
    packet_stream: &mut PacketStream,
    packet_sink: &mut PacketSink,
    mut remote_stream: S,
    mut remote_sink: K,
    chip_id: &str,
    transport_name: &str,
) -> bool
where
    S: futures::Stream<Item = io::Result<Bytes>> + Unpin,
    K: futures::Sink<Bytes, Error = io::Error> + Unpin,
{
    enum BridgeError {
        Guest(packet_stream::PacketStreamError),
        Remote(io::Error),
    }

    select! {
        res = async {
            while let Some(packet) = packet_stream.next().await {
                let packet = packet.map_err(BridgeError::Guest)?;
                remote_sink.send(packet).await.map_err(BridgeError::Remote)?;
            }
            Ok::<(), BridgeError>(())
        } => {
            match res {
                Err(BridgeError::Guest(error)) if error.is_expected_disconnect() => {
                    debug!(%error, %chip_id, "Upstream guest read disconnected");
                    true
                }
                Err(BridgeError::Guest(error)) => {
                    warn!(%error, %chip_id, "Upstream bridge failed for chip (Guest)");
                    true
                }
                Err(BridgeError::Remote(error))
                    if packet_stream::error::is_expected_disconnect_io(&error) =>
                {
                    info!(
                        %error,
                        %chip_id,
                        %transport_name,
                        "Upstream bridge to primary daemon disconnected"
                    );
                    false
                }
                Err(BridgeError::Remote(error)) => {
                    warn!(
                        %error,
                        %chip_id,
                        %transport_name,
                        "Upstream bridge to primary daemon failed"
                    );
                    false
                }
                Ok(()) => true, // Guest FD reader hit EOF, break loop permanently!
            }
        }
        res = async {
            while let Some(packet) = remote_stream.next().await {
                let packet = packet.map_err(BridgeError::Remote)?;
                packet_sink.send(packet).await.map_err(BridgeError::Guest)?;
            }
            Ok::<(), BridgeError>(())
        } => {
            match res {
                Err(BridgeError::Guest(error)) if error.is_expected_disconnect() => {
                    debug!(%error, %chip_id, "Downstream guest write disconnected");
                    true
                }
                Err(BridgeError::Guest(error)) => {
                    warn!(%error, %chip_id, "Downstream bridge failed for chip (Guest)");
                    true
                }
                Err(BridgeError::Remote(error))
                    if packet_stream::error::is_expected_disconnect_io(&error) =>
                {
                    info!(
                        %error,
                        %chip_id,
                        %transport_name,
                        "Downstream bridge from primary daemon disconnected"
                    );
                    false
                }
                Err(BridgeError::Remote(error)) => {
                    warn!(
                        %error,
                        %chip_id,
                        %transport_name,
                        "Downstream bridge from primary daemon failed"
                    );
                    false
                }
                Ok(()) => false, // Remote stream disconnected, need to reconnect
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BridgeOutcome {
    Reconnect,
    GuestDisconnected,
    Abort,
}

async fn run_tcp_bridge_session(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    packet_stream: &mut PacketStream,
    packet_sink: &mut PacketSink,
    chip_info: &PsChipInfo,
    chip_id: &str,
) -> BridgeOutcome {
    let mut framed_tcp = Framed::new(stream, LengthDelimitedCodec::new());
    let init_json = match serde_json::to_vec(&PsInitInfo {
        chip_info: chip_info.clone(),
        transport_type: "TCP Forwarder".to_string(),
    }) {
        Ok(json) => json,
        Err(error) => {
            warn!(%error, "Failed to serialize InitInfo");
            return BridgeOutcome::Abort;
        }
    };

    if let Err(error) = framed_tcp.send(Bytes::from(init_json)).await {
        if packet_stream::error::is_expected_disconnect_io(&error) {
            info!(%error, "Primary daemon disconnected while sending InitInfo");
        } else {
            warn!(%error, "Failed to send InitInfo");
        }
        return BridgeOutcome::Reconnect;
    }

    info!("Sent initial ChipInfo to primary daemon for chip {chip_id}");

    let (tcp_sink, tcp_stream) = framed_tcp.split();
    let tcp_stream = tcp_stream.map(|res| res.map(bytes::BytesMut::freeze));
    if bridge_packets(packet_stream, packet_sink, tcp_stream, tcp_sink, chip_id, "TCP").await {
        BridgeOutcome::GuestDisconnected
    } else {
        BridgeOutcome::Reconnect
    }
}

async fn run_bridge_session(
    target: &ConnectorTarget,
    packet_stream: &mut PacketStream,
    packet_sink: &mut PacketSink,
    chip_info: &PsChipInfo,
    device_guid: &str,
    chip_id: &str,
    connect_warn_tracker: &mut ConnectWarnTracker,
) -> BridgeOutcome {
    match target {
        ConnectorTarget::WebSocket(server_addr) => {
            let path = websocket_server::client::build_packet_stream_path(chip_info, device_guid);
            match websocket_server::client::connect(server_addr, &path).await {
                Ok((ws_stream, ws_sink)) => {
                    connect_warn_tracker.reset();
                    info!(%chip_id, "Connected WebSocket forwarder to primary daemon");
                    if bridge_packets(
                        packet_stream,
                        packet_sink,
                        ws_stream,
                        ws_sink,
                        chip_id,
                        "WebSocket",
                    )
                    .await
                    {
                        BridgeOutcome::GuestDisconnected
                    } else {
                        BridgeOutcome::Reconnect
                    }
                }
                Err(error) => {
                    if connect_warn_tracker.should_warn(NonTransientConnectError::from_ws(&error)) {
                        warn!(
                            %error,
                            "Failed to connect to primary daemon WebSocket {server_addr}{path}"
                        );
                    } else {
                        info!(
                            %error,
                            "Failed to connect to primary daemon WebSocket {server_addr}{path}"
                        );
                    }
                    BridgeOutcome::Reconnect
                }
            }
        }
        ConnectorTarget::Tcp(server_addr) => match TcpStream::connect(server_addr).await {
            Ok(stream) => {
                connect_warn_tracker.reset();
                run_tcp_bridge_session(stream, packet_stream, packet_sink, chip_info, chip_id).await
            }
            Err(error) => {
                if connect_warn_tracker.should_warn(NonTransientConnectError::from_io(&error)) {
                    warn!(%error, "Failed to connect to primary daemon TCP port");
                } else {
                    info!(%error, "Failed to connect to primary daemon TCP port");
                }
                BridgeOutcome::Reconnect
            }
        },
    }
}

async fn run_chip_bridge(
    mut packet_stream: PacketStream,
    mut packet_sink: PacketSink,
    chip_info: PsChipInfo,
    device_guid: String,
    target: ConnectorTarget,
) {
    let chip_id = chip_info.chip.as_ref().map_or("Unknown".to_string(), |c| c.id.clone());
    let mut connect_warn_tracker = ConnectWarnTracker::default();

    loop {
        let outcome = run_bridge_session(
            &target,
            &mut packet_stream,
            &mut packet_sink,
            &chip_info,
            &device_guid,
            &chip_id,
            &mut connect_warn_tracker,
        )
        .await;

        match outcome {
            BridgeOutcome::GuestDisconnected => {
                info!("Guest radio transport disconnected permanently for chip {chip_id}");
                break;
            }
            BridgeOutcome::Abort => break,
            BridgeOutcome::Reconnect => {}
        }

        info!(
            %chip_id,
            "Forwarder stream disconnected, re-establishing session in 1s..."
        );
        tokio::time::sleep(RETRY_INTERVAL).await;
    }
    info!("Duplex bridge closed for chip {chip_id}");
}

async fn run_connector_loop(
    mut listener: impl TransportListener,
    target: ConnectorTarget,
) -> Result<(), String> {
    let mut join_set = JoinSet::new();

    loop {
        tokio::select! {
            res = listener.accept() => {
                match res {
                    Ok((packet_stream, packet_sink, chip_info, guid)) => {
                        join_set.spawn(run_chip_bridge(
                            packet_stream,
                            packet_sink,
                            chip_info,
                            guid,
                            target.clone(),
                        ));
                    }
                    Err(error) => {
                        warn!(%error, "Error accepting connection");
                        break;
                    }
                }
            }
            res = join_set.join_next(), if !join_set.is_empty() => {
                if let Some(Err(e)) = res {
                    return Err(format!("Bridge task panicked: {e}"));
                }
            }
        }
    }

    info!("Connector forwarder disconnected unexpectedly");
    Err("Connector forwarder disconnected unexpectedly from guest FDs".to_string())
}

/// Orchestrates the Cuttlefish packet forwarder connector daemon.
async fn run_netsimd_connector(args: &Args, connector_instance: u16) -> Result<(), String> {
    let Some(fd_startup_str) = args.fd_startup_str.as_deref() else {
        return Err("Failed to start netsimd forwarder, missing `-s` arg".to_string());
    };

    let dual_fd_config: DualFdConfig = serde_json::from_str(fd_startup_str)
        .map_err(|e| format!("Could not parse startup info JSON: {e}"))?;

    let Some(target) = resolve_connector_target(
        common::util::ini_file::get_ws_server_address(connector_instance),
        common::util::ini_file::get_tcp_server_address(connector_instance),
    ) else {
        return Err(format!(
            "No primary netsimd ws or tcp port found for instance {connector_instance}"
        ));
    };

    info!("Starting in Connector mode to {target:?}");

    let listener = DualFdListener::new(dual_fd_config)
        .map_err(|e| format!("Failed to create DualFdListener: {e}"))?;

    run_connector_loop(listener, target).await
}

#[cfg(test)]
mod tests {
    use common::util::net::bind_tcp_loopback;
    use grpc_server::ChannelTransportListener;
    use netsim_model::{ChipInfo, ChipKind};
    use tokio::sync::mpsc;

    use super::*;

    #[test]
    fn test_cuttlefish_defaults_enable_tcp_listener_and_test_beacons() {
        assert!(should_start_tcp_listener(None));
        assert!(should_start_tcp_listener(Some(8080)));
        assert!(default_test_beacons());
    }

    #[test]
    fn test_cuttlefish_preflight_check_succeeds() {
        let args = Args::default();
        assert!(preflight_check(&args).is_ok());
    }

    #[tokio::test]
    async fn test_cuttlefish_start_servers_binds_rootcanal_and_aborts_task() {
        let args = Args { test_port: Some(0), ..Default::default() };
        let (_runner, device_client) = device_actor::new();
        let mut listener_addresses = HashMap::new();
        let mut ini_data = HashMap::new();

        let tasks = start_servers(&args, 1, &device_client, &mut listener_addresses, &mut ini_data)
            .expect("start_servers with ephemeral port should succeed");

        let rootcanal_addr = listener_addresses
            .get("netsim_rootcanal")
            .expect("netsim_rootcanal listener must be registered");
        let StreamAddress::Tcp(addr) = rootcanal_addr else {
            panic!("Expected TCP address");
        };
        let bound_port = addr.port();
        assert_ne!(bound_port, 0);
        assert_eq!(ini_data.get("test.port"), Some(&bound_port.to_string()));

        tasks.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cuttlefish_init_transport_listeners_ignores_empty_and_malformed_json() {
        let (table, _guard) = crate::isolated_error_stats();
        let mut streams = Streams::new();
        let args_empty = Args { fd_startup_str: Some(String::new()), ..Default::default() };
        init_transport_listeners(&args_empty, &mut streams).await;
        assert!(streams.listener_address("netsim_dualfd").is_none());
        assert!(table.snapshot().is_empty());

        let args_malformed =
            Args { fd_startup_str: Some("invalid json".to_string()), ..Default::default() };
        init_transport_listeners(&args_malformed, &mut streams).await;
        assert!(streams.listener_address("netsim_dualfd").is_none());
        assert_eq!(table.snapshot(), vec![(err::Code::InvalidFdStartup as u32, 1)]);
    }

    #[test]
    fn test_resolve_connector_target() {
        assert_eq!(
            resolve_connector_target(
                Some("localhost:7681".to_string()),
                Some("localhost:5678".to_string()),
            ),
            Some(ConnectorTarget::WebSocket("localhost:7681".to_string()))
        );
        assert_eq!(
            resolve_connector_target(None, Some("localhost:5678".to_string())),
            Some(ConnectorTarget::Tcp("localhost:5678".to_string()))
        );
        assert_eq!(resolve_connector_target(None, None), None);
    }

    #[tokio::test]
    async fn test_run_chip_bridge_websocket_loopback() {
        let listener = bind_tcp_loopback(0).unwrap();
        let ws_addr = listener.local_addr().unwrap().to_string();
        let (_runner, device_client) = device_actor::new();
        tokio::spawn(websocket_server::server::run(listener, device_client));

        let (guest_in_tx, guest_in_rx) = mpsc::channel(4);
        let (guest_out_tx, mut guest_out_rx) = mpsc::channel(4);
        let stream: PacketStream =
            Box::pin(futures::stream::unfold(guest_in_rx, |mut rx| async move {
                rx.recv().await.map(|item| (Ok(item), rx))
            }));
        let sink: PacketSink =
            Box::pin(futures::sink::unfold(guest_out_tx, |tx, item: Bytes| async move {
                tx.send(item)
                    .await
                    .map_err(|e| packet_stream::PacketStreamError::Io(io::Error::other(e)))?;
                Ok(tx)
            }));

        let mut chip_info = ChipInfo::new("cvd-1", ChipKind::BLUETOOTH);
        if let Some(chip) = &mut chip_info.chip {
            chip.loopback = true;
        }

        let bridge = tokio::spawn(run_chip_bridge(
            stream,
            sink,
            chip_info,
            "dualfd-cvd-1".to_string(),
            ConnectorTarget::WebSocket(ws_addr),
        ));

        let payload = Bytes::from_static(&[0x01, 0x03, 0x0c, 0x00]);
        guest_in_tx.send(payload.clone()).await.unwrap();
        assert_eq!(guest_out_rx.recv().await.unwrap(), payload);

        drop(guest_in_tx);
        bridge.await.unwrap();
    }

    #[tokio::test]
    async fn test_cuttlefish_run_connector_mode_if_requested_missing_fd_startup_str() {
        let args = Args { connector_instance: Some(1), logtostderr: true, ..Default::default() };
        let result = run_connector_mode_if_requested(&args).await;
        assert!(matches!(result, Some(RunResult::InitializationError(_))));
    }

    fn make_loopback_guest_transport(
        device_name: &str,
        kind: ChipKind,
        guid: &str,
    ) -> (mpsc::Sender<Bytes>, mpsc::Receiver<Bytes>, (ChipInfo, String, PacketStream, PacketSink))
    {
        let (guest_in_tx, guest_in_rx) = mpsc::channel(4);
        let (guest_out_tx, guest_out_rx) = mpsc::channel(4);
        let stream: PacketStream =
            Box::pin(futures::stream::unfold(guest_in_rx, |mut rx| async move {
                rx.recv().await.map(|item| (Ok(item), rx))
            }));
        let sink: PacketSink =
            Box::pin(futures::sink::unfold(guest_out_tx, |tx, item: Bytes| async move {
                tx.send(item)
                    .await
                    .map_err(|e| packet_stream::PacketStreamError::Io(io::Error::other(e)))?;
                Ok(tx)
            }));

        let mut chip_info = ChipInfo::new(device_name, kind);
        if let Some(chip) = &mut chip_info.chip {
            chip.loopback = true;
        }

        (guest_in_tx, guest_out_rx, (chip_info, guid.to_string(), stream, sink))
    }

    #[tokio::test]
    async fn test_connector_keeps_running_after_guest_radio_disconnect() {
        let ws_listener = bind_tcp_loopback(0).unwrap();
        let ws_addr = ws_listener.local_addr().unwrap().to_string();
        let (_runner, device_client) = device_actor::new();
        let ws_handle = tokio::spawn(websocket_server::server::run(ws_listener, device_client));

        let (accept_tx, accept_rx) = mpsc::channel(8);
        let listener = ChannelTransportListener {
            rx: accept_rx,
            local_addr: StreamAddress::Fd { in_fd: 0, out_fd: None },
        };

        let mut loop_handle =
            tokio::spawn(run_connector_loop(listener, ConnectorTarget::WebSocket(ws_addr)));

        // 1. Given: send CELLULAR guest 1 and BLUETOOTH sibling; round-trip one packet on each.
        let (cell1_in_tx, mut cell1_out_rx, cell1_guest) =
            make_loopback_guest_transport("cvd-2", ChipKind::CELLULAR, "dualfd-cellular");
        let (bt_in_tx, mut bt_out_rx, bt_guest) =
            make_loopback_guest_transport("cvd-2", ChipKind::BLUETOOTH, "dualfd-bt");

        accept_tx.send(cell1_guest).await.expect("send cell1 guest");
        accept_tx.send(bt_guest).await.expect("send bt guest");

        let cell1_payload = Bytes::from_static(b"cell-1");
        cell1_in_tx.send(cell1_payload.clone()).await.expect("send cell1 packet");
        let cell1_echo = tokio::time::timeout(Duration::from_secs(5), cell1_out_rx.recv())
            .await
            .expect("timeout waiting for cell1 echo")
            .expect("cell1 stream closed unexpectedly");
        assert_eq!(cell1_echo, cell1_payload);

        let bt1_payload = Bytes::from_static(b"bt-1");
        bt_in_tx.send(bt1_payload.clone()).await.expect("send bt1 packet");
        let bt1_echo = tokio::time::timeout(Duration::from_secs(5), bt_out_rx.recv())
            .await
            .expect("timeout waiting for bt1 echo")
            .expect("bt stream closed unexpectedly");
        assert_eq!(bt1_echo, bt1_payload);

        // 2. When: guest RIL drops (guest EOF); output stream closes.
        drop(cell1_in_tx);
        let cell1_eof = tokio::time::timeout(Duration::from_secs(5), cell1_out_rx.recv())
            .await
            .expect("timeout waiting for cell1 EOF");
        assert!(cell1_eof.is_none(), "expected cell1 output stream to terminate upon guest EOF");

        // 3. Then: connector loop remains running.
        // Pre-fix: run_connector_loop exits immediately on any radio EOF.
        // Post-fix: run_connector_loop stays alive to service reconnections.
        let liveness = tokio::time::timeout(Duration::from_millis(300), &mut loop_handle).await;
        assert!(
            liveness.is_err(),
            "connector loop exited unexpectedly after guest radio disconnect: {:?}",
            liveness.unwrap()
        );

        // 4. When / Then: cellular guest reconnects with same guid and can round-trip packets.
        let (cell2_in_tx, mut cell2_out_rx, cell2_guest) =
            make_loopback_guest_transport("cvd-2", ChipKind::CELLULAR, "dualfd-cellular");
        accept_tx.send(cell2_guest).await.expect("send cell2 guest");

        let cell2_payload = Bytes::from_static(b"cell-2");
        cell2_in_tx.send(cell2_payload.clone()).await.expect("send cell2 packet");
        let cell2_echo = tokio::time::timeout(Duration::from_secs(5), cell2_out_rx.recv())
            .await
            .expect("timeout waiting for cell2 echo")
            .expect("cell2 stream closed unexpectedly");
        assert_eq!(cell2_echo, cell2_payload);

        // 5. Then: sibling BLUETOOTH bridge is still alive and responds to packets.
        let bt2_payload = Bytes::from_static(b"bt-2");
        bt_in_tx.send(bt2_payload.clone()).await.expect("send bt2 packet");
        let bt2_echo = tokio::time::timeout(Duration::from_secs(5), bt_out_rx.recv())
            .await
            .expect("timeout waiting for bt2 echo")
            .expect("bt stream closed unexpectedly");
        assert_eq!(bt2_echo, bt2_payload);

        // 6. Teardown
        drop(cell2_in_tx);
        drop(bt_in_tx);
        let bt_eof = tokio::time::timeout(Duration::from_secs(5), bt_out_rx.recv())
            .await
            .expect("timeout waiting for bt EOF");
        assert!(bt_eof.is_none());

        loop_handle.abort();
        ws_handle.abort();
    }

    #[cfg(unix)]
    #[test]
    fn test_init_dualfd_listener_negative_fd_records_create_failed() {
        let (table, _guard) = crate::isolated_error_stats();

        let mut streams = Streams::new();
        init_dualfd_listener(
            r#"{"devices":[{"name":"cvd-1","chips":[{"kind":"BLUETOOTH","fdIn":-1}]}]}"#,
            &mut streams,
        );

        assert!(streams.listener_address("netsim_dualfd").is_none());
        assert_eq!(table.snapshot(), vec![(err::Code::DualFdListenerCreateFailed as u32, 1)]);
    }

    type BoxStream<E> =
        std::pin::Pin<Box<dyn futures::Stream<Item = Result<Bytes, E>> + Send + Sync>>;
    type BoxSink<E> = std::pin::Pin<Box<dyn futures::Sink<Bytes, Error = E> + Send + Sync>>;

    fn drain_sink<E: Send + Sync + 'static>() -> BoxSink<E> {
        Box::pin(futures::sink::drain().sink_map_err(|never| match never {}))
    }

    fn fail_sink<E: From<io::Error> + Send + Sync + 'static>(kind: io::ErrorKind) -> BoxSink<E> {
        Box::pin(futures::sink::unfold((), move |(), _: Bytes| async move {
            Err(E::from(io::Error::from(kind)))
        }))
    }

    fn one_packet<E: Send + Sync + 'static>() -> BoxStream<E> {
        Box::pin(futures::stream::once(async { Ok(Bytes::from_static(b"pkt")) }))
    }

    fn no_packets<E: Send + Sync + 'static>() -> BoxStream<E> {
        Box::pin(futures::stream::pending())
    }

    fn fail_stream<E: From<io::Error> + Send + Sync + 'static>(
        kind: io::ErrorKind,
    ) -> BoxStream<E> {
        Box::pin(futures::stream::once(async move { Err(E::from(io::Error::from(kind))) }))
    }

    struct LevelCapture(std::sync::Arc<std::sync::Mutex<Vec<tracing::Level>>>);

    impl tracing::Subscriber for LevelCapture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if event.metadata().target() == module_path!().trim_end_matches("::tests") {
                self.0.lock().unwrap().push(*event.metadata().level());
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    struct CapturedLevels {
        levels: std::sync::Arc<std::sync::Mutex<Vec<tracing::Level>>>,
        _default_guard: tracing::subscriber::DefaultGuard,
        _multi_dispatch: tracing::Dispatch,
    }

    impl CapturedLevels {
        fn start() -> Self {
            use std::sync::{Arc, Mutex};
            let levels = Arc::new(Mutex::new(Vec::new()));
            // Keep >= 2 live Dispatchers so tracing-core does not cache `Interest::never`
            // for other threads hitting callsites without a subscriber.
            let multi_dispatch =
                tracing::Dispatch::new(LevelCapture(Arc::new(Mutex::new(Vec::new()))));
            let default_guard = tracing::subscriber::set_default(LevelCapture(Arc::clone(&levels)));
            Self { levels, _default_guard: default_guard, _multi_dispatch: multi_dispatch }
        }

        fn take(&self) -> Vec<tracing::Level> {
            std::mem::take(&mut *self.levels.lock().unwrap())
        }
    }

    #[tokio::test]
    async fn test_bridge_packets_logs_level_without_recording_error_stats() {
        use tracing::Level;

        let (reset, other) = (io::ErrorKind::ConnectionReset, io::ErrorKind::Other);
        // (guest stream, guest sink, remote stream, remote sink, done, level)
        let make_cases = || {
            [
                (fail_stream(other), drain_sink(), no_packets(), drain_sink(), true, Level::WARN),
                (fail_stream(reset), drain_sink(), no_packets(), drain_sink(), true, Level::DEBUG),
                (no_packets(), fail_sink(other), one_packet(), drain_sink(), true, Level::WARN),
                (no_packets(), fail_sink(reset), one_packet(), drain_sink(), true, Level::DEBUG),
                (one_packet(), drain_sink(), no_packets(), fail_sink(reset), false, Level::INFO),
                (one_packet(), drain_sink(), no_packets(), fail_sink(other), false, Level::WARN),
                (no_packets(), drain_sink(), fail_stream(reset), drain_sink(), false, Level::INFO),
                (no_packets(), drain_sink(), fail_stream(other), drain_sink(), false, Level::WARN),
            ]
        };

        // Run ErrorStats and level capture in separate passes because both install a
        // thread-local tracing subscriber and ErrorStats also catches cross-crate logs.
        for (
            i,
            (mut guest_stream, mut guest_sink, remote_stream, remote_sink, _guest_done, _level),
        ) in make_cases().into_iter().enumerate()
        {
            let (table, _guard) = crate::isolated_error_stats();
            let _ = bridge_packets(
                &mut guest_stream,
                &mut guest_sink,
                remote_stream,
                remote_sink,
                "bt-0",
                "TCP",
            )
            .await;
            assert_eq!(table.snapshot(), [], "stats case {i}");
        }

        let captured = CapturedLevels::start();
        for (
            i,
            (mut guest_stream, mut guest_sink, remote_stream, remote_sink, guest_done, expected),
        ) in make_cases().into_iter().enumerate()
        {
            let done = bridge_packets(
                &mut guest_stream,
                &mut guest_sink,
                remote_stream,
                remote_sink,
                "bt-0",
                "TCP",
            )
            .await;
            assert_eq!(done, guest_done, "level case {i}");
            assert_eq!(captured.take(), vec![expected], "level case {i}");
        }
    }

    #[tokio::test]
    async fn test_run_connector_loop_accept_failure_warns_without_error_stats() {
        let make_closed_listener = || {
            let (accept_tx, accept_rx) = mpsc::channel(1);
            drop(accept_tx);
            ChannelTransportListener {
                rx: accept_rx,
                local_addr: StreamAddress::Fd { in_fd: 0, out_fd: None },
            }
        };

        {
            let (table, _guard) = crate::isolated_error_stats();
            let res = run_connector_loop(
                make_closed_listener(),
                ConnectorTarget::Tcp("127.0.0.1:1".into()),
            )
            .await;
            assert!(res.is_err());
            assert_eq!(table.snapshot(), []);
        }

        let captured = CapturedLevels::start();
        let res =
            run_connector_loop(make_closed_listener(), ConnectorTarget::Tcp("127.0.0.1:1".into()))
                .await;
        assert!(res.is_err());
        assert_eq!(captured.take(), vec![tracing::Level::WARN, tracing::Level::INFO]);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn test_run_bridge_session_unreachable_target_logs_info_without_error_stats() {
        let listener = bind_tcp_loopback(0).expect("bind loopback listener");
        let (addr, _port_guard) = common::util::net::release_loopback_listener(listener)
            .await
            .expect("release loopback listener");
        let addr = addr.to_string();
        let chip_info = PsChipInfo::new("cvd-1", ChipKind::BLUETOOTH);

        for target in [ConnectorTarget::WebSocket(addr.clone()), ConnectorTarget::Tcp(addr)] {
            {
                let (table, _guard) = crate::isolated_error_stats();
                let outcome = run_bridge_session(
                    &target,
                    &mut no_packets(),
                    &mut drain_sink(),
                    &chip_info,
                    "guid-1",
                    "bt-0",
                    &mut ConnectWarnTracker::default(),
                )
                .await;
                assert_eq!(outcome, BridgeOutcome::Reconnect, "{target:?}");
                assert_eq!(table.snapshot(), [], "{target:?}");
            }

            let captured = CapturedLevels::start();
            let outcome = run_bridge_session(
                &target,
                &mut no_packets(),
                &mut drain_sink(),
                &chip_info,
                "guid-1",
                "bt-0",
                &mut ConnectWarnTracker::default(),
            )
            .await;
            assert_eq!(outcome, BridgeOutcome::Reconnect, "{target:?}");
            assert_eq!(captured.take(), vec![tracing::Level::INFO], "{target:?}");
        }
    }

    #[test]
    fn test_non_transient_connect_error_classifies_io_and_ws_errors() {
        use websocket_server::client::ClientError;

        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::NotConnected,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::Interrupted,
        ] {
            let io_err = io::Error::from(kind);
            assert_eq!(NonTransientConnectError::from_io(&io_err), None, "{kind:?}");
            assert_eq!(
                NonTransientConnectError::from_ws(&ClientError::Io(io_err)),
                None,
                "{kind:?}"
            );
        }

        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::InvalidInput,
            io::ErrorKind::AddrNotAvailable,
            io::ErrorKind::Other,
        ] {
            let io_err = io::Error::from(kind);
            let expected = Some(NonTransientConnectError::Io(kind));
            assert_eq!(NonTransientConnectError::from_io(&io_err), expected, "{kind:?}");
            assert_eq!(
                NonTransientConnectError::from_ws(&ClientError::Io(io_err)),
                expected,
                "{kind:?}"
            );
        }

        assert_eq!(
            NonTransientConnectError::from_ws(&ClientError::Rejected(404)),
            Some(NonTransientConnectError::WsRejected(404))
        );
        assert_eq!(
            NonTransientConnectError::from_ws(&ClientError::InvalidAccept),
            Some(NonTransientConnectError::WsInvalidAccept)
        );
        assert_eq!(
            NonTransientConnectError::from_ws(&ClientError::ResponseTooLarge),
            Some(NonTransientConnectError::WsResponseTooLarge)
        );
    }

    #[test]
    fn test_connect_warn_tracker_dedups_consecutive_and_resets() {
        let mut tracker = ConnectWarnTracker::default();
        assert!(!tracker.should_warn(None));
        assert!(tracker.should_warn(Some(NonTransientConnectError::WsRejected(404))));
        assert!(!tracker.should_warn(Some(NonTransientConnectError::WsRejected(404))));
        assert!(!tracker.should_warn(None));
        assert!(!tracker.should_warn(Some(NonTransientConnectError::WsRejected(404))));
        assert!(tracker.should_warn(Some(NonTransientConnectError::WsRejected(500))));
        assert!(!tracker.should_warn(Some(NonTransientConnectError::WsRejected(500))));
        assert!(tracker.should_warn(Some(NonTransientConnectError::WsRejected(404))));

        tracker.reset();
        assert!(tracker.should_warn(Some(NonTransientConnectError::WsRejected(404))));
    }

    async fn read_http_request(stream: &mut TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
                .await
                .expect("timeout reading HTTP request")
                .expect("read HTTP request");
            assert_ne!(n, 0, "unexpected EOF reading HTTP request");
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn test_run_bridge_session_websocket_connect_dedup_and_reset_on_reconnect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        enum WsStep {
            Raw(&'static [u8]),
            AcceptAndClose,
        }

        let listener = bind_tcp_loopback(0).expect("bind loopback listener");
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let steps = [
                WsStep::Raw(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"),
                WsStep::Raw(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"),
                WsStep::Raw(b"NOT_HTTP\r\n\r\n"),
                WsStep::AcceptAndClose,
                WsStep::Raw(b"NOT_HTTP\r\n\r\n"),
                WsStep::Raw(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"),
            ];
            for step in steps {
                let (mut stream, _) = listener.accept().await.expect("accept client");
                let req = read_http_request(&mut stream).await;
                match step {
                    WsStep::Raw(bytes) => {
                        stream.write_all(bytes).await.expect("write raw response");
                        let _ = stream.shutdown().await;
                    }
                    WsStep::AcceptAndClose => {
                        let key = req
                            .lines()
                            .find_map(|line| {
                                let (name, val) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("sec-websocket-key")
                                    .then(|| val.trim().to_string())
                            })
                            .expect("Sec-WebSocket-Key header");
                        let accept = common::util::websocket::accept_key(key);
                        let resp = format!(
                            "HTTP/1.1 101 Switching Protocols\r\n\
                             Upgrade: websocket\r\n\
                             Connection: Upgrade\r\n\
                             Sec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        stream.write_all(resp.as_bytes()).await.expect("write 101");
                        // RFC 6455 unmasked Close frame (FIN=1, opcode=8, len=0) avoids RST error.
                        const WS_CLOSE_FRAME: [u8; 2] = [0x88, 0x00];
                        stream.write_all(&WS_CLOSE_FRAME).await.expect("write close frame");
                        let mut drain = [0u8; 64];
                        let _ =
                            tokio::time::timeout(Duration::from_secs(2), stream.read(&mut drain))
                                .await;
                    }
                }
            }
        });

        let target = ConnectorTarget::WebSocket(addr);
        let chip_info = PsChipInfo::new("cvd-1", ChipKind::BLUETOOTH);
        let mut tracker = ConnectWarnTracker::default();

        let captured = CapturedLevels::start();
        for (step, expected_level) in [
            ("first 404 warns", tracing::Level::WARN),
            ("repeat 404 dedups to info", tracing::Level::INFO),
            ("distinct parse error warns", tracing::Level::WARN),
            ("successful connect logs info and resets tracker", tracing::Level::INFO),
            ("same parse error warns again after reconnect", tracing::Level::WARN),
        ] {
            let outcome = run_bridge_session(
                &target,
                &mut no_packets(),
                &mut drain_sink(),
                &chip_info,
                "guid-1",
                "bt-0",
                &mut tracker,
            )
            .await;
            assert_eq!(outcome, BridgeOutcome::Reconnect, "{step}");
            assert_eq!(captured.take(), vec![expected_level], "{step}");
        }
        drop(captured);

        let (table, _guard) = crate::isolated_error_stats();
        let outcome = run_bridge_session(
            &target,
            &mut no_packets(),
            &mut drain_sink(),
            &chip_info,
            "guid-1",
            "bt-0",
            &mut ConnectWarnTracker::default(),
        )
        .await;
        assert_eq!(outcome, BridgeOutcome::Reconnect);
        assert_eq!(table.snapshot(), []);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_run_bridge_session_tcp_connect_dedup_and_reset_on_reconnect() {
        use tokio::io::AsyncWriteExt;

        let listener = bind_tcp_loopback(0).expect("bind loopback listener");
        let valid_addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept TCP client");
            let mut framed = Framed::new(stream, LengthDelimitedCodec::new());
            let init = tokio::time::timeout(Duration::from_secs(2), framed.next())
                .await
                .expect("timeout reading InitInfo")
                .expect("expected InitInfo frame")
                .expect("read InitInfo frame");
            assert!(!init.is_empty());
            let _ = framed.into_inner().shutdown().await;
        });

        let invalid_target = ConnectorTarget::Tcp("127.0.0.1:notaport".into());
        let valid_target = ConnectorTarget::Tcp(valid_addr);
        let chip_info = PsChipInfo::new("cvd-1", ChipKind::BLUETOOTH);
        let mut tracker = ConnectWarnTracker::default();

        let captured = CapturedLevels::start();
        for (step, target, expected_level) in [
            ("first invalid addr warns", &invalid_target, tracing::Level::WARN),
            ("repeat invalid addr dedups to info", &invalid_target, tracing::Level::INFO),
            ("successful TCP connect resets tracker", &valid_target, tracing::Level::INFO),
            (
                "same invalid addr warns again after reconnect",
                &invalid_target,
                tracing::Level::WARN,
            ),
        ] {
            let outcome = run_bridge_session(
                target,
                &mut no_packets(),
                &mut drain_sink(),
                &chip_info,
                "guid-1",
                "bt-0",
                &mut tracker,
            )
            .await;
            assert_eq!(outcome, BridgeOutcome::Reconnect, "{step}");
            assert_eq!(captured.take(), vec![expected_level], "{step}");
        }
        drop(captured);

        let (table, _guard) = crate::isolated_error_stats();
        let outcome = run_bridge_session(
            &invalid_target,
            &mut no_packets(),
            &mut drain_sink(),
            &chip_info,
            "guid-1",
            "bt-0",
            &mut ConnectWarnTracker::default(),
        )
        .await;
        assert_eq!(outcome, BridgeOutcome::Reconnect);
        assert_eq!(table.snapshot(), []);

        server.await.unwrap();
    }

    struct FailWriteStream(io::ErrorKind);

    impl tokio::io::AsyncRead for FailWriteStream {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl tokio::io::AsyncWrite for FailWriteStream {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            std::task::Poll::Ready(Err(io::Error::from(self.0)))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn test_run_tcp_bridge_session_init_info_send_logs_level_without_error_stats() {
        let chip_info = PsChipInfo::new("cvd-1", ChipKind::BLUETOOTH);
        let cases = [
            (io::ErrorKind::BrokenPipe, tracing::Level::INFO),
            (io::ErrorKind::ConnectionReset, tracing::Level::INFO),
            (io::ErrorKind::Other, tracing::Level::WARN),
        ];

        for (kind, expected_level) in cases {
            {
                let (table, _guard) = crate::isolated_error_stats();
                let outcome = run_tcp_bridge_session(
                    FailWriteStream(kind),
                    &mut no_packets(),
                    &mut drain_sink(),
                    &chip_info,
                    "bt-0",
                )
                .await;
                assert_eq!(outcome, BridgeOutcome::Reconnect, "stats {kind:?}");
                assert_eq!(table.snapshot(), [], "stats {kind:?}");
            }

            let captured = CapturedLevels::start();
            let outcome = run_tcp_bridge_session(
                FailWriteStream(kind),
                &mut no_packets(),
                &mut drain_sink(),
                &chip_info,
                "bt-0",
            )
            .await;
            assert_eq!(outcome, BridgeOutcome::Reconnect, "level {kind:?}");
            assert_eq!(captured.take(), vec![expected_level], "level {kind:?}");
        }
    }
}
