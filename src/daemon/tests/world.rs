#![allow(clippy::field_reassign_with_default)]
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
    io::Write as _,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use bytes::Bytes;
use daemon::{NetsimDaemon, StartUpMode};
use futures::{SinkExt, StreamExt};
use grpcio::ChannelBuilder;
use netsim_proto::{
    access_point::{
        AccessPoint, CreateAccessPointRequest, DeleteAccessPointRequest, DisconnectRequest,
        ExecuteAccessPointRequest, GetAccessPointRequest, UpdateAccessPointRequest,
    },
    access_point_grpc::AccessPointServiceClient,
    common::ChipKind,
    frontend::{CreateDeviceRequest, DeleteChipRequest, DeleteDeviceRequest},
    frontend_grpc::FrontendServiceClient,
    hci_packet::hcipacket::PacketType,
    model::{ChipCreate, DeviceCreate},
    nfc_service_grpc::NfcServiceClient,
    packet_streamer::PacketRequest,
    packet_streamer_grpc::PacketStreamerClient,
    protobuf::{EnumOrUnknown, MessageField},
    startup::{Chip as StartupChip, ChipInfo, DeviceInfo},
};
use netsim_rest_api::NetsimRestClient;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};
use websocket_server::ManualWebSocketClient;

// Share a single gRPC Environment across all server instances within the same
// process (namely during parallel test execution) to prevent Abseil lock
// contention.
static SHARED_ENV: OnceLock<Arc<grpcio::Environment>> = OnceLock::new();

const KEEPALIVE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const KEEPALIVE_HEADER_CAP: usize = 1024;
const DEVICE_POLL_TIMEOUT: Duration = Duration::from_secs(5);
const DEVICE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const SUBPROCESS_TEST_ENV: &str = "NETSIM_DAEMON_TEST_SUBPROCESS";
const SUBPROCESS_DISCOVERY_DIR_ENV: &str = "NETSIM_DAEMON_TEST_DISCOVERY_DIR";
const SUBPROCESS_FD_STARTUP_STR_ENV: &str = "NETSIM_DAEMON_TEST_FD_STARTUP_STR";
const SUBPROCESS_GUEST_FDS_ENV: &str = "NETSIM_DAEMON_TEST_GUEST_FDS";
const SUBPROCESS_USER: &str = "netsimtest";
const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(target_os = "linux")]
const SOAK_SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(60);
const SUBPROCESS_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CHILD_TEST_PASS_MARKER: &str = "1 passed; 0 failed";
const REDACTED_WIFI_PASSWORD_FIELD: &str = r#"wifi_password: "<redacted>""#;
const ARTIFACTS_PATH_LOG_MARKER: &str = "netsim artifacts path:";
const VERSION_LOG_MARKER: &str = "Netsim Version: ";
const SCRUBBED_ENV_VARS: &[&str] = &[
    "RUST_LOG",
    "NETSIM_INSTANCE",
    "NETSIM_ARGS",
    "NETSIM_GRPC_PORT",
    "NETSIM_HTTP_PORT",
    "NETSIM_HCI_PORT",
    "NETSIM_WS_PORT",
    "NETSIM_TCP_PORT",
    "NETSIM_TEST_DATA_DIR",
    SUBPROCESS_FD_STARTUP_STR_ENV,
    SUBPROCESS_GUEST_FDS_ENV,
    "http_proxy",
    "XML_OUTPUT_FILE",
    "GUNIT_OUTPUT",
    "TESTBRIDGE_TEST_ONLY",
    "TEST_SHARD_INDEX",
    "TEST_TOTAL_SHARDS",
    "TEST_SHARD_STATUS_FILE",
];

/// Output and temporary directories captured from an isolated child test run.
pub struct IsolatedChildOutput {
    stdout: String,
    stderr: String,
    android_tmp: tempfile::TempDir,
    discovery_dir: tempfile::TempDir,
}

impl IsolatedChildOutput {
    fn netsimd_temp_dir(&self) -> PathBuf {
        expected_netsimd_temp_dir(self.android_tmp.path())
    }

    fn discovery_dir(&self) -> &Path {
        self.discovery_dir.path()
    }

    /// Then the isolated child's captured stdout contains `expected`.
    pub fn then_stdout_contains(&self, expected: &str) {
        assert!(
            self.stdout.contains(expected),
            "Expected {expected:?} in child stdout, got:\n{}",
            self.stdout
        );
    }

    /// Then the isolated child left its discovery directory empty.
    pub fn then_discovery_dir_is_empty(&self) {
        let has_entries = std::fs::read_dir(self.discovery_dir())
            .expect("Failed to read discovery_dir")
            .next()
            .is_some();
        assert!(
            !has_entries,
            "Expected discovery_dir {} to remain empty",
            self.discovery_dir().display()
        );
    }

    /// Then the isolated child wrote no `.ini` file in its discovery directory
    /// (unlike `then_discovery_dir_is_empty`, `.lock` and `.init.lock` files
    /// remain on disk after `IniFileUninitialized::drop`).
    pub fn then_discovery_dir_has_no_ini_file(&self) {
        assert_no_ini_files(self.discovery_dir());
    }

    /// Then the isolated child's captured stderr contains a `"netsim I "` log line with `info_msg`.
    fn then_stderr_logs_info(&self, info_msg: &str) {
        assert_has_log_line(&self.stderr, "netsim I ", info_msg, "child stderr");
    }

    /// Then the isolated child's captured stderr logs `info_msg` at INFO level while
    /// suppressing `debug_msg` and emitting no `"netsim D "` lines.
    pub fn then_stderr_logs_info_and_suppresses_debug(&self, info_msg: &str, debug_msg: &str) {
        self.then_stderr_logs_info(info_msg);
        assert!(
            !self.stderr.contains(debug_msg),
            "Did not expect {debug_msg:?} on child stderr, got:\n{}",
            self.stderr
        );
        assert!(
            !self.stderr.lines().any(|line| line.starts_with("netsim D ")),
            "Did not expect stderr line starting with \"netsim D \", got:\n{}",
            self.stderr
        );
    }

    /// Then the isolated child's captured stderr logs `info_msg` at INFO level
    /// and `debug_msg` at DEBUG level.
    pub fn then_stderr_logs_info_and_debug(&self, info_msg: &str, debug_msg: &str) {
        self.then_stderr_logs_info(info_msg);
        assert_has_log_line(&self.stderr, "netsim D ", debug_msg, "child stderr");
    }

    /// Then `netsimd_temp_dir()` was created at the expected path.
    fn then_netsimd_temp_dir_exists(&self) {
        let netsimd_temp = self.netsimd_temp_dir();
        assert!(
            netsimd_temp.is_dir(),
            "Expected netsimd temp dir {} to exist",
            netsimd_temp.display()
        );
    }

    /// Then no netsim stdout/stderr log files exist under `netsimd_temp_dir`.
    pub fn then_no_log_files_created(&self) {
        let netsimd_temp = self.netsimd_temp_dir();
        let logs = collect_netsim_log_contents(&netsimd_temp);
        assert!(
            logs.is_empty(),
            "Expected no netsim log files in {}, found:\n{}",
            netsimd_temp.display(),
            format_log_diagnostics(&logs)
        );
    }

    /// Then `netsimd_temp_dir()` exists without log files, piped stdout passed,
    /// and child stderr logs startup and one full version line with `secret` redacted.
    pub fn then_logtostderr_writes_redacted_stderr_without_log_files(&self, secret: &str) {
        self.then_netsimd_temp_dir_exists();
        self.then_no_log_files_created();
        self.then_stdout_contains(CHILD_TEST_PASS_MARKER);
        self.then_stderr_logs_info("netsim startup");
        assert_single_version_log(&self.stderr, "child stderr");
        assert_redacts_secret(&self.stderr, secret, "child stderr");
    }

    /// Then default `netsim_stdout.log` and `netsim_stderr.log` were not created.
    pub fn then_no_default_log_files_created(&self) {
        let netsimd_temp = self.netsimd_temp_dir();
        assert!(
            !netsimd_temp.join("netsim_stdout.log").exists(),
            "Did not expect netsim_stdout.log in {}",
            netsimd_temp.display()
        );
        assert!(
            !netsimd_temp.join("netsim_stderr.log").exists(),
            "Did not expect netsim_stderr.log in {}",
            netsimd_temp.display()
        );
    }

    /// Then `stdout_filename` captures the pass marker while piped stdout does not,
    /// and `stderr_filename` logs the artifacts path, one full version line, and
    /// redacted `secret` while piped stderr keeps one pre-redirection version line
    /// and leaks neither the artifacts path nor `secret`.
    pub fn then_redirected_logs_written(
        &self,
        stdout_filename: &str,
        stderr_filename: &str,
        secret: &str,
    ) {
        let netsimd_temp = self.netsimd_temp_dir();
        let stdout_log_path = netsimd_temp.join(stdout_filename);
        let stderr_log_path = netsimd_temp.join(stderr_filename);

        assert!(
            stdout_log_path.exists(),
            "Expected {stdout_filename} in {}",
            netsimd_temp.display()
        );
        assert!(
            stderr_log_path.exists(),
            "Expected {stderr_filename} in {}",
            netsimd_temp.display()
        );

        let stdout_log = std::fs::read_to_string(&stdout_log_path).unwrap_or_else(|err| {
            panic!("Failed to read {}: {err:?}", stdout_log_path.display());
        });
        assert!(
            stdout_log.contains(CHILD_TEST_PASS_MARKER),
            "Expected {CHILD_TEST_PASS_MARKER:?} in {}: {stdout_log}",
            stdout_log_path.display()
        );
        assert!(
            !self.stdout.contains(CHILD_TEST_PASS_MARKER),
            "Expected stdout to redirect to {} instead of child stdout pipe, got:\n{}",
            stdout_log_path.display(),
            self.stdout
        );

        let stderr_log = std::fs::read_to_string(&stderr_log_path).unwrap_or_else(|err| {
            panic!("Failed to read {}: {err:?}", stderr_log_path.display());
        });
        let stderr_log_source = stderr_log_path.display().to_string();
        assert_has_log_line(
            &stderr_log,
            "netsim I ",
            ARTIFACTS_PATH_LOG_MARKER,
            &stderr_log_source,
        );
        assert_single_version_log(&stderr_log, &stderr_log_source);
        assert_redacts_secret(&stderr_log, secret, &stderr_log_source);
        assert_single_version_log(&self.stderr, "child stderr");
        assert!(
            !self.stderr.contains(ARTIFACTS_PATH_LOG_MARKER),
            "Expected stderr to redirect to {stderr_log_source} instead of child stderr pipe, got:\n{}",
            self.stderr
        );
        assert!(
            !self.stderr.contains(secret),
            "Expected pre-redirection piped stderr not to leak {secret:?}, got:\n{}",
            self.stderr
        );
    }
}

fn expected_netsimd_temp_dir(android_tmp: &Path) -> PathBuf {
    #[cfg(not(target_os = "windows"))]
    {
        android_tmp.join(format!("android-{SUBPROCESS_USER}")).join("netsimd")
    }
    #[cfg(target_os = "windows")]
    {
        android_tmp.join("netsimd")
    }
}

fn read_pipe(mut pipe: impl std::io::Read) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = pipe.read_to_end(&mut buf);
    buf
}

fn collect_netsim_log_contents(netsimd_temp: &Path) -> Vec<(String, String)> {
    let entries = match std::fs::read_dir(netsimd_temp) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => panic!("Failed to read netsimd temp dir {}: {err:?}", netsimd_temp.display()),
    };
    let mut logs: Vec<(String, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let file_name = path.file_name()?.to_str()?;
            if file_name.starts_with("netsim_")
                && (file_name.ends_with("stdout.log") || file_name.ends_with("stderr.log"))
            {
                let content = match std::fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(err) => format!("<failed to read {}: {err:?}>", path.display()),
                };
                Some((file_name.to_string(), content))
            } else {
                None
            }
        })
        .collect();
    logs.sort_by(|(left_name, _), (right_name, _)| left_name.cmp(right_name));
    logs
}

fn format_log_diagnostics(logs: &[(String, String)]) -> String {
    if logs.is_empty() {
        return "<none>".to_string();
    }
    logs.iter()
        .map(|(name, content)| format!("--- {name} ---\n{content}"))
        .collect::<Vec<_>>()
        .join("\n")
}

struct ChildKillGuard(Option<Child>);

impl ChildKillGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn child_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("Child process missing")
    }

    fn kill_and_wait(&mut self) -> Option<std::io::Result<ExitStatus>> {
        self.0.take().map(|mut child| {
            let _ = child.kill();
            child.wait()
        })
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        let _ = self.kill_and_wait();
    }
}

fn collect_child_failure_diagnostics(
    stdout_reader: std::thread::JoinHandle<Vec<u8>>,
    stderr_reader: std::thread::JoinHandle<Vec<u8>>,
    netsimd_temp: &Path,
) -> (String, String, String) {
    let stdout = String::from_utf8_lossy(&stdout_reader.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_reader.join().unwrap_or_default()).into_owned();
    let logs = collect_netsim_log_contents(netsimd_temp);
    (stdout, stderr, format_log_diagnostics(&logs))
}

fn assert_has_log_line(log_text: &str, level_prefix: &str, expected_message: &str, source: &str) {
    assert!(
        log_text
            .lines()
            .any(|line| line.starts_with(level_prefix) && line.contains(expected_message)),
        "Expected {source} line starting with {level_prefix:?} containing {expected_message:?}, got:\n{log_text}",
    );
}

fn assert_single_version_log(log_text: &str, source: &str) {
    let expected = format!(
        "{VERSION_LOG_MARKER}{}, OS: {}, Arch: {}",
        daemon::get_version(),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    let version_lines: Vec<&str> = log_text
        .lines()
        .filter(|line| line.starts_with("netsim I ") && line.contains(VERSION_LOG_MARKER))
        .collect();
    let [version_line] = version_lines.as_slice() else {
        panic!(
            "Expected exactly one {VERSION_LOG_MARKER:?} INFO line in {source}, got {}:\n{log_text}",
            version_lines.len(),
        );
    };
    assert!(
        version_line.ends_with(&expected),
        "Expected {source} version line to end with {expected:?}, got {version_line:?}",
    );
}

fn assert_redacts_secret(log_text: &str, secret: &str, source: &str) {
    assert_has_log_line(log_text, "netsim I ", REDACTED_WIFI_PASSWORD_FIELD, source);
    assert!(
        !log_text.contains(secret),
        "Found unredacted secret {secret:?} in {source}, got:\n{log_text}",
    );
}

fn assert_no_ini_files(dir: &Path) {
    let ini_files: Vec<String> = std::fs::read_dir(dir)
        .expect("Failed to read discovery_dir")
        .flatten()
        .filter_map(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|ext| ext == "ini")
                .then(|| entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    assert!(
        ini_files.is_empty(),
        "Expected no .ini files in {}, found {ini_files:?}",
        dir.display()
    );
}

fn assert_tcp_forwarder_init_error(
    result: Result<StartUpMode, daemon::RunResult>,
    expected_port: u16,
) {
    let Err(daemon::RunResult::InitializationError(msg)) = result else {
        panic!(
            "Expected Err(RunResult::InitializationError) for TCP forwarder port {expected_port}, got {result:?}"
        );
    };
    let expected_port_str = expected_port.to_string();
    assert!(
        msg.contains("TCP forwarder") && msg.contains(&expected_port_str),
        "Expected TCP forwarder init error mentioning port {expected_port}, got: {msg}"
    );
}

pub type IsolatedPacketStream = (
    grpcio::ClientDuplexSender<PacketRequest>,
    grpcio::ClientDuplexReceiver<netsim_proto::packet_streamer::PacketResponse>,
);

/// The BDD World for Daemon tests.
pub struct World {
    pub daemon: Option<NetsimDaemon>,
    pub daemon_task: Option<tokio::task::JoinHandle<()>>,
    pub frontend_client: FrontendServiceClient,
    pub access_point_client: AccessPointServiceClient,
    pub nfc_client: NfcServiceClient,
    pub packet_client: PacketStreamerClient,
    pub capture_client: capture_actor::CaptureClient,
    pub slirp_client: slirp_actor::SlirpClient,
    pub wifi_client: wifi_actor::WifiClient,
    pub packet_sender:
        Option<grpcio::ClientDuplexSender<netsim_proto::packet_streamer::PacketRequest>>,
    pub packet_receiver:
        Option<grpcio::ClientDuplexReceiver<netsim_proto::packet_streamer::PacketResponse>>,

    pub grpc_port: u16,
    pub http_port: u16,
    env: Arc<grpcio::Environment>,
    packet_streams: Vec<IsolatedPacketStream>,
    ws_port: Option<u16>,
    ws_client: Option<ManualWebSocketClient>,
    keepalive_streams: Vec<tokio::net::TcpStream>,
    #[cfg(all(unix, feature = "cuttlefish"))]
    nfc_guests: Vec<cuttlefish_nfc::CuttlefishNfcGuest>,
    temp_dir: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(task) = self.daemon_task.take() {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

impl World {
    /// Given a running Netsim Daemon
    pub async fn new() -> Self {
        let mut args = daemon::Args::default();
        args.logtostderr = true; // Disable log redirection
        args.no_shutdown = true; // Prevent tests from dying when deleting devices
        Self::new_with_args(args).await
    }

    /// Starts a Netsim Daemon configured with an active WebSocket listener on port 0.
    pub async fn new_with_websocket() -> Self {
        let mut args = daemon::Args::default();
        args.logtostderr = true;
        args.no_shutdown = true;
        args.ws_port = Some(0);
        Self::new_with_args(args).await
    }

    /// Parses real CLI flags with `--no-http-proxy` prepended and `sanitize()` applied,
    /// preserving the parsed `logtostderr` value.
    fn parse_cli_args_preserving_stdio(cli_flags: &[&str]) -> daemon::Args {
        let full_args: Vec<&str> = std::iter::once("netsimd")
            .chain(std::iter::once("--no-http-proxy"))
            .chain(cli_flags.iter().copied())
            .collect();
        let mut args = <daemon::Args as clap::Parser>::try_parse_from(full_args)
            .expect("Failed to parse CLI flags");
        args.sanitize();
        args
    }

    /// Constructs a `World` from parsed CLI flags with `logtostderr = true` so in-process
    /// BDD scenarios do not redirect process-wide stdout/stderr file descriptors.
    pub async fn new_with_cli_args(cli_flags: &[&str]) -> Self {
        let mut args = Self::parse_cli_args_preserving_stdio(cli_flags);
        args.logtostderr = true;
        Self::new_with_args(args).await
    }

    pub async fn new_with_args(args: daemon::Args) -> Self {
        let temp_dir = std::env::temp_dir().join(format!("netsim_test_{}", rand::random::<u32>()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");
        Self::new_with_args_in_dir(temp_dir, args).await
    }

    fn init_test_logging() {
        static LOG_INIT: std::sync::Once = std::sync::Once::new();
        LOG_INIT.call_once(common::util::netsim_logger::init_for_test);
    }

    /// Given a running Netsim Daemon started in an existing discovery
    /// directory, which lets scenarios pre-seed `netsim.ini` and its locks.
    pub async fn new_with_args_in_dir(temp_dir: PathBuf, args: daemon::Args) -> Self {
        Self::init_test_logging();

        let startup_mode =
            NetsimDaemon::new_with_dirs(temp_dir.clone(), Self::with_test_ports(args))
                .await
                .expect("Failed to create daemon");

        let StartUpMode::Owner(daemon) = startup_mode else {
            panic!("Expected to start as Owner");
        };

        let grpc_port = daemon.grpc_port().expect("NetsimDaemon has no gRPC port");
        let http_port = daemon.http_port().expect("NetsimDaemon has no HTTP port");
        let ws_port = daemon.ws_port();

        // Allow some time for bindings
        tokio::time::sleep(Duration::from_millis(100)).await;

        let capture_client = daemon.capture_client().clone();
        let slirp_client = daemon.slirp_client().clone();
        let wifi_client = daemon.wifi_client().clone();

        let env = SHARED_ENV.get_or_init(|| Arc::new(grpcio::Environment::new(1))).clone();
        let ch = ChannelBuilder::new(Arc::clone(&env)).connect(&format!("localhost:{grpc_port}"));
        let frontend_client = FrontendServiceClient::new(ch.clone());
        let access_point_client = AccessPointServiceClient::new(ch.clone());
        let nfc_client = NfcServiceClient::new(ch.clone());
        let packet_client = PacketStreamerClient::new(ch.clone());

        World {
            daemon: Some(daemon),
            daemon_task: None,
            frontend_client,
            access_point_client,
            nfc_client,
            packet_client,
            capture_client,
            slirp_client,
            wifi_client,
            packet_sender: None,
            packet_receiver: None,
            grpc_port,
            http_port,
            env,
            packet_streams: Vec::new(),
            ws_port,
            ws_client: None,
            keepalive_streams: Vec::new(),
            #[cfg(all(unix, feature = "cuttlefish"))]
            nfc_guests: Vec::new(),
            temp_dir,
        }
    }

    pub fn get_temp_dir(&self) -> &std::path::Path {
        &self.temp_dir
    }

    /// Lets the OS assign random available ports unless a scenario set them or
    /// tests instance-specific default port resolution.
    fn with_test_ports(mut args: daemon::Args) -> daemon::Args {
        if args.instance.is_none() && args.hci_port.is_none() {
            args.hci_port = Some(0);
        }
        #[cfg(feature = "cuttlefish")]
        if args.instance.is_none() && args.test_port.is_none() {
            args.test_port = Some(0);
        }
        args
    }

    /// Assigns OS-assigned ephemeral ports to any unset listener flags so isolated
    /// child owner probes never collide on default ports even with `--instance`.
    fn with_isolated_owner_ports(mut args: daemon::Args) -> daemon::Args {
        args.grpc_port.get_or_insert(0);
        args.http_port.get_or_insert(0);
        args.hci_port.get_or_insert(0);
        #[cfg(feature = "cuttlefish")]
        {
            args.test_port.get_or_insert(0);
        }
        args
    }

    fn read_ini_map(dir: &Path, instance: u16) -> HashMap<String, String> {
        let ini_path = dir.join(common::util::ini_file::get_ini_filename(instance));
        let content = std::fs::read_to_string(&ini_path).expect("Failed to read netsim ini");
        common::util::ini_file::parse_ini(
            &content,
            &common::util::ini_file::IniParserOptions::default(),
        )
        .expect("Failed to parse netsim ini")
    }

    /// Given an occupied IPv4 loopback TCP port held open for the lifetime of the returned guard.
    pub fn given_occupied_loopback_port() -> (std::net::TcpListener, u16) {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .expect("Failed to bind occupied loopback TCP port");
        let port = listener.local_addr().expect("Failed to read occupied loopback port").port();
        (listener, port)
    }

    /// When netsimd starts in a fresh discovery directory with explicit `hci_port`,
    /// `ws_port`, and `tcp_port`.
    pub async fn when_daemon_starts_with_tcp_port(
        hci_port: u16,
        ws_port: u16,
        tcp_port: u16,
    ) -> (tempfile::TempDir, Result<StartUpMode, daemon::RunResult>) {
        Self::init_test_logging();
        let discovery_dir = tempfile::tempdir().expect("Failed to create temp discovery_dir");
        let args = Self::with_isolated_owner_ports(daemon::Args {
            logtostderr: true,
            no_shutdown: true,
            hci_port: Some(hci_port),
            ws_port: Some(ws_port),
            tcp_port: Some(tcp_port),
            ..Default::default()
        });
        let result = NetsimDaemon::new_with_dirs(discovery_dir.path().to_path_buf(), args).await;
        (discovery_dir, result)
    }

    /// Then startup failed with `InitializationError` mentioning `expected_port` and left no `.ini` file.
    pub fn then_startup_failed_with_init_error_without_ini(
        dir: &Path,
        result: Result<StartUpMode, daemon::RunResult>,
        expected_port: u16,
    ) {
        assert_tcp_forwarder_init_error(result, expected_port);
        assert_no_ini_files(dir);
    }

    /// Asserts netsimd fails initialization with `detail` and `casimir_rf_path`, leaving no `.ini`.
    #[cfg(unix)]
    pub async fn then_casimir_rf_start_fails(
        casimir_rf_path: &Path,
        grpc_uds_path: Option<&Path>,
        detail: &str,
    ) {
        Self::init_test_logging();
        let dir = tempfile::tempdir().expect("Failed to create temp discovery_dir");
        let args = Self::with_isolated_owner_ports(daemon::Args {
            logtostderr: true,
            no_shutdown: true,
            casimir_rf_path: Some(casimir_rf_path.to_string_lossy().into_owned()),
            grpc_uds_path: grpc_uds_path.map(|p| p.to_string_lossy().into_owned()),
            ..Default::default()
        });
        let res = NetsimDaemon::new_with_dirs(dir.path().to_path_buf(), args).await;
        let Err(daemon::RunResult::InitializationError(msg)) = res else {
            panic!("Expected InitializationError for {}, got {res:?}", casimir_rf_path.display());
        };
        let path = casimir_rf_path.to_string_lossy();
        assert!(msg.contains(detail) && msg.contains(path.as_ref()), "Unexpected error: {msg}");
        assert_no_ini_files(dir.path());
    }

    /// Then every loopback TCP port in `ports` can be rebound immediately.
    pub fn then_loopback_ports_are_rebindable(ports: &[u16]) {
        for &port in ports {
            std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap_or_else(|err| {
                panic!("Expected loopback port {port} to be released after startup failure: {err}")
            });
        }
    }

    /// Then `netsim_{instance}.ini` records non-zero ephemeral `hci.port` (and
    /// `test.port` under `cuttlefish`) distinct from the occupied default ports
    /// and matching the running daemon's bound ports.
    pub fn then_ini_records_ephemeral_hci_and_test_ports(
        &self,
        instance: u16,
        occupied_hci_port: u16,
        #[cfg(feature = "cuttlefish")] occupied_test_port: u16,
    ) {
        let daemon = self.daemon.as_ref().expect("Daemon not available");
        let ini_map = Self::read_ini_map(&self.temp_dir, instance);

        let recorded_hci_port: u16 = ini_map
            .get("hci.port")
            .expect("hci.port must be recorded in netsim.ini")
            .parse()
            .expect("hci.port must be u16");
        assert_ne!(recorded_hci_port, 0);
        assert_ne!(recorded_hci_port, occupied_hci_port);
        assert_eq!(daemon.hci_port(), Some(recorded_hci_port));

        #[cfg(feature = "cuttlefish")]
        {
            let recorded_test_port: u16 = ini_map
                .get("test.port")
                .expect("test.port must be recorded in netsim.ini")
                .parse()
                .expect("test.port must be u16");
            assert_ne!(recorded_test_port, 0);
            assert_ne!(recorded_test_port, occupied_test_port);
            assert_eq!(daemon.test_port(), Some(recorded_test_port));
        }

        #[cfg(not(feature = "cuttlefish"))]
        {
            assert!(!ini_map.contains_key("test.port"));
            assert_eq!(daemon.test_port(), None);
        }
    }

    /// When another netsimd starts in this World's discovery directory
    pub async fn when_start_daemon_in_same_dir(&mut self, args: daemon::Args) -> StartUpMode {
        NetsimDaemon::new_with_dirs(self.temp_dir.clone(), Self::with_test_ports(args))
            .await
            .expect("Failed to start another daemon")
    }

    /// Then netsim.ini advertises `grpc_port` and netsim.ini.lock is still held
    pub fn then_discovery_file_advertises_port(&self, grpc_port: u16) {
        let ini_file = daemon::IniFile::new_for_dir(self.temp_dir.clone(), 1).unwrap();
        match ini_file.try_acquire() {
            Ok(daemon::IniFileAccess::Reader(config)) => assert_eq!(config.grpc_port, grpc_port),
            other => panic!("Expected Reader({grpc_port}), got {other:?}"),
        }
    }

    /// Then netsim.ini is gone and netsim.ini.lock can be acquired again
    pub fn then_discovery_files_released(&self) {
        assert!(!self.temp_dir.join("netsim.ini").exists(), "netsim.ini was not removed");
        let ini_file = daemon::IniFile::new_for_dir(self.temp_dir.clone(), 1).unwrap();
        assert!(
            matches!(ini_file.try_acquire(), Ok(daemon::IniFileAccess::Writer(_))),
            "netsim.ini.lock was not released"
        );
    }

    /// When I request the version
    pub async fn when_get_version(&mut self) -> String {
        let resp = self
            .frontend_client
            .get_version_async(&netsim_proto::empty::Empty::new())
            .expect("GetVersion failed")
            .await
            .expect("RPC failed");
        resp.version
    }

    fn assert_rpc_unimplemented<T: std::fmt::Debug>(rpc_name: &str, result: grpcio::Result<T>) {
        match result {
            Err(grpcio::Error::RpcFailure(status)) => {
                assert_eq!(
                    status.code(),
                    grpcio::RpcStatusCode::UNIMPLEMENTED,
                    "{rpc_name} returned unexpected gRPC status: {status:?}"
                );
            }
            other => panic!("Expected {rpc_name} to fail with UNIMPLEMENTED, got {other:?}"),
        }
    }

    /// Then default CLI flags leave `no_cli_ui` false while `--no-cli-ui` and `--no_cli_ui` enable it.
    pub fn then_no_cli_ui_cli_aliases_parse() {
        assert!(!Self::parse_cli_args_preserving_stdio(&[]).no_cli_ui);
        assert!(Self::parse_cli_args_preserving_stdio(&["--no-cli-ui"]).no_cli_ui);
        assert!(Self::parse_cli_args_preserving_stdio(&["--no_cli_ui"]).no_cli_ui);
    }

    /// Then FrontendService RPCs fail with UNIMPLEMENTED when `--no-cli-ui` is set.
    pub async fn then_frontend_cli_ui_is_unimplemented(&mut self) {
        let get_version_res = self
            .frontend_client
            .get_version_async(&netsim_proto::empty::Empty::new())
            .expect("GetVersion call failed")
            .await;
        Self::assert_rpc_unimplemented("FrontendService/GetVersion", get_version_res);

        let list_device_res = self
            .frontend_client
            .list_device_async(&netsim_proto::empty::Empty::new())
            .expect("ListDevice call failed")
            .await;
        Self::assert_rpc_unimplemented("FrontendService/ListDevice", list_device_res);
    }

    fn is_isolated_child_for(test_name: &str) -> bool {
        std::env::var_os(SUBPROCESS_TEST_ENV).is_some_and(|target| target == test_name)
    }

    /// Spawns `<rel_module>::<test_name>` in an isolated child process with clean
    /// `ANDROID_TMP` and discovery directories and captures stdout, stderr, and temp handles.
    fn run_isolated_child_test(
        module_path: &str,
        test_name: &str,
        extra_env: &[(&str, &str)],
    ) -> IsolatedChildOutput {
        Self::run_isolated_child_test_with_cmd(
            module_path,
            test_name,
            extra_env,
            SUBPROCESS_TIMEOUT,
            |_| {},
        )
    }

    fn run_isolated_child_test_with_cmd(
        module_path: &str,
        test_name: &str,
        extra_env: &[(&str, &str)],
        child_timeout: Duration,
        configure_cmd: impl FnOnce(&mut Command),
    ) -> IsolatedChildOutput {
        let android_tmp = tempfile::tempdir().expect("Failed to create temp ANDROID_TMP");
        let discovery_dir = tempfile::tempdir().expect("Failed to create temp discovery_dir");
        let current_exe =
            std::env::current_exe().expect("Failed to resolve current test executable");
        let exact_filter = module_path
            .split_once("::")
            .map_or_else(|| test_name.to_string(), |(_, rel)| format!("{rel}::{test_name}"));

        let mut cmd = Command::new(current_exe);
        cmd.args(["--exact", exact_filter.as_str(), "--test-threads=1", "--nocapture"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("ANDROID_TMP", android_tmp.path())
            .env(SUBPROCESS_DISCOVERY_DIR_ENV, discovery_dir.path())
            .env(SUBPROCESS_TEST_ENV, test_name)
            .env("USER", SUBPROCESS_USER);
        for &var in SCRUBBED_ENV_VARS {
            cmd.env_remove(var);
        }
        for &(key, value) in extra_env {
            cmd.env(key, value);
        }
        configure_cmd(&mut cmd);

        let spawned = cmd.spawn().unwrap_or_else(|err| {
            panic!("Failed to spawn isolated child test {exact_filter}: {err:?}")
        });
        drop(cmd);
        let mut child = ChildKillGuard::new(spawned);

        // Drain stdout and stderr on dedicated reader threads while polling
        // `try_wait` so verbose child logs cannot block on a full pipe buffer.
        let stdout_pipe = child.child_mut().stdout.take().expect("Child stdout pipe missing");
        let stderr_pipe = child.child_mut().stderr.take().expect("Child stderr pipe missing");
        let stdout_reader = std::thread::spawn(move || read_pipe(stdout_pipe));
        let stderr_reader = std::thread::spawn(move || read_pipe(stderr_pipe));

        let netsimd_temp = expected_netsimd_temp_dir(android_tmp.path());
        let deadline = Instant::now() + child_timeout;
        let status = loop {
            match child.child_mut().try_wait() {
                Ok(Some(status)) => {
                    child.disarm();
                    break status;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let wait_status = child.kill_and_wait();
                        let (stdout, stderr, logs) = collect_child_failure_diagnostics(
                            stdout_reader,
                            stderr_reader,
                            &netsimd_temp,
                        );
                        panic!(
                            "Isolated child test {exact_filter} timed out after {child_timeout:?}; wait={wait_status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}\nlogs:\n{logs}"
                        );
                    }
                    std::thread::sleep(SUBPROCESS_POLL_INTERVAL);
                }
                Err(err) => {
                    let wait_status = child.kill_and_wait();
                    let (stdout, stderr, logs) = collect_child_failure_diagnostics(
                        stdout_reader,
                        stderr_reader,
                        &netsimd_temp,
                    );
                    panic!(
                        "Failed waiting for isolated child test {exact_filter}: {err:?}; wait={wait_status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}\nlogs:\n{logs}",
                    );
                }
            }
        };

        let stdout_bytes = stdout_reader.join().expect("Failed to join child stdout reader thread");
        let stderr_bytes = stderr_reader.join().expect("Failed to join child stderr reader thread");
        let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
        let logs = collect_netsim_log_contents(&netsimd_temp);

        // When log redirection is active (`!logtostderr`), `libtest --nocapture`
        // writes its summary into `netsim_[<instance>_]stdout.log` instead of the pipe.
        let stdout_passed = stdout.contains(CHILD_TEST_PASS_MARKER);
        let redirected_stdout_passed = logs.iter().any(|(name, content)| {
            name.ends_with("stdout.log") && content.contains(CHILD_TEST_PASS_MARKER)
        });

        if !status.success() || (!stdout_passed && !redirected_stdout_passed) {
            panic!(
                "Isolated child test {exact_filter} failed (status={status:?}, stdout_passed={stdout_passed}, redirected_stdout_passed={redirected_stdout_passed})\nstdout:\n{stdout}\nstderr:\n{stderr}\nlogs:\n{}",
                format_log_diagnostics(&logs),
            );
        }

        IsolatedChildOutput { stdout, stderr, android_tmp, discovery_dir }
    }

    /// Runs `NetsimDaemon::new_with_dirs` directly in an isolated child process without
    /// constructing `World` so `World::new_with_args_in_dir` (`init_for_test`) cannot
    /// pre-lock the global `tracing` subscriber before `logger::init` runs.
    fn run_child_daemon_probe<F>(args: daemon::Args, verify: F)
    where
        F: FnOnce(Result<StartUpMode, daemon::RunResult>),
    {
        let discovery_dir = PathBuf::from(
            std::env::var_os(SUBPROCESS_DISCOVERY_DIR_ENV)
                .expect("SUBPROCESS_DISCOVERY_DIR_ENV must be set in child process"),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Failed to build child Tokio runtime");

        runtime.block_on(async {
            let result = NetsimDaemon::new_with_dirs(discovery_dir, args).await;
            verify(result);
        });

        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        runtime.shutdown_background();
    }

    /// Two-phase isolated child test entry point that starts `NetsimDaemon` as
    /// `StartUpMode::Owner` with `cli_flags` and ephemeral ports, invoking `on_owner`
    /// in the child (`None`) and returning captured outputs in the parent (`Some`).
    pub fn when_run_isolated_owner(
        module_path: &str,
        test_name: &str,
        cli_flags: &[&str],
        on_owner: impl FnOnce(),
    ) -> Option<IsolatedChildOutput> {
        Self::when_run_isolated_owner_with_netsim_args(
            module_path,
            test_name,
            cli_flags,
            None,
            on_owner,
        )
    }

    /// Two-phase isolated child test entry point that starts `NetsimDaemon` as
    /// `StartUpMode::Owner` with `cli_flags`, optional `NETSIM_ARGS`, and ephemeral ports.
    pub fn when_run_isolated_owner_with_netsim_args(
        module_path: &str,
        test_name: &str,
        cli_flags: &[&str],
        netsim_args: Option<&str>,
        on_owner: impl FnOnce(),
    ) -> Option<IsolatedChildOutput> {
        if Self::is_isolated_child_for(test_name) {
            // Read NETSIM_ARGS from the child's OS environment rather than `netsim_args`
            // so the test verifies the variable reached the spawned child process.
            let parsed_args = match std::env::var("NETSIM_ARGS").ok() {
                Some(child_netsim_args) => {
                    let full_args = std::iter::once("netsimd")
                        .chain(std::iter::once("--no-http-proxy"))
                        .chain(cli_flags.iter().copied());
                    daemon::Args::parse_from_with_env(full_args, Some(child_netsim_args.as_str()))
                }
                None => Self::parse_cli_args_preserving_stdio(cli_flags),
            };
            let args = Self::with_isolated_owner_ports(parsed_args);
            Self::run_child_daemon_probe(args, |result| {
                let daemon = match result {
                    Ok(StartUpMode::Owner(daemon)) => daemon,
                    Ok(StartUpMode::Client(_)) => {
                        panic!("Expected StartUpMode::Owner, got StartUpMode::Client")
                    }
                    Err(err) => panic!("Expected StartUpMode::Owner, got Err({err:?})"),
                };
                on_owner();
                drop(daemon);
            });
            return None;
        }
        let extra_env: Vec<(&str, &str)> =
            netsim_args.into_iter().map(|args| ("NETSIM_ARGS", args)).collect();
        Some(Self::run_isolated_child_test(module_path, test_name, &extra_env))
    }

    /// Two-phase isolated child test entry point that starts `NetsimDaemon` with
    /// `cli_flags` and asserts `Err(daemon::RunResult::ExitedNormally)` in the child
    /// (`None`), returning captured outputs in the parent (`Some`).
    pub fn when_run_child_exit_probe(
        module_path: &str,
        test_name: &str,
        cli_flags: &[&str],
    ) -> Option<IsolatedChildOutput> {
        if Self::is_isolated_child_for(test_name) {
            let args = Self::parse_cli_args_preserving_stdio(cli_flags);
            Self::run_child_daemon_probe(args, |result| match result {
                Err(daemon::RunResult::ExitedNormally) => {}
                Err(err) => panic!("Expected ExitedNormally, got Err({err:?})"),
                Ok(_) => panic!("Expected Err(RunResult::ExitedNormally), got Ok(StartUpMode)"),
            });
            return None;
        }
        Some(Self::run_isolated_child_test(module_path, test_name, &[]))
    }

    /// Two-phase isolated child probe that starts `NetsimDaemon` with `NETSIM_TCP_PORT`
    /// set to `port` (an occupied IPv4 loopback port) and asserts `InitializationError`.
    pub fn when_run_child_tcp_env_bind_conflict_probe(
        module_path: &str,
        test_name: &str,
        port: u16,
    ) -> Option<IsolatedChildOutput> {
        if Self::is_isolated_child_for(test_name) {
            let expected_port: u16 = std::env::var("NETSIM_TCP_PORT")
                .expect("NETSIM_TCP_PORT must be set in child process")
                .parse()
                .expect("NETSIM_TCP_PORT must be a valid u16");
            let args = Self::with_isolated_owner_ports(daemon::Args {
                logtostderr: true,
                no_shutdown: true,
                tcp_port: None,
                ..Default::default()
            });
            Self::run_child_daemon_probe(args, |result| {
                assert_tcp_forwarder_init_error(result, expected_port);
            });
            return None;
        }
        let port_str = port.to_string();
        Some(Self::run_isolated_child_test(
            module_path,
            test_name,
            &[("NETSIM_TCP_PORT", &port_str)],
        ))
    }

    /// Then `netsim.ini` in `SUBPROCESS_DISCOVERY_DIR_ENV` records a non-zero
    /// `tcp.port` under `cuttlefish` and omits `tcp.port` on standard platforms.
    pub fn then_child_ini_records_platform_tcp_policy() {
        let discovery_dir = PathBuf::from(
            std::env::var_os(SUBPROCESS_DISCOVERY_DIR_ENV)
                .expect("SUBPROCESS_DISCOVERY_DIR_ENV must be set in child process"),
        );
        let ini_map = Self::read_ini_map(&discovery_dir, 1);
        #[cfg(feature = "cuttlefish")]
        {
            let port: u16 = ini_map
                .get("tcp.port")
                .expect("tcp.port must be recorded in netsim.ini under cuttlefish")
                .parse()
                .expect("tcp.port must be u16");
            assert!(port > 0, "Expected non-zero tcp.port in netsim.ini, got {port}");
        }
        #[cfg(not(feature = "cuttlefish"))]
        {
            assert!(
                !ini_map.contains_key("tcp.port"),
                "Did not expect tcp.port in netsim.ini without cuttlefish, got {ini_map:?}"
            );
        }
    }

    /// Runs `<module_path>::<test_name>` in an isolated child process with
    /// `SOAK_SUBPROCESS_TIMEOUT` and returns `true` in the parent after it
    /// passes, or `false` when already running in that child.
    #[cfg(target_os = "linux")]
    pub fn when_delegated_to_isolated_child(module_path: &str, test_name: &str) -> bool {
        if Self::is_isolated_child_for(test_name) {
            return false;
        }
        let _output = Self::run_isolated_child_test_with_cmd(
            module_path,
            test_name,
            &[],
            SOAK_SUBPROCESS_TIMEOUT,
            |_| {},
        );
        true
    }

    /// Waits until `SlirpActor` initializes its backend and yields once so the
    /// native slirp loop task spawns its child tasks before baseline sampling.
    /// Callers should pass a non-default `--host-dns` IP literal to skip async
    /// host DNS discovery.
    pub async fn when_wait_for_slirp_initialized(&mut self) {
        let ready = timeout(DEVICE_POLL_TIMEOUT, async {
            while !self
                .slirp_client
                .status()
                .await
                .expect("Failed to query SlirpActor status")
                .initialized
            {
                tokio::time::sleep(DEVICE_POLL_INTERVAL).await;
            }
        })
        .await;
        assert!(ready.is_ok(), "SlirpActor did not initialize within {DEVICE_POLL_TIMEOUT:?}");
        tokio::task::yield_now().await;
    }

    pub fn alive_task_count() -> usize {
        tokio::runtime::Handle::current().metrics().num_alive_tasks()
    }

    /// Returns the process-wide open file descriptor count on Linux.
    /// Callers must run in an isolated child process so sibling tests cannot skew it.
    #[cfg(target_os = "linux")]
    pub fn open_fd_count() -> usize {
        std::fs::read_dir("/proc/self/fd").expect("Failed to read /proc/self/fd").count()
    }

    async fn wait_until_at_most(
        label: &str,
        context: &str,
        baseline: usize,
        sample: fn() -> usize,
    ) {
        let mut actual = sample();
        let drained = timeout(DEVICE_POLL_TIMEOUT, async {
            while actual > baseline {
                tokio::time::sleep(DEVICE_POLL_INTERVAL).await;
                actual = sample();
            }
        })
        .await;
        assert!(
            drained.is_ok(),
            "{context}: {label} {actual} exceeded baseline {baseline} after {DEVICE_POLL_TIMEOUT:?}"
        );
    }

    /// Polls until alive Tokio tasks drain to at most `baseline` while the daemon
    /// task remains running. Polling lets per-cycle delete/reset stats writes and
    /// chip-removal notifications finish, and `<=` avoids flakes if a periodic
    /// stats autosave was in flight at baseline capture.
    pub async fn then_alive_tasks_within(&mut self, baseline: usize, context: &str) {
        Self::wait_until_at_most("alive task count", context, baseline, Self::alive_task_count)
            .await;
        tokio::task::yield_now().await;
        assert!(!self.is_daemon_finished(), "{context}: daemon task exited unexpectedly");
    }

    /// Polls until process-wide open FDs drain to at most `baseline`, allowing
    /// transient background stats writes or startup resolver FDs to close.
    #[cfg(target_os = "linux")]
    pub async fn then_open_fds_within(baseline: usize, context: &str) {
        Self::wait_until_at_most("open FD count", context, baseline, Self::open_fd_count).await;
    }

    /// When I call reset
    pub async fn when_reset_is_called(&mut self) {
        self.frontend_client
            .reset_async(&netsim_proto::empty::Empty::new())
            .expect("Reset failed")
            .await
            .expect("RPC failed");
    }

    /// When I create a device with name and chip
    pub async fn when_create_device(&mut self, name: &str, chip_name: &str) -> u32 {
        let mut create_req = CreateDeviceRequest::new();
        let mut device_create = DeviceCreate::new();
        device_create.name = name.to_string();

        let mut chip_create = ChipCreate::new();
        chip_create.name = chip_name.to_string();
        chip_create.kind = EnumOrUnknown::new(ChipKind::BLUETOOTH);
        chip_create.manufacturer = "TestMfg".to_string();
        chip_create.product_name = "TestProduct".to_string();
        chip_create.address = "11:22:33:44:55:66".to_string();
        let mut ble_beacon = netsim_proto::model::chip_create::BleBeaconCreate::new();
        ble_beacon.address = "11:22:33:44:55:66".to_string();
        chip_create.set_ble_beacon(ble_beacon);

        device_create.chips.push(chip_create);
        create_req.device = MessageField::some(device_create);

        let resp = self
            .frontend_client
            .create_device_async(&create_req)
            .expect("CreateDevice failed")
            .await
            .expect("RPC failed");
        resp.device.id
    }

    pub async fn when_delete_device(&mut self, device_id: u32) {
        let mut req = DeleteDeviceRequest::new();
        req.id = device_id;
        self.frontend_client
            .delete_device_async(&req)
            .expect("DeleteDevice failed")
            .await
            .expect("RPC failed");
    }

    /// When I list access points
    pub async fn when_list_access_points(
        &mut self,
    ) -> Vec<netsim_proto::access_point::AccessPoint> {
        let resp = self
            .access_point_client
            .list_async(&netsim_proto::access_point::ListAccessPointsRequest::new())
            .expect("ListAccessPoints failed")
            .await
            .expect("RPC failed");
        resp.access_points
    }

    /// When I list devices
    pub async fn when_list_devices(&mut self) -> Vec<netsim_proto::model::Device> {
        let resp = self
            .frontend_client
            .list_device_async(&netsim_proto::empty::Empty::new())
            .expect("ListDevice failed")
            .await
            .expect("RPC failed");
        resp.devices
    }

    /// When I delete a chip (device)
    pub async fn when_delete_chip(&mut self, chip_id: u32) {
        let mut req = DeleteChipRequest::new();
        req.id = chip_id;
        self.frontend_client
            .delete_chip_async(&req)
            .expect("DeleteChip failed")
            .await
            .expect("RPC failed");
    }

    /// When a CreateDevice gRPC request is sent, returning the raw RPC result.
    pub async fn when_try_create_device_with_chips(
        &mut self,
        name: &str,
        chips: Vec<ChipCreate>,
    ) -> grpcio::Result<u32> {
        let mut create_req = CreateDeviceRequest::new();
        let mut device_create = DeviceCreate::new();
        device_create.name = name.to_string();
        device_create.chips = chips;
        create_req.device = MessageField::some(device_create);
        Ok(self.frontend_client.create_device_async(&create_req)?.await?.device.id)
    }

    /// When I create a device with specific chips
    pub async fn when_create_device_with_chips(
        &mut self,
        name: &str,
        chips: Vec<ChipCreate>,
    ) -> u32 {
        self.when_try_create_device_with_chips(name, chips).await.expect("CreateDevice failed")
    }

    /// When I patch a device
    pub async fn when_patch_device(
        &mut self,
        patch_req: &netsim_proto::frontend::PatchDeviceRequest,
    ) {
        self.when_try_patch_device(patch_req).await.expect("RPC failed");
    }

    /// When I attempt to patch a device and capture the raw gRPC result.
    pub async fn when_try_patch_device(
        &mut self,
        patch_req: &netsim_proto::frontend::PatchDeviceRequest,
    ) -> Result<netsim_proto::empty::Empty, grpcio::Error> {
        self.frontend_client.patch_device_async(patch_req).expect("PatchDevice failed").await
    }

    /// Start the daemon in the background, handing it the discovery lock so
    /// that, as in `daemon::run`, `netsim.ini.lock` is released when
    /// `run_daemon` returns.
    pub async fn when_spawn_daemon(&mut self) {
        if self.daemon_task.is_some() {
            panic!("Daemon already spawned");
        }
        if let Some(daemon) = self.daemon.take() {
            let task = tokio::spawn(async move {
                let _ = daemon.run_daemon().await;
            });
            self.daemon_task = Some(task);
        } else {
            panic!("Daemon not initialized or already consumed");
        }
    }

    pub async fn then_daemon_shutdown(&mut self, timeout_ms: u64) {
        if let Some(task) = self.daemon_task.take() {
            let result =
                tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), task).await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => panic!("Daemon task failed: {e}"),
                Err(e) => panic!("Daemon failed to shut down within timeout: {e}"),
            }
        } else {
            panic!("No daemon spawned to shut down");
        }
    }

    /// Then the daemon and DeviceActor remain alive and serving across the entire window.
    pub async fn then_daemon_stays_running(&mut self, duration_ms: u64) {
        tokio::time::sleep(Duration::from_millis(duration_ms)).await;
        assert!(!self.is_daemon_finished(), "Daemon unexpectedly shut down within {duration_ms}ms");
        let _ = self.when_list_devices().await;
    }

    pub fn is_daemon_finished(&self) -> bool {
        if let Some(task) = &self.daemon_task {
            task.is_finished()
        } else {
            true // If no task, treat as finished (or not running)
        }
    }

    /// Helper to create a Bluetooth chip configuration
    pub fn make_bluetooth_chip(name: &str, address: &str) -> ChipCreate {
        let mut chip = ChipCreate::new();
        chip.name = name.to_string();
        chip.kind = EnumOrUnknown::new(ChipKind::BLUETOOTH);
        chip.address = address.to_string();
        chip
    }

    /// Helper to create a UWB chip configuration
    pub fn make_uwb_chip(name: &str) -> ChipCreate {
        let mut chip = ChipCreate::new();
        chip.name = name.to_string();
        chip.kind = EnumOrUnknown::new(ChipKind::UWB);
        chip
    }

    /// When I patch the radio state of a chip
    pub async fn when_patch_state(
        &mut self,
        device_id: u32,
        chip_id: Option<u32>,
        kind: ChipKind,
        state: bool,
    ) {
        let mut patch_req = netsim_proto::frontend::PatchDeviceRequest::new();
        patch_req.id = Some(device_id);

        let mut patch_fields =
            netsim_proto::frontend::patch_device_request::PatchDeviceFields::new();

        let mut chip_patch = netsim_proto::model::Chip::new();
        if let Some(id) = chip_id {
            chip_patch.id = id;
        }
        chip_patch.kind = EnumOrUnknown::new(kind);

        if kind == ChipKind::BLUETOOTH {
            let mut bt_data = netsim_proto::model::chip::Bluetooth::new();
            let mut classic = netsim_proto::model::chip::Radio::new();
            classic.state = Some(state);
            bt_data.classic = MessageField::some(classic);
            chip_patch.set_bt(bt_data);
        } else if kind == ChipKind::UWB {
            let mut radio = netsim_proto::model::chip::Radio::new();
            radio.state = Some(state);
            chip_patch.set_uwb(radio);
        }

        patch_fields.chips.push(chip_patch);
        patch_req.device = MessageField::some(patch_fields);

        self.when_patch_device(&patch_req).await;
    }

    /// Then I verify the radio state of a chip
    pub async fn then_radio_state_is(&mut self, device_id: u32, kind: ChipKind, expected: bool) {
        let devices = self.when_list_devices().await;
        let device = devices.iter().find(|d| d.id == device_id).expect("Device missing");

        // Find the chips of the given kind
        let chips: Vec<_> =
            device.chips.iter().filter(|c| c.kind == EnumOrUnknown::new(kind)).collect();

        assert!(!chips.is_empty(), "No chips of kind {kind:?} found");

        for chip in chips {
            let state = match kind {
                ChipKind::BLUETOOTH => {
                    if let Some(netsim_proto::model::chip::Chip::Bt(bt)) = &chip.chip {
                        bt.classic.as_ref().and_then(|r| r.state).unwrap_or(true)
                    } else {
                        panic!("Chip kind mismatch");
                    }
                }
                ChipKind::UWB => {
                    if let Some(netsim_proto::model::chip::Chip::Uwb(radio)) = &chip.chip {
                        radio.state.unwrap_or(true)
                    } else {
                        panic!("Chip kind mismatch");
                    }
                }
                _ => true, // Default to true for other kinds for now
            };
            assert_eq!(state, expected, "Radio state for chip {} should be {}", chip.id, expected);
        }
    }

    /// When I patch the capture state of a chip
    pub async fn when_patch_capture(&mut self, chip_id: u32, enabled: bool) {
        self.capture_client
            .update_capture(netsim_model::ChipId::from(chip_id), enabled)
            .await
            .expect("Failed to patch capture");
    }

    /// Then I verify the capture state of a chip
    pub async fn then_capture_is(&mut self, chip_id: u32, expected: bool) {
        let captures = self.capture_client.list_captures().await.expect("Failed to list captures");
        let capture = captures
            .iter()
            .find(|c| c.chip_id == netsim_model::ChipId::from(chip_id))
            .expect("Capture info missing");

        assert_eq!(
            capture.enabled, expected,
            "Capture expected for chip {chip_id} should be {expected}"
        );
    }

    /// When I create a new Access Point
    pub async fn when_create_access_point(
        &mut self,
        ssid: &str,
        channel: u32,
        hw_mode: &str,
    ) -> u32 {
        let mut ap_config = AccessPoint::new();
        ap_config.ssid = ssid.to_string();
        ap_config.channel = channel;
        ap_config.hw_mode = hw_mode.to_string();

        let mut create_req = CreateAccessPointRequest::new();
        create_req.access_point = MessageField::some(ap_config);

        let created_ap = self
            .access_point_client
            .create_async(&create_req)
            .expect("Create AP failed")
            .await
            .expect("RPC failed");
        created_ap.id
    }

    /// When I get an Access Point by ID
    pub async fn when_get_access_point(&mut self, id: u32) -> AccessPoint {
        let mut get_req = GetAccessPointRequest::new();
        get_req.id = id;
        self.access_point_client
            .get_async(&get_req)
            .expect("Get AP failed")
            .await
            .expect("RPC failed")
    }

    /// When I update an Access Point
    pub async fn when_update_access_point(
        &mut self,
        id: u32,
        ssid: Option<&str>,
        channel: Option<u32>,
    ) {
        let mut update_req = UpdateAccessPointRequest::new();
        update_req.id = id;
        if let Some(s) = ssid {
            update_req.ssid = Some(s.to_string());
        }
        if let Some(c) = channel {
            update_req.channel = Some(c);
        }
        self.access_point_client
            .update_async(&update_req)
            .expect("Update AP failed")
            .await
            .expect("RPC failed");
    }

    /// When I delete an Access Point
    pub async fn when_delete_access_point(&mut self, id: u32) {
        let mut delete_req = DeleteAccessPointRequest::new();
        delete_req.id = id;
        self.access_point_client
            .delete_async(&delete_req)
            .expect("Delete AP failed")
            .await
            .expect("RPC failed");
    }

    /// When I execute disconnect on an Access Point
    pub async fn when_execute_disconnect(&mut self, id: u32, mac_address: &str) {
        let mut disconnect_req = DisconnectRequest::new();
        disconnect_req.mac_address = mac_address.to_string();

        let mut execute_req = ExecuteAccessPointRequest::new();
        execute_req.id = id;
        execute_req.set_disconnect(disconnect_req);

        self.access_point_client
            .execute_async(&execute_req)
            .expect("Execute failed")
            .await
            .expect("RPC failed");
    }

    /// Then I verify the Access Point exists and matches the SSID
    pub async fn then_access_point_exists(&mut self, id: u32, expected_ssid: &str) {
        let ap = self.when_get_access_point(id).await;
        assert_eq!(ap.ssid, expected_ssid);
    }

    /// Then I verify the Access Point matches the expected configuration
    pub async fn then_access_point_matches(
        &mut self,
        id: u32,
        ssid: &str,
        channel: u32,
        hw_mode: &str,
    ) {
        let ap = self.when_get_access_point(id).await;
        assert_eq!(ap.ssid, ssid);
        assert_eq!(ap.channel, channel);
        assert_eq!(ap.hw_mode, hw_mode);
    }

    /// Then I verify the Access Point is not found
    pub async fn then_access_point_not_found(&mut self, id: u32) {
        let mut get_req = GetAccessPointRequest::new();
        get_req.id = id;
        let get_result = self.access_point_client.get_async(&get_req).expect("Get AP failed").await;
        assert!(get_result.is_err(), "Get should fail for deleted AP");
    }

    /// Then I verify the Access Point is in the list
    pub async fn then_access_point_in_list(&mut self, id: u32) {
        let aps = self.when_list_access_points().await;
        assert!(aps.iter().any(|ap| ap.id == id));
    }

    /// Then I verify the Access Point is NOT in the list
    pub async fn then_access_point_not_in_list(&mut self, id: u32) {
        let aps = self.when_list_access_points().await;
        assert!(!aps.iter().any(|ap| ap.id == id));
    }

    /// Then I verify the device list contains a device
    pub async fn then_device_list_contains(&mut self, device_id: u32, device_name: &str) {
        let devices = self.when_list_devices().await;
        assert!(devices.iter().any(|d| d.id == device_id && d.name == device_name));
    }

    /// Then I verify the device list does not contain a device
    pub async fn then_device_list_does_not_contain(&mut self, device_id: u32) {
        let devices = self.when_list_devices().await;
        assert!(!devices.iter().any(|d| d.id == device_id));
    }
    /// Then I verify the device position
    pub async fn then_device_position_is(
        &mut self,
        device_id: u32,
        expected_x: f32,
        expected_y: f32,
    ) {
        let devices = self.when_list_devices().await;
        let device = devices.iter().find(|d| d.id == device_id).expect("Device missing");
        let pos = device.position.as_ref().unwrap();
        assert!((pos.x - expected_x).abs() < 0.001, "Expected X {}, got {}", expected_x, pos.x);
        assert!((pos.y - expected_y).abs() < 0.001, "Expected Y {}, got {}", expected_y, pos.y);
    }

    /// Then I verify the device position by name
    pub async fn then_device_position_by_name_is(
        &mut self,
        name: &str,
        expected_x: f32,
        expected_y: f32,
    ) {
        let devices = self.when_list_devices().await;
        let device = devices.iter().find(|d| d.name == name).expect("Device missing");
        let pos = device.position.as_ref().unwrap();
        assert!((pos.x - expected_x).abs() < 0.001, "Expected X {}, got {}", expected_x, pos.x);
        assert!((pos.y - expected_y).abs() < 0.001, "Expected Y {}, got {}", expected_y, pos.y);
    }

    /// Then I verify an Access Point exists by SSID
    pub async fn then_access_point_exists_by_ssid(&mut self, ssid: &str) {
        let aps = self.when_list_access_points().await;
        assert!(aps.iter().any(|a| a.ssid == ssid), "AP with SSID {ssid} not found in list");
    }

    /// Then I verify an Access Point matches by SSID
    pub async fn then_access_point_matches_by_ssid(
        &mut self,
        ssid: &str,
        channel: u32,
        hw_mode: &str,
    ) {
        let aps = self.when_list_access_points().await;
        let ap = aps.iter().find(|a| a.ssid == ssid).expect("AP missing");
        assert_eq!(ap.channel, channel);
        assert_eq!(ap.hw_mode, hw_mode);
    }

    /// Then I verify the device list contains a device by name
    pub async fn then_device_list_contains_by_name(&mut self, name: &str) {
        let devices = self.when_list_devices().await;
        assert!(devices.iter().any(|d| d.name == name));
    }

    /// Then the device list does not contain a device matching `expected_name`.
    pub async fn then_device_list_does_not_contain_by_name(&mut self, expected_name: &str) {
        let devices = self.when_list_devices().await;
        assert!(!devices.iter().any(|d| d.name == expected_name), "Unexpected '{expected_name}'");
    }

    /// Then the gRPC result is an `RpcFailure` whose status message contains `expected`.
    pub fn then_rpc_error_contains<T: std::fmt::Debug>(result: grpcio::Result<T>, expected: &str) {
        let Err(grpcio::Error::RpcFailure(status)) = result else {
            panic!("Expected RpcFailure containing '{expected}', got {result:?}");
        };
        assert!(status.message().contains(expected), "Unexpected status: {status:?}");
    }

    /// Poll when_list_devices until expected_name is registered in DeviceActor.
    pub async fn then_eventually_device_list_contains_by_name(&mut self, expected_name: &str) {
        timeout(DEVICE_POLL_TIMEOUT, async {
            loop {
                let devices = self.when_list_devices().await;
                if devices.iter().any(|d| d.name == expected_name) {
                    return;
                }
                tokio::time::sleep(DEVICE_POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Timed out waiting for device list to contain device with name '{expected_name}'"
            )
        });
    }

    /// When I create a test device with detailed options
    pub async fn when_create_detailed_device(
        &mut self,
        device_name: &str,
        chip_name: &str,
        kind: ChipKind,
        address: &str,
        is_beacon: bool,
    ) -> (u32, u32) {
        let mut chip = ChipCreate::new();
        chip.name = chip_name.to_string();
        chip.kind = EnumOrUnknown::new(kind);
        chip.manufacturer = "Mfg".to_string();
        chip.product_name = "Prod".to_string();
        if is_beacon {
            let mut ble_beacon = netsim_proto::model::chip_create::BleBeaconCreate::new();
            ble_beacon.address = address.to_string();
            chip.set_ble_beacon(ble_beacon);
        }

        let mut device = DeviceCreate::new();
        device.name = device_name.to_string();
        device.chips.push(chip);

        let mut req = CreateDeviceRequest::new();
        req.device = MessageField::some(device);

        let resp = self
            .frontend_client
            .create_device_async(&req)
            .expect("CreateDevice failed")
            .await
            .expect("RPC failed");
        let device_id = resp.device.id;

        // Fetch the detailed device to get the chip ID
        let list_resp = self
            .frontend_client
            .list_device_async(&netsim_proto::empty::Empty::new())
            .expect("ListDevice failed")
            .await
            .expect("RPC failed");

        let device_detail =
            list_resp.devices.iter().find(|d| d.id == device_id).expect("Device not found");
        let chip_id = device_detail.chips[0].id;

        (device_id, chip_id)
    }

    pub async fn when_create_link(
        &mut self,
        sender_id: u32,
        receiver_id: u32,
        rssi: i32,
        kind: ChipKind,
    ) -> u32 {
        let mut link = netsim_proto::model::Link::new();
        link.sender_id = sender_id;
        link.receiver_id = receiver_id;
        link.rssi = rssi;
        link.kind = EnumOrUnknown::new(kind);

        let mut create_req = netsim_proto::frontend::CreateLinkRequest::new();
        create_req.link = MessageField::some(link);
        let resp = self
            .frontend_client
            .create_link_async(&create_req)
            .expect("CreateLink")
            .await
            .expect("RPC Create");
        resp.link.id
    }

    pub async fn when_patch_link(&mut self, id: u32, rssi: i32, kind: ChipKind) {
        let mut link = netsim_proto::model::Link::new();
        link.rssi = rssi;
        link.kind = EnumOrUnknown::new(kind);
        let mut patch_req = netsim_proto::frontend::PatchLinkRequest::new();
        patch_req.id = id;
        patch_req.link = MessageField::some(link);
        self.frontend_client
            .patch_link_async(&patch_req)
            .expect("PatchLink")
            .await
            .expect("RPC Patch");
    }

    pub async fn when_delete_link(&mut self, id: u32) {
        let mut delete_req = netsim_proto::frontend::DeleteLinkRequest::new();
        delete_req.id = id;
        self.frontend_client
            .delete_link_async(&delete_req)
            .expect("DeleteLink")
            .await
            .expect("RPC Delete");
    }

    pub async fn then_link_count_is(&mut self, expected_count: usize) {
        let list_resp = self
            .frontend_client
            .list_link_async(&netsim_proto::empty::Empty::new())
            .expect("ListLink")
            .await
            .expect("RPC List");
        assert_eq!(list_resp.links.len(), expected_count);
    }

    pub async fn then_link_matches(
        &mut self,
        id: u32,
        sender_id: u32,
        receiver_id: u32,
        rssi: i32,
        kind: ChipKind,
    ) {
        let list_resp = self
            .frontend_client
            .list_link_async(&netsim_proto::empty::Empty::new())
            .expect("ListLink")
            .await
            .expect("RPC List");
        let link = list_resp.links.iter().find(|l| l.id == id).expect("Link missing");
        assert_eq!(link.sender_id, sender_id);
        assert_eq!(link.receiver_id, receiver_id);
        assert_eq!(link.rssi, rssi);
        assert_eq!(link.kind.enum_value_or_default(), kind);
    }

    pub async fn then_link_rssi_is(&mut self, id: u32, expected_rssi: i32) {
        let list_resp = self
            .frontend_client
            .list_link_async(&netsim_proto::empty::Empty::new())
            .expect("ListLink")
            .await
            .expect("RPC List");
        let link = list_resp.links.iter().find(|l| l.id == id).expect("Link missing");
        assert_eq!(link.rssi, expected_rssi);
    }

    pub async fn when_open_packet_stream(&mut self) {
        let (sender, receiver) =
            self.packet_client.stream_packets().expect("Failed to create stream");
        self.packet_sender = Some(sender);
        self.packet_receiver = Some(receiver);
    }

    pub async fn when_send_packet_initial_info(&mut self, chip_name: &str) {
        let mut chip_info = netsim_proto::startup::ChipInfo::new();
        chip_info.name = chip_name.to_string();

        let mut chip = netsim_proto::startup::Chip::new();
        chip.kind = netsim_proto::protobuf::EnumOrUnknown::new(ChipKind::BLUETOOTH); // Default to Bluetooth for streamer testing
        chip.address = "11:22:33:44:55:66".to_string();
        chip_info.chip = netsim_proto::protobuf::MessageField::some(chip);

        self.send_initial_info(chip_info).await;
    }

    pub async fn given_initial_info_sent_with_bt_properties(
        &mut self,
        chip_name: &str,
        bt_properties: netsim_proto::configuration::Controller,
    ) {
        let mut chip_info = netsim_proto::startup::ChipInfo::new();
        chip_info.name = chip_name.to_string();

        let mut chip = netsim_proto::startup::Chip::new();
        chip.kind = netsim_proto::protobuf::EnumOrUnknown::new(ChipKind::BLUETOOTH);
        chip.address = "11:22:33:44:55:66".to_string();
        chip.bt_properties = netsim_proto::protobuf::MessageField::some(bt_properties);
        chip_info.chip = netsim_proto::protobuf::MessageField::some(chip);

        self.send_initial_info(chip_info).await;
    }

    pub async fn when_send_hci_packet(
        &mut self,
        packet_type: netsim_proto::hci_packet::hcipacket::PacketType,
        data: Vec<u8>,
    ) {
        let sender = self.packet_sender.as_mut().expect("No packet sender");
        let mut packet_req = netsim_proto::packet_streamer::PacketRequest::new();
        let mut hci_packet = netsim_proto::hci_packet::HCIPacket::new();
        hci_packet.packet_type = packet_type.into();
        hci_packet.packet = data;
        packet_req.set_hci_packet(hci_packet);

        sender
            .send((packet_req, grpcio::WriteFlags::default()))
            .await
            .expect("Failed to send HCI Packet");
    }

    pub async fn when_close_packet_stream(&mut self) {
        if let Some(mut sender) = self.packet_sender.take() {
            sender.close().await.expect("Failed to close stream");
        }
    }

    pub async fn then_packet_stream_receives(&mut self) {
        let receiver = self.packet_receiver.as_mut().expect("No packet receiver");
        let _ = receiver.next().await;
    }

    /// Sends InitialInfo for a Bluetooth chip with `loopback` set.
    pub async fn when_send_loopback_initial_info(&mut self, device_name: &str) {
        let mut chip = StartupChip::new();
        chip.kind = EnumOrUnknown::new(ChipKind::BLUETOOTH);
        chip.loopback = true;
        let mut device_info = DeviceInfo::new();
        device_info.name = device_name.to_string();
        let mut chip_info = ChipInfo::new();
        chip_info.chip = MessageField::some(chip);
        chip_info.device_info = MessageField::some(device_info);
        self.send_initial_info(chip_info).await;
    }

    /// Send a non-loopback Bluetooth InitialInfo with an explicit device name so DeviceActor registers a device.
    pub async fn when_send_device_initial_info(&mut self, device_name: &str) {
        let mut chip = StartupChip::new();
        chip.kind = EnumOrUnknown::new(ChipKind::BLUETOOTH);
        chip.address = "33:33:33:33:33:33".to_string();
        chip.manufacturer = "TestMfg".to_string();
        chip.product_name = "TestProduct".to_string();

        let mut device_info = DeviceInfo::new();
        device_info.name = device_name.to_string();
        device_info.kind = "EMULATOR".to_string();

        let mut chip_info = ChipInfo::new();
        chip_info.chip = MessageField::some(chip);
        chip_info.device_info = MessageField::some(device_info);

        self.send_initial_info(chip_info).await;
    }

    async fn send_initial_info(&mut self, chip_info: ChipInfo) {
        let sender = self.packet_sender.as_mut().expect("No packet sender");
        let mut initial_req = PacketRequest::new();
        initial_req.set_initial_info(chip_info);
        sender
            .send((initial_req, grpcio::WriteFlags::default()))
            .await
            .expect("Failed to send InitialInfo");
    }

    pub async fn then_packet_stream_receives_hci(&mut self, packet_type: PacketType, data: &[u8]) {
        let receiver = self.packet_receiver.as_mut().expect("No packet receiver");
        let response = timeout(Duration::from_secs(5), receiver.next())
            .await
            .expect("Timed out waiting for a packet")
            .expect("Stream ended")
            .expect("Stream error");
        let hci = response.hci_packet();
        assert_eq!(hci.packet_type.enum_value_or_default(), packet_type);
        assert_eq!(hci.packet, data);
    }

    pub async fn then_packet_stream_receives_hci_event(&mut self) -> Vec<u8> {
        let receiver = self.packet_receiver.as_mut().expect("No packet receiver");
        let response = timeout(Duration::from_secs(5), receiver.next())
            .await
            .expect("Timed out waiting for a packet")
            .expect("Stream ended")
            .expect("Stream error");
        let hci = response.hci_packet();
        assert_eq!(hci.packet_type.enum_value_or_default(), PacketType::EVENT);
        hci.packet.clone()
    }

    pub async fn when_connect_websocket(&mut self, path: &str) {
        let ws_port = self.ws_port.expect("NetsimDaemon has no WebSocket port");
        self.connect_websocket(ws_port, path).await;
    }

    pub async fn when_connect_http_websocket(&mut self, path: &str) {
        self.connect_websocket(self.http_port, path).await;
    }

    async fn connect_websocket(&mut self, port: u16, path: &str) {
        let client = ManualWebSocketClient::connect("127.0.0.1", port, path)
            .await
            .expect("Failed to connect WebSocket");
        self.ws_client = Some(client);
    }

    pub async fn when_close_websocket(&mut self) {
        if let Some(mut client) = self.ws_client.take() {
            client.close().await;
        }
    }

    fn ws_client(&mut self) -> &mut ManualWebSocketClient {
        self.ws_client.as_mut().expect("No WebSocket client")
    }

    pub async fn when_send_websocket_text(&mut self, text: &str) {
        self.ws_client().send_text(text).await;
    }

    pub async fn when_send_websocket_binary(&mut self, data: &[u8]) {
        self.ws_client().send_binary(Bytes::copy_from_slice(data)).await;
    }

    async fn read_websocket_binary(&mut self) -> Bytes {
        let client = self.ws_client();
        timeout(Duration::from_secs(5), client.read_binary())
            .await
            .expect("Timed out waiting for WebSocket binary response")
    }

    pub async fn then_websocket_receives_binary(&mut self, expected: &[u8]) {
        let resp = self.read_websocket_binary().await;
        assert_eq!(resp.as_ref(), expected);
    }

    pub async fn then_websocket_receives_le_features_with_cis_cleared(&mut self) {
        let feat_resp = self.read_websocket_binary().await;
        // Command complete event length is 15 (0x04, 0x0e, 0x0c, 0x01, 0x03, 0x20, status, features[8])
        assert_eq!(feat_resp.len(), 15);
        assert_eq!(feat_resp[6], 0x00, "status should be SUCCESS");
        // Byte 3 of features (packet index 10) bits 4-5 correspond to CIS.
        assert_eq!(feat_resp[10] & 0x30, 0x00, "CIS feature bits should be cleared");
    }

    pub async fn then_websocket_receives_ble_scan_report(&mut self, expected_mac: [u8; 6]) {
        let client = self.ws_client();
        timeout(Duration::from_secs(5), async {
            loop {
                let frame = client.read_binary().await;
                if common::util::scanner_util::parse_hci_scan_report(&frame)
                    .is_ok_and(|reports| reports.iter().any(|r| r.mac == expected_mac))
                {
                    return;
                }
            }
        })
        .await
        .expect("Timed out waiting for BLE scan report from expected MAC");
    }

    pub async fn then_websocket_receives_ble_sniff_pdu(&mut self) {
        let client = self.ws_client();
        let pdu = timeout(Duration::from_secs(5), async {
            loop {
                let frame = client.read_binary().await;
                if frame.first() == Some(&0x0b) {
                    return frame;
                }
            }
        })
        .await
        .expect("Timed out waiting for BLE sniff PDU");
        assert!(pdu.len() >= 16, "Expected LE advertising PDU >= 16 bytes, got {}", pdu.len());
    }

    pub async fn then_transient_ble_devices_removed(&mut self, beacon_id: u32) {
        let rest_client = NetsimRestClient::new("localhost", self.http_port);
        timeout(Duration::from_secs(5), async {
            loop {
                let devices =
                    rest_client.get_devices().send().await.expect("Failed to get devices");
                if devices.devices.iter().any(|d| d.id == beacon_id)
                    && !devices.devices.iter().any(|d| {
                        d.name.starts_with("BleScanner-") || d.name.starts_with("BleSniffer-")
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Transient BleScanner/BleSniffer devices were not cleaned up on disconnect");
    }

    /// When a launcher opens an HTTP /v1/keepalive upgrade lease.
    pub async fn when_open_keepalive(&mut self) {
        let mut stream =
            match tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, self.http_port)).await {
                Ok(s) => s,
                Err(_) => tokio::net::TcpStream::connect(("localhost", self.http_port))
                    .await
                    .expect("Failed to connect to netsimd HTTP server for keepalive"),
            };

        const KEEPALIVE_REQ: &[u8] = b"GET /v1/keepalive HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: netsim-keepalive\r\n\r\n";
        stream.write_all(KEEPALIVE_REQ).await.expect("Failed to write keepalive request");

        let mut buf = [0u8; KEEPALIVE_HEADER_CAP];
        let mut bytes_read = 0;
        timeout(KEEPALIVE_HANDSHAKE_TIMEOUT, async {
            while bytes_read < KEEPALIVE_HEADER_CAP {
                let n = stream
                    .read(&mut buf[bytes_read..])
                    .await
                    .expect("Failed to read keepalive response");
                assert!(n > 0, "Unexpected EOF while reading keepalive response headers");
                bytes_read += n;
                if buf[..bytes_read].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        })
        .await
        .expect("Timed out waiting for keepalive response");

        let resp_str =
            std::str::from_utf8(&buf[..bytes_read]).expect("Keepalive response is not valid UTF-8");
        assert!(
            resp_str.starts_with("HTTP/1.1 101 "),
            "Expected HTTP/1.1 101 Switching Protocols, got: {resp_str}"
        );
        assert!(
            resp_str.contains("\r\n\r\n"),
            "Keepalive response headers not terminated with \\r\\n\\r\\n: {resp_str}"
        );

        self.keepalive_streams.push(stream);
    }

    /// When the most recently opened /v1/keepalive lease is closed.
    pub fn when_close_keepalive(&mut self) {
        self.keepalive_streams.pop().expect("Expected an active keepalive stream to close");
    }

    async fn connect_emulator_stream(
        &mut self,
        kind: ChipKind,
        device_name: &str,
        adb_serial: &str,
        avd_path: &str,
    ) -> IsolatedPacketStream {
        let ch = ChannelBuilder::new(Arc::clone(&self.env))
            .use_local_subchannel_pool(true)
            .connect(&format!("localhost:{}", self.grpc_port));
        let client = PacketStreamerClient::new(ch);
        let (mut sender, receiver) =
            client.stream_packets().expect("Failed to open emulator PacketStreamer stream");

        let mut chip = StartupChip::new();
        chip.kind = EnumOrUnknown::new(kind);

        let mut device_info = DeviceInfo::new();
        device_info.name = device_name.to_string();
        device_info.kind = "EMULATOR".to_string();
        device_info.adb_serial = adb_serial.to_string();
        device_info.avd_path = avd_path.to_string();

        let mut chip_info = ChipInfo::new();
        chip_info.chip = MessageField::some(chip);
        chip_info.device_info = MessageField::some(device_info);

        let mut initial_req = PacketRequest::new();
        initial_req.set_initial_info(chip_info);
        sender
            .send((initial_req, grpcio::WriteFlags::default()))
            .await
            .expect("Failed to send emulator InitialInfo");

        (sender, receiver)
    }

    pub async fn when_connect_emulator_packet_stream(
        &mut self,
        device_name: &str,
        adb_serial: &str,
    ) {
        let s = self.connect_emulator_stream(ChipKind::WIFI, device_name, adb_serial, "").await;
        self.packet_streams.push(s);
    }

    pub async fn then_rest_devices_have_adb_serials(
        &mut self,
        device_name: &str,
        expected_serials: &[&str],
    ) {
        let rest_client = NetsimRestClient::new("localhost", self.http_port);
        let mut expected: Vec<String> = expected_serials.iter().map(|s| (*s).to_string()).collect();
        expected.sort();

        let matched = timeout(Duration::from_secs(5), async {
            loop {
                let resp =
                    rest_client.get_devices().send().await.expect("Failed to get devices via REST");
                let devices: Vec<_> = resp
                    .devices
                    .into_iter()
                    .filter(|d| !d.name.starts_with("gDevice-beacon-") && d.name == device_name)
                    .collect();
                if devices.len() == expected.len() {
                    break devices;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Timed out waiting for simulated emulators to appear over REST");

        let mut ids: Vec<u32> = matched.iter().map(|d| d.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), expected.len(), "Each emulator must receive a distinct device ID");

        let mut actual: Vec<String> =
            matched.iter().filter_map(|d| d.adb_serial().map(str::to_string)).collect();
        actual.sort();
        assert_eq!(actual, expected);
    }

    pub async fn then_grpc_devices_have_adb_serials(
        &mut self,
        device_name: &str,
        expected_serials: &[&str],
    ) {
        let mut expected: Vec<String> = expected_serials.iter().map(|s| (*s).to_string()).collect();
        expected.sort();

        let matched = timeout(Duration::from_secs(5), async {
            loop {
                let devices: Vec<_> = self
                    .when_list_devices()
                    .await
                    .into_iter()
                    .filter(|d| !d.name.starts_with("gDevice-beacon-") && d.name == device_name)
                    .collect();
                if devices.len() == expected.len() {
                    break devices;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Timed out waiting for simulated emulators to appear over gRPC");

        let mut ids: Vec<u32> = matched.iter().map(|d| d.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), expected.len(), "Each emulator must receive a distinct device ID");

        let mut actual: Vec<String> = matched.into_iter().map(|d| d.adb_serial).collect();
        actual.sort();
        assert_eq!(actual, expected);
    }

    pub async fn then_rest_captures_have_adb_serials(
        &mut self,
        device_name: &str,
        expected_serials: &[&str],
    ) {
        let rest_client = NetsimRestClient::new("localhost", self.http_port);
        let mut expected: Vec<String> = expected_serials.iter().map(|s| (*s).to_string()).collect();
        expected.sort();

        let matched = timeout(Duration::from_secs(5), async {
            loop {
                let resp = rest_client
                    .get_captures()
                    .send()
                    .await
                    .expect("Failed to get captures via REST");
                let captures: Vec<_> =
                    resp.captures.into_iter().filter(|c| c.device_name == device_name).collect();
                if captures.len() == expected.len() {
                    break captures;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Timed out waiting for simulated emulator captures over REST");

        let mut actual: Vec<String> = matched.into_iter().map(|c| c.adb_serial).collect();
        actual.sort();
        assert_eq!(actual, expected);
    }

    pub async fn when_connect_bt_emu(&mut self, name: &str) -> IsolatedPacketStream {
        self.when_connect_bt_emu_with_avd_path(name, "").await
    }

    pub async fn when_connect_bt_emu_with_avd_path(
        &mut self,
        name: &str,
        avd_path: &str,
    ) -> IsolatedPacketStream {
        self.connect_emulator_stream(ChipKind::BLUETOOTH, name, "", avd_path).await
    }

    pub async fn then_grpc_bt_addresses_for(&mut self, name: &str, count: usize) -> Vec<String> {
        timeout(DEVICE_POLL_TIMEOUT, async {
            loop {
                let mut bt: Vec<_> = self
                    .when_list_devices()
                    .await
                    .into_iter()
                    .filter(|d| d.name == name)
                    .flat_map(|d| d.chips)
                    .filter(|c| c.has_bt() && !c.bt().address.is_empty())
                    .map(|c| c.bt().address.clone())
                    .collect();
                if bt.len() == count {
                    bt.sort();
                    return bt;
                }
                tokio::time::sleep(DEVICE_POLL_INTERVAL).await;
            }
        })
        .await
        .expect("bt emu timeout")
    }

    /// Then SlirpActor reports `expected` as its configured DNS servers.
    pub async fn then_slirp_configured_dns_servers_are(&mut self, expected: &[IpAddr]) {
        let status = self.slirp_client.status().await.expect("Failed to query SlirpActor status");
        assert_eq!(
            status.configured_dns_servers, expected,
            "Unexpected Slirp configured DNS servers"
        );
    }

    /// Then WifiActor reports `expected` for host mDNS forwarding.
    pub async fn then_host_mdns_forwarding_enabled(&mut self, expected: bool) {
        let enabled = self
            .wifi_client
            .is_host_mdns_forwarding_enabled()
            .await
            .expect("Failed to query WifiActor host mDNS forwarding state");
        assert_eq!(enabled, expected, "Unexpected daemon host mDNS forwarding state");
    }
}

#[cfg(all(unix, feature = "cuttlefish"))]
mod cuttlefish_nfc {
    use std::{
        io::Write as _,
        os::{
            fd::{AsRawFd as _, OwnedFd},
            unix::net::UnixStream as StdUnixStream,
        },
        path::PathBuf,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use netsim_proto::{common::ChipKind, protobuf::EnumOrUnknown};
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        time::timeout,
    };

    use super::{
        DEVICE_POLL_INTERVAL, DEVICE_POLL_TIMEOUT, SUBPROCESS_DISCOVERY_DIR_ENV,
        SUBPROCESS_FD_STARTUP_STR_ENV, SUBPROCESS_GUEST_FDS_ENV, SUBPROCESS_TIMEOUT, World,
    };

    const NCI_CORE_RSP_HDR: u8 = 0x40;
    const NCI_CORE_NTF_HDR: u8 = 0x60;
    const NCI_CORE_RESET_CMD: [u8; 4] = [0x20, 0x00, 0x01, 0x01];
    const NCI_HEADER_LEN: usize = 3;
    const NCI_OID_CORE_RESET: u8 = 0x00;
    const NCI_STATUS_OK: u8 = 0x00;
    const NCI_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
    const NO_NCI_PROBE_TIMEOUT: Duration = Duration::from_millis(75);

    static CHILD_INHERITED_FDS_INITIALIZED: AtomicBool = AtomicBool::new(false);

    pub struct CuttlefishNfcGuest {
        device_name: String,
        tx: tokio::net::UnixStream,
        rx: tokio::net::UnixStream,
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct InheritedGuestNfcSpec {
        device_name: String,
        tx_fd: i32,
        rx_fd: i32,
    }

    fn claim_nonblocking_unix_stream(fd: i32, label: &str) -> StdUnixStream {
        let owned_fd = command_fds::inherited::take_fd_ownership(fd)
            .unwrap_or_else(|err| panic!("Failed to claim guest NFC {label} FD {fd}: {err:?}"));
        let stream = StdUnixStream::from(owned_fd);
        stream
            .set_nonblocking(true)
            .unwrap_or_else(|err| panic!("Failed to set guest NFC {label} nonblocking: {err:?}"));
        stream
    }

    fn assert_nci_core_reset_frame(pkt: &[u8], expected_hdr: u8, label: &str) {
        assert!(
            pkt.len() > NCI_HEADER_LEN,
            "Expected {label} with non-empty payload (> {NCI_HEADER_LEN} bytes), got {pkt:?}"
        );
        assert_eq!(pkt[0], expected_hdr);
        assert_eq!(pkt[1], NCI_OID_CORE_RESET);
    }

    async fn read_nci_frame_from_stream(stream: &mut tokio::net::UnixStream) -> Vec<u8> {
        let mut header = [0u8; NCI_HEADER_LEN];
        timeout(NCI_FRAME_TIMEOUT, stream.read_exact(&mut header))
            .await
            .expect("Timed out reading NCI header")
            .expect("Failed to read NCI header");
        let payload_len = usize::from(header[2]);
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            timeout(NCI_FRAME_TIMEOUT, stream.read_exact(&mut payload))
                .await
                .expect("Timed out reading NCI payload")
                .expect("Failed to read NCI payload");
        }
        [&header[..], &payload[..]].concat()
    }

    impl World {
        /// Spawns an isolated child process with inherited `DualFd` `fdIn`/`fdOut` descriptors and
        /// passes `-s <fd_startup_str>` so `NetsimDaemon` exercises `init_dualfd_listener` and
        /// `DualFdListener::new` (`command_fds::inherited::take_fd_ownership`).
        ///
        /// # Safety
        ///
        /// Must be called from a synchronous `#[test]` entry point so that when the isolated child
        /// re-enters this test, no code in the child process has claimed ownership of any file
        /// descriptor `> 2` (for example, before starting a Tokio runtime or opening files or
        /// sockets).
        pub unsafe fn when_run_isolated_cuttlefish_fd_startup_nfc_test<F, Fut>(
            module_path: &str,
            test_name: &str,
            device_names: &[&str],
            scenario: F,
        ) where
            F: FnOnce(World) -> Fut,
            Fut: std::future::Future<Output = ()>,
        {
            if Self::is_isolated_child_for(test_name) {
                assert!(
                    tokio::runtime::Handle::try_current().is_err(),
                    "when_run_isolated_cuttlefish_fd_startup_nfc_test must run outside a Tokio runtime"
                );
                assert!(
                    !CHILD_INHERITED_FDS_INITIALIZED.swap(true, Ordering::AcqRel),
                    "when_run_isolated_cuttlefish_fd_startup_nfc_test must be called at most once per child process"
                );
                // SAFETY: `run_isolated_child_test_with_cmd` spawns a fresh `libtest` child with
                // `--exact ... --test-threads=1 --nocapture`, and `std`/`libtest` leave no FDs > 2
                // open before this test body enters. The guards above verify no Tokio runtime
                // context is entered on this thread and this runs once per child, and the caller
                // guarantees no code in this process has claimed ownership of any FD > 2 yet,
                // satisfying `command_fds::inherited::init_inherited_fds`'s `# Safety` contract.
                unsafe {
                    command_fds::inherited::init_inherited_fds()
                        .expect("Failed to initialize inherited file descriptors in child");
                }
                let fd_startup_str = std::env::var(SUBPROCESS_FD_STARTUP_STR_ENV)
                    .expect("SUBPROCESS_FD_STARTUP_STR_ENV must be set in child process");
                let guest_specs_json = std::env::var(SUBPROCESS_GUEST_FDS_ENV)
                    .expect("SUBPROCESS_GUEST_FDS_ENV must be set in child process");
                let guest_specs: Vec<InheritedGuestNfcSpec> =
                    serde_json::from_str(&guest_specs_json)
                        .expect("Failed to parse SUBPROCESS_GUEST_FDS_ENV");
                let claimed_guests: Vec<(String, StdUnixStream, StdUnixStream)> = guest_specs
                    .into_iter()
                    .map(|spec| {
                        (
                            spec.device_name,
                            claim_nonblocking_unix_stream(spec.tx_fd, "tx"),
                            claim_nonblocking_unix_stream(spec.rx_fd, "rx"),
                        )
                    })
                    .collect();

                let discovery_root = PathBuf::from(
                    std::env::var_os(SUBPROCESS_DISCOVERY_DIR_ENV)
                        .expect("SUBPROCESS_DISCOVERY_DIR_ENV must be set in child process"),
                );
                let owner_dir = discovery_root.join("owner");
                std::fs::create_dir_all(&owner_dir).expect("Failed to create child owner_dir");

                let parsed_args = Self::parse_cli_args_preserving_stdio(&[
                    "-l",
                    "--no-shutdown",
                    "-s",
                    &fd_startup_str,
                ]);
                let args = Self::with_isolated_owner_ports(parsed_args);

                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("Failed to build child Tokio runtime");

                runtime.block_on(async move {
                    let mut world = Self::new_with_args_in_dir(owner_dir, args).await;
                    world.nfc_guests = claimed_guests
                        .into_iter()
                        .map(|(device_name, tx, rx)| CuttlefishNfcGuest {
                            device_name,
                            tx: tokio::net::UnixStream::from_std(tx)
                                .expect("Failed to wrap guest NFC tx stream in Tokio"),
                            rx: tokio::net::UnixStream::from_std(rx)
                                .expect("Failed to wrap guest NFC rx stream in Tokio"),
                        })
                        .collect();
                    world.when_spawn_daemon().await;
                    scenario(world).await;
                });

                let _ = std::io::stdout().flush();
                let _ = std::io::stderr().flush();
                runtime.shutdown_background();
                return;
            }

            let mut preserved_fds: Vec<OwnedFd> = Vec::with_capacity(device_names.len() * 4);
            let mut devices = Vec::with_capacity(device_names.len());
            let mut guest_specs = Vec::with_capacity(device_names.len());

            for &name in device_names {
                let (guest_rx, host_in) =
                    StdUnixStream::pair().expect("Failed to create DualFd fdIn UnixStream pair");
                let (guest_tx, host_out) =
                    StdUnixStream::pair().expect("Failed to create DualFd fdOut UnixStream pair");
                let [guest_rx, host_in, guest_tx, host_out] =
                    [guest_rx, host_in, guest_tx, host_out].map(OwnedFd::from);

                let [guest_rx_fd, host_in_fd, guest_tx_fd, host_out_fd] =
                    [&guest_rx, &host_in, &guest_tx, &host_out].map(OwnedFd::as_raw_fd);
                assert_ne!(host_in_fd, host_out_fd, "DualFd fdIn and fdOut must be distinct FDs");

                preserved_fds.extend([guest_rx, host_in, guest_tx, host_out]);
                devices.push(serde_json::json!({
                    "name": name,
                    "device_info": { "name": name, "kind": "CUTTLEFISH" },
                    "chips": [{ "kind": "NFC", "fdIn": host_in_fd, "fdOut": host_out_fd }],
                }));
                guest_specs.push(InheritedGuestNfcSpec {
                    device_name: name.to_string(),
                    tx_fd: guest_tx_fd,
                    rx_fd: guest_rx_fd,
                });
            }

            let fd_startup_str = serde_json::json!({ "devices": devices }).to_string();
            let guest_specs_json =
                serde_json::to_string(&guest_specs).expect("Failed to serialize guest NFC specs");

            let _output = Self::run_isolated_child_test_with_cmd(
                module_path,
                test_name,
                &[
                    (SUBPROCESS_FD_STARTUP_STR_ENV, &fd_startup_str),
                    (SUBPROCESS_GUEST_FDS_ENV, &guest_specs_json),
                ],
                SUBPROCESS_TIMEOUT,
                |cmd| {
                    command_fds::CommandFdExt::preserved_fds(cmd, preserved_fds);
                },
            );
        }

        fn nfc_guest_mut(&mut self, instance_idx: usize) -> &mut CuttlefishNfcGuest {
            self.nfc_guests
                .get_mut(instance_idx)
                .unwrap_or_else(|| panic!("NFC guest {instance_idx} not found"))
        }

        pub async fn then_two_cuttlefish_nfc_chips_registered(&mut self) -> (u32, u32) {
            assert_eq!(self.nfc_guests.len(), 2, "Expected 2 registered Cuttlefish NFC guests");
            let name0 = self.nfc_guests[0].device_name.clone();
            let name1 = self.nfc_guests[1].device_name.clone();
            timeout(DEVICE_POLL_TIMEOUT, async {
                loop {
                    let devices = self.when_list_devices().await;
                    let find_nfc_chip_id = |name: &str| {
                        devices
                            .iter()
                            .find(|d| d.name == name)
                            .and_then(|d| {
                                d.chips.iter().find(|c| c.kind == EnumOrUnknown::new(ChipKind::NFC))
                            })
                            .map(|c| c.id)
                    };
                    if let (Some(chip0_id), Some(chip1_id)) =
                        (find_nfc_chip_id(&name0), find_nfc_chip_id(&name1))
                    {
                        break (chip0_id, chip1_id);
                    }
                    tokio::time::sleep(DEVICE_POLL_INTERVAL).await;
                }
            })
            .await
            .expect("Timed out waiting for Cuttlefish NFC devices to register")
        }

        pub async fn when_guest_sends_nci_core_reset(&mut self, instance_idx: usize) {
            self.nfc_guest_mut(instance_idx)
                .tx
                .write_all(&NCI_CORE_RESET_CMD)
                .await
                .expect("DualFd write_all failed");
        }

        pub async fn when_set_nfc_power(&mut self, chip_id: u32, enabled: bool) {
            let mut req = netsim_proto::nfc_service::SetPowerRequest::new();
            req.chip_id = chip_id;
            req.power_on = enabled;
            self.nfc_client
                .set_power_async(&req)
                .expect("Failed to call set_power_async")
                .await
                .expect("Failed to get set power response");
        }

        pub async fn then_nfc_chip_power_is(&mut self, chip_id: u32, expected: bool) {
            let mut req = netsim_proto::nfc_service::GetStatusRequest::new();
            req.chip_id = 0; // chip_id = 0 queries all NFC chips
            let chips = self
                .nfc_client
                .get_status_async(&req)
                .expect("Failed to call get_status_async")
                .await
                .expect("Failed to get status response")
                .chips;
            let chip = chips
                .iter()
                .find(|c| c.id == chip_id)
                .unwrap_or_else(|| panic!("missing chip {chip_id} in get_status"));
            assert!(chip.has_nfc());
            assert_eq!(
                chip.nfc().state,
                Some(expected),
                "NFC power state for chip {chip_id} should be {expected}"
            );
        }

        pub async fn then_guest_receives_nci_reset(&mut self, instance_idx: usize) {
            let guest = self.nfc_guest_mut(instance_idx);
            let rsp = read_nci_frame_from_stream(&mut guest.rx).await;
            assert_nci_core_reset_frame(&rsp, NCI_CORE_RSP_HDR, "NCI CORE_RESET_RSP");
            assert_eq!(rsp[NCI_HEADER_LEN], NCI_STATUS_OK);
            let ntf = read_nci_frame_from_stream(&mut guest.rx).await;
            assert_nci_core_reset_frame(&ntf, NCI_CORE_NTF_HDR, "NCI CORE_RESET_NTF");
        }

        pub async fn then_guest_receives_no_nci(&mut self, instance_idx: usize) {
            let guest = self.nfc_guest_mut(instance_idx);
            let mut probe = [0u8; 1];
            if let Ok(result) = timeout(NO_NCI_PROBE_TIMEOUT, guest.rx.read(&mut probe)).await {
                match result {
                    Ok(n) if n > 0 => panic!(
                        "instance {instance_idx} expected silence on DualFd rx, got {n} byte(s) (first={:#04x})",
                        probe[0]
                    ),
                    Ok(_) => panic!(
                        "instance {instance_idx} expected silence on DualFd rx, got unexpected EOF"
                    ),
                    Err(err) => panic!(
                        "instance {instance_idx} expected silence on DualFd rx, got read error: {err:?}"
                    ),
                }
            }
        }
    }
}
