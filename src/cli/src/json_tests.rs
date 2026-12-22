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

use std::{
    env,
    ffi::OsString,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, ExitCode, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use clap::{CommandFactory, Parser};
use netsim_model::{Chip, ChipId, ChipKind, Device, DeviceInfo};
use netsim_proto::nfc_service::GetStatusResponse;
use netsim_rest_api::{
    CaptureInfo, ErrorResponse, ListCaptureResponse, ListDeviceResponse, RestError, RpcStatus,
    VersionResponse,
};

use crate::{
    CliEnv,
    args::{Command, NetsimArgs},
    error::Error,
    nfc::display::write_status as write_nfc_status,
    run_cli,
};

const SUBPROCESS_MODE_ENV: &str = "NETSIM_CLI_JSON_SUBPROCESS_MODE";

/// RAII guard to clean up a temporary test directory on Drop even on panic.
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let path = env::temp_dir().join(format!("{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct FlushRecordingWriter {
    buf: Vec<u8>,
    flushed_chunks: Vec<Vec<u8>>,
}

impl Write for FlushRecordingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushed_chunks.push(std::mem::take(&mut self.buf));
        Ok(())
    }
}

struct BrokenPipeWriter {
    lines_before_pipe_close: usize,
    written: Vec<u8>,
}

impl Write for BrokenPipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.lines_before_pipe_close == 0 {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        let mut accepted = 0;
        for &byte in buf {
            self.written.push(byte);
            accepted += 1;
            if byte == b'\n' {
                self.lines_before_pipe_close -= 1;
                if self.lines_before_pipe_close == 0 {
                    break;
                }
            }
        }
        Ok(accepted)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailingWriter(io::ErrorKind);

impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(self.0))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn sample_device() -> Device {
    Device {
        id: 11,
        name: "Pixel_9".to_string(),
        device_info: Some(DeviceInfo {
            adb_serial: "emulator-5554".to_string(),
            ..Default::default()
        }),
        chips: vec![Chip {
            id: 101,
            kind: ChipKind::BLUETOOTH,
            name: "bt-chip".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn sample_capture() -> CaptureInfo {
    CaptureInfo {
        chip_id: ChipId(1001),
        chip_kind: ChipKind::BLUETOOTH,
        device_name: "Pixel_9".to_string(),
        adb_serial: "emulator-5554".to_string(),
        enabled: true,
        valid: true,
        records_written: 42,
        bytes_written: 4096,
        seconds: 1_700_000_000,
        nanos: 123_000,
        filepath: None,
    }
}

struct CliOutput {
    exit_code: ExitCode,
    stdout: String,
    stderr: String,
}

fn os_args(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn run_with_lookups_and_writer(
    args: &[&str],
    http_server: &dyn Fn(u16) -> Option<String>,
    grpc_server: &dyn Fn(u16) -> Option<String>,
    out: &mut impl Write,
) -> (ExitCode, String) {
    let cli_env = CliEnv { http_server, grpc_server, poll_interval: Duration::ZERO };
    let mut stderr = Vec::new();
    let exit_code = run_cli(os_args(args), out, &mut stderr, &cli_env);
    (exit_code, String::from_utf8(stderr).unwrap())
}

fn run_with_lookups(
    args: &[&str],
    http_server: &dyn Fn(u16) -> Option<String>,
    grpc_server: &dyn Fn(u16) -> Option<String>,
) -> CliOutput {
    let mut stdout = Vec::new();
    let (exit_code, stderr) =
        run_with_lookups_and_writer(args, http_server, grpc_server, &mut stdout);
    CliOutput { exit_code, stdout: String::from_utf8(stdout).unwrap(), stderr }
}

fn run_with_http_addr(args: &[&str], http_addr: Option<&str>) -> CliOutput {
    let addr = http_addr.map(str::to_string);
    let http_lookup = |_: u16| addr.clone();
    let grpc_lookup = |_: u16| -> Option<String> { None };
    run_with_lookups(args, &http_lookup, &grpc_lookup)
}

fn run_with_writer(
    args: &[&str],
    http_addr: Option<&str>,
    out: &mut impl Write,
) -> (ExitCode, String) {
    let addr = http_addr.map(str::to_string);
    let http_lookup = |_: u16| addr.clone();
    let grpc_lookup = |_: u16| -> Option<String> { None };
    run_with_lookups_and_writer(args, &http_lookup, &grpc_lookup, out)
}

fn parse_single_line_error(stderr: &str) -> ErrorResponse {
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 compact JSON error line, got: {stderr:?}");
    serde_json::from_str(lines[0]).unwrap_or_else(|e| panic!("invalid error JSON {stderr:?}: {e}"))
}

fn assert_json_error(
    res: &CliOutput,
    exit_code: ExitCode,
    code: i64,
    status: RpcStatus,
    needle: Option<&str>,
) {
    assert_eq!(res.exit_code, exit_code);
    assert_eq!(res.stdout, "");
    let err = parse_single_line_error(&res.stderr);
    assert_eq!(err.error.code, code);
    assert_eq!(err.error.status, status);
    if let Some(expected) = needle {
        assert!(err.error.message.contains(expected), "expected {expected:?} in {:?}", err.error);
    }
}

fn assert_early_rejections(cases: &[(&[&str], &str)], code: i64, status: RpcStatus) {
    let forbidden = |_: u16| -> Option<String> {
        panic!("discovery must not run for early {code} rejections");
    };
    let cli_env =
        CliEnv { http_server: &forbidden, grpc_server: &forbidden, poll_interval: Duration::ZERO };
    for &(argv, expected) in cases {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let exit_code = run_cli(os_args(argv), &mut stdout, &mut stderr, &cli_env);
        assert_eq!(exit_code, ExitCode::FAILURE, "failed for {argv:?}");
        assert_eq!(stdout, b"", "expected empty stdout for {argv:?}");
        let err = parse_single_line_error(&String::from_utf8(stderr).unwrap());
        assert_eq!(err.error.code, code, "wrong code for {argv:?}");
        assert_eq!(err.error.status, status, "wrong status for {argv:?}");
        assert!(
            err.error.message.contains(expected),
            "expected {expected:?} in {:?} for {argv:?}",
            err.error.message
        );
    }
}

fn run_subprocess_json_devices(test_name: &str, mode: &str, tmpdir: &Path) -> String {
    let output = ProcessCommand::new(env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .stdin(Stdio::null())
        .env(SUBPROCESS_MODE_ENV, mode)
        .env("TMPDIR", tmpdir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stderr).unwrap()
}

fn maybe_run_child(mode: &str, argv: &[&str]) -> bool {
    if env::var(SUBPROCESS_MODE_ENV).as_deref() != Ok(mode) {
        return false;
    }
    let mut stdout = Vec::new();
    let code = run_cli(os_args(argv), &mut stdout, &mut io::stderr(), &CliEnv::default());
    assert_eq!(code, ExitCode::FAILURE);
    assert_eq!(stdout, b"");
    true
}

#[test]
fn test_duplicate_json_flags_removed() {
    NetsimArgs::command().debug_assert();
    assert!(NetsimArgs::try_parse_from(["netsim", "devices", "--json"]).unwrap().json);
    assert!(NetsimArgs::try_parse_from(["netsim", "nfc", "list", "--json"]).unwrap().json);
}

fn run_with_single_ok(argv: &[&str], body: &str) -> CliOutput {
    let server = StubHttpServer::start_one("200 OK", body);
    let res = run_with_http_addr(argv, Some(server.addr()));
    if res.exit_code == ExitCode::SUCCESS {
        server.join();
    }
    res
}

fn assert_continuous_flush_and_poll3_error(argv: &[&str], ok_body: &str) {
    let err_body =
        r#"{"error":{"code":503,"message":"daemon shutting down","status":"UNAVAILABLE"}}"#;
    let server = StubHttpServer::start(&[
        ("200 OK", ok_body),
        ("200 OK", ok_body),
        ("503 Service Unavailable", err_body),
    ]);
    let mut out = FlushRecordingWriter::default();
    let (code, stderr) = run_with_writer(argv, Some(server.addr()), &mut out);
    assert_eq!(code, ExitCode::FAILURE);
    server.join();
    assert!(out.buf.is_empty(), "expected no unflushed bytes, got: {:?}", out.buf);
    let chunks: Vec<String> =
        out.flushed_chunks.into_iter().map(|chunk| String::from_utf8(chunk).unwrap()).collect();
    let expected_line = format!("{ok_body}\n");
    assert_eq!(chunks, [expected_line.as_str(), expected_line.as_str()]);
    let err = parse_single_line_error(&stderr);
    assert_eq!(err.error.code, 503);
    assert_eq!(err.error.status, RpcStatus::Unavailable);
}

fn assert_continuous_broken_pipe_exits_zero(
    argv: &[&str],
    ok_body: &str,
    lines_before_close: usize,
    expected_written: &str,
) {
    let server = StubHttpServer::start(&[("200 OK", ok_body), ("200 OK", ok_body)]);
    let mut out = BrokenPipeWriter { lines_before_pipe_close: lines_before_close, written: vec![] };
    let (code, stderr) = run_with_writer(argv, Some(server.addr()), &mut out);
    assert_eq!(code, ExitCode::SUCCESS);
    server.join();
    assert_eq!(String::from_utf8(out.written).unwrap(), expected_written);
    assert_eq!(stderr, "");
}

#[test]
fn test_global_json_flag_before_subcommand() {
    let body = serde_json::to_string(&VersionResponse { version: "0.3.92".to_string() }).unwrap();
    let res = run_with_single_ok(&["netsim", "--json", "version"], &body);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert_eq!(res.stdout, "{\"version\":\"0.3.92\"}\n");
    assert_eq!(res.stderr, "");
}

#[test]
fn test_global_json_flag_after_subcommand() {
    let body = serde_json::to_string(&VersionResponse { version: "0.3.92".to_string() }).unwrap();
    let res = run_with_single_ok(&["netsim", "version", "--json"], &body);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert_eq!(res.stdout, "{\"version\":\"0.3.92\"}\n");
    assert_eq!(res.stderr, "");
}

#[test]
fn test_devices_json_byte_compatible() {
    let body =
        serde_json::to_string(&ListDeviceResponse { devices: vec![sample_device()] }).unwrap();
    let res = run_with_single_ok(&["netsim", "devices", "--json"], &body);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert_eq!(res.stdout, format!("{body}\n"));
    assert_eq!(res.stderr, "");
}

#[test]
fn test_nfc_list_json_compact_single_line_array() {
    let mut chip = netsim_proto::model::Chip::new();
    chip.id = 7;
    chip.name = "nfc-chip".to_string();
    let mut nfc = netsim_proto::model::chip::Radio::new();
    nfc.state = Some(true);
    chip.set_nfc(nfc);
    let mut resp = GetStatusResponse::new();
    resp.chips.push(chip);

    let mut out = Vec::new();
    write_nfc_status(&mut out, &resp, true).unwrap();
    let stdout = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 compact line, got: {stdout:?}");
    let arr: Vec<serde_json::Value> = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["chip_id"], 7);
    assert_eq!(arr[0]["name"], "nfc-chip");
    assert_eq!(arr[0]["power"], "ON");
}

#[test]
fn test_capture_list_json_emits_ten_fields_with_separate_serial() {
    let body =
        serde_json::to_string(&ListCaptureResponse { captures: vec![sample_capture()] }).unwrap();
    let res = run_with_single_ok(&["netsim", "capture", "list", "--json"], &body);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert_eq!(res.stderr, "");
    let parsed: serde_json::Value = serde_json::from_str(res.stdout.trim()).unwrap();
    let cap = &parsed["captures"][0];
    assert_eq!(cap.as_object().unwrap().len(), 10);
    assert_eq!(cap["chip_id"], 1001);
    assert_eq!(cap["chip_kind"], "BLUETOOTH");
    assert_eq!(cap["device_name"], "Pixel_9");
    assert_eq!(cap["adb_serial"], "emulator-5554");
    assert_eq!(cap["enabled"], true);
    assert_eq!(cap["valid"], true);
    assert_eq!(cap["records_written"], 42);
    assert_eq!(cap["bytes_written"], 4096);
    assert_eq!(cap["seconds"], 1_700_000_000);
    assert_eq!(cap["nanos"], 123_000);
}

#[test]
fn test_capture_list_json_empty_match() {
    let body =
        serde_json::to_string(&ListCaptureResponse { captures: vec![sample_capture()] }).unwrap();
    let res = run_with_single_ok(&["netsim", "capture", "list", "none", "--json"], &body);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert_eq!(res.stdout, "{\"captures\":[]}\n");
    assert_eq!(res.stderr, "");
}

#[test]
fn test_devices_continuous_json_flushes_and_fails_on_poll_three() {
    let body =
        serde_json::to_string(&ListDeviceResponse { devices: vec![sample_device()] }).unwrap();
    assert_continuous_flush_and_poll3_error(&["netsim", "devices", "-c", "--json"], &body);
}

#[test]
fn test_devices_continuous_json_broken_pipe_exits_zero() {
    let body =
        serde_json::to_string(&ListDeviceResponse { devices: vec![sample_device()] }).unwrap();
    assert_continuous_broken_pipe_exits_zero(
        &["netsim", "devices", "-c", "--json"],
        &body,
        1,
        &format!("{body}\n"),
    );
}

#[test]
fn test_devices_continuous_text_broken_pipe_exits_zero() {
    let body =
        serde_json::to_string(&ListDeviceResponse { devices: vec![sample_device()] }).unwrap();
    assert_continuous_broken_pipe_exits_zero(
        &["netsim", "devices", "-c"],
        &body,
        1,
        "Pixel_9 (emulator-5554) \n",
    );
}

#[test]
fn test_capture_list_continuous_json_flushes_and_fails_on_poll_three() {
    let body =
        serde_json::to_string(&ListCaptureResponse { captures: vec![sample_capture()] }).unwrap();
    assert_continuous_flush_and_poll3_error(&["netsim", "capture", "list", "-c", "--json"], &body);
}

#[test]
fn test_capture_list_continuous_json_broken_pipe_exits_zero() {
    let body =
        serde_json::to_string(&ListCaptureResponse { captures: vec![sample_capture()] }).unwrap();
    assert_continuous_broken_pipe_exits_zero(
        &["netsim", "capture", "list", "-c", "--json"],
        &body,
        1,
        &format!("{body}\n"),
    );
}

#[test]
fn test_capture_list_continuous_text_broken_pipe_exits_zero() {
    let body =
        serde_json::to_string(&ListCaptureResponse { captures: vec![sample_capture()] }).unwrap();
    let expected = concat!(
        "List of Captures:\n",
        "Device Name             | Chip Kind   | State    | Records |\n",
        "Pixel_9 (emulator-5554) | BLUETOOTH   | on       |      42 |\n",
    );
    assert_continuous_broken_pipe_exits_zero(
        &["netsim", "capture", "list", "-c"],
        &body,
        3,
        expected,
    );
}

#[test]
fn test_stdout_non_broken_pipe_io_error_returns_500_json() {
    let body = serde_json::to_string(&VersionResponse { version: "0.3.92".to_string() }).unwrap();
    let server = StubHttpServer::start_one("200 OK", &body);
    let mut out = FailingWriter(io::ErrorKind::PermissionDenied);
    let (code, stderr) =
        run_with_writer(&["netsim", "--json", "version"], Some(server.addr()), &mut out);
    assert_eq!(code, ExitCode::FAILURE);
    server.join();
    let err = parse_single_line_error(&stderr);
    assert_eq!(err.error.code, 500);
    assert_eq!(err.error.status, RpcStatus::Internal);
}

#[test]
fn test_version_text_default_unchanged() {
    let body = serde_json::to_string(&VersionResponse { version: "0.3.92".to_string() }).unwrap();
    let res = run_with_single_ok(&["netsim", "version"], &body);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert_eq!(res.stdout, "Netsim version: 0.3.92\n");
    assert_eq!(res.stderr, "");
}

#[test]
fn test_devices_text_default_unchanged() {
    let body =
        serde_json::to_string(&ListDeviceResponse { devices: vec![sample_device()] }).unwrap();
    let res = run_with_single_ok(&["netsim", "devices"], &body);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert_eq!(res.stdout, "Pixel_9 (emulator-5554) \n");
    assert_eq!(res.stderr, "");
}

#[test]
fn test_capture_list_text_default_unchanged() {
    let body =
        serde_json::to_string(&ListCaptureResponse { captures: vec![sample_capture()] }).unwrap();
    let res = run_with_single_ok(&["netsim", "capture", "list"], &body);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        res.stdout,
        concat!(
            "List of Captures:\n",
            "Device Name             | Chip Kind   | State    | Records |\n",
            "Pixel_9 (emulator-5554) | BLUETOOTH   | on       |      42 |\n",
        )
    );
    assert_eq!(res.stderr, "");
}

#[test]
fn test_early_legacy_grpc_commands_return_501_without_discovery() {
    let cases: [(&[&str], &str); 21] = [
        (&["netsim", "--json", "gsm", "status"], "b/566532616"),
        (&["netsim", "--json", "gsm", "list"], "b/566532616"),
        (&["netsim", "--json", "gsm", "call", "5551234"], "b/566532616"),
        (&["netsim", "--json", "gsm", "accept", "5551234"], "b/566532616"),
        (&["netsim", "--json", "gsm", "cancel", "5551234"], "b/566532616"),
        (&["netsim", "--json", "gsm", "hold", "5551234"], "b/566532616"),
        (&["netsim", "--json", "gsm", "signal", "15"], "b/566532616"),
        (&["netsim", "--json", "gsm", "voice", "home"], "b/566532616"),
        (&["netsim", "--json", "gsm", "data", "home"], "b/566532616"),
        (&["netsim", "--json", "gsm", "sim", "present"], "b/566532616"),
        (&["netsim", "--json", "gsm", "tech", "lte"], "b/566532616"),
        (&["netsim", "--json", "gsm", "operator", "310260"], "b/566532616"),
        (&["netsim", "--json", "sms", "send", "5551234", "hi"], "b/566532616"),
        (&["netsim", "--json", "sms", "pdu", "00"], "b/566532616"),
        (&["netsim", "--json", "nfc", "poll"], "b/566532615"),
        (&["netsim", "--json", "nfc", "apdu", "1", "00A4"], "b/566532615"),
        (&["netsim", "--json", "nfc", "radio", "on"], "b/566532615"),
        (&["netsim", "--json", "link", "create", "bluetooth"], "b/574092867"),
        (&["netsim", "--json", "link", "patch", "bluetooth"], "b/574092867"),
        (&["netsim", "--json", "link", "delete", "bluetooth"], "b/574092867"),
        (&["netsim", "--json", "beacon", "create", "uwb"], "b/574092867"),
    ];
    assert_early_rejections(&cases, 501, RpcStatus::Unimplemented);
}

#[test]
fn test_interim_unmigrated_rest_commands_return_501_without_discovery() {
    let cases: [(&[&str], &str); 12] = [
        (&["netsim", "--json", "radio", "wifi", "up", "dev"], "b/597802031"),
        (&["netsim", "--json", "move", "dev", "1", "2"], "b/597802031"),
        (&["netsim", "--json", "reset"], "b/597802031"),
        (&["netsim", "--json", "link", "list"], "b/597802031"),
        (&["netsim", "--json", "capture", "patch", "on", "dev"], "b/597802031"),
        (&["netsim", "--json", "capture", "get", "dev"], "b/597802031"),
        (&["netsim", "--json", "ap", "list"], "b/597802031"),
        (&["netsim", "--json", "ble", "scan"], "b/597802031"),
        (&["netsim", "--json", "ble", "sniff"], "b/597802031"),
        (&["netsim", "--json", "beacon", "create", "ble", "dev"], "b/597802031"),
        (&["netsim", "--json", "beacon", "patch", "ble", "dev", "chip"], "b/597802031"),
        (&["netsim", "--json", "beacon", "remove", "dev"], "b/597802031"),
    ];
    assert_early_rejections(&cases, 501, RpcStatus::Unimplemented);
}

#[test]
fn test_early_binary_and_launcher_commands_return_400_without_side_effects() {
    let pid = std::process::id();
    let stream_path = env::temp_dir().join(format!("netsim_early_400_stream_{pid}.pcap"));
    let sniff_path = env::temp_dir().join(format!("netsim_early_400_sniff_{pid}.pcap"));
    let _ = std::fs::remove_file(&stream_path);
    let _ = std::fs::remove_file(&sniff_path);
    let stream_str = stream_path.to_str().unwrap();
    let sniff_str = sniff_path.to_str().unwrap();

    let stream_argv = ["netsim", "--json", "capture", "stream", "1", "-o", stream_str];
    let sniff_argv = ["netsim", "--json", "ble", "sniff", "--pcap", sniff_str];
    let cases: [(&[&str], &str); 7] = [
        (&["netsim", "--json", "artifact"], "desktop launcher"),
        (&["netsim", "--json", "bumble"], "desktop launcher"),
        (&["netsim", "--json", "capture", "stream", "1"], "omit --json"),
        (&stream_argv, "omit --json"),
        (&["netsim", "--json", "ble", "scan", "--pcap"], "omit --pcap"),
        (&["netsim", "--json", "ble", "sniff", "--pcap", "-"], "omit --pcap"),
        (&sniff_argv, "omit --pcap"),
    ];
    assert_early_rejections(&cases, 400, RpcStatus::InvalidArgument);
    assert!(!stream_path.exists(), "capture stream -o must not create output file");
    assert!(!sniff_path.exists(), "ble sniff --pcap must not create output file");
}

#[test]
fn test_missing_daemon_config_mutes_logs_and_returns_503() {
    if maybe_run_child("missing_ini", &["netsim", "--json", "capture", "list"]) {
        return;
    }
    let empty_dir = TempDirGuard::new("netsim_missing_ini_test");
    let stderr = run_subprocess_json_devices(
        "json_tests::test_missing_daemon_config_mutes_logs_and_returns_503",
        "missing_ini",
        empty_dir.path(),
    );
    assert!(!stderr.contains("Unable to find netsim ini file"), "log leaked: {stderr:?}");
    let err = parse_single_line_error(&stderr);
    assert_eq!(err.error.code, 503);
    assert_eq!(err.error.status, RpcStatus::Unavailable);
}

#[test]
fn test_unreachable_netsim_ini_probe_returns_503() {
    if maybe_run_child("unreachable_ini", &["netsim", "--json", "version"]) {
        return;
    }
    // Bind without listen() so discovery's 100ms probe deterministically fails.
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let port = reserved.local_addr().unwrap().port();

    let ini_dir = TempDirGuard::new("netsim_unreachable_ini_test");
    std::fs::write(ini_dir.path().join("netsim.ini"), format!("http.port=127.0.0.1:{port}\n"))
        .unwrap();

    let stderr = run_subprocess_json_devices(
        "json_tests::test_unreachable_netsim_ini_probe_returns_503",
        "unreachable_ini",
        ini_dir.path(),
    );
    drop(reserved);
    let err = parse_single_line_error(&stderr);
    assert_eq!(err.error.code, 503);
    assert_eq!(err.error.status, RpcStatus::Unavailable);
}

#[test]
fn test_nfc_list_json_missing_grpc_server_returns_503() {
    let http_lookup = |_: u16| -> Option<String> {
        panic!("non-REST command must not look up HTTP server");
    };
    let grpc_lookup = |_: u16| -> Option<String> { None };
    let res = run_with_lookups(&["netsim", "nfc", "list", "--json"], &http_lookup, &grpc_lookup);
    assert_json_error(&res, ExitCode::FAILURE, 503, RpcStatus::Unavailable, None);
}

#[test]
fn test_http_read_timeout_returns_504() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        let _ = done_rx.recv();
    });

    let res = run_with_http_addr(&["netsim", "--json", "version"], Some(&addr));
    let _ = done_tx.send(());
    server.join().unwrap();

    assert_json_error(&res, ExitCode::FAILURE, 504, RpcStatus::DeadlineExceeded, None);
}

#[test]
fn test_rest_client_connect_timeout_maps_to_504() {
    let err = RestError::Connect("127.0.0.1:8554".into(), io::Error::from(io::ErrorKind::TimedOut));
    let resp = Error::from(err).to_error_response();
    assert_eq!(resp.error.code, 504);
    assert_eq!(resp.error.status, RpcStatus::DeadlineExceeded);
}

#[test]
fn test_rest_client_connect_refused_maps_to_503() {
    let err = RestError::Connect(
        "127.0.0.1:8554".into(),
        io::Error::from(io::ErrorKind::ConnectionRefused),
    );
    let resp = Error::from(err).to_error_response();
    assert_eq!(resp.error.code, 503);
    assert_eq!(resp.error.status, RpcStatus::Unavailable);
}

#[test]
fn test_http_status_error_maps_codes_to_aip193_status() {
    let cases = [
        (400, RpcStatus::InvalidArgument),
        (404, RpcStatus::NotFound),
        (409, RpcStatus::AlreadyExists),
        (418, RpcStatus::FailedPrecondition),
        (503, RpcStatus::Unavailable),
        (504, RpcStatus::DeadlineExceeded),
        (500, RpcStatus::Internal),
        (0, RpcStatus::Internal),
    ];
    for (code, expected_status) in cases {
        let resp = Error::http_status(code, "upgrade rejected").to_error_response();
        assert_eq!(resp.error.code, i64::from(code));
        assert_eq!(resp.error.status, expected_status);
        assert_eq!(resp.error.message, "upgrade rejected");
    }
}

#[test]
fn test_grpc_error_maps_to_aip193() {
    let rpc = |code, msg: &str| {
        grpcio::Error::RpcFailure(grpcio::RpcStatus::with_message(code, msg.to_string()))
    };
    let cases = [
        (rpc(grpcio::RpcStatusCode::UNAVAILABLE, "offline"), 503, RpcStatus::Unavailable),
        (
            rpc(grpcio::RpcStatusCode::DEADLINE_EXCEEDED, "timeout"),
            504,
            RpcStatus::DeadlineExceeded,
        ),
        (rpc(grpcio::RpcStatusCode::INVALID_ARGUMENT, "bad"), 400, RpcStatus::InvalidArgument),
        (rpc(grpcio::RpcStatusCode::NOT_FOUND, "missing"), 404, RpcStatus::NotFound),
        (grpcio::Error::RemoteStopped, 503, RpcStatus::Unavailable),
        (grpcio::Error::QueueShutdown, 503, RpcStatus::Unavailable),
        (grpcio::Error::RpcFinished(None), 503, RpcStatus::Unavailable),
        (rpc(grpcio::RpcStatusCode::INTERNAL, "fault"), 500, RpcStatus::Internal),
    ];
    for (grpc_err, code, status) in cases {
        let resp = Error::from(grpc_err).to_error_response();
        assert_eq!(resp.error.code, code);
        assert_eq!(resp.error.status, status);
    }
}

#[test]
fn test_unknown_flag_with_json_returns_400_and_exit_2() {
    let res = run_with_http_addr(&["netsim", "--json", "--unknown-flag"], None);
    assert_json_error(&res, ExitCode::from(2), 400, RpcStatus::InvalidArgument, None);
}

#[test]
fn test_bare_json_flag_without_subcommand_returns_400_and_exit_2() {
    let res = run_with_http_addr(&["netsim", "--json"], None);
    assert_json_error(&res, ExitCode::from(2), 400, RpcStatus::InvalidArgument, None);
}

#[test]
fn test_unknown_flag_without_json_prints_text_and_exits_2() {
    let res = run_with_http_addr(&["netsim", "--bogus"], None);
    assert_eq!(res.exit_code, ExitCode::from(2));
    assert_eq!(res.stdout, "");
    assert!(res.stderr.contains("--bogus"), "stderr: {:?}", res.stderr);
    assert!(res.stderr.contains("Usage:"), "stderr: {:?}", res.stderr);
}

#[test]
fn test_explicit_help_with_json_prints_text_and_exits_zero() {
    let res = run_with_http_addr(&["netsim", "--json", "--help"], None);
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    assert!(res.stdout.contains("Usage:"));
    assert_eq!(res.stderr, "");
}

#[test]
fn test_sms_send_trailing_json_stays_in_message_body() {
    let args =
        NetsimArgs::try_parse_from(["netsim", "sms", "send", "5551234", "hi", "--json"]).unwrap();
    assert!(!args.json);
    let Command::Sms(crate::sms::args::SmsCommand::Send(sms)) = args.command else {
        panic!("expected SmsCommand::Send");
    };
    assert_eq!(sms.sender, "5551234");
    assert_eq!(sms.text, vec!["hi", "--json"]);
}

#[test]
fn test_sms_send_prefix_json_selects_json_mode_and_returns_501() {
    let res = run_with_http_addr(&["netsim", "--json", "sms", "send", "5551234", "hi"], None);
    assert_json_error(&res, ExitCode::FAILURE, 501, RpcStatus::Unimplemented, Some("b/566532616"));
}

const STUB_IO_TIMEOUT: Duration = Duration::from_secs(5);

struct StubHttpServer {
    sock_addr: SocketAddr,
    addr: String,
    expected: usize,
    stop: Arc<AtomicBool>,
    _listener: Arc<TcpListener>,
    handle: Option<thread::JoinHandle<Vec<String>>>,
}

impl StubHttpServer {
    fn start(responses: &[(&str, &str)]) -> Self {
        let expected = responses.len();
        let listener = Arc::new(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let sock_addr = listener.local_addr().unwrap();
        let addr = sock_addr.to_string();
        let responses: Vec<(String, String)> =
            responses.iter().map(|&(s, b)| (s.to_string(), b.to_string())).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let listener_loop = Arc::clone(&listener);
        let handle = thread::spawn(move || {
            let mut requests = Vec::with_capacity(responses.len());
            for (status, body) in responses {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let (mut stream, _) = listener_loop.accept().unwrap();
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(STUB_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(STUB_IO_TIMEOUT));
                let request = read_http_request(&mut stream);
                if request.is_empty() {
                    break;
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                requests.push(request);
            }
            requests
        });
        Self { sock_addr, addr, expected, stop, _listener: listener, handle: Some(handle) }
    }

    fn start_one(status: &str, body: &str) -> Self {
        Self::start(&[(status, body)])
    }

    fn addr(&self) -> &str {
        &self.addr
    }

    fn shutdown(&mut self) -> Option<thread::JoinHandle<Vec<String>>> {
        let handle = self.handle.take()?;
        self.stop.store(true, Ordering::Release);
        if !handle.is_finished() {
            let _ = TcpStream::connect_timeout(&self.sock_addr, STUB_IO_TIMEOUT);
        }
        Some(handle)
    }

    fn join(mut self) -> Vec<String> {
        let requests = self.shutdown().map_or_else(Vec::new, |handle| handle.join().unwrap());
        assert_eq!(
            requests.len(),
            self.expected,
            "stub server did not receive all scripted requests"
        );
        requests
    }

    fn join_one(self) -> String {
        self.join().pop().unwrap()
    }
}

impl Drop for StubHttpServer {
    fn drop(&mut self) {
        if let Some(handle) = self.shutdown() {
            let _ = handle.join();
        }
    }
}

fn content_length(headers: &str) -> usize {
    headers
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0)
}

/// Drains headers and `Content-Length` body bytes so closing avoids TCP RST.
fn read_http_request(stream: &mut impl Read) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_err) => 0,
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..header_end]);
            let body_len = content_length(&head);
            if buf.len() - (header_end + 4) >= body_len || n == 0 {
                return String::from_utf8_lossy(&buf).into_owned();
            }
        } else if n == 0 {
            return String::from_utf8_lossy(&buf).into_owned();
        }
    }
}

fn test_device() -> Device {
    Device { id: 1, name: "dev".into(), ..Default::default() }
}

fn single_device_json() -> String {
    serde_json::to_string(&ListDeviceResponse { devices: vec![test_device()] }).unwrap()
}

#[test]
fn test_rest_dispatch_reset_sends_http_request() {
    let server = StubHttpServer::start_one("200 OK", "");
    let res = run_with_http_addr(&["netsim", "reset"], Some(server.addr()));
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    let req = server.join_one();
    assert!(req.starts_with("POST /v1/devices:reset "), "req: {req:?}");
}

#[test]
fn test_rest_dispatch_link_list_empty_sends_http_request() {
    let server = StubHttpServer::start_one("200 OK", r#"{"links":[]}"#);
    let res = run_with_http_addr(&["netsim", "link", "list"], Some(server.addr()));
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    let req = server.join_one();
    assert!(req.starts_with("GET /v1/links "), "req: {req:?}");
}

#[test]
fn test_rest_dispatch_devices_json_emits_compact_line() {
    let server = StubHttpServer::start_one("200 OK", r#"{"devices":[]}"#);
    let res = run_with_http_addr(&["netsim", "--json", "devices"], Some(server.addr()));
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    let req = server.join_one();
    assert!(req.starts_with("GET /v1/devices "), "req: {req:?}");
    assert_eq!(res.stdout, "{\"devices\":[]}\n");
    assert_eq!(res.stderr, "");
}

#[test]
fn test_rest_dispatch_version_sends_http_request() {
    let server = StubHttpServer::start_one("200 OK", r#"{"version":"1.2.3"}"#);
    let res = run_with_http_addr(&["netsim", "version"], Some(server.addr()));
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    let req = server.join_one();
    assert!(req.starts_with("GET /v1/version "), "req: {req:?}");
}

#[test]
fn test_rest_dispatch_radio_sends_http_request() {
    let devices_json = single_device_json();
    let device_json = serde_json::to_string(&test_device()).unwrap();
    let server = StubHttpServer::start(&[("200 OK", &devices_json), ("200 OK", &device_json)]);
    let res =
        run_with_http_addr(&["netsim", "-v", "radio", "wifi", "up", "dev"], Some(server.addr()));
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    let reqs = server.join();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].starts_with("GET /v1/devices "), "req0: {:?}", reqs[0]);
    assert!(reqs[1].starts_with("PATCH /v1/devices/1 "), "req1: {:?}", reqs[1]);
}

#[test]
fn test_rest_dispatch_move_sends_http_request() {
    let devices_json = single_device_json();
    let device_json = serde_json::to_string(&test_device()).unwrap();
    let server = StubHttpServer::start(&[("200 OK", &devices_json), ("200 OK", &device_json)]);
    let res =
        run_with_http_addr(&["netsim", "-v", "move", "dev", "1.0", "2.0"], Some(server.addr()));
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    let reqs = server.join();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].starts_with("GET /v1/devices "), "req0: {:?}", reqs[0]);
    assert!(reqs[1].starts_with("PATCH /v1/devices/1 "), "req1: {:?}", reqs[1]);
}

#[test]
fn test_rest_dispatch_beacon_remove_sends_http_request() {
    let devices_json = single_device_json();
    let server = StubHttpServer::start(&[("200 OK", &devices_json), ("204 No Content", "")]);
    let res = run_with_http_addr(&["netsim", "-v", "beacon", "remove", "dev"], Some(server.addr()));
    assert_eq!(res.exit_code, ExitCode::SUCCESS);
    let reqs = server.join();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].starts_with("GET /v1/devices "), "req0: {:?}", reqs[0]);
    assert!(reqs[1].starts_with("DELETE /v1/devices/1 "), "req1: {:?}", reqs[1]);
}
