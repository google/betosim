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
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use netsim_model::{ChipInfo, ChipKind};
use packet_stream::{Streams, TransportType};
use tokio::time::timeout;

use crate::world::World;

// HACK: Raw HCI packets until rootcanal packet crate is easily usable
const HCI_RESET_COMMAND: [u8; 3] = [0x03, 0x0c, 0x00]; // OpCode, Length

// Feature: Device Integration via UDS
//
//   As a virtual device
//   I want to connect to netsim via Unix Domain Socket
//   So that I can send and receive radio packets

// Scenario: Bluetooth HCI Reset via UDS
//   Given a running Netsim Daemon listening on UDS
//   When a client connects and identifies as a Bluetooth chip
//   And the client sends an HCI Reset command
//   Then the client receives an HCI Command Complete event
#[tokio::test]
#[ignore]
async fn test_bluetooth_hci_reset() {
    // Given a running Netsim Daemon
    let mut world = World::new().await;

    // Start daemon
    world.when_spawn_daemon().await;

    // Spawn the client task
    let client_task = tokio::spawn(async move {
        // Allow some time for netsimd to fully start
        tokio::time::sleep(Duration::from_millis(100)).await;

        let transport = TransportType::tcp("localhost", world.grpc_port);
        let chip_info = ChipInfo::new("bt_test", ChipKind::BLUETOOTH);

        let streams = Streams::new();
        let (mut stream, mut sink) = streams
            .connect(transport, chip_info)
            .await
            .expect("Failed to connect to netsim socket");

        // Send HCI Reset Command
        sink.send(Bytes::from_static(&HCI_RESET_COMMAND)).await.expect("Failed to send HCI Reset");

        // Receive and check response
        match timeout(Duration::from_secs(2), stream.next()).await {
            Ok(Some(Ok(packet))) => {
                assert!(packet.len() >= 6, "Response too short");
                let expected_event: [u8; 6] = [0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00];
                assert_eq!(&packet[0..6], expected_event, "HCI Reset event did not match");
            }
            Ok(Some(Err(e))) => panic!("Failed to receive response: {}", e),
            Ok(None) => panic!("Stream closed unexpectedly"),
            Err(_) => panic!("Timeout waiting for HCI Reset response"),
        }
    });

    // Wait for client
    match timeout(Duration::from_secs(5), async move {
        let _ = client_task.await;
    })
    .await
    {
        Ok(_) => {}
        Err(_) => panic!("Test timed out"),
    }
}

// Scenario: Configure Default AP via CLI Args
//   Given I start netsimd with --wifi-ssid, --wifi-password, etc.
//   Then the default AP should be created with those settings
#[tokio::test]
async fn test_ap_config_args() {
    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.wifi.wifi_ssid = Some("CustomAP".to_string());
    args.wifi.wifi_password = Some("Secret123".to_string());
    args.wifi.wifi_channel = Some(6);
    args.wifi.wifi_beacon_interval = Some(200);
    args.wifi.wifi_mode = Some(daemon::ClapWifiMode::N);

    let mut world = World::new_with_args(args).await;

    world.then_access_point_matches_by_ssid("CustomAP", 6, "n").await;
}

// Scenario: Start daemon with --pcap
//   Given I start netsimd with --pcap
//   Then default capture state for new devices is enabled
#[tokio::test]
async fn test_pcap_args_enabled() {
    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;
    args.pcap = true;

    let mut world = World::new_with_args(args).await;

    // Spawn daemon task to process background tasks
    world.when_spawn_daemon().await;

    let device_id = world.when_create_device("TestDevice", "TestChip").await;
    let devices = world.when_list_devices().await;
    let device = devices.iter().find(|d| d.id == device_id).expect("Device missing");
    let chip = device.chips.first().expect("Chip missing");

    world.then_capture_is(chip.id, true).await;
}

// Scenario: Start daemon without --pcap
//   Given I start netsimd without --pcap
//   Then default capture state for new devices is disabled
#[tokio::test]
async fn test_pcap_args_disabled() {
    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;
    args.pcap = false;

    let mut world = World::new_with_args(args).await;

    world.when_spawn_daemon().await;

    let device_id = world.when_create_device("TestDevice", "TestChip").await;
    let devices = world.when_list_devices().await;
    let device = devices.iter().find(|d| d.id == device_id).expect("Device missing");
    let chip = device.chips.first().expect("Chip missing");

    world.then_capture_is(chip.id, false).await;
}

const VERBOSE_INFO_PROBE: &str = "netsim_verbose_info_probe";
const VERBOSE_DEBUG_PROBE: &str = "netsim_verbose_debug_probe";
const WIFI_SECRET_PROBE: &str = "secret-pass-probe";

fn emit_verbose_log_probes() {
    tracing::info!("{VERBOSE_INFO_PROBE}");
    tracing::debug!("{VERBOSE_DEBUG_PROBE}");
}

/// Scenario: --no-cli-ui disables gRPC FrontendService while keeping backend gRPC and HTTP running
///   Given CLI flags with --no-cli-ui (or --no_cli_ui)
///   When netsimd spawns the daemon and opens/closes an HTTP /v1/keepalive lease
///   Then CLI aliases parse, FrontendService RPCs fail with UNIMPLEMENTED, and AndroidWifi stays served
#[tokio::test]
async fn test_no_cli_ui_disables_frontend_grpc_while_keeping_backend_and_http() {
    // Given CLI flags with --no-cli-ui
    let mut world = World::new_with_cli_args(&["--no-shutdown", "--no-cli-ui"]).await;

    // When netsimd spawns the daemon and opens and closes an HTTP /v1/keepalive lease
    world.when_spawn_daemon().await;
    world.when_open_keepalive().await;
    world.when_close_keepalive();

    // Then CLI aliases parse, FrontendService RPCs fail with UNIMPLEMENTED, and AndroidWifi stays served
    World::then_no_cli_ui_cli_aliases_parse();
    world.then_frontend_cli_ui_is_unimplemented().await;
    world.then_access_point_exists_by_ssid("AndroidWifi").await;
}

/// Scenario: --version prints the version banner and exits before creating discovery files
///   Given an empty discovery directory
///   When netsimd is invoked with --version
///   Then it prints "Netsim version: " to stdout and returns ExitedNormally
///   And leaves the discovery directory empty without creating log files
#[test]
fn test_version_flag_prints_banner_and_exits_before_creating_discovery_files() {
    // Given an isolated subprocess with an empty discovery directory
    // When netsimd runs with --version
    let Some(output) = World::when_run_child_exit_probe(
        module_path!(),
        "test_version_flag_prints_banner_and_exits_before_creating_discovery_files",
        &["--version"],
    ) else {
        return;
    };

    // Then stdout prints the version banner while discovery_dir and log files stay empty
    output.then_stdout_contains("Netsim version: ");
    output.then_discovery_dir_is_empty();
    output.then_no_log_files_created();
}

/// Scenario: Default daemon logger emits INFO logs and suppresses DEBUG logs
///   Given an isolated daemon process starting with -l --no-shutdown
///   When launched without -v or --verbose and emitting INFO and DEBUG probes
///   Then stderr contains a "netsim I " line with the INFO probe
///   And stderr suppresses the DEBUG probe and emits no "netsim D " lines
#[test]
fn test_default_logger_logs_info_and_suppresses_debug() {
    // Given default (non-verbose) CLI flags with -l --no-shutdown
    // When NetsimDaemon starts as Owner and emits INFO and DEBUG probes
    let Some(output) = World::when_run_isolated_owner(
        module_path!(),
        "test_default_logger_logs_info_and_suppresses_debug",
        &["-l", "--no-shutdown"],
        emit_verbose_log_probes,
    ) else {
        return;
    };

    // Then INFO logs are emitted without DEBUG probes or any "netsim D " line
    output.then_stderr_logs_info_and_suppresses_debug(VERBOSE_INFO_PROBE, VERBOSE_DEBUG_PROBE);
}

/// Scenario: -v enables daemon DEBUG logging alongside INFO logs
///   Given an isolated daemon process starting with -l --no-shutdown -v
///   When NetsimDaemon starts as Owner and emits INFO and DEBUG probes
///   Then stderr contains both a "netsim I " INFO probe line and a "netsim D " DEBUG probe line
#[test]
fn test_short_verbose_flag_enables_debug_logs() {
    // Given CLI flags with -v
    // When NetsimDaemon starts as Owner and emits INFO and DEBUG probes
    let Some(output) = World::when_run_isolated_owner(
        module_path!(),
        "test_short_verbose_flag_enables_debug_logs",
        &["-l", "--no-shutdown", "-v"],
        emit_verbose_log_probes,
    ) else {
        return;
    };

    // Then both INFO and DEBUG probes appear with their level prefixes on stderr
    output.then_stderr_logs_info_and_debug(VERBOSE_INFO_PROBE, VERBOSE_DEBUG_PROBE);
}

/// Scenario: --verbose enables daemon DEBUG logging alongside INFO logs
///   Given an isolated daemon process starting with -l --no-shutdown --verbose
///   When NetsimDaemon starts as Owner and emits INFO and DEBUG probes
///   Then stderr contains both a "netsim I " INFO probe line and a "netsim D " DEBUG probe line
#[test]
fn test_long_verbose_flag_enables_debug_logs() {
    // Given CLI flags with --verbose
    // When NetsimDaemon starts as Owner and emits INFO and DEBUG probes
    let Some(output) = World::when_run_isolated_owner(
        module_path!(),
        "test_long_verbose_flag_enables_debug_logs",
        &["-l", "--no-shutdown", "--verbose"],
        emit_verbose_log_probes,
    ) else {
        return;
    };

    // Then both INFO and DEBUG probes appear with their level prefixes on stderr
    output.then_stderr_logs_info_and_debug(VERBOSE_INFO_PROBE, VERBOSE_DEBUG_PROBE);
}

/// Scenario: Default daemon launch redirects stdout and stderr into netsim_stdout.log and netsim_stderr.log
///   Given netsimd invoked with --no-shutdown --wifi-password secret-pass-probe and no -l flag
///   When NetsimDaemon starts as the default instance
///   Then netsim_stdout.log captures the pass marker while piped stdout does not
///   And netsim_stderr.log captures the artifacts path with the wifi password redacted
#[test]
fn test_default_log_redirection_writes_stdout_and_stderr_logs() {
    // Given default log redirection (logtostderr unset) with --wifi-password
    // When NetsimDaemon starts as Owner for the default instance
    let Some(output) = World::when_run_isolated_owner(
        module_path!(),
        "test_default_log_redirection_writes_stdout_and_stderr_logs",
        &["--no-shutdown", "--wifi-password", WIFI_SECRET_PROBE],
        || {},
    ) else {
        return;
    };

    // Then netsim_stdout.log and netsim_stderr.log receive redirected output with redacted args
    output.then_redirected_logs_written(
        "netsim_stdout.log",
        "netsim_stderr.log",
        WIFI_SECRET_PROBE,
    );
}

/// Scenario: --instance 3 redirects stdout and stderr into instance-numbered log files
///   Given netsimd invoked with --no-shutdown --wifi-password secret-pass-probe --instance 3
///   When NetsimDaemon starts as Owner without -l
///   Then netsim_3_stdout.log and netsim_3_stderr.log receive redirected output with redacted args
///   And default netsim_stdout.log and netsim_stderr.log files are not created
#[test]
fn test_instance_flag_redirects_numbered_daemon_logs() {
    // Given --instance 3 and --wifi-password without logtostderr
    // When NetsimDaemon starts as Owner for instance 3
    let Some(output) = World::when_run_isolated_owner(
        module_path!(),
        "test_instance_flag_redirects_numbered_daemon_logs",
        &["--no-shutdown", "--wifi-password", WIFI_SECRET_PROBE, "--instance", "3"],
        || {},
    ) else {
        return;
    };

    // Then instance-prefixed log files receive redirected output without creating default log files
    output.then_redirected_logs_written(
        "netsim_3_stdout.log",
        "netsim_3_stderr.log",
        WIFI_SECRET_PROBE,
    );
    output.then_no_default_log_files_created();
}

/// Scenario: -l writes startup logs to stderr with wifi_password redacted and creates no log files
///   Given netsimd invoked with -l --no-shutdown --wifi-password secret-pass-probe
///   When NetsimDaemon starts as Owner
///   Then netsimd_temp_dir exists with no log files created
///   And piped stdout contains the pass marker while stderr logs startup with the secret redacted
#[test]
fn test_short_logtostderr_flag_writes_stderr_without_log_files() {
    // Given CLI flags with -l and --wifi-password
    // When NetsimDaemon starts as Owner
    let Some(output) = World::when_run_isolated_owner(
        module_path!(),
        "test_short_logtostderr_flag_writes_stderr_without_log_files",
        &["-l", "--no-shutdown", "--wifi-password", WIFI_SECRET_PROBE],
        || {},
    ) else {
        return;
    };

    // Then netsimd_temp_dir exists without log files, stdout passes, and redacted logs appear on stderr
    output.then_logtostderr_writes_redacted_stderr_without_log_files(WIFI_SECRET_PROBE);
}

/// Scenario: --logtostderr writes startup logs to stderr with wifi_password redacted and creates no log files
///   Given netsimd invoked with --logtostderr --no-shutdown --wifi-password secret-pass-probe
///   When NetsimDaemon starts as Owner
///   Then netsimd_temp_dir exists with no log files created
///   And piped stdout contains the pass marker while stderr logs startup with the secret redacted
#[test]
fn test_long_logtostderr_flag_writes_stderr_without_log_files() {
    // Given CLI flags with --logtostderr and --wifi-password
    // When NetsimDaemon starts as Owner
    let Some(output) = World::when_run_isolated_owner(
        module_path!(),
        "test_long_logtostderr_flag_writes_stderr_without_log_files",
        &["--logtostderr", "--no-shutdown", "--wifi-password", WIFI_SECRET_PROBE],
        || {},
    ) else {
        return;
    };

    // Then netsimd_temp_dir exists without log files, stdout passes, and redacted logs appear on stderr
    output.then_logtostderr_writes_redacted_stderr_without_log_files(WIFI_SECRET_PROBE);
}

/// Scenario: NETSIM_ARGS injects -l, -v, and --wifi-password, logging DEBUG probes and redacting wifi_password on stderr
///   Given netsimd invoked with --no-shutdown and NETSIM_ARGS="-l -v --wifi-password secret-pass-probe"
///   When NetsimDaemon starts as Owner and emits INFO and DEBUG probes
///   Then netsimd_temp_dir exists with no log files created
///   And stderr logs INFO and DEBUG probes and redacts wifi_password
#[test]
fn test_netsim_args_env_enables_verbose_and_redacts_wifi_password_on_stderr() {
    // Given CLI flags with --no-shutdown and NETSIM_ARGS injecting -l, -v, and --wifi-password
    let netsim_args = format!("-l -v --wifi-password {WIFI_SECRET_PROBE}");
    // When NetsimDaemon starts as Owner and emits INFO and DEBUG probes
    let Some(output) = World::when_run_isolated_owner_with_netsim_args(
        module_path!(),
        "test_netsim_args_env_enables_verbose_and_redacts_wifi_password_on_stderr",
        &["--no-shutdown"],
        Some(netsim_args.as_str()),
        emit_verbose_log_probes,
    ) else {
        return;
    };

    // Then stderr logs INFO and DEBUG probes with wifi_password redacted and creates no log files
    output.then_logtostderr_writes_redacted_stderr_without_log_files(WIFI_SECRET_PROBE);
    output.then_stderr_logs_info_and_debug(VERBOSE_INFO_PROBE, VERBOSE_DEBUG_PROBE);
}

/// Scenario: NETSIM_ARGS injects --instance and --wifi-password into redirected instance log files with redaction
///   Given netsimd invoked with --no-shutdown and NETSIM_ARGS="--instance 4 --wifi-password secret-pass-probe"
///   When NetsimDaemon starts as Owner without -l
///   Then netsim_4_stdout.log and netsim_4_stderr.log receive redirected output with wifi_password redacted
///   And default netsim_stdout.log and netsim_stderr.log files are not created
#[test]
fn test_netsim_args_env_redirects_instance_logs_and_redacts_wifi_password() {
    // Given CLI flags with --no-shutdown and NETSIM_ARGS injecting --instance 4 and --wifi-password
    let netsim_args = format!("--instance 4 --wifi-password {WIFI_SECRET_PROBE}");
    // When NetsimDaemon starts as Owner for instance 4
    let Some(output) = World::when_run_isolated_owner_with_netsim_args(
        module_path!(),
        "test_netsim_args_env_redirects_instance_logs_and_redacts_wifi_password",
        &["--no-shutdown"],
        Some(netsim_args.as_str()),
        || {},
    ) else {
        return;
    };

    // Then instance 4 log files receive redirected output with wifi_password redacted and no default log files exist
    output.then_redirected_logs_written(
        "netsim_4_stdout.log",
        "netsim_4_stderr.log",
        WIFI_SECRET_PROBE,
    );
    output.then_no_default_log_files_created();
}

// Scenario: Toggle capture using generic patch
//   Given I start netsimd
//   When a device is created and its capture is toggled
//   Then its capture state updates correctly
#[tokio::test]
async fn test_capture_patch_enabled_flag() {
    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;
    args.pcap = false;

    let mut world = World::new_with_args(args).await;

    world.when_spawn_daemon().await;

    let device_id = world.when_create_device("TestDevice", "TestChip").await;
    let devices = world.when_list_devices().await;
    let device = devices.iter().find(|d| d.id == device_id).expect("Device missing");
    let chip = device.chips.first().expect("Chip missing");

    // Initially disabled
    world.then_capture_is(chip.id, false).await;

    // Patch to enable
    world.when_patch_capture(chip.id, true).await;
    world.then_capture_is(chip.id, true).await;

    // Patch to disable
    world.when_patch_capture(chip.id, false).await;
    world.then_capture_is(chip.id, false).await;
}

// Scenario: Start daemon with --test_beacons
//   Given I start netsimd with --test_beacons
//   Then test beacons should be created automatically
#[tokio::test]
async fn test_test_beacons_args() {
    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.test_beacons = true;

    let mut world = World::new_with_args(args).await;

    world.then_device_list_contains_by_name("gDevice-beacon-1").await;
    world.then_device_list_contains_by_name("gDevice-beacon-2").await;
}

// Scenario: Start daemon with unresolvable HTTP proxy
//   Given I start netsimd with an unresolvable --http-proxy
//   Then netsimd logs the error without crashing or exiting, and gRPC services
// remain responsive
#[tokio::test]
async fn test_daemon_startup_with_invalid_proxy() {
    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;
    args.http_proxy = Some("http://invalid-unresolvable-proxy.invalid:8080".to_string());

    // Daemon should start up successfully without crashing or exiting
    let mut world = World::new_with_args(args).await;
    world.when_spawn_daemon().await;

    // Verify gRPC frontend service is healthy and responsive
    let version = world.when_get_version().await;
    assert!(!version.is_empty());
}

// Scenario: Start daemon with empty --http-proxy override
//   Given I start netsimd with an empty/whitespace --http-proxy
//   Then sanitize() clears http_proxy to None and daemon starts normally
#[tokio::test]
async fn test_daemon_startup_with_empty_http_proxy() {
    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;
    args.http_proxy = Some("   ".to_string());

    let mut world = World::new_with_args(args).await;
    world.when_spawn_daemon().await;

    let version = world.when_get_version().await;
    assert!(!version.is_empty());
}

// Scenario: Start daemon with valid HTTP proxy
//   Given I start netsimd with a valid --http-proxy
//   Then netsimd initializes HTTP proxy manager and starts normally
#[tokio::test]
async fn test_daemon_startup_with_valid_proxy() {
    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;
    args.http_proxy = Some("http://127.0.0.1:8080".to_string());

    let mut world = World::new_with_args(args).await;
    world.when_spawn_daemon().await;

    let version = world.when_get_version().await;
    assert!(!version.is_empty());
}

// Feature: Discovery lock recovery
//
//   As an emulator launching netsimd
//   I want a wedged netsimd's stale netsim.ini.lock to be evicted
//   So that later AVDs can still boot

fn bind_wedged_loopback_listeners() -> (u16, Vec<std::net::TcpListener>) {
    for _ in 0..32 {
        let v4 = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = v4.local_addr().unwrap().port();
        match std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, port)) {
            Ok(v6) => return (port, vec![v4, v6]),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(err) if err.kind() == std::io::ErrorKind::AddrNotAvailable => {
                return (port, vec![v4]);
            }
            Err(err) => panic!("failed to bind IPv6 loopback listener on [::1]:{port}: {err}"),
        }
    }
    panic!("failed to bind matching IPv4 and IPv6 loopback listeners");
}

// Scenario: Start daemon while an unresponsive owner holds netsim.ini.lock
//   Given netsim.ini advertises a gRPC port that accepts TCP but never answers
//   And its owner still holds netsim.ini.lock
//   When I start netsimd in the same discovery directory
//   Then it evicts the stale lock and starts as Owner on a new port
//   And the evicted owner releasing its lock leaves the new netsim.ini intact
#[tokio::test]
async fn test_startup_evicts_stale_lock_of_unresponsive_owner() {
    let temp_dir =
        std::env::temp_dir().join(format!("netsim_stale_lock_{}", rand::random::<u32>()));
    std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

    let (dead_port, _wedged_listeners) = bind_wedged_loopback_listeners();

    let stale_ini = daemon::IniFile::new_for_dir(temp_dir.clone(), 1).unwrap();
    let Ok(daemon::IniFileAccess::Writer(stale_writer)) = stale_ini.try_acquire() else {
        panic!("Wedged owner should be Writer");
    };
    let mut stale_data = HashMap::new();
    stale_data.insert("pid".to_string(), std::process::id().to_string());
    stale_data.insert("grpc.port".to_string(), dead_port.to_string());
    let stale_guard = stale_writer.write(&stale_data).unwrap();

    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;

    // `new_with_args_in_dir` panics unless the daemon starts as Owner.
    let mut world = World::new_with_args_in_dir(temp_dir, args).await;
    world.when_spawn_daemon().await;

    assert_ne!(world.grpc_port, dead_port);
    assert!(!stale_guard.still_owns_lock());
    world.then_discovery_file_advertises_port(world.grpc_port);

    drop(stale_guard);
    world.then_discovery_file_advertises_port(world.grpc_port);
}

// Scenario: Start daemon when shared discovery directory advertises a port from
// another container's isolated network namespace
//   Given netsim.ini in a shared /tmp or TMPDIR advertises a gRPC port that is
//     not listening in the current network namespace
//   And the other container's netsimd still holds netsim.ini.lock
//   When I start netsimd in the same discovery directory
//   Then the 100 ms TCP liveness probe rejects the unreachable port
//   And netsimd evicts the cross-namespace lock and starts as Owner on a reachable port
#[tokio::test]
async fn test_startup_evicts_cross_namespace_unreachable_port_and_starts_daemon() {
    let temp_dir =
        std::env::temp_dir().join(format!("netsim_cross_ns_lock_{}", rand::random::<u32>()));
    std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

    let ephemeral_listener = std::net::TcpListener::bind("localhost:0").unwrap();
    let unreachable_port = ephemeral_listener.local_addr().unwrap().port();
    drop(ephemeral_listener);

    let foreign_ini = daemon::IniFile::new_for_dir(temp_dir.clone(), 1).unwrap();
    let Ok(daemon::IniFileAccess::Writer(foreign_writer)) = foreign_ini.try_acquire() else {
        panic!("Foreign container owner should be Writer");
    };
    let mut foreign_data = HashMap::new();
    foreign_data.insert("pid".to_string(), std::process::id().to_string());
    foreign_data.insert("grpc.port".to_string(), unreachable_port.to_string());
    let foreign_guard = foreign_writer.write(&foreign_data).unwrap();

    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;

    let mut world = World::new_with_args_in_dir(temp_dir, args).await;
    world.when_spawn_daemon().await;

    assert!(world.grpc_port != 0);
    assert!(!foreign_guard.still_owns_lock());
    world.then_discovery_file_advertises_port(world.grpc_port);
    assert!(common::util::ini_file::is_server_reachable(&format!("localhost:{}", world.grpc_port)));

    drop(foreign_guard);
    world.then_discovery_file_advertises_port(world.grpc_port);
}

// Scenario: Start daemon while a responsive owner holds netsim.ini.lock
//   Given a running Netsim Daemon
//   When I start another netsimd in the same discovery directory
//   Then it becomes a Client of the running daemon instead of evicting it
#[tokio::test]
async fn test_startup_joins_responsive_owner_as_client() {
    let mut world = World::new().await;
    world.when_spawn_daemon().await;

    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;

    match world.when_start_daemon_in_same_dir(args).await {
        daemon::StartUpMode::Client(config) => assert_eq!(config.grpc_port, world.grpc_port),
        _ => panic!("Expected StartUpMode::Client"),
    }
    world.then_discovery_file_advertises_port(world.grpc_port);
}

// Scenario: Another process holds netsim.ini.init.lock when the stale owner
// is first evicted
//   Given netsim.ini advertises a gRPC port that accepts TCP but never answers
//   And its owner still holds netsim.ini.lock
//   And another starter takes netsim.ini.init.lock as soon as the liveness
//     probe connects and keeps it past the probe deadline
//   When I start netsimd in the same discovery directory
//   Then its first eviction attempt is skipped rather than consumed
//   And it evicts the stale lock once netsim.ini.init.lock is released
//   And starts as Owner on a new port
#[tokio::test]
async fn test_startup_retries_eviction_after_busy_init_lock() {
    let temp_dir =
        std::env::temp_dir().join(format!("netsim_busy_init_lock_{}", rand::random::<u32>()));
    std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

    let (dead_port, wedged_listeners) = bind_wedged_loopback_listeners();

    let stale_ini = daemon::IniFile::new_for_dir(temp_dir.clone(), 1).unwrap();
    let Ok(daemon::IniFileAccess::Writer(stale_writer)) = stale_ini.try_acquire() else {
        panic!("Wedged owner should be Writer");
    };
    let mut stale_data = HashMap::new();
    stale_data.insert("pid".to_string(), std::process::id().to_string());
    stale_data.insert("grpc.port".to_string(), dead_port.to_string());
    let stale_guard = stale_writer.write(&stale_data).unwrap();

    // The probe connecting to the dead port is the first moment that is
    // provably after `try_acquire` released `netsim.ini.init.lock` and at
    // least 400 ms before `evict_stale_lock` runs. Hold the init lock from
    // then until both 400 ms HTTP/2 liveness probe attempts finish (and at
    // least 900 ms have elapsed) plus a 150 ms grace window so the first
    // eviction attempt deterministically finds it busy, then release it so the
    // retry succeeds.
    let init_lock_path = temp_dir.join("netsim.ini.init.lock");
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(0);
    let init_lock_holder = tokio::task::spawn_blocking(move || {
        for listener in &wedged_listeners {
            listener.set_nonblocking(true).unwrap();
        }
        let init_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&init_lock_path)
            .unwrap();
        ready_tx.send(()).unwrap();

        let mut deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut locked_at: Option<std::time::Instant> = None;
        let mut accepted_streams: Vec<(std::net::TcpStream, Option<std::time::Instant>, bool)> =
            Vec::new();
        let mut buf = [0u8; 256];

        let completed_http2_probes = loop {
            for listener in &wedged_listeners {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if locked_at.is_none() {
                                init_lock.lock().unwrap();
                                let now = std::time::Instant::now();
                                locked_at = Some(now);
                                deadline = now + Duration::from_secs(5);
                            }
                            stream.set_nonblocking(true).unwrap();
                            accepted_streams.push((stream, None, false));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(err) => panic!("accept on the dead port failed: {err}"),
                    }
                }
            }

            for (stream, preface_at, closed) in &mut accepted_streams {
                if *closed {
                    continue;
                }
                loop {
                    match std::io::Read::read(stream, &mut buf) {
                        Ok(n) if n > 0 => {
                            if preface_at.is_none() {
                                *preface_at = Some(std::time::Instant::now());
                            }
                        }
                        Ok(_) => {
                            *closed = true;
                            break;
                        }
                        Err(err)
                            if err.kind() == std::io::ErrorKind::WouldBlock
                                || err.kind() == std::io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            *closed = true;
                            break;
                        }
                    }
                }
            }

            // gRPC C-core keeps in-flight HTTP/2 handshake sockets open past a
            // short `wait_for_connected` deadline, so a 400 ms probe attempt is
            // complete once its HTTP/2 client preface has been observed for at
            // least 450 ms (or the peer closed the stream).
            let completed_http2_probes = accepted_streams
                .iter()
                .filter(|(_, preface_at, closed)| {
                    preface_at.is_some_and(|t| *closed || t.elapsed() >= Duration::from_millis(450))
                })
                .count();
            if let Some(locked_instant) = locked_at {
                if completed_http2_probes >= 2
                    && locked_instant.elapsed() >= Duration::from_millis(900)
                {
                    break completed_http2_probes;
                }
            }

            if std::time::Instant::now() >= deadline {
                break completed_http2_probes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };

        let probe_connected = locked_at.is_some();
        if probe_connected {
            std::thread::sleep(Duration::from_millis(150));
            // Unlock explicitly so the daemon's retry never observes a lazily
            // released LockFileEx lock on Windows.
            init_lock.unlock().unwrap();
            drop(init_lock);
        }
        // Keep the accepted probe connections and the dead port open (still
        // silent) until the test ends.
        (probe_connected, completed_http2_probes, accepted_streams, wedged_listeners)
    });
    ready_rx.recv().unwrap();

    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;

    // `new_with_args_in_dir` panics unless the daemon starts as Owner.
    let mut world = World::new_with_args_in_dir(temp_dir, args).await;
    world.when_spawn_daemon().await;

    let (probe_connected, completed_http2_probes, _accepted_streams, _wedged_listeners) =
        init_lock_holder.await.unwrap();
    assert!(probe_connected, "the dead port never saw the liveness probe connect");
    assert!(
        completed_http2_probes >= 2,
        "expected 2 completed HTTP/2 liveness probes before releasing init lock, got {completed_http2_probes}"
    );
    assert_ne!(world.grpc_port, dead_port);
    assert!(!stale_guard.still_owns_lock());
    world.then_discovery_file_advertises_port(world.grpc_port);
    drop(stale_guard);
}

// Scenario: WebSocket with Laird BL654 preset applies buffer size (b/573454032, b/560823435)
//   Given a running Netsim Daemon with WebSocket enabled and a connected BT WebSocket client
//   When an initial Text JSON chip-config frame sets preset "laird_bl654" and HCI LE Read Buffer Size is queried
//   Then the controller reports LAIRD_BL654 buffer size (512 bytes / 0x0200, 4 packets / 0x04)
#[tokio::test]
async fn test_websocket_bt_properties_laird_bl654_preset_buffer_size() {
    let mut world = World::new_with_websocket().await;
    world.when_spawn_daemon().await;
    world.when_connect_websocket("/v1/websocket/bt?name=ws-laird").await;
    world.when_send_websocket_text(r#"{"preset":"laird_bl654"}"#).await;

    world.when_send_websocket_binary(&[0x01, 0x03, 0x0c, 0x00]).await;
    world.then_websocket_receives_binary(&[0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).await;

    // LAIRD_BL654: 512 bytes (0x0200) and 4 packets (0x04)
    world.when_send_websocket_binary(&[0x01, 0x02, 0x20, 0x00]).await;
    world
        .then_websocket_receives_binary(&[
            0x04, 0x0e, 0x07, 0x01, 0x02, 0x20, 0x00, 0x00, 0x02, 0x04,
        ])
        .await;
}

// Scenario: WebSocket with default binary-only streaming config buffer size
//   Given a running Netsim Daemon with WebSocket enabled and a connected BT WebSocket client
//   When binary HCI commands are streamed directly without an initial Text config frame
//   Then the controller reports DEFAULT buffer size (27 bytes / 0x001b, 20 packets / 0x14)
#[tokio::test]
async fn test_websocket_bt_properties_binary_only_default_buffer_size() {
    let mut world = World::new_with_websocket().await;
    world.when_spawn_daemon().await;
    world.when_connect_websocket("/v1/websocket/bt?name=ws-default").await;

    world.when_send_websocket_binary(&[0x01, 0x03, 0x0c, 0x00]).await;
    world.then_websocket_receives_binary(&[0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).await;

    // DEFAULT: 27 bytes (0x001b) and 20 packets (0x14)
    world.when_send_websocket_binary(&[0x01, 0x02, 0x20, 0x00]).await;
    world
        .then_websocket_receives_binary(&[
            0x04, 0x0e, 0x07, 0x01, 0x02, 0x20, 0x00, 0x1b, 0x00, 0x14,
        ])
        .await;
}

// Scenario: WebSocket disabling CIS feature clears feature bits
//   Given a running Netsim Daemon with WebSocket enabled and a connected BT WebSocket client
//   When an initial Text JSON chip-config frame disables le_connected_isochronous_stream
//   Then HCI LE Read Local Supported Features reports the CIS feature bits cleared
#[tokio::test]
async fn test_websocket_bt_properties_disable_cis_feature() {
    let mut world = World::new_with_websocket().await;
    world.when_spawn_daemon().await;
    world.when_connect_websocket("/v1/websocket/bt?name=ws-cis").await;
    world
        .when_send_websocket_text(r#"{"features":{"le_connected_isochronous_stream":false}}"#)
        .await;

    world.when_send_websocket_binary(&[0x01, 0x03, 0x0c, 0x00]).await;
    world.then_websocket_receives_binary(&[0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).await;

    world.when_send_websocket_binary(&[0x01, 0x03, 0x20, 0x00]).await;
    world.then_websocket_receives_le_features_with_cis_cleared().await;
}

// Scenario: HCI and Rootcanal control servers fall back to ephemeral ports and
// record them in netsim.ini when default ports are already in use
//   Given the default hci_port (6402 + instance - 1) and test_port (7500 + instance - 1) are occupied
//   When netsimd starts without explicit --hci-port or --test-port overrides
//   Then netsimd falls back to OS-assigned ephemeral ports and writes hci.port (and test.port) to netsim.ini
#[tokio::test]
async fn test_daemon_hci_and_test_port_ephemeral_fallback_recorded_in_ini() {
    let instance = 200 + (rand::random::<u16>() % 200);
    let default_hci_port = common::util::os_utils::get_hci_port(0, instance - 1) as u16;
    let _occupied_hci = common::util::net::bind_tcp_loopback(default_hci_port).unwrap();
    #[cfg(feature = "cuttlefish")]
    let default_test_port = 7500 + instance - 1;
    #[cfg(feature = "cuttlefish")]
    let _occupied_test = common::util::net::bind_tcp_loopback(default_test_port).unwrap();

    let mut args = daemon::Args::default();
    args.logtostderr = true;
    args.no_shutdown = true;
    args.instance = Some(instance);

    let world = World::new_with_args(args).await;

    world.then_ini_records_ephemeral_hci_and_test_ports(
        instance,
        default_hci_port,
        #[cfg(feature = "cuttlefish")]
        default_test_port,
    );
}

const TEST_BT_MAC: &str = "aa:bb:cc:dd:ee:01";
const TEST_BEACONS: [&str; 2] = ["gDevice-beacon-1", "gDevice-beacon-2"];

fn bt_chips(name: &str) -> Vec<netsim_proto::model::ChipCreate> {
    vec![World::make_bluetooth_chip(name, TEST_BT_MAC)]
}

// Scenario: Default daemon launch spawns builtin test beacons only on Cuttlefish builds
#[tokio::test]
async fn test_default_test_beacons_match_platform() {
    // Given a daemon launched with --no-shutdown and no beacon CLI flags
    let mut world = World::new_with_cli_args(&["--no-shutdown"]).await;
    // Then builtin test beacons are present on Cuttlefish and absent otherwise
    if cfg!(feature = "cuttlefish") {
        world.then_device_list_contains_by_name(TEST_BEACONS[0]).await;
        world.then_device_list_contains_by_name(TEST_BEACONS[1]).await;
    } else {
        world.then_device_list_does_not_contain_by_name(TEST_BEACONS[0]).await;
        world.then_device_list_does_not_contain_by_name(TEST_BEACONS[1]).await;
    }
}

// Scenario: --no-test-beacons suppresses startup beacons and overrides --test-beacons
#[tokio::test]
async fn test_no_test_beacons_overrides_test_beacons() {
    // Given a daemon launched with --no-shutdown and --test-beacons followed by --no-test-beacons
    let mut world =
        World::new_with_cli_args(&["--no-shutdown", "--test-beacons", "--no-test-beacons"]).await;
    // Then neither builtin test beacon is registered
    world.then_device_list_does_not_contain_by_name(TEST_BEACONS[0]).await;
    world.then_device_list_does_not_contain_by_name(TEST_BEACONS[1]).await;
}

// Scenario: Trailing --test-beacons overrides an earlier --no-test-beacons flag
#[tokio::test]
async fn test_test_beacons_overrides_no_test_beacons() {
    // Given a daemon launched with --no-shutdown and --no-test-beacons followed by --test-beacons
    let mut world =
        World::new_with_cli_args(&["--no-shutdown", "--no-test-beacons", "--test-beacons"]).await;
    // Then both builtin test beacons are registered
    world.then_device_list_contains_by_name(TEST_BEACONS[0]).await;
    world.then_device_list_contains_by_name(TEST_BEACONS[1]).await;
}

// Scenario: Default daemon mode allows two Bluetooth devices with the same MAC address
#[tokio::test]
async fn test_default_allows_duplicate_bluetooth_mac() {
    // Given a daemon launched with --no-shutdown and without --disable-address-reuse
    let mut world = World::new_with_cli_args(&["--no-shutdown"]).await;
    // When two Bluetooth devices reuse the same MAC address
    let id1 = world.when_create_device_with_chips("BtReuse1", bt_chips("bt0")).await;
    let id2 = world.when_create_device_with_chips("BtReuse2", bt_chips("bt1")).await;
    // Then both devices are registered
    world.then_device_list_contains(id1, "BtReuse1").await;
    world.then_device_list_contains(id2, "BtReuse2").await;
}

// Scenario: --disable-address-reuse rejects a second Bluetooth device reusing an active MAC
#[tokio::test]
async fn test_disable_address_reuse_rejects_duplicate_bluetooth_mac() {
    // Given --no-shutdown, --disable-address-reuse, and one registered Bluetooth device
    let mut world = World::new_with_cli_args(&["--no-shutdown", "--disable-address-reuse"]).await;
    let id1 = world.when_create_device_with_chips("BtStrict1", bt_chips("bt0")).await;
    // When a second Bluetooth device reuses the same MAC address
    let res = world.when_try_create_device_with_chips("BtStrict2", bt_chips("bt1")).await;
    // Then CreateDevice fails and only the first device remains registered
    World::then_rpc_error_contains(res, "address already in use");
    world.then_device_list_contains(id1, "BtStrict1").await;
    world.then_device_list_does_not_contain_by_name("BtStrict2").await;
}

const DEFAULT_SLIRP_DNS_V4: IpAddr = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
const TEST_DNS_V4: &str = "192.0.2.53";
const TEST_DNS_V6: &str = "2001:db8::53";

// Scenario: Default daemon launch configures backend-default SlirpActor DNS servers
#[tokio::test]
async fn test_default_host_dns_reports_backend_default_slirp_dns() {
    // Given a daemon launched with --no-shutdown and no --host-dns flag
    let mut world = World::new_with_cli_args(&["--no-shutdown"]).await;
    // When the daemon is spawned
    world.when_spawn_daemon().await;
    // Then SlirpActor reports [8.8.8.8] on Native and an empty list on CFfi
    match slirp_actor::SlirpBackend::default() {
        slirp_actor::SlirpBackend::Native => {
            world.then_slirp_configured_dns_servers_are(&[DEFAULT_SLIRP_DNS_V4]).await;
        }
        slirp_actor::SlirpBackend::CFfi => {
            world.then_slirp_configured_dns_servers_are(&[]).await;
        }
    }
}

// Scenario: --host-dns configures SlirpActor DNS servers and drops invalid entries
#[tokio::test]
async fn test_host_dns_cli_flag_configures_slirp_and_drops_invalid() {
    // Given a daemon launched with --no-shutdown and --host-dns with valid and invalid entries
    let host_dns_flag = format!("--host-dns={TEST_DNS_V4}, {TEST_DNS_V6}, badhost:notaport");
    let mut world = World::new_with_cli_args(&["--no-shutdown", &host_dns_flag]).await;
    // When the daemon is spawned
    world.when_spawn_daemon().await;
    // Then only the valid IPv4 and IPv6 DNS servers are configured
    world
        .then_slirp_configured_dns_servers_are(&[
            TEST_DNS_V4.parse().unwrap(),
            TEST_DNS_V6.parse().unwrap(),
        ])
        .await;
}

// Scenario: Default daemon launch disables host mDNS forwarding in WifiActor
#[tokio::test]
async fn test_default_disables_host_mdns_forwarding() {
    // Given
    let mut world = World::new_with_cli_args(&["--no-shutdown"]).await;
    // When
    world.when_spawn_daemon().await;
    // Then
    world.then_host_mdns_forwarding_enabled(false).await;
}

// Scenario: --forward-host-mdns enables host mDNS forwarding in WifiActor
#[tokio::test]
async fn test_forward_host_mdns_cli_flag_enables_wifi_actor_forwarding() {
    // Given
    let mut world = World::new_with_cli_args(&["--no-shutdown", "--forward-host-mdns"]).await;
    // When
    world.when_spawn_daemon().await;
    // Then
    world.then_host_mdns_forwarding_enabled(true).await;
}

// Scenario: Explicit --tcp-port bind conflict fails daemon startup, leaves no netsim.ini, and releases hci/ws ports
#[tokio::test]
async fn test_explicit_tcp_port_bind_conflict_fails_startup_without_ini() {
    // Given an occupied IPv4 loopback TCP port and free explicit hci and ws ports
    let (_occupied, tcp_port) = World::given_occupied_loopback_port();
    let (hci_probe, hci_port) = World::given_occupied_loopback_port();
    let (ws_probe, ws_port) = World::given_occupied_loopback_port();
    drop((hci_probe, ws_probe));
    // When netsimd starts with --tcp-port set to that occupied port
    let (discovery_dir, result) =
        World::when_daemon_starts_with_tcp_port(hci_port, ws_port, tcp_port).await;
    // Then startup fails with InitializationError, leaves no netsim.ini, and releases hci/ws ports
    World::then_startup_failed_with_init_error_without_ini(discovery_dir.path(), result, tcp_port);
    World::then_loopback_ports_are_rebindable(&[hci_port, ws_port]);
}

// Scenario: NETSIM_TCP_PORT bind conflict fails daemon startup and leaves no netsim.ini
#[test]
fn test_netsim_tcp_port_env_bind_conflict_fails_startup_without_ini() {
    // Given an occupied IPv4 loopback TCP port
    let (_occupied, port) = World::given_occupied_loopback_port();
    // When an isolated netsimd child starts with NETSIM_TCP_PORT set to that port
    let Some(output) = World::when_run_child_tcp_env_bind_conflict_probe(
        module_path!(),
        "test_netsim_tcp_port_env_bind_conflict_fails_startup_without_ini",
        port,
    ) else {
        return;
    };
    // Then child startup fails with InitializationError and leaves no netsim.ini file
    output.then_discovery_dir_has_no_ini_file();
}

// Scenario: Default startup without explicit TCP port preserves platform tcp.port policy
#[test]
fn test_default_startup_without_tcp_port_preserves_platform_tcp_policy() {
    // Given an isolated child process with NETSIM_TCP_PORT scrubbed and tcp_port unset
    // When netsimd starts as Owner
    // Then Cuttlefish records a non-zero tcp.port in netsim.ini while standard omits tcp.port
    World::when_run_isolated_owner(
        module_path!(),
        "test_default_startup_without_tcp_port_preserves_platform_tcp_policy",
        &["-l", "--no-shutdown"],
        World::then_child_ini_records_platform_tcp_policy,
    );
}

const IDLE_SHUTDOWN_TIMEOUT_MS: u64 = 10_000;

fn assert_distinct_valid_mac_pair(pair: &[String], expected: &str) {
    let [first, second] = pair else {
        panic!("expected 2 emulators, got {pair:?}");
    };
    assert_ne!(first, second);
    assert!(pair.iter().any(|m| m == expected), "missing {expected} in {pair:?}");
    assert!(pair.iter().all(|m| daemon::is_valid_mac_address(m)), "invalid MAC in {pair:?}");
}

// Scenario: Concurrent duplicate emulators get distinct MACs and reclaim on reboot
#[tokio::test]
async fn test_concurrent_duplicate_bt_emulators_get_distinct_macs_and_reclaim_on_reboot() {
    // Given a default-mode daemon and one live emulator
    let mut w = World::new_with_cli_args(&["--no-shutdown"]).await;
    w.when_spawn_daemon().await;
    let e1 = w.when_connect_bt_emu("Pixel_9_dup_mac").await;
    let mac1 = w.then_grpc_bt_addresses_for("Pixel_9_dup_mac", 1).await.pop().unwrap();
    // When a second emulator with the same name connects concurrently
    let _e2 = w.when_connect_bt_emu("Pixel_9_dup_mac").await;
    let pair = w.then_grpc_bt_addresses_for("Pixel_9_dup_mac", 2).await;
    // Then both emulators stay connected with valid, distinct Bluetooth MACs
    assert_distinct_valid_mac_pair(&pair, &mac1);
    let mac2 = pair.iter().find(|m| m.as_str() != mac1).unwrap().clone();
    // When the first emulator disconnects and a replacement connects
    drop(e1);
    assert_eq!(w.then_grpc_bt_addresses_for("Pixel_9_dup_mac", 1).await, vec![mac2]);
    let _e3 = w.when_connect_bt_emu("Pixel_9_dup_mac").await;
    // Then the reconnecting emulator reclaims the released primary MAC
    assert_eq!(w.then_grpc_bt_addresses_for("Pixel_9_dup_mac", 2).await, pair);
}

// Scenario: AVD MACs persist across graceful idle shutdown and reverse-order restart
#[tokio::test]
async fn test_bt_mac_persists_across_daemon_restart_in_reverse_order() {
    // Given an AVD root with Phone (.avd directory) and Watch (.ini pointer) plus a daemon
    let root = tempfile::tempdir().unwrap();
    let avd_a = root.path().join("Phone.avd");
    let avd_b = root.path().join("Watch.avd");
    let ini_b = root.path().join("Watch.ini");
    std::fs::create_dir_all(&avd_a).unwrap();
    std::fs::create_dir_all(&avd_b).unwrap();
    std::fs::write(&ini_b, format!("path={}\n", avd_b.display())).unwrap();
    let (path_a, path_b) = (avd_a.to_str().unwrap(), ini_b.to_str().unwrap());

    let mut w1 = World::new_with_cli_args(&["--disable-address-reuse"]).await;
    w1.when_spawn_daemon().await;

    // When Phone then Watch connect, disconnect, and the daemon shuts down on idle
    let a1 = w1.when_connect_bt_emu_with_avd_path("Phone", path_a).await;
    let mac_a = w1.then_grpc_bt_addresses_for("Phone", 1).await.pop().unwrap();
    let b1 = w1.when_connect_bt_emu_with_avd_path("Watch", path_b).await;
    let mac_b = w1.then_grpc_bt_addresses_for("Watch", 1).await.pop().unwrap();
    assert!(daemon::is_valid_mac_address(&mac_a) && daemon::is_valid_mac_address(&mac_b));
    assert_ne!(mac_a, mac_b);
    drop((a1, b1));
    w1.then_daemon_shutdown(IDLE_SHUTDOWN_TIMEOUT_MS).await;

    // Then both distinct MACs are flushed to their respective netsim.ini files
    assert_eq!(
        std::fs::read_to_string(avd_a.join("netsim.ini")).unwrap(),
        format!("bluetooth.address = {mac_a}\n")
    );
    assert_eq!(
        std::fs::read_to_string(avd_b.join("netsim.ini")).unwrap(),
        format!("bluetooth.address = {mac_b}\n")
    );

    // When a fresh daemon starts and Watch reconnects before Phone
    let mut w2 = World::new_with_cli_args(&["--disable-address-reuse"]).await;
    w2.when_spawn_daemon().await;
    let b2 = w2.when_connect_bt_emu_with_avd_path("Watch", path_b).await;

    // Then Watch and Phone each reclaim their original persisted MACs
    assert_eq!(w2.then_grpc_bt_addresses_for("Watch", 1).await, vec![mac_b]);
    let a2 = w2.when_connect_bt_emu_with_avd_path("Phone", path_a).await;
    assert_eq!(w2.then_grpc_bt_addresses_for("Phone", 1).await, vec![mac_a]);
    drop((b2, a2));
    w2.then_daemon_shutdown(IDLE_SHUTDOWN_TIMEOUT_MS).await;
}

// Scenario: Wiped AVD skips offline sibling AVD MAC across daemon restart
#[tokio::test]
async fn test_wiped_avd_skips_offline_sibling_mac_across_restart() {
    // Given an AVD root with Phone and a wiped Tablet AVD, where Phone persists a MAC and exits
    let root = tempfile::tempdir().unwrap();
    let avd_a = root.path().join("Phone.avd");
    let avd_c = root.path().join("Tablet.avd");
    std::fs::create_dir_all(&avd_a).unwrap();
    std::fs::create_dir_all(&avd_c).unwrap();

    let mut w1 = World::new_with_cli_args(&["--disable-address-reuse"]).await;
    w1.when_spawn_daemon().await;
    let a1 = w1.when_connect_bt_emu_with_avd_path("Phone", avd_a.to_str().unwrap()).await;
    let mac_a = w1.then_grpc_bt_addresses_for("Phone", 1).await.pop().unwrap();
    drop(a1);
    w1.then_daemon_shutdown(IDLE_SHUTDOWN_TIMEOUT_MS).await;

    // When Tablet connects to a fresh daemon while Phone is offline, then Phone reconnects
    let mut w2 = World::new_with_cli_args(&["--disable-address-reuse"]).await;
    w2.when_spawn_daemon().await;
    let c2 = w2.when_connect_bt_emu_with_avd_path("Tablet", avd_c.to_str().unwrap()).await;
    let mac_c = w2.then_grpc_bt_addresses_for("Tablet", 1).await.pop().unwrap();

    // Then Tablet gets a distinct MAC while Phone keeps its persisted MAC and Tablet persists
    assert!(daemon::is_valid_mac_address(&mac_c));
    assert_ne!(mac_c, mac_a);
    let a2 = w2.when_connect_bt_emu_with_avd_path("Phone", avd_a.to_str().unwrap()).await;
    assert_eq!(w2.then_grpc_bt_addresses_for("Phone", 1).await, vec![mac_a]);
    drop((c2, a2));
    w2.then_daemon_shutdown(IDLE_SHUTDOWN_TIMEOUT_MS).await;
    assert_eq!(
        std::fs::read_to_string(avd_c.join("netsim.ini")).unwrap(),
        format!("bluetooth.address = {mac_c}\n")
    );
}

// Scenario: Concurrent shared-AVD emulators get distinct MACs without overwriting netsim.ini
#[tokio::test]
async fn test_concurrent_shared_avd_bt_emulators_preserve_netsim_ini() {
    // Given an AVD with a persisted MAC in netsim.ini and a running daemon
    let (dir, persisted) = (tempfile::tempdir().unwrap(), "BB:BB:BB:00:30:01");
    let avd = dir.path().join("Pixel_8_shared.avd");
    let ini = format!("bluetooth.address = {persisted}\n");
    std::fs::create_dir_all(&avd).unwrap();
    std::fs::write(avd.join("netsim.ini"), &ini).unwrap();
    let mut w = World::new_with_cli_args(&["--disable-address-reuse"]).await;
    w.when_spawn_daemon().await;

    // When two emulators connect concurrently using the same AVD path
    let path = avd.to_str().unwrap();
    let e1 = w.when_connect_bt_emu_with_avd_path("Pixel_8_shared", path).await;
    assert_eq!(w.then_grpc_bt_addresses_for("Pixel_8_shared", 1).await, vec![persisted]);
    let e2 = w.when_connect_bt_emu_with_avd_path("Pixel_8_shared", path).await;
    let pair = w.then_grpc_bt_addresses_for("Pixel_8_shared", 2).await;

    // Then both stay connected with distinct valid MACs and netsim.ini is unchanged after shutdown
    assert_distinct_valid_mac_pair(&pair, persisted);
    drop((e1, e2));
    w.then_daemon_shutdown(IDLE_SHUTDOWN_TIMEOUT_MS).await;
    assert_eq!(std::fs::read_to_string(avd.join("netsim.ini")).unwrap(), ini);
}
