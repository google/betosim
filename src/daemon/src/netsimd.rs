// Copyright 2023-2025 The Android Open Source Project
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
    io,
    path::PathBuf,
    sync::{Arc, OnceLock, atomic::AtomicU32},
    time::Duration,
};

use capture_actor::CaptureClient;
use common::{
    system::netsimd_temp_dir,
    util::{
        bluetooth_mac::is_valid_mac_address,
        net::{bind_tcp_loopback, bind_tcp_loopback_with_ephemeral_fallback},
        os_utils::{
            get_discovery_directory, get_hci_port, get_instance, get_instance_name,
            redirect_std_stream,
        },
        zip_artifact::{remove_old_artifacts_in_dir, zip_artifacts_in_dir},
    },
};
use device_actor::DeviceClient;
use device_api::{DeviceAddChip, DeviceConfig};
use futures::{FutureExt, SinkExt, StreamExt, pin_mut};
use grpc_server::PacketStreamerService;
use link_actor::LinkClient;
use netsim_model::{
    BluetoothMode, ChipClient, ChipInfo, ChipKind, DeviceParams, PacketSink as ApiPacketSink,
    PacketStream as ApiPacketStream, Pose, set_if_some,
};
use packet_stream::{
    StreamAddress, Streams, non_empty_trimmed,
    transport::traits::{PacketSink, PacketStream},
};
use slirp_actor::SlirpClient;
use tokio::{
    signal::{self},
    sync::mpsc,
    task::JoinSet,
};
use tracing::{debug, error, info, warn};

#[cfg(unix)]
use crate::casimir_rf::{CasimirRfListener, CasimirRfServer, paths_refer_to_same_socket};
use crate::{
    args::Args,
    err,
    ini_file::{IniFile, IniFileAccess, IniFileInitialized, IniFileUninitialized, NetsimConfig},
    logger, platform,
    version::{get_version, strip_version_suffix},
};

const MAX_INIT_RETRIES: i32 = 100;
const RETRY_DELAY: Duration = Duration::from_millis(100);
/// Number of gRPC connection attempts before treating a lock owner as unresponsive.
const LIVENESS_PROBE_ATTEMPTS: u32 = 2;
/// Per-attempt deadline for [`is_netsimd_alive`] gRPC connection probes.
const LIVENESS_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
/// Maximum time to wait for `DeviceActor` and secondary actors to shut down.
const ACTOR_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum time to wait for session artifact zipping while `netsim.ini.lock` is held.
const ARTIFACT_ZIP_TIMEOUT: Duration = Duration::from_secs(3);
/// Hard deadline for daemon teardown before forcing process exit to release `netsim.ini.lock`.
const TEARDOWN_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, PartialEq)]
pub enum RunResult {
    ExitedNormally,
    InitializationError(String),
    RuntimeError(String),
}

pub fn init_error<E: std::fmt::Display>(e: E) -> RunResult {
    RunResult::InitializationError(e.to_string())
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum StartUpMode {
    Owner(NetsimDaemon),
    Client(NetsimConfig),
}

/// Echoes every packet back to its sender (`startup.Chip.loopback`).
///
/// No device or chip is created, so transport tests and benchmarks measure
/// only the packet-stream path: transport framing plus stream plumbing.
async fn run_loopback(stream: PacketStream, sink: PacketSink, device_name: &str) {
    info!("Loopback packet stream for {device_name}");
    match stream.forward(sink).await {
        Ok(()) => {}
        Err(error) if error.is_expected_disconnect() => {
            debug!(%error, %device_name, "Loopback packet stream closed");
        }
        Err(error) => {
            warn!(
                code = err::Code::LoopbackStreamFailed as u32,
                %error,
                %device_name,
                "Loopback packet stream failed"
            );
        }
    }
    info!("Loopback packet stream for {device_name} closed");
}

fn cellular_chip_variant(
    chip: &packet_stream::Chip,
    device_info: Option<&packet_stream::DeviceInfo>,
    quirks: netsim_model::Quirks,
    network_configs: Vec<netsim_model::CellNetworkConfig>,
) -> netsim_model::ChipVariant {
    let cell_props = chip.cellular_properties.as_ref();
    let sim_type = cell_props.and_then(|p| p.sim_type);
    let sim_profile = non_empty_trimmed(cell_props.and_then(|p| p.sim_profile.as_deref()));
    let phone_number = non_empty_trimmed(cell_props.and_then(|p| p.phone_number.as_deref()));
    let timezone_override = non_empty_trimmed(device_info.and_then(|d| d.timezone.as_deref()));
    netsim_model::ChipVariant::Cell(netsim_model::Cell {
        sim_type,
        sim_profile,
        phone_number,
        timezone_override,
        quirks,
        network_configs,
        ..Default::default()
    })
}

fn has_legacy_bt_mac_id(chip: &packet_stream::Chip) -> bool {
    chip.kind == ChipKind::BLUETOOTH && chip.address.is_empty() && is_valid_mac_address(&chip.id)
}

async fn build_chip_variant(
    chip: &mut packet_stream::Chip,
    device_name: &str,
    stream_device_info: Option<&packet_stream::DeviceInfo>,
    model_device_info: Option<&netsim_model::DeviceInfo>,
) -> Option<netsim_model::ChipVariant> {
    match chip.kind {
        ChipKind::BLUETOOTH => {
            // Legacy clients pass the MAC as chip.id when chip.address is unset.
            let address =
                if has_legacy_bt_mac_id(chip) { chip.id.clone() } else { chip.address.clone() };
            let bt_properties =
                chip.bt_properties.take().map(netsim_model::Controller::from).unwrap_or_default();
            let preset = bt_properties.config.preset.clone();
            Some(netsim_model::ChipVariant::Bluetooth(Box::new(netsim_model::Bluetooth {
                address,
                bt_properties,
                preset,
                mode: BluetoothMode::Device(DeviceParams {}),
                ..Default::default()
            })))
        }
        ChipKind::UWB => Some(netsim_model::ChipVariant::Uwb(netsim_model::Uwb::default())),
        ChipKind::WIFI => {
            Some(netsim_model::ChipVariant::Wifi(netsim_model::Wifi { radio: Default::default() }))
        }
        ChipKind::CELLULAR => {
            let quirks = netsim_model::Quirks::from_device_info(model_device_info);
            let network_configs = if quirks.is_cuttlefish {
                crate::cuttlefish::resolve_cuttlefish_network_config(device_name)
                    .await
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };

            Some(cellular_chip_variant(chip, stream_device_info, quirks, network_configs))
        }
        ChipKind::NFC => Some(netsim_model::ChipVariant::Nfc(netsim_model::Nfc::default())),
        ChipKind::ETHERNET => Some(netsim_model::ChipVariant::Ethernet(Default::default())),
        ChipKind::CELLULAR_DATA => {
            Some(netsim_model::ChipVariant::CellularData(Default::default()))
        }
        ChipKind::UNSPECIFIED => None,
    }
}

async fn handle_new_connection(
    device_client: DeviceClient,
    _capture_client: CaptureClient,
    _next_chip_id: Arc<AtomicU32>,
    stream: PacketStream,
    sink: PacketSink,
    chip_info: ChipInfo,
    device_guid: String,
) {
    let device_name = chip_info.device_name();
    info!("Handling new connection for {chip_info}");
    let device_config = DeviceConfig {
        name: device_name.clone(),
        visible: true,
        pose: Pose { position: Default::default(), orientation: Default::default() },
        builtin: false,
        device_info: chip_info.device_info.clone().map(Into::into),
    };

    let Some(mut chip) = chip_info.chip else {
        warn!(
            code = err::Code::ChipInfoMissingChip as u32,
            "ChipInfo missing 'chip' field for {}. Dropping connection.", chip_info.name
        );
        return;
    };

    if chip.loopback {
        run_loopback(stream, sink, &device_name).await;
        return;
    }

    let Some(chip_variant) = build_chip_variant(
        &mut chip,
        &device_name,
        chip_info.device_info.as_ref(),
        device_config.device_info.as_ref(),
    )
    .await
    else {
        error!(
            code = err::Code::UnsupportedChipKind as u32,
            "Unsupported chip kind: {}", chip.kind
        );
        return;
    };

    let chip_instance = netsim_model::Chip {
        id: 0,
        kind: chip.kind,
        name: chip.name.clone(),
        manufacturer: chip.manufacturer.clone(),
        product_name: chip.product_name.clone(),
        variant: Some(chip_variant),
        ..Default::default()
    };

    // Convert packet_stream types to netsim_model types
    let mut logged_stream_error = false;
    let api_stream: ApiPacketStream =
        Box::new(stream.filter_map(move |item| {
            std::future::ready(packet_or_log(item, &mut logged_stream_error))
        }));

    let api_sink: ApiPacketSink = Box::pin(sink.sink_map_err(io::Error::other));

    let avd_path = chip_info.device_info.as_ref().map_or("", |d| d.avd_path.as_str());
    let avd_mac =
        device_actor::load_avd_mac_snapshot(chip.kind, has_legacy_bt_mac_id(&chip), avd_path).await;

    let request = DeviceAddChip {
        device_guid,
        packet_stream: Some(api_stream),
        packet_sink: Some(api_sink),
        device_config,
        chip: chip_instance,
        avd_mac,
    };

    if let Err(error) = device_client.add_chip(request).await {
        // `is_expected_teardown_error` also matches `DeviceNotFound`, which
        // should still count as a registration failure here.
        if device_actor::DeviceError::downcast_from(&error).is_none()
            && device_client.is_expected_teardown_error(&error)
        {
            debug!(
                %error,
                name = %chip_info.name,
                "Skipping stream registration during daemon shutdown"
            );
        } else {
            error!(
                code = err::Code::StreamRegisterFailed as u32,
                %error,
                name = %chip_info.name,
                "Failed to register stream"
            );
        }
    }
}

fn packet_or_log<T>(item: packet_stream::error::Result<T>, logged_error: &mut bool) -> Option<T> {
    match item {
        Ok(packet) => Some(packet),
        Err(error) if error.is_expected_disconnect() => {
            debug!(%error, "Packet stream closed");
            None
        }
        Err(error) if !std::mem::replace(logged_error, true) => {
            error!(
                code = err::Code::GuestPacketStreamFailed as u32,
                %error,
                "Error in packet stream"
            );
            None
        }
        Err(error) => {
            debug!(%error, "Subsequent error in packet stream");
            None
        }
    }
}

fn get_env_port_impl<F>(var_name: &str, get_var: F) -> Option<u16>
where
    F: Fn(&str) -> Result<String, std::env::VarError>,
{
    get_var(var_name).ok().and_then(|val| {
        let trimmed = val.trim();
        match trimmed.parse::<u16>() {
            Ok(port) => Some(port),
            Err(error) => {
                warn!(
                    code = err::Code::InvalidEnvPort as u32,
                    %error,
                    %var_name,
                    %val,
                    "Environment variable value could not be parsed as a port"
                );
                None
            }
        }
    })
}
/// Resolves a port number, prioritizing the command line argument (`arg_port`)
/// over the environment variable (`env_var`).
///
/// Returns `None` if neither the argument is provided nor the environment
/// variable is set/valid.
fn resolve_port_with_env<F>(arg_port: Option<u16>, env_var: &str, get_var: F) -> Option<u16>
where
    F: Fn(&str) -> Result<String, std::env::VarError>,
{
    arg_port.or_else(|| get_env_port_impl(env_var, get_var))
}

/// Checks whether the netsimd gRPC server on `grpc_port` is responsive,
/// matching legacy `rust_main.rs::is_netsimd_alive`.
async fn is_netsimd_alive(grpc_port: u16) -> bool {
    static PROBE_ENV: OnceLock<Arc<grpcio::Environment>> = OnceLock::new();
    if grpc_port == 0 {
        return false;
    }
    let addr = format!("localhost:{grpc_port}");
    if !common::util::ini_file::is_server_reachable(&addr) {
        debug!("is_netsimd_alive fast TCP probe failed for {addr}");
        return false;
    }
    let env = PROBE_ENV.get_or_init(|| Arc::new(grpcio::Environment::new(1))).clone();
    for attempt in 1..=LIVENESS_PROBE_ATTEMPTS {
        let channel = grpcio::ChannelBuilder::new(env.clone()).connect(&addr);
        let deadline = grpcio::Deadline::from(LIVENESS_PROBE_TIMEOUT);
        if channel.wait_for_connected(deadline).await {
            return true;
        }
        debug!("is_netsimd_alive attempt {attempt}/{LIVENESS_PROBE_ATTEMPTS} failed for {addr}");
    }
    false
}

/// Waits for `device_teardown` until `deadline`, then runs `cancel_calls`
/// even on timeout so a stalled `DeviceActor` cannot leave gRPC calls open.
async fn cancel_calls_after(
    deadline: tokio::time::Instant,
    device_teardown: impl Future<Output = ()>,
    cancel_calls: impl FnOnce(),
) -> Result<(), tokio::time::error::Elapsed> {
    let result = tokio::time::timeout_at(deadline, device_teardown).await;
    cancel_calls();
    result
}

/// Runs `zip_fn` on Tokio's blocking pool and waits at most `timeout_duration`
/// for it. Returns `true` when `zip_fn` returned before the deadline (a zip
/// error is logged but still counts, because the task is finished) and `false`
/// when it timed out or panicked. On timeout the blocking task is detached via
/// `runtime.shutdown_background()` as `run()` exits, so callers must not assume
/// the artifact directory is quiescent afterwards.
async fn run_zip_with_timeout<F, E>(timeout_duration: Duration, zip_fn: F) -> bool
where
    F: FnOnce() -> Result<(), E> + Send + 'static,
    E: std::fmt::Debug + Send + 'static,
{
    let Ok(join_result) =
        tokio::time::timeout(timeout_duration, tokio::task::spawn_blocking(zip_fn)).await
    else {
        warn!(
            code = err::Code::ArtifactZipTimeout as u32,
            "Artifact zip exceeded {timeout_duration:?}; leaving artifacts unzipped"
        );
        return false;
    };
    match join_result {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            error!(code = err::Code::ArtifactZipFailed as u32, ?error, "Failed to zip artifacts");
            true
        }
        Err(error) => {
            error!(
                code = err::Code::ArtifactZipTaskPanicked as u32,
                %error,
                "Artifact zip task panicked"
            );
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn setup_grpc_listener(
    streams: &mut Streams,
    listener_addresses: &mut HashMap<String, StreamAddress>,
    requested_port: u16,
    #[cfg(unix)] grpc_uds_path: Option<String>,
    enable_cli_ui: bool,
    device_client: DeviceClient,
    link_client: LinkClient,
    ap_client: ap_actor::ApClient,
    cell_client: cell_actor::CellClient,
    nfc_client: nfc_actor::NfcClient,
    wifi_client: wifi_actor::WifiClient,
    capture_client: CaptureClient,
    version: String,
    frontend_stats: Arc<netsim_model::FrontendStats>,
) -> Result<(u16, grpcio::Server), RunResult> {
    // Create a channel to bridge PacketStreamerService connections to Streams
    let (new_connection_tx, new_connection_rx) = mpsc::channel(100);
    let packet_streamer_service = PacketStreamerService::new(new_connection_tx);

    // Start the gRPC server
    let (server, port) = grpc_server::start(
        "localhost",
        requested_port.into(),
        #[cfg(unix)]
        grpc_uds_path.clone(),
        enable_cli_ui,
        device_client,
        link_client,
        ap_client,
        cell_client,
        nfc_client,
        wifi_client,
        capture_client,
        packet_streamer_service,
        version,
        frontend_stats,
    )
    .map_err(|e| init_error(format!("Failed to start gRPC server: {e}")))?;

    let listener = grpc_server::ChannelTransportListener {
        rx: new_connection_rx,
        local_addr: StreamAddress::Grpc(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
            port,
        )),
    };

    let _ = streams.add_listener("netsim_grpc", Box::new(listener));

    info!("gRPC port: {}", port);
    listener_addresses.insert(
        "netsim_grpc".to_string(),
        StreamAddress::Grpc(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
            port,
        )),
    );
    #[cfg(unix)]
    if let Some(ref uds_path) = grpc_uds_path {
        listener_addresses.insert(
            "netsim_uds".to_string(),
            StreamAddress::Uds(std::path::PathBuf::from(uds_path)),
        );
    }

    Ok((port, server))
}

/// The main daemon for netsim.
///
/// This struct manages the lifecycle of various servers (Bluetooth, Device),
/// and handles incoming connections using the `packet_stream` crate.
#[derive(Debug)]
pub struct NetsimDaemon {
    /// Set of spawned Tokio tasks, including the chip and device servers.
    join_set: JoinSet<()>,
    /// Manages the network listeners (UDS, gRPC) for incoming connections.
    streams: Streams,
    /// Client for interacting with the Device Service.
    device_client: DeviceClient,
    /// Client for interacting with the Capture Service.
    capture_client: CaptureClient,
    /// Shared counter for generating ChipIds.
    next_chip_id: Arc<AtomicU32>,
    /// Addresses of the active listeners.
    listener_addresses: HashMap<String, StreamAddress>,
    /// Command line arguments passed to the daemon.
    args: Args,
    /// The gRPC server instance (kept alive).
    grpc_server: Option<grpcio::Server>,
    /// The port the HTTP /v1 API is listening on.
    http_port: Option<u16>,
    /// The HTTP listener task, aborted when the daemon is dropped so the HTTP
    /// port does not outlive it.
    http_task: tokio::task::JoinHandle<()>,
    /// The port the HCI socket server is listening on.
    hci_port: Option<u16>,
    /// The HCI listener task, aborted when the daemon is dropped so the HCI
    /// port does not outlive it.
    hci_task: Option<tokio::task::JoinHandle<()>>,
    /// The port the WebSocket server is listening on.
    ws_port: Option<u16>,
    /// The WebSocket listener task, aborted when the daemon is dropped so the
    /// WebSocket port does not outlive it.
    ws_task: Option<tokio::task::JoinHandle<()>>,
    /// Temporary compatibility Casimir RF socket server, aborted and unlinked
    /// when the daemon stops or is dropped.
    #[cfg(unix)]
    casimir_rf_server: Option<CasimirRfServer>,
    /// Platform-specific tasks, aborted when the daemon is dropped.
    platform_tasks: platform::PlatformTasks,
    /// The DeviceActor task handle.
    device_task: tokio::task::JoinHandle<()>,
    /// The BluetoothActor task handle, drained on shutdown to flush `netsim.ini` writes.
    bt_task: tokio::task::JoinHandle<()>,
    /// The CaptureActor task handle.
    capture_task: tokio::task::JoinHandle<()>,
    /// Directory for session artifacts (pcaps, stats, zip archives).
    artifact_dir: PathBuf,
    link_client: Box<dyn link_api::LinkClient>,

    slirp_client: SlirpClient,
    #[cfg(any(test, feature = "testing"))]
    wifi_client: wifi_actor::WifiClient,
    chip_clients: HashMap<ChipKind, Box<dyn ChipClient>>,
    /// Guard holding the discovery INI file lock. Declared as the last field so
    /// `netsim.ini.lock` is released only after `grpc_server`, actor clients,
    /// and task handles are dropped (Rust drops struct fields in declaration
    /// order).
    ini_guard: IniFileInitialized,
}

impl Drop for NetsimDaemon {
    fn drop(&mut self) {
        // The HTTP listener task owns its TCP listener. Aborting it here
        // releases the port, so restarting the daemon in the same process does
        // not fail with "Address already in use".
        self.http_task.abort();
        if let Some(task) = &self.hci_task {
            task.abort();
        }
        if let Some(task) = &self.ws_task {
            task.abort();
        }
        #[cfg(unix)]
        drop(self.casimir_rf_server.take());
        self.platform_tasks.abort();
        self.device_task.abort();
        self.bt_task.abort();
        self.capture_task.abort();
    }
}

impl NetsimDaemon {
    /// Returns a reference to the CaptureClient.
    pub fn capture_client(&self) -> &CaptureClient {
        &self.capture_client
    }

    /// Returns a clone of the DeviceClient.
    pub fn device_client(&self) -> DeviceClient {
        self.device_client.clone()
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn slirp_client(&self) -> &SlirpClient {
        &self.slirp_client
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn wifi_client(&self) -> &wifi_actor::WifiClient {
        &self.wifi_client
    }

    /// Creates a new `NetsimDaemon` instance or returns config for forwarding.
    ///
    /// Returns:
    /// - `Ok(StartUpMode::Owner)`: Daemon instance, lock acquired.
    /// - `Ok(StartUpMode::Client)`: Config of running daemon, lock not
    ///   acquired.
    /// - `Err(RunResult::InitializationError)`: Fatal error.
    #[allow(clippy::new_ret_no_self)]
    pub async fn new() -> Result<StartUpMode, RunResult> {
        let discovery_dir = get_discovery_directory();
        Self::new_with_dirs(discovery_dir, Args::parse()).await
    }

    /// Creates a new `NetsimDaemon` instance with custom directories.
    pub async fn new_with_dirs(
        discovery_dir: PathBuf,
        mut args: Args,
    ) -> Result<StartUpMode, RunResult> {
        args.sanitize();
        if args.version {
            #[allow(clippy::print_stdout)]
            {
                println!("Netsim version: {}", get_version());
            }
            return Err(RunResult::ExitedNormally);
        }

        logger::init("netsim", args.verbose);

        if let Some(result) = platform::run_connector_mode_if_requested(&args).await {
            return Err(result);
        }

        info!("netsim startup");

        // Log where netsim artifacts are located
        info!("Artifacts: {:?}", netsimd_temp_dir());
        info!("{}", args.format_for_log());

        platform::preflight_check(&args)?;

        Self::log_version();

        let mut attempts = 0;
        let mut stale_eviction_attempted = false;
        // Support Cuttlefish multi-instance by using instance-specific INI
        // files.
        let instance_num = get_instance(args.instance);

        loop {
            let ini_file =
                IniFile::new_for_dir(discovery_dir.clone(), instance_num).map_err(init_error)?;

            // Attempt to acquire the singleton lock for the netsim daemon.
            // The lock is managed by direct file locking on the netsim.ini
            // file.
            match ini_file.try_acquire().map_err(init_error)? {
                // This instance is the Writer (the primary daemon).
                IniFileAccess::Writer(uninitialized_guard) => {
                    return Self::initialize_primary_daemon(uninitialized_guard, args).await;
                }
                // This instance is a Reader, another daemon is already running.
                IniFileAccess::Reader(config) => {
                    if is_netsimd_alive(config.grpc_port).await {
                        info!("Lock held by another process. Reading config: {:?}", config);
                        return Ok(StartUpMode::Client(config));
                    }
                    if stale_eviction_attempted {
                        return Err(init_error(format!(
                            "Existing netsimd (pid {:?}) on port {} is unresponsive and stale lock could not be evicted",
                            config.pid, config.grpc_port
                        )));
                    }
                    warn!(
                        code = err::Code::StaleDaemonDetected as u32,
                        "Existing netsimd (pid {:?}) on port {} is unresponsive; removing stale netsim.ini and starting new daemon",
                        config.pid,
                        config.grpc_port
                    );
                    if IniFile::evict_stale_lock(&discovery_dir, instance_num, &config)
                        .map_err(init_error)?
                    {
                        stale_eviction_attempted = true;
                        continue;
                    }
                    // Nothing was evicted: another process holds
                    // `netsim.ini.init.lock` (evicting the same owner,
                    // initializing as the new owner, or briefly inspecting
                    // the discovery files) or the files changed since
                    // `try_acquire`. Re-observe after the `Initializing`
                    // back-off instead of spending the single eviction
                    // attempt on a no-op.
                    info!("Stale lock eviction skipped; re-checking discovery files");
                }
                // Another process holds `netsim.ini.init.lock` or has not
                // published `netsim.ini` yet.
                IniFileAccess::Initializing => {}
            }

            if attempts >= MAX_INIT_RETRIES {
                return Err(init_error("Timed out waiting for daemon to initialize"));
            }
            attempts += 1;
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }

    fn log_version() {
        info!(
            "Netsim Version: {}, OS: {}, Arch: {}",
            get_version(),
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    }

    pub(crate) fn redirect_daemon_logs(args: &Args, connector_instance: Option<u16>) {
        if !args.logtostderr {
            if let Err(error) =
                redirect_std_stream(&get_instance_name(args.instance, connector_instance))
            {
                error!(code = err::Code::StdStreamRedirectFailed as u32, ?error);
            }

            // Emit startup metadata after redirecting so netsim_stderr.log (or
            // the instance/connector stderr log) includes it.
            info!("netsim artifacts path: {:?}", netsimd_temp_dir());
            info!("{}", args.format_for_log());
            Self::log_version();
        }
    }

    async fn initialize_primary_daemon(
        ini_guard: IniFileUninitialized,
        args: Args,
    ) -> Result<StartUpMode, RunResult> {
        // Redirect stdout/stderr ONLY after acquiring `netsim.ini.lock` so a
        // newly spawned instance waiting on `.lock` does not truncate the
        // active/draining primary daemon's logs.
        Self::redirect_daemon_logs(&args, None);
        info!("Acquired lock (Owner)");
        info!("INI file path: {}", ini_guard.path().display());

        let artifact_dir = if cfg!(feature = "testing") {
            ini_guard.path().parent().map_or_else(netsimd_temp_dir, std::path::Path::to_path_buf)
        } else {
            netsimd_temp_dir()
        };

        // Gets rid of old artifacts (pcap and zip files)
        remove_old_artifacts_in_dir(&artifact_dir);

        // Initialize listeners (UDS, gRPC).
        let mut listener_addresses = HashMap::new();
        let mut streams = Streams::new();

        platform::init_transport_listeners(&args, &mut streams).await;

        // Setup Link Server
        let (link_runner, link_client) = link_actor::new();

        // Setup Device Server Channel
        let (device_runner, device_client) = device_actor::new();

        // Setup Slirp Actor
        let slirp_backend = if args.no_slirp_native {
            slirp_actor::SlirpBackend::CFfi
        } else if args.slirp_native {
            slirp_actor::SlirpBackend::Native
        } else {
            Default::default()
        };
        let (slirp_runner, slirp_client) = slirp_actor::new();
        let slirp_actor_state = slirp_actor::SlirpActor::new_with_backend(
            Default::default(),
            args.http_proxy.clone(),
            args.host_dns.clone(),
            slirp_backend,
        )
        .await;

        // Setup Cell Server
        let (cell_runner, cell_client) = cell_actor::new();
        let cell_actor_state =
            cell_actor::CellActor::new(device_client.clone(), slirp_client.clone());

        // Setup Capture Server
        let (capture_runner, capture_client) = capture_actor::new();

        // Coordinate IDs across all actors
        let next_chip_id = Arc::new(AtomicU32::new(0));

        let frontend_stats = Arc::new(netsim_model::FrontendStats::default());

        let shared_keys = Arc::new(ap_actor::SharedKeyStore::new());
        let (ap_runner, ap_client) = ap_actor::new();
        let ap_actor_state = ap_actor::ApActor::new(shared_keys.clone());

        let (wifi_runner, wifi_client, wifi_actor_state, eth_runner, eth_client, eth_actor_state) = {
            // Setup Wifi Actor
            let (wifi_runner, wifi_client) = wifi_actor::new();
            // Initialize wifi_tap configuration.
            // If --wifi-cvd-tap is set, it implies explicit "cvd-etap-%02d"
            // pattern for pooling. If --wifi-tap is set, it
            // overrides everything.
            let wifi_tap = args.wifi.resolved_tap();

            // TAP preflight check is now done in `new_with_dirs` before lock
            // acquisition.

            let wifi_actor_state = wifi_actor::WifiActor::new(
                Some(Arc::new(ap_client.clone())),
                Some(slirp_client.clone()),
                device_client.clone(),
                wifi_tap,
                shared_keys,
                Arc::new(wifi_actor::SystemClock),
                args.forward_host_mdns,
            );

            // Setup Ethernet Actor
            let (eth_runner, eth_client) = ethernet_actor::new();
            let eth_actor_state =
                ethernet_actor::EthernetActor::new(slirp_client.clone(), device_client.clone());

            (wifi_runner, wifi_client, wifi_actor_state, eth_runner, eth_client, eth_actor_state)
        };

        // Setup NFC Server
        let (nfc_runner, nfc_client) = nfc_actor::new();
        let mut nfc_actor_state =
            nfc_actor::NfcActor::new(device_client.clone(), nfc_client.stats.clone());
        nfc_actor_state.start_casimir();

        // Check `--grpc-uds-path` before binding (so an existing shared socket
        // is not unlinked), bind before `setup_grpc_listener`, and re-check so
        // case-insensitive filesystems and bind mounts match by inode.
        #[cfg(unix)]
        let casimir_rf_listener = if let Some(path) = args.casimir_rf_path.as_deref() {
            let reject_match = || match args.grpc_uds_path.as_deref() {
                Some(g) if paths_refer_to_same_socket(g, path) => Err(init_error(format!(
                    "Casimir RF socket path {path} must not match --grpc-uds-path"
                ))),
                _ => Ok(()),
            };
            reject_match()?;
            let listener = CasimirRfListener::try_new(PathBuf::from(path)).map_err(init_error)?;
            reject_match()?;
            Some(listener)
        } else {
            None
        };

        // gRPC port is determined after the listener starts.
        let resolved_grpc_port =
            resolve_port_with_env(args.grpc_port, "NETSIM_GRPC_PORT", |name| std::env::var(name))
                .unwrap_or(0);
        let (actual_grpc_port, grpc_server) = setup_grpc_listener(
            &mut streams,
            &mut listener_addresses,
            resolved_grpc_port,
            #[cfg(unix)]
            args.grpc_uds_path.clone(),
            !args.no_cli_ui,
            device_client.clone(),
            link_client.clone(),
            ap_client.clone(),
            cell_client.clone(),
            nfc_client.clone(),
            wifi_client.clone(),
            capture_client.clone(),
            get_version(),
            frontend_stats.clone(),
        )?;

        // HTTP server for the /v1 API
        let resolved_http_port =
            resolve_port_with_env(args.http_port, "NETSIM_HTTP_PORT", |name| std::env::var(name))
                .unwrap_or(0);
        let http_listener = bind_tcp_loopback(resolved_http_port).map_err(|e| {
            init_error(format!("Failed to bind requested HTTP port {resolved_http_port}: {e}"))
        })?;
        let actual_http_port = http_listener.local_addr().map_err(init_error)?.port();

        // HCI TCP socket server
        let instance_num = get_instance(args.instance);
        let is_explicit_hci = args.hci_port.is_some() || std::env::var("NETSIM_HCI_PORT").is_ok();
        let resolved_hci_port =
            resolve_port_with_env(args.hci_port, "NETSIM_HCI_PORT", |name| std::env::var(name))
                .unwrap_or_else(|| get_hci_port(0, instance_num - 1) as u16);
        let mut actual_hci_port = None;
        let mut hci_listener = None;
        if let Some(listener) = bind_tcp_loopback_with_ephemeral_fallback(
            resolved_hci_port,
            is_explicit_hci,
            "HCI socket server",
        )
        .map_err(|error| {
            init_error(format!(
                "Failed to bind requested HCI socket server port {resolved_hci_port}: {error}"
            ))
        })? {
            actual_hci_port = Some(listener.local_addr().map_err(init_error)?.port());
            hci_listener = Some(listener);
        }

        // WebSocket server
        let mut actual_ws_port = None;
        let mut ws_listener = None;
        let resolved_ws_port_opt =
            resolve_port_with_env(args.ws_port, "NETSIM_WS_PORT", |name| std::env::var(name));
        let websocket_port = resolved_ws_port_opt.map(|p| p + instance_num - 1);
        if let Some(ws_port) = websocket_port {
            match bind_tcp_loopback(ws_port) {
                Ok(listener) => {
                    actual_ws_port = Some(listener.local_addr().map_err(init_error)?.port());
                    ws_listener = Some(listener);
                }
                Err(e) => {
                    return Err(init_error(format!(
                        "Failed to bind requested WebSocket server port {ws_port}: {e}"
                    )));
                }
            }
        }

        // Write the current daemon's information to the INI file.
        // Clients will use this to connect.
        let mut ini_data = HashMap::from([
            ("pid".to_string(), std::process::id().to_string()),
            ("grpc.port".to_string(), actual_grpc_port.to_string()),
            ("http.port".to_string(), actual_http_port.to_string()),
        ]);
        if let Some(port) = actual_hci_port {
            ini_data.insert("hci.port".to_string(), port.to_string());
        }
        if let Some(ws_port) = actual_ws_port {
            ini_data.insert("ws.port".to_string(), ws_port.to_string());
        }
        if let Some(StreamAddress::Uds(path)) = listener_addresses.get("netsim_uds") {
            ini_data.insert("uds.path".to_string(), path.to_string_lossy().to_string());
        }

        let platform_tasks = platform::start_servers(
            &args,
            instance_num,
            &device_client,
            &mut listener_addresses,
            &mut ini_data,
        )?;

        let mut actual_tcp_port = None;
        let resolved_tcp_port_opt =
            resolve_port_with_env(args.tcp_port, "NETSIM_TCP_PORT", |name| std::env::var(name));
        let should_start_tcp = platform::should_start_tcp_listener(resolved_tcp_port_opt);

        if should_start_tcp {
            let tcp_port = resolved_tcp_port_opt.unwrap_or(0);
            if let Err(error) = streams
                .start_listener(
                    "tcp",
                    packet_stream::transport::TransportType::tcp("127.0.0.1", tcp_port),
                )
                .await
            {
                if resolved_tcp_port_opt.is_some() {
                    return Err(init_error(format!(
                        "Failed to bind requested TCP forwarder port {tcp_port}: {error}"
                    )));
                }
                error!(
                    code = err::Code::TcpForwarderBindFailed as u32,
                    %error,
                    "Failed to start TCP forwarder listener"
                );
            } else if let Some(packet_stream::StreamAddress::Tcp(socket_addr)) =
                streams.listener_address("tcp")
            {
                actual_tcp_port = Some(socket_addr.port());
            }
        }

        if let Some(port) = actual_tcp_port {
            ini_data.insert("tcp.port".to_string(), port.to_string());
        }

        // Setup Bluetooth Server
        let (bt_runner, bt_client) = bluetooth_actor::new();
        let bt_actor_state =
            bluetooth_actor::BluetoothActor::new(device_client.clone(), args.disable_address_reuse);

        // Setup Uwb Server
        let (uwb_runner, uwb_client) = uwb_actor::new();
        let uwb_actor = uwb_actor::UwbActor::new(device_client.clone());

        #[cfg(any(test, feature = "testing"))]
        let daemon_wifi_client = wifi_client.clone();
        // Prepare chip clients map for DeviceServer
        let mut chip_clients: HashMap<ChipKind, Box<dyn ChipClient>> = HashMap::new();
        chip_clients.insert(ChipKind::BLUETOOTH, Box::new(bt_client.clone()));
        chip_clients.insert(ChipKind::WIFI, Box::new(wifi_client));
        chip_clients.insert(ChipKind::ETHERNET, Box::new(eth_client.clone()));
        chip_clients.insert(ChipKind::CELLULAR_DATA, Box::new(eth_client.clone()));
        chip_clients.insert(ChipKind::UWB, Box::new(uwb_client.clone()));
        chip_clients.insert(ChipKind::CELLULAR, Box::new(cell_client.clone()));
        chip_clients.insert(ChipKind::NFC, Box::new(nfc_client.clone()));
        // Note: ApClient is NOT added to chip_clients as it is now an
        // independent specialist.

        // Setup Link Actor State
        // Create a new map for LinkActor.
        // We need to inject ChipClients into LinkActor so it can propagate link
        // changes (like RSSI updates) to the underlying radio actors
        // (e.g., BluetoothActor).
        let link_chip_clients = chip_clients.iter().map(|(&k, v)| (k, v.clone())).collect();
        let link_actor_state = link_actor::LinkActor::new(link_chip_clients);

        let (startup_timeout, idle_timeout) = if args.no_shutdown {
            (None, None)
        } else {
            (
                Some(args.startup_timeout.map_or(Duration::from_secs(15), Duration::from_millis)),
                Some(
                    args.idle_shutdown_timeout
                        .map_or(Duration::from_secs(0), Duration::from_millis),
                ),
            )
        };

        let stats_path = if cfg!(feature = "testing") {
            Some(artifact_dir.join("netsim_session_stats.json"))
        } else {
            None
        };

        let mut device_actor_state = device_actor::DeviceActor::new(
            chip_clients.clone(),
            next_chip_id.clone(),
            Some(Arc::new(capture_client.clone())),
            Box::new(link_client.clone()),
            startup_timeout,
            idle_timeout,
            strip_version_suffix(&get_version()).to_owned(),
            stats_path,
            None,
            frontend_stats.clone(),
        );

        // Spawn server tasks
        let mut join_set = JoinSet::new();
        join_set.spawn(wifi_runner.run(wifi_actor_state));
        join_set.spawn(eth_runner.run(eth_actor_state));
        join_set.spawn(ap_runner.run(ap_actor_state));
        join_set.spawn(slirp_runner.run(slirp_actor_state));
        join_set.spawn(cell_runner.run(cell_actor_state));
        join_set.spawn(link_runner.run(link_actor_state));
        join_set.spawn(uwb_runner.run(uwb_actor));
        join_set.spawn(nfc_runner.run(nfc_actor_state));

        // Spawn BluetoothActor separately so shutdown deterministically drains netsim.ini writes
        let bt_task = tokio::spawn(bt_runner.run(bt_actor_state));

        // Spawn CaptureActor separately so shutdown can deterministically await flush
        let capture_dir =
            if cfg!(feature = "testing") { Some(artifact_dir.join("pcaps")) } else { None };
        let capture_task = tokio::spawn(
            capture_runner.run(capture_actor::CaptureActor::new(args.pcap, capture_dir)),
        );

        // Spawn DeviceActor separately
        device_actor_state.set_self_client(device_client.clone());
        let device_task = tokio::spawn(device_runner.run(device_actor_state));

        // Create Default AP
        {
            let mut ap_config = ap_actor::ApConfig::default();
            if let Some(ssid) = &args.wifi.wifi_ssid {
                ap_config.ssid = ssid.clone();
            }
            set_if_some!(
                ap_config.wpa_passphrase,
                args.wifi.wifi_password.clone().map(netsim_secret::Secret::into_exposed),
                Some
            );
            set_if_some!(ap_config.channel, args.wifi.wifi_channel);
            set_if_some!(ap_config.beacon_interval, args.wifi.wifi_beacon_interval);
            set_if_some!(ap_config.hw_mode, args.wifi.wifi_mode, Into::into);

            if let Err(error) = ap_client.create_ap(Some(0), ap_config).await {
                warn!(
                    code = err::Code::DefaultApCreateFailed as u32,
                    %error,
                    "Failed to create default AP"
                );
            }
        }

        // Create test beacons if required
        let test_beacons = match (args.test_beacons, args.no_test_beacons) {
            (true, false) => true,
            (false, true) => false,
            (false, false) => platform::default_test_beacons(),
            (true, true) => {
                return Err(init_error(
                    "unexpected flag combination: cannot set both --test-beacons and --no-test-beacons",
                ));
            }
        };

        if test_beacons {
            crate::test_beacons::create_test_beacons(&device_client).await;
        }

        // Write netsim.ini atomically ONLY after DeviceActor, Default AP, and test beacons
        // are running so external launchers cannot connect before actors are ready.
        let initialized_guard = ini_guard.write(&ini_data).map_err(init_error)?;
        info!("Wrote to INI file {}", initialized_guard.path().display());

        let daemon_chip_clients = daemon_shutdown_chip_clients(chip_clients);

        let http_task = tokio::spawn(netsim_rest_api::server::run(
            http_listener,
            device_client.clone(),
            Arc::new(link_client.clone()),
            ap_client.clone(),
            capture_client.clone(),
            get_version(),
        ));
        let hci_task = hci_listener
            .map(|listener| tokio::spawn(hci_server::run(listener, device_client.clone())));
        let ws_task = ws_listener.map(|listener| {
            tokio::spawn(websocket_server::server::run(listener, device_client.clone()))
        });
        #[cfg(unix)]
        let casimir_rf_server = casimir_rf_listener.map(|listener| listener.spawn(nfc_client));

        Ok(StartUpMode::Owner(NetsimDaemon {
            device_client,
            capture_client,
            next_chip_id,
            join_set,
            streams,
            listener_addresses,
            args,
            grpc_server: Some(grpc_server),
            http_port: Some(actual_http_port),
            http_task,
            hci_port: actual_hci_port,
            hci_task,
            ws_port: actual_ws_port,
            ws_task,
            #[cfg(unix)]
            casimir_rf_server,
            platform_tasks,
            device_task,
            bt_task,
            capture_task,
            artifact_dir,
            link_client: Box::new(link_client),
            slirp_client,
            #[cfg(any(test, feature = "testing"))]
            wifi_client: daemon_wifi_client,
            chip_clients: daemon_chip_clients,
            ini_guard: initialized_guard,
        }))
    }
    /// Gets the gRPC port, if the server is running.
    pub fn grpc_port(&self) -> Option<u16> {
        self.listener_addresses.get("netsim_grpc").and_then(|addr| match addr {
            StreamAddress::Tcp(socket_addr) | StreamAddress::Grpc(socket_addr) => {
                Some(socket_addr.port())
            }
            _ => None,
        })
    }

    /// Gets the HTTP /v1 API port, if the server is running.
    pub fn http_port(&self) -> Option<u16> {
        self.http_port
    }

    /// Gets the HCI socket server port, if the server is running.
    pub fn hci_port(&self) -> Option<u16> {
        self.hci_port
    }

    /// Gets the WebSocket server port, if the server is running.
    pub fn ws_port(&self) -> Option<u16> {
        self.ws_port
    }

    /// Gets the Rootcanal test port, if the server is running.
    pub fn test_port(&self) -> Option<u16> {
        self.listener_addresses.get("netsim_rootcanal").and_then(|addr| match addr {
            StreamAddress::Tcp(socket_addr) => Some(socket_addr.port()),
            _ => None,
        })
    }

    async fn shutdown_actors(&mut self, grpc_shutdown: Option<grpcio::ShutdownFuture>) {
        info!("Graceful shutdown requested for all actors");

        let link_fut = self.link_client.shutdown();
        let slirp_fut = async {
            if let Err(error) = self.slirp_client.shutdown().await {
                warn!(
                    code = err::Code::SlirpActorShutdownFailed as u32,
                    %error,
                    "SlirpActor shutdown error"
                );
            }
        };
        let chips_fut = futures::future::join_all(self.chip_clients.values().map(|c| c.shutdown()));

        // Execute all shutdown dispatches concurrently
        let (link_res, (), chips_res) = tokio::join!(link_fut, slirp_fut, chips_fut);

        if let Err(error) = link_res {
            warn!(
                code = err::Code::LinkActorShutdownFailed as u32,
                %error,
                "LinkActor shutdown error"
            );
        }
        for res in chips_res {
            if let Err(error) = res {
                warn!(
                    code = err::Code::ChipActorShutdownFailed as u32,
                    %error,
                    "ChipActor shutdown error"
                );
            }
        }
        // Only drain bt_task if shutdown was dispatched via chip_clients;
        // otherwise awaiting it would stall until ACTOR_TEARDOWN_TIMEOUT.
        if self.chip_clients.contains_key(&ChipKind::BLUETOOTH)
            && !self.bt_task.is_finished()
            && let Err(error) = (&mut self.bt_task).await
        {
            warn!(
                code = err::Code::BluetoothActorShutdownFailed as u32,
                %error,
                "BluetoothActor task exited with error on shutdown"
            );
        }
        // Shut down CaptureActor after packet producers have stopped, and await
        // task completion so all buffered PCAP data is flushed and file handles
        // are closed before zipping.
        if !self.capture_task.is_finished() {
            if let Err(error) = self.capture_client.shutdown().await {
                warn!(
                    code = err::Code::CaptureActorShutdownFailed as u32,
                    %error,
                    "CaptureActor shutdown error"
                );
            }
            let _ = (&mut self.capture_task).await;
        }
        if let Some(fut) = grpc_shutdown {
            let _ = fut.await;
        }
    }

    fn handle_device_actor_completion(result: Result<(), tokio::task::JoinError>) -> RunResult {
        match result {
            Ok(()) => {
                info!("DeviceActor exited. Shutting down daemon.");
                RunResult::ExitedNormally
            }
            Err(error) => {
                error!(
                    code = err::Code::DeviceActorPanicked as u32,
                    %error,
                    "DeviceActor exited abnormally"
                );
                RunResult::RuntimeError(format!("DeviceActor exited abnormally: {error}"))
            }
        }
    }

    fn handle_secondary_task_completion(
        task_name: &str,
        result: Result<(), tokio::task::JoinError>,
    ) -> RunResult {
        match result {
            Ok(()) => {
                error!(
                    code = err::Code::SecondaryServerExitedEarly as u32,
                    task = task_name,
                    "Monitored task exited unexpectedly. Shutting down."
                );
                RunResult::RuntimeError(format!("{task_name} exited unexpectedly"))
            }
            Err(error) => {
                error!(
                    code = err::Code::SecondaryServerPanicked as u32,
                    task = task_name,
                    %error,
                    "Monitored task exited abnormally"
                );
                RunResult::RuntimeError(format!("{task_name} exited abnormally: {error}"))
            }
        }
    }

    /// Runs the main event loop for the daemon, then tears it down while
    /// `self.ini_guard` keeps `netsim.ini.lock` held; the guard is released only
    /// after `self` (actors, gRPC server, C++ FFI state) has been dropped.
    pub async fn run_daemon(mut self) -> RunResult {
        info!("Netsimd started {}", if self.args.no_shutdown { "--no-shutdown" } else { "" });

        let shutdown_signal = shutdown_signal();
        pin_mut!(shutdown_signal);

        let run_result = loop {
            tokio::select! {
                // Branch 1: Handle incoming gRPC/UDS streams (New Clients)
                accept_result = self.streams.accept_any() => {
                    match accept_result {
                        Ok((listener_name, (stream, sink, chip_info, guid))) => {
                            info!("Accepted connection on {}:", listener_name);
                            // Spawning the handler ensures the main loop isn't blocked
                            let device_client = self.device_client.clone();
                            let capture_client = self.capture_client.clone();
                            let next_chip_id = self.next_chip_id.clone();
                            // Spawn connection handling to avoid blocking the main loop
                            // handle_new_connection performs async operations (like device_client.add_chip)
                            // which could delay accepting other connections if awaited directly.
                            tokio::spawn(handle_new_connection(device_client, capture_client, next_chip_id, stream, sink, chip_info, guid));
                        }
                        Err(error) => {
                            error!(
                                code = err::Code::MainListenerAcceptFailed as u32,
                                %error,
                                "Error accepting connection. Stopping new connections."
                            );
                        }
                    }
                }

                // Branch 2: Wait for DeviceActor to complete (primary shutdown signal)
                device_result = &mut self.device_task => {
                    break Self::handle_device_actor_completion(device_result);
                }

                // Branch 3: Wait for a monitored secondary task to complete (abnormal shutdown)
                join_result = self.join_set.join_next() => {
                    break if let Some(result) = join_result {
                        Self::handle_secondary_task_completion("Secondary server task", result)
                    } else {
                        error!(
                            code = err::Code::SecondaryServerTaskSetEmpty as u32,
                            "Secondary server task set is unexpectedly empty"
                        );
                        RunResult::RuntimeError(
                            "Secondary server task set is unexpectedly empty".to_string(),
                        )
                    };
                }
                bt_result = &mut self.bt_task => {
                    break Self::handle_secondary_task_completion("BluetoothActor", bt_result);
                }
                capture_result = &mut self.capture_task => {
                    break Self::handle_secondary_task_completion("CaptureActor", capture_result);
                }
                http_result = &mut self.http_task => {
                    break Self::handle_secondary_task_completion("HTTP server", http_result);
                }

                // Branch 4: Graceful shutdown
                () = &mut shutdown_signal => {
                    info!("Shutting down gracefully...");
                    break RunResult::ExitedNormally;
                }
            }
        };
        // Hard watchdog armed with a disarm channel: if actor teardown,
        // zipping, or a C++ FFI destructor (`Drop` of `NetsimDaemon`) hangs
        // past `TEARDOWN_WATCHDOG_TIMEOUT` while `netsim.ini.lock` is still
        // held, force-exit so the OS releases `.lock`. Dropping `watchdog_tx`
        // at the end of `run_daemon` disconnects the channel so the blocking
        // task exits immediately on normal shutdown.
        let (watchdog_tx, watchdog_rx) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            if matches!(
                watchdog_rx.recv_timeout(TEARDOWN_WATCHDOG_TIMEOUT),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                error!(
                    code = err::Code::TeardownWatchdogFired as u32,
                    "Teardown watchdog fired after {TEARDOWN_WATCHDOG_TIMEOUT:?}; exiting without releasing resources gracefully"
                );
                std::process::exit(2);
            }
        });

        self.ini_guard.unlink_discovery_file_once();
        #[cfg(unix)]
        drop(self.casimir_rf_server.take());
        let grpc_shutdown = self.grpc_server.as_mut().map(grpcio::Server::shutdown);
        let deadline = tokio::time::Instant::now() + ACTOR_TEARDOWN_TIMEOUT;
        // Shut down DeviceActor sequentially before secondary actors so it can
        // query active chip stats during on_shutdown() without racing against
        // chip actor termination.
        let device_teardown = async {
            if !self.device_task.is_finished() {
                let _ = self.device_client.shutdown().await;
                let _ = (&mut self.device_task).await;
            }
        };
        // Cancel active gRPC calls after DeviceActor flushes
        // netsim_session_stats.json; later teardown codes and disconnects
        // remain in logs and RAM but are not persisted in session stats.
        let cancel_calls = || {
            if let Some(server) = self.grpc_server.as_mut() {
                server.cancel_all_calls();
            }
        };
        let device_timed_out =
            cancel_calls_after(deadline, device_teardown, cancel_calls).await.is_err();
        let timed_out = device_timed_out
            || tokio::time::timeout_at(deadline, async {
                self.shutdown_actors(grpc_shutdown).await;
                self.join_set.shutdown().await;
            })
            .await
            .is_err();
        if timed_out {
            warn!(
                code = err::Code::ActorTeardownTimeout as u32,
                "Actor teardown exceeded {ACTOR_TEARDOWN_TIMEOUT:?} timeout; continuing shutdown"
            );
        }
        info!("NetsimDaemon main loop exited.");
        // Zip session artifacts under `ARTIFACT_ZIP_TIMEOUT` while `.lock` is
        // still held so a successor cannot call `remove_old_artifacts_in_dir()`
        // mid-zip.
        let artifact_dir = self.artifact_dir.clone();
        let _ =
            run_zip_with_timeout(ARTIFACT_ZIP_TIMEOUT, move || zip_artifacts_in_dir(&artifact_dir))
                .await;
        // Drop `self` (C++ FFI / gRPC destructors and lastly `ini_guard` to
        // release `netsim.ini.lock`) while the teardown watchdog is still
        // armed, then disarm it.
        drop(self);
        drop(watchdog_tx);
        run_result
    }
}

/// Removes `ChipKind::CELLULAR_DATA` from `chip_clients` before storing it on
/// `NetsimDaemon` for `shutdown_actors`, because it shares `EthernetActor`
/// with `ChipKind::ETHERNET` and two concurrent shutdown requests race.
fn daemon_shutdown_chip_clients(
    mut chip_clients: HashMap<ChipKind, Box<dyn ChipClient>>,
) -> HashMap<ChipKind, Box<dyn ChipClient>> {
    chip_clients.remove(&ChipKind::CELLULAR_DATA);
    chip_clients
}

/// Listens for process shutdown signals to enable graceful termination.
///
/// - On Unix: listens for `SIGINT` (Ctrl+C) and `SIGTERM`.
/// - On Windows: listens for Ctrl+C and `CTRL_CLOSE_EVENT`.
///
/// If it fails to listen for a signal, that error is logged and ignored.
async fn shutdown_signal() {
    let ctrl_c = signal::ctrl_c().fuse();
    pin_mut!(ctrl_c);

    let mut terminate = {
        #[cfg(unix)]
        {
            match signal::unix::signal(signal::unix::SignalKind::terminate()) {
                Ok(sig) => Some(sig),
                Err(error) => {
                    warn!(
                        code = err::Code::SigtermListenFailed as u32,
                        %error,
                        "Failed to listen for terminate signal"
                    );
                    None
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            match signal::windows::ctrl_close() {
                Ok(sig) => Some(sig),
                Err(error) => {
                    warn!(
                        code = err::Code::CtrlCloseListenFailed as u32,
                        %error,
                        "Failed to listen for ctrl_close signal"
                    );
                    None
                }
            }
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        {
            None
        }
    };
    let terminate_fut = async {
        if let Some(ref mut sig) = terminate {
            sig.recv().await;
        } else {
            // Signal failed to init or unsupported platform
            futures::future::pending::<Option<()>>().await;
        }
    };
    pin_mut!(terminate_fut);

    loop {
        tokio::select! {
            res = &mut ctrl_c => {
                if let Err(error) = res {
                    warn!(
                        code = err::Code::CtrlCListenFailed as u32,
                        %error,
                        "Failed to listen for ctrl+c signal"
                    );
                } else {
                    info!("Ctrl+C received");
                    break;
                }
            }
            () = &mut terminate_fut => {
                info!("Termination signal received");
                break;
            }
        }
    }
}

pub fn run() -> RunResult {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            return RunResult::InitializationError(format!("Failed to start Tokio runtime: {err}"));
        }
    };
    let result = runtime.block_on(run_async());
    // Detach any wedged worker or timed-out `spawn_blocking` task immediately
    // once `run_async()` returns (`Runtime::drop` would block indefinitely, and
    // waiting after `ini_guard` is dropped would keep `.lock`-less cleanup alive).
    runtime.shutdown_background();
    result
}

async fn run_async() -> RunResult {
    match NetsimDaemon::new().await {
        Ok(StartUpMode::Owner(daemon)) => daemon.run_daemon().await,
        Ok(StartUpMode::Client(config)) => {
            // If we are just a client, we shouldn't necessarily fail, but if
            // the user expected to start a NEW daemon, they might
            // be confused. For now, valid behavior is to print info
            // and exit normally (acting as a client/discovery).
            info!("Another netsimd is running. Will use its config: {:?}", config);
            info!("Target gRPC port: {}", config.grpc_port);
            RunResult::ExitedNormally
        }
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    #[test]
    fn test_get_env_port_impl() {
        let (table, _guard) = crate::isolated_error_stats();
        let mock_env = |name: &str| match name {
            "VALID" => Ok("1234".to_string()),
            "WHITESPACE" => Ok("  5678  ".to_string()),
            "INVALID" => Ok("not_a_port".to_string()),
            "EMPTY" => Ok(String::new()),
            "OVERFLOW" => Ok("999999".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };

        assert_eq!(get_env_port_impl("VALID", mock_env), Some(1234));
        assert_eq!(get_env_port_impl("WHITESPACE", mock_env), Some(5678));
        assert_eq!(get_env_port_impl("INVALID", mock_env), None);
        assert_eq!(get_env_port_impl("EMPTY", mock_env), None);
        assert_eq!(get_env_port_impl("OVERFLOW", mock_env), None);
        assert_eq!(get_env_port_impl("NOT_PRESENT", mock_env), None);
        assert_eq!(table.snapshot(), vec![(err::Code::InvalidEnvPort as u32, 3)]);
    }

    #[test]
    fn test_resolve_port_with_env() {
        let mock_env = |name: &str| match name {
            "NETSIM_PORT" => Ok("1234".to_string()),
            "INVALID_PORT" => Ok("invalid".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };

        // Case 1: CLI arg is Some, should ignore environment variable
        assert_eq!(resolve_port_with_env(Some(5678), "NETSIM_PORT", mock_env), Some(5678));
        assert_eq!(resolve_port_with_env(Some(5678), "NOT_PRESENT", mock_env), Some(5678));

        // Case 2: CLI arg is None, environment variable is present and valid
        assert_eq!(resolve_port_with_env(None, "NETSIM_PORT", mock_env), Some(1234));

        // Case 3: CLI arg is None, environment variable is invalid/malformed
        assert_eq!(resolve_port_with_env(None, "INVALID_PORT", mock_env), None);

        // Case 4: CLI arg is None, environment variable is not present
        assert_eq!(resolve_port_with_env(None, "NOT_PRESENT", mock_env), None);
    }

    #[tokio::test]
    async fn test_handle_new_connection_missing_chip() {
        let (table, _guard) = crate::isolated_error_stats();
        let (_runner, device_client) = device_actor::new();
        let (_capture_runner, capture_client) = capture_actor::new();
        let stream: PacketStream = Box::pin(futures::stream::empty());
        let sink: PacketSink =
            Box::pin(futures::sink::drain().sink_map_err(|never| match never {}));
        let chip_info = ChipInfo { name: "test-device".to_string(), chip: None, device_info: None };
        handle_new_connection(
            device_client,
            capture_client,
            Arc::new(AtomicU32::new(1)),
            stream,
            sink,
            chip_info,
            "guid-1".to_string(),
        )
        .await;
        assert_eq!(table.snapshot(), vec![(err::Code::ChipInfoMissingChip as u32, 1)]);
    }

    #[tokio::test]
    async fn test_handle_new_connection_unsupported_kind() {
        let (table, _guard) = crate::isolated_error_stats();
        let (_runner, device_client) = device_actor::new();
        let (_capture_runner, capture_client) = capture_actor::new();
        let stream: PacketStream = Box::pin(futures::stream::empty());
        let sink: PacketSink =
            Box::pin(futures::sink::drain().sink_map_err(|never| match never {}));
        let chip_info = ChipInfo {
            name: "test-device".to_string(),
            chip: Some(packet_stream::Chip::new(ChipKind::UNSPECIFIED, "unsupported")),
            device_info: None,
        };
        handle_new_connection(
            device_client,
            capture_client,
            Arc::new(AtomicU32::new(1)),
            stream,
            sink,
            chip_info,
            "guid-2".to_string(),
        )
        .await;
        assert_eq!(table.snapshot(), vec![(err::Code::UnsupportedChipKind as u32, 1)]);
    }

    #[tokio::test]
    async fn test_handle_new_connection_add_chip_error() {
        let (table, _guard) = crate::isolated_error_stats();
        let (runner, device_client) = device_actor::new();
        let (_capture_runner, capture_client) = capture_actor::new();
        // Dropping runner ensures device_client.add_chip fails with Send error
        drop(runner);
        let stream: PacketStream = Box::pin(futures::stream::empty());
        let sink: PacketSink =
            Box::pin(futures::sink::drain().sink_map_err(|never| match never {}));
        let chip_info = ChipInfo::new("Pixel 9", ChipKind::BLUETOOTH);
        handle_new_connection(
            device_client,
            capture_client,
            Arc::new(AtomicU32::new(1)),
            stream,
            sink,
            chip_info,
            "guid-3".to_string(),
        )
        .await;
        assert_eq!(table.snapshot(), vec![(err::Code::StreamRegisterFailed as u32, 1)]);
    }

    #[tokio::test]
    async fn test_handle_new_connection_add_chip_shutdown_records_no_code() {
        let (table, _guard) = crate::isolated_error_stats();
        let (runner, device_client) = device_actor::new();
        let (_capture_runner, capture_client) = capture_actor::new();
        drop(runner);
        // Mark the client as shutting down, matching normal daemon exit.
        let _ = device_client.shutdown().await;
        let stream: PacketStream = Box::pin(futures::stream::empty());
        let sink: PacketSink =
            Box::pin(futures::sink::drain().sink_map_err(|never| match never {}));
        handle_new_connection(
            device_client,
            capture_client,
            Arc::new(AtomicU32::new(1)),
            stream,
            sink,
            ChipInfo::new("Pixel 9", ChipKind::BLUETOOTH),
            "guid-4".to_string(),
        )
        .await;
        assert!(table.snapshot().is_empty(), "unexpected codes: {:?}", table.snapshot());
    }

    #[tokio::test]
    async fn test_build_chip_variant_covers_all_chip_kinds() {
        let mut bt = packet_stream::Chip::new(ChipKind::BLUETOOTH, "bt");
        assert!(matches!(
            build_chip_variant(&mut bt, "Pixel 9", None, None).await,
            Some(netsim_model::ChipVariant::Bluetooth(_))
        ));

        let mut uwb = packet_stream::Chip::new(ChipKind::UWB, "uwb");
        assert!(matches!(
            build_chip_variant(&mut uwb, "Pixel 9", None, None).await,
            Some(netsim_model::ChipVariant::Uwb(_))
        ));

        let mut wifi = packet_stream::Chip::new(ChipKind::WIFI, "wifi");
        assert!(matches!(
            build_chip_variant(&mut wifi, "Pixel 9", None, None).await,
            Some(netsim_model::ChipVariant::Wifi(_))
        ));

        let mut cell = packet_stream::Chip::new(ChipKind::CELLULAR, "cell");
        assert!(matches!(
            build_chip_variant(&mut cell, "Pixel 9", None, None).await,
            Some(netsim_model::ChipVariant::Cell(_))
        ));

        let mut nfc = packet_stream::Chip::new(ChipKind::NFC, "nfc");
        assert!(matches!(
            build_chip_variant(&mut nfc, "Pixel 9", None, None).await,
            Some(netsim_model::ChipVariant::Nfc(_))
        ));

        let mut cell_data = packet_stream::Chip::new(ChipKind::CELLULAR_DATA, "cell-data");
        assert!(matches!(
            build_chip_variant(&mut cell_data, "Pixel 9", None, None).await,
            Some(netsim_model::ChipVariant::CellularData(_))
        ));

        let mut ethernet = packet_stream::Chip::new(ChipKind::ETHERNET, "eth");
        assert!(matches!(
            build_chip_variant(&mut ethernet, "Pixel 9", None, None).await,
            Some(netsim_model::ChipVariant::Ethernet(_))
        ));

        let mut unspecified = packet_stream::Chip::new(ChipKind::UNSPECIFIED, "bad");
        assert!(build_chip_variant(&mut unspecified, "Pixel 9", None, None).await.is_none());
    }

    #[tokio::test]
    async fn test_build_chip_variant_bluetooth_legacy_chip_id_requires_valid_mac() {
        for (chip_id, explicit_address, expected_address) in [
            ("02:00:00:00:00:01", "", "02:00:00:00:00:01"),
            ("not-a-mac-address", "", ""),
            ("02:00:00:00:00:01", "AA:BB:CC:DD:EE:01", "AA:BB:CC:DD:EE:01"),
        ] {
            let mut chip = packet_stream::Chip::new(ChipKind::BLUETOOTH, "bt");
            chip.id = chip_id.to_string();
            chip.address = explicit_address.to_string();
            let Some(netsim_model::ChipVariant::Bluetooth(bt)) =
                build_chip_variant(&mut chip, "Pixel 9", None, None).await
            else {
                panic!("expected Bluetooth variant");
            };
            assert_eq!(bt.address, expected_address, "chip_id={chip_id:?}");
        }
    }

    #[tokio::test]
    async fn test_is_netsimd_alive_rejects_unresponsive_port() {
        assert!(!is_netsimd_alive(0).await);

        // A closed port in the current network namespace (e.g. a port belonging
        // to another container's isolated network namespace sharing /tmp) must
        // be rejected by the 100 ms TCP reachability probe without waiting for
        // the 2 x 400 ms gRPC channel deadlines.
        let reserved = common::util::net::ReservedClosedPort::try_new_dual_stack().unwrap();
        let closed_port = reserved.port();
        let closed_probe_start = std::time::Instant::now();
        assert!(!is_netsimd_alive(closed_port).await);
        assert!(closed_probe_start.elapsed() < Duration::from_millis(400));
        drop(reserved);

        // A listener that never completes the HTTP/2 handshake models a
        // wedged netsimd that still holds its port open.
        let listener = std::net::TcpListener::bind("localhost:0").unwrap();
        let dead_port = listener.local_addr().unwrap().port();

        let probe_start = std::time::Instant::now();
        assert!(!is_netsimd_alive(dead_port).await);
        // Two 400ms attempts must stay well below the Initializing retry budget.
        assert!(probe_start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn test_run_zip_with_timeout_bounds_a_stalled_zip() {
        let (table, _guard) = crate::isolated_error_stats();
        assert!(run_zip_with_timeout(Duration::from_secs(1), || Ok::<(), io::Error>(())).await);
        // A zip error is logged but still counts as finished.
        assert!(
            run_zip_with_timeout(Duration::from_secs(1), || Err(io::Error::other("zip failed")))
                .await
        );
        // A panicking blocking task resolves `JoinError` to `false` without aborting teardown.
        assert!(
            !run_zip_with_timeout(Duration::from_secs(1), || -> Result<(), io::Error> {
                panic!("zip panicked");
            })
            .await
        );

        // A zip task that never returns must not block teardown.
        let (unblock_zip_tx, unblock_zip_rx) = std::sync::mpsc::channel::<()>();
        let start = std::time::Instant::now();
        let finished_in_time = run_zip_with_timeout(Duration::from_millis(100), move || {
            let _ = unblock_zip_rx.recv();
            Ok::<(), io::Error>(())
        })
        .await;
        assert!(!finished_in_time);
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(unblock_zip_tx);
        assert_eq!(
            table.snapshot(),
            vec![
                (err::Code::ArtifactZipFailed as u32, 1),
                (err::Code::ArtifactZipTimeout as u32, 1),
                (err::Code::ArtifactZipTaskPanicked as u32, 1),
            ]
        );
    }

    #[test]
    fn test_cellular_chip_variant_reads_cellular_properties() {
        let mut chip = packet_stream::Chip::new(ChipKind::CELLULAR, "modem");
        chip.cellular_properties = Some(packet_stream::CellularProperties {
            sim_type: Some(2),
            sim_profile: Some("  <p/>  ".to_string()),
            phone_number: Some("  15551234567  ".to_string()),
        });
        let device_info = packet_stream::DeviceInfo {
            timezone: Some("  UTC  ".to_string()),
            ..Default::default()
        };
        let netsim_model::ChipVariant::Cell(cell) = cellular_chip_variant(
            &chip,
            Some(&device_info),
            netsim_model::Quirks::default(),
            Vec::new(),
        ) else {
            panic!("expected Cell variant");
        };
        assert_eq!(cell.sim_type, Some(2));
        assert_eq!(cell.sim_profile.as_deref(), Some("<p/>"));
        assert_eq!(cell.phone_number.as_deref(), Some("15551234567"));
        assert_eq!(cell.timezone_override.as_deref(), Some("UTC"));
    }

    #[derive(Clone, Copy, Debug)]
    enum MonitoredTaskFailure {
        DevicePanics,
        DeviceCancelled,
        JoinSetPanics,
        JoinSetExitsEarly,
        JoinSetEmpty,
        BtPanics,
        BtExitsEarly,
        CapturePanics,
        CaptureExitsEarly,
        HttpPanics,
        HttpExitsEarly,
    }

    struct TestDaemon {
        daemon: NetsimDaemon,
        device_client: DeviceClient,
        // Dropped last so `ini_guard` releases the lock before removal.
        _temp_dir: tempfile::TempDir,
    }

    fn make_test_daemon() -> TestDaemon {
        let temp_dir = tempfile::tempdir().unwrap();
        let ini_file = IniFile::new_for_dir(temp_dir.path().to_path_buf(), 1).unwrap();
        let IniFileAccess::Writer(uninit) = ini_file.try_acquire().unwrap() else {
            panic!("expected IniFileAccess::Writer");
        };
        let ini_guard = uninit.write(&HashMap::new()).unwrap();

        let (link_runner, link_client) = link_actor::new();
        drop(link_runner);
        let (slirp_runner, slirp_client) = slirp_actor::new();
        drop(slirp_runner);
        let (_wifi_runner, wifi_client) = wifi_actor::new();

        let next_chip_id = Arc::new(AtomicU32::new(0));
        let (device_runner, device_client) = device_actor::new();
        let device_actor = device_actor::DeviceActor::new(
            HashMap::new(),
            next_chip_id.clone(),
            None,
            Box::new(link_client.clone()),
            None,
            None,
            String::new(),
            Some(temp_dir.path().join("netsim_session_stats.json")),
            None,
            Arc::new(netsim_model::FrontendStats::default()),
        );
        let device_task = tokio::spawn(device_runner.run(device_actor));

        let (capture_runner, capture_client) = capture_actor::new();
        let capture_task =
            tokio::spawn(capture_runner.run(capture_actor::CaptureActor::new(false, None)));

        let mut join_set = JoinSet::new();
        join_set.spawn(std::future::pending());

        #[cfg(feature = "cuttlefish")]
        let platform_tasks = platform::PlatformTasks::default();
        #[cfg(not(feature = "cuttlefish"))]
        let platform_tasks = platform::PlatformTasks;

        let daemon = NetsimDaemon {
            join_set,
            streams: Streams::new(),
            device_client: device_client.clone(),
            capture_client,
            next_chip_id,
            listener_addresses: HashMap::new(),
            args: Args::default(),
            grpc_server: None,
            http_port: None,
            http_task: tokio::spawn(std::future::pending()),
            hci_port: None,
            hci_task: None,
            ws_port: None,
            ws_task: None,
            #[cfg(unix)]
            casimir_rf_server: None,
            platform_tasks,
            device_task,
            bt_task: tokio::spawn(std::future::pending()),
            capture_task,
            artifact_dir: temp_dir.path().to_path_buf(),
            link_client: Box::new(link_client),
            slirp_client,
            wifi_client,
            chip_clients: HashMap::new(),
            ini_guard,
        };
        TestDaemon { daemon, device_client, _temp_dir: temp_dir }
    }

    fn apply_monitored_task_failure(daemon: &mut NetsimDaemon, failure: MonitoredTaskFailure) {
        match failure {
            MonitoredTaskFailure::DevicePanics => {
                std::mem::replace(&mut daemon.device_task, tokio::spawn(async { panic!("boom") }))
                    .abort();
            }
            MonitoredTaskFailure::DeviceCancelled => {
                let handle = tokio::spawn(std::future::pending());
                handle.abort();
                std::mem::replace(&mut daemon.device_task, handle).abort();
            }
            MonitoredTaskFailure::JoinSetPanics => {
                daemon.join_set.spawn(async { panic!("boom") });
            }
            MonitoredTaskFailure::JoinSetExitsEarly => {
                daemon.join_set.spawn(async {});
            }
            MonitoredTaskFailure::JoinSetEmpty => {
                daemon.join_set = JoinSet::new();
            }
            MonitoredTaskFailure::BtPanics => {
                std::mem::replace(&mut daemon.bt_task, tokio::spawn(async { panic!("boom") }))
                    .abort();
            }
            MonitoredTaskFailure::BtExitsEarly => {
                std::mem::replace(&mut daemon.bt_task, tokio::spawn(async {})).abort();
            }
            MonitoredTaskFailure::CapturePanics => {
                std::mem::replace(&mut daemon.capture_task, tokio::spawn(async { panic!("boom") }))
                    .abort();
            }
            MonitoredTaskFailure::CaptureExitsEarly => {
                std::mem::replace(&mut daemon.capture_task, tokio::spawn(async {})).abort();
            }
            MonitoredTaskFailure::HttpPanics => {
                std::mem::replace(&mut daemon.http_task, tokio::spawn(async { panic!("boom") }))
                    .abort();
            }
            MonitoredTaskFailure::HttpExitsEarly => {
                std::mem::replace(&mut daemon.http_task, tokio::spawn(async {})).abort();
            }
        }
    }

    #[tokio::test]
    async fn test_run_daemon_exits_normally_on_device_actor_shutdown() {
        let harness = make_test_daemon();
        harness.device_client.shutdown().await.unwrap();
        assert_eq!(harness.daemon.run_daemon().await, RunResult::ExitedNormally);
    }

    #[tokio::test]
    async fn test_run_daemon_returns_error_on_abnormal_monitored_task_exit() {
        use MonitoredTaskFailure::*;
        use err::Code::*;
        for (failure, expected_task, expected_code) in [
            (DevicePanics, "DeviceActor", DeviceActorPanicked),
            (DeviceCancelled, "DeviceActor", DeviceActorPanicked),
            (JoinSetPanics, "Secondary server task", SecondaryServerPanicked),
            (JoinSetExitsEarly, "Secondary server task", SecondaryServerExitedEarly),
            (JoinSetEmpty, "Secondary server task", SecondaryServerTaskSetEmpty),
            (BtPanics, "BluetoothActor", SecondaryServerPanicked),
            (BtExitsEarly, "BluetoothActor", SecondaryServerExitedEarly),
            (CapturePanics, "CaptureActor", SecondaryServerPanicked),
            (CaptureExitsEarly, "CaptureActor", SecondaryServerExitedEarly),
            (HttpPanics, "HTTP server", SecondaryServerPanicked),
            (HttpExitsEarly, "HTTP server", SecondaryServerExitedEarly),
        ] {
            let (table, _guard) = crate::isolated_error_stats();
            let mut harness = make_test_daemon();
            let ini_path = harness.daemon.ini_guard.path().clone();
            apply_monitored_task_failure(&mut harness.daemon, failure);
            let result = harness.daemon.run_daemon().await;
            let RunResult::RuntimeError(message) = result else {
                panic!("case {failure:?}: expected RuntimeError, got {result:?}");
            };
            assert!(
                message.contains(expected_task),
                "case {failure:?}: expected {expected_task:?} in {message:?}"
            );
            assert!(!ini_path.exists(), "case {failure:?}: expected teardown to unlink netsim.ini");
            assert!(
                table.snapshot().contains(&(expected_code as u32, 1)),
                "case {failure:?}: expected ({expected_code:?}, 1) in {:?}",
                table.snapshot()
            );
        }
    }

    #[test]
    fn test_packet_or_log_records_code_only_once_for_unexpected_errors() {
        use packet_stream::PacketStreamError::Io;
        let packet = Bytes::from_static(b"pkt");
        let cases = [
            (false, Ok(packet.clone()), Some(packet), false, vec![]),
            (false, Err(Io(io::ErrorKind::ConnectionReset.into())), None, false, vec![]),
            (
                false,
                Err(Io(io::Error::other("stream broken"))),
                None,
                true,
                vec![(err::Code::GuestPacketStreamFailed as u32, 1)],
            ),
            (true, Err(Io(io::Error::other("still broken"))), None, true, vec![]),
        ];
        for (mut logged_error, item, expected, expected_logged, codes) in cases {
            let (table, _guard) = crate::isolated_error_stats();
            assert_eq!(packet_or_log(item, &mut logged_error), expected);
            assert_eq!(logged_error, expected_logged);
            assert_eq!(table.snapshot(), codes);
        }
    }

    #[tokio::test]
    async fn test_run_loopback_records_code_only_for_unexpected_sink_errors() {
        let cases = [
            (io::ErrorKind::ConnectionReset, vec![]),
            (io::ErrorKind::Other, vec![(err::Code::LoopbackStreamFailed as u32, 1)]),
        ];
        for (kind, codes) in cases {
            let (table, _guard) = crate::isolated_error_stats();
            let stream: PacketStream =
                Box::pin(futures::stream::once(async { Ok(Bytes::from_static(b"pkt")) }));
            let sink: PacketSink =
                Box::pin(futures::sink::unfold((), move |(), _: Bytes| async move {
                    Err(packet_stream::PacketStreamError::Io(kind.into()))
                }));
            run_loopback(stream, sink, "loopback-test-dev").await;
            assert_eq!(table.snapshot(), codes, "{kind:?}");
        }
    }

    #[tokio::test]
    async fn test_cancel_calls_after_waits_for_device_teardown() {
        let events = std::cell::RefCell::new(Vec::new());
        let result = cancel_calls_after(
            tokio::time::Instant::now() + Duration::from_secs(60),
            async { events.borrow_mut().push("device teardown") },
            || events.borrow_mut().push("cancel calls"),
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(events.into_inner(), ["device teardown", "cancel calls"]);
    }

    #[tokio::test]
    async fn test_cancel_calls_after_cancels_when_device_teardown_times_out() {
        let mut cancelled = false;
        let result = cancel_calls_after(
            tokio::time::Instant::now() + Duration::from_millis(10),
            std::future::pending(),
            || cancelled = true,
        )
        .await;
        assert!(result.is_err());
        assert!(cancelled);
    }

    #[tokio::test]
    async fn test_shutdown_actors_records_code_per_failed_actor() {
        let mut harness = make_test_daemon();
        harness.daemon.device_task.abort();
        let (wifi_tx, _) = mpsc::channel(1);
        harness.daemon.chip_clients.insert(
            ChipKind::WIFI,
            Box::new(netsim_model::RadioChipClient::new(wifi_tx)) as Box<dyn ChipClient>,
        );
        let (bt_tx, mut bt_rx) = mpsc::channel(1);
        harness.daemon.chip_clients.insert(
            ChipKind::BLUETOOTH,
            Box::new(netsim_model::RadioChipClient::new(bt_tx)) as Box<dyn ChipClient>,
        );
        // Blocks on shutdown dispatch so `!bt_task.is_finished()` stays true
        // until `bt_task.await` polls it, then panics.
        std::mem::replace(
            &mut harness.daemon.bt_task,
            tokio::spawn(async move {
                let _ = bt_rx.recv().await;
                tokio::task::yield_now().await;
                panic!("bt actor failed during shutdown");
            }),
        )
        .abort();
        let (capture_tx, mut capture_rx) = mpsc::channel(1);
        harness.daemon.capture_client =
            CaptureClient::new(device_actor::ResourceClient::new(capture_tx));
        std::mem::replace(
            &mut harness.daemon.capture_task,
            tokio::spawn(async move {
                let _ = capture_rx.recv().await;
            }),
        )
        .abort();
        let (table, _guard) = crate::isolated_error_stats();
        harness.daemon.shutdown_actors(None).await;
        assert_eq!(
            table.snapshot(),
            vec![
                (err::Code::SlirpActorShutdownFailed as u32, 1),
                (err::Code::LinkActorShutdownFailed as u32, 1),
                (err::Code::ChipActorShutdownFailed as u32, 1),
                (err::Code::CaptureActorShutdownFailed as u32, 1),
                (err::Code::BluetoothActorShutdownFailed as u32, 1),
            ]
        );
    }

    #[tokio::test]
    async fn test_daemon_shutdown_chip_clients_shuts_down_ethernet_actor_once() {
        let mut harness = make_test_daemon();
        harness.daemon.device_task.abort();
        let (eth_runner, eth_client) = ethernet_actor::new();
        let eth_task = tokio::spawn(eth_runner.run(ethernet_actor::EthernetActor::new(
            harness.daemon.slirp_client.clone(),
            harness.device_client.clone(),
        )));
        let mut chip_clients: HashMap<ChipKind, Box<dyn ChipClient>> = HashMap::new();
        chip_clients.insert(ChipKind::ETHERNET, Box::new(eth_client.clone()));
        chip_clients.insert(ChipKind::CELLULAR_DATA, Box::new(eth_client));
        let shutdown_clients = daemon_shutdown_chip_clients(chip_clients);
        assert!(shutdown_clients.contains_key(&ChipKind::ETHERNET));
        assert!(!shutdown_clients.contains_key(&ChipKind::CELLULAR_DATA));
        harness.daemon.chip_clients = shutdown_clients;
        let (table, _guard) = crate::isolated_error_stats();
        harness.daemon.shutdown_actors(None).await;
        eth_task.await.unwrap();
        let codes = table.snapshot();
        assert!(
            !codes.iter().any(|(c, _)| *c == err::Code::ChipActorShutdownFailed as u32),
            "unexpected ChipActorShutdownFailed in {codes:?}"
        );
    }
}
