// Copyright 2022 The Android Open Source Project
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

//! Command Line Interface for Netsim

#![allow(clippy::print_stdout, clippy::print_stderr)]
#![deny(unsafe_code)]

mod ap;
mod args;
mod ble;
mod browser;
mod capture_stream;
mod cell_helper;
mod display;
mod error;
mod grpc_client;
mod gsm;
mod nfc;
mod requests;
mod response;
mod sms;

use std::{env, path::PathBuf, process::ExitCode};

use args::NetsimArgs;
use clap::Parser;
use common::util::{
    ini_file::{get_http_server_address, get_server_address},
    netsim_logger,
    os_utils::get_instance,
};
use grpcio::{ChannelBuilder, EnvBuilder};
use netsim_proto::{
    cell_grpc::CellServiceClient, frontend_grpc::FrontendServiceClient,
    nfc_service_grpc::NfcServiceClient,
};
use netsim_rest_api::{CaptureInfo, CaptureUpdate, ListDeviceResponse, NetsimRestClient};
use tracing::error;

use crate::{
    display::DisplayExt,
    error::{Error, Result},
    grpc_client::{GrpcRequest, GrpcResponse},
};

/// helper function to send the Grpc request(s) and handle the response(s) per
/// the given command
fn perform_command(
    command: &args::Command,
    client: FrontendServiceClient,
    verbose: bool,
) -> Result<()> {
    // Get command's gRPC request(s)
    let requests = match command {
        args::Command::Link(_) => command.get_requests(&client),
        _ => Ok(vec![command.get_request()?]),
    }?;
    let mut process_error = false;
    // Process each request
    for req in &requests {
        let result = grpc_client::send_grpc(&client, req);
        if let Err(error) = process_result(command, result, Some(req), verbose) {
            error!(%error);
            process_error = true;
        }
    }
    if process_error {
        return Err("Not all requests were processed successfully.".into());
    }
    Ok(())
}

fn find_device<'a>(
    response: &'a ListDeviceResponse,
    device_name: &str,
) -> Result<&'a netsim_model::Device> {
    match netsim_model::select_device_by_name_or_serial(&response.devices, device_name) {
        Ok(device) => Ok(device),
        Err(netsim_model::DeviceMatchError::AmbiguousName) => Err(format!(
            "Multiple devices match name '{device_name}'; specify the ADB serial instead"
        )
        .into()),
        Err(netsim_model::DeviceMatchError::AmbiguousAdbSerial) => {
            Err(format!("Multiple devices match ADB serial '{device_name}'").into())
        }
        Err(netsim_model::DeviceMatchError::NotFound) => {
            Err(format!("Device not found: {device_name}").into())
        }
    }
}

fn find_device_id(response: &ListDeviceResponse, device_name: &str) -> Result<u32> {
    Ok(find_device(response, device_name)?.id)
}

fn find_device_and_chip_id<'a>(
    response: &'a ListDeviceResponse,
    device_name: &str,
    chip_name: &str,
) -> Result<(u32, u32, &'a str)> {
    let device = find_device(response, device_name)?;
    let chip = device
        .chips
        .iter()
        .find(|chip| chip.name == chip_name)
        .ok_or_else(|| format!("Chip not found: {chip_name}"))?;
    Ok((device.id, chip.id, device.name.as_str()))
}

fn run_beacon_create_ble(
    cmd: &args::BeaconCreateBle,
    rest: &NetsimRestClient,
    verbose: bool,
) -> Result<()> {
    let req = netsim_model::DeviceCreate::from(cmd);
    let device = rest.create_device(&req).send_blocking()?;
    if verbose {
        let [chip] = device.chips.as_slice() else {
            return Err(concat!(
                "the REST request completed successfully but the response ",
                "contained an unexpected number of chips"
            )
            .into());
        };
        println!("Created device '{}' with ble beacon chip '{}'", device.name, chip.name);
    }
    Ok(())
}

fn run_beacon_patch_ble(
    cmd: &args::BeaconPatchBle,
    rest: &NetsimRestClient,
    verbose: bool,
) -> Result<()> {
    let devices = rest.get_devices().send_blocking()?;
    let (device_id, chip_id, device_name) =
        find_device_and_chip_id(&devices, &cmd.device_name, &cmd.chip_name)?;
    let patch = cmd.to_device_update(device_id, chip_id, device_name);
    rest.patch_device(device_id, &patch).send_blocking()?;
    if verbose {
        response::print_beacon_patch_ble_verbose(cmd);
    }
    Ok(())
}

fn run_beacon_remove(
    cmd: &args::BeaconRemove,
    rest: &NetsimRestClient,
    verbose: bool,
) -> Result<()> {
    let devices = rest.get_devices().send_blocking()?;
    let id = find_device_id(&devices, &cmd.device_name)?;
    rest.delete_device(id).send_blocking()?;
    if verbose {
        println!("Removed device '{}'", cmd.device_name);
    }
    Ok(())
}

fn patch_device_by_name(
    rest: &NetsimRestClient,
    device_name: &str,
    patch: &netsim_model::DeviceUpdate,
) -> Result<()> {
    let devices = rest.get_devices().send_blocking()?;
    let id = find_device_id(&devices, device_name)?;
    rest.patch_device(id, patch).send_blocking()?;
    Ok(())
}

/// Check and handle the gRPC call result
fn process_result(
    command: &args::Command,
    result: Result<GrpcResponse>,
    request: Option<&GrpcRequest>,
    verbose: bool,
) -> Result<()> {
    match result {
        Ok(response) => command.print_response(&response, request, verbose),
        Err(e) => Err(format!("Grpc call error: {e}").into()),
    }
}
/// Runs `command` if it is served over the REST/HTTP API; returns `None`
/// otherwise.
fn run_rest(
    command: &args::Command,
    rest: &NetsimRestClient,
    http_server: &str,
    verbose: bool,
) -> Option<Result<()>> {
    let result = match command {
        args::Command::Version => rest
            .get_version()
            .send_blocking()
            .map(|resp| println!("Netsim version: {}", resp.version)),
        args::Command::Radio(cmd) => {
            return Some(
                patch_device_by_name(rest, &cmd.name, &requests::radio_to_device_update(cmd)).map(
                    |()| {
                        if verbose {
                            println!("Radio {} is {} for {}", cmd.radio_type, cmd.status, cmd.name);
                        }
                    },
                ),
            );
        }
        args::Command::Move(cmd) => {
            return Some(
                patch_device_by_name(rest, &cmd.name, &requests::move_to_device_update(cmd)).map(
                    |()| {
                        if verbose {
                            println!(
                                "Moved device:{} to x: {:.2}, y: {:.2}, z: {:.2}",
                                cmd.name,
                                cmd.x,
                                cmd.y,
                                cmd.z.unwrap_or_default()
                            );
                        }
                    },
                ),
            );
        }
        args::Command::Beacon(args::Beacon::Create(args::BeaconCreate::Ble(cmd))) => {
            return Some(run_beacon_create_ble(cmd, rest, verbose));
        }
        args::Command::Beacon(args::Beacon::Patch(args::BeaconPatch::Ble(cmd))) => {
            return Some(run_beacon_patch_ble(cmd, rest, verbose));
        }
        args::Command::Beacon(args::Beacon::Remove(cmd)) => {
            return Some(run_beacon_remove(cmd, rest, verbose));
        }
        args::Command::Devices(cmd) => {
            return Some(repeat(cmd.continuous, || {
                let resp = rest.get_devices().send_blocking()?;
                if cmd.json {
                    let json = serde_json::to_string(&resp)
                        .map_err(|e| Error::from(format!("JSON mapping error: {e}")))?;
                    println!("{json}");
                } else {
                    println!("{}", resp.display(verbose));
                }
                Ok(())
            }));
        }
        args::Command::Reset => rest.reset().send_blocking().map(|()| {
            if verbose {
                println!("All devices have been reset.");
            }
        }),
        args::Command::Link(args::Link::List) => {
            rest.get_links().send_blocking().and_then(|links| {
                let devices = if links.links.is_empty() {
                    ListDeviceResponse { devices: Vec::new() }
                } else {
                    rest.get_devices().send_blocking()?
                };
                println!(
                    "{}",
                    display::Displayer::new(
                        display::LinkTable { links: &links, devices: &devices },
                        verbose,
                    )
                );
                Ok(())
            })
        }
        args::Command::Capture(args::Capture::List(cmd)) => {
            return Some(repeat(cmd.continuous, || {
                let captures = filtered_captures(rest, &cmd.patterns)?;
                response::print_capture_list(&captures, &cmd.patterns, verbose);
                Ok(())
            }));
        }
        args::Command::Capture(args::Capture::Patch(cmd)) => {
            return Some(patch_captures(rest, cmd, verbose));
        }
        args::Command::Capture(args::Capture::Get(cmd)) => {
            return Some(download_captures(rest, cmd, verbose));
        }
        args::Command::Capture(args::Capture::Stream(cmd)) => {
            return Some(capture_stream::stream_capture(http_server, cmd));
        }
        args::Command::Ap(cmd) => {
            return Some(crate::ap::client::execute(cmd, rest, verbose));
        }
        args::Command::Ble(cmd) => {
            return Some(crate::ble::client::execute(cmd, http_server, verbose));
        }
        _ => return None,
    };
    Some(result.map_err(Error::from))
}

fn patch_captures(rest: &NetsimRestClient, cmd: &args::PatchCapture, verbose: bool) -> Result<()> {
    let patch = CaptureUpdate { state: matches!(cmd.state, args::OnOffState::On) };
    for_each_capture(rest, &cmd.patterns, |capture| {
        if !capture.valid {
            return Ok(());
        }
        rest.patch_capture(capture.chip_id.0, &patch).send_blocking()?;
        if verbose {
            println!(
                "Patched Capture state to {}",
                args::Command::on_off_state_to_string(cmd.state)
            );
        }
        Ok(())
    })
}

fn download_captures(rest: &NetsimRestClient, cmd: &args::GetCapture, verbose: bool) -> Result<()> {
    let dir = match &cmd.location {
        Some(location) => PathBuf::from(location),
        None => env::current_dir()?,
    };
    for_each_capture(rest, &cmd.patterns, |capture| {
        let output_file = dir.join(requests::capture_filename(capture));
        rest.get_capture(capture.chip_id.0).send_to_file_blocking(&output_file).map_err(|e| {
            Error::from(format!("Failed to download {}: {e}", output_file.display()))
        })?;
        if verbose {
            println!("Successfully downloaded file: {}", output_file.display());
        }
        Ok(())
    })
}

/// Lists captures matching all `patterns` (all captures if empty).
fn filtered_captures(rest: &NetsimRestClient, patterns: &[String]) -> Result<Vec<CaptureInfo>> {
    let mut captures = rest.get_captures().send_blocking()?.captures;
    if !patterns.is_empty() {
        response::filter_captures(&mut captures, patterns);
    }
    Ok(captures)
}

/// Runs `f` on every capture matching `patterns`, logging each failure.
fn for_each_capture(
    rest: &NetsimRestClient,
    patterns: &[String],
    mut f: impl FnMut(&CaptureInfo) -> Result<()>,
) -> Result<()> {
    let mut failed = false;
    for capture in filtered_captures(rest, patterns)? {
        if let Err(error) = f(&capture) {
            error!(%error);
            failed = true;
        }
    }
    if failed {
        return Err("Not all requests were processed successfully.".into());
    }
    Ok(())
}

/// Standard Netsim CLI entry point
fn main() -> ExitCode {
    let args = NetsimArgs::parse();
    netsim_logger::init("netsim", args.verbose);
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            error!(%error);
            ExitCode::FAILURE
        }
    }
}

fn validate_beacon_rest_args(args: &NetsimArgs) -> Result<()> {
    if args.vsock.is_none() && args.port.is_none() {
        return Ok(());
    }
    let subcommand = match &args.command {
        args::Command::Beacon(args::Beacon::Create(args::BeaconCreate::Ble(_))) => {
            Some("beacon create ble")
        }
        args::Command::Beacon(args::Beacon::Patch(args::BeaconPatch::Ble(_))) => {
            Some("beacon patch ble")
        }
        args::Command::Beacon(args::Beacon::Remove(_)) => Some("beacon remove"),
        _ => None,
    };
    if let Some(cmd) = subcommand {
        return Err(format!(
            "--vsock and --port are not supported for '{cmd}'; it uses the REST API"
        )
        .into());
    }
    Ok(())
}

/// Dispatches `args.command` to the browser, the REST API, or gRPC.
fn run(args: NetsimArgs) -> Result<()> {
    validate_beacon_rest_args(&args)?;
    let verbose = args.verbose;
    match &args.command {
        args::Command::Artifact => {
            let artifact_dir = common::system::netsimd_temp_dir();
            println!("netsim artifact directory: {}", artifact_dir.display());
            browser::open(artifact_dir);
            return Ok(());
        }
        args::Command::Bumble => {
            println!("Opening Bumble Hive on default web browser");
            browser::open("https://google.github.io/bumble/hive/index.html");
            return Ok(());
        }
        _ => {}
    }

    let instance_num = get_instance(args.instance);
    let http_server = get_http_server_address(instance_num).unwrap_or_default();
    let rest_client = NetsimRestClient::from_addr(http_server.clone());
    if let Some(result) = run_rest(&args.command, &rest_client, &http_server, verbose) {
        return result;
    }

    let server = match (args.vsock, args.port) {
        (Some(vsock), _) => format!("vsock:{vsock}"),
        (_, Some(port)) => format!("localhost:{port}"),
        _ => get_server_address(instance_num).unwrap_or_default(),
    };
    let channel =
        ChannelBuilder::new(std::sync::Arc::new(EnvBuilder::new().build())).connect(&server);
    match args.command {
        args::Command::Gsm(cmd) => {
            crate::gsm::client::execute(cmd, &CellServiceClient::new(channel), verbose)
        }
        args::Command::Sms(cmd) => {
            crate::sms::client::execute(cmd, &CellServiceClient::new(channel), verbose)
        }
        args::Command::Nfc(cmd) => {
            crate::nfc::client::execute(&cmd, &NfcServiceClient::new(channel), verbose)
        }
        command => perform_command(&command, FrontendServiceClient::new(channel), verbose),
    }
}

/// Runs `f` once, or once a second until it fails when `continuous` is set.
pub(crate) fn repeat(continuous: bool, mut f: impl FnMut() -> Result<()>) -> Result<()> {
    loop {
        f()?;
        if !continuous {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpStream,
        thread,
    };

    use clap::Parser;
    use netsim_model::{Chip, ChipId, Device, DeviceInfo};
    use netsim_rest_api::{ListDeviceResponse, NetsimRestClient};

    use crate::{
        args::{NetsimArgs, OnOffState, PatchCapture},
        capture_stream::tests::listen,
        filtered_captures, find_device, find_device_and_chip_id, find_device_id, patch_captures,
        run, validate_beacon_rest_args,
    };

    #[test]
    fn test_remove_device() {
        let device_name = String::from("a-device");
        let device_id = 42;

        let response = ListDeviceResponse {
            devices: vec![Device {
                id: device_id,
                name: device_name.clone(),
                ..Default::default()
            }],
        };

        let id = find_device_id(&response, &device_name);
        assert!(id.is_ok(), "{}", id.unwrap_err());
        let id = id.unwrap();

        assert_eq!(device_id, id);
    }

    #[test]
    fn test_find_device_id_not_found() {
        let response = ListDeviceResponse { devices: vec![] };
        let err = find_device_id(&response, "missing").unwrap_err();
        assert_eq!(err.to_string(), "Device not found: missing");
    }

    #[test]
    fn test_find_device_and_chip_id() {
        let response = ListDeviceResponse {
            devices: vec![Device {
                id: 7,
                name: "beacon-dev".to_string(),
                chips: vec![Chip {
                    id: 1001,
                    name: "beacon-chip".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        assert_eq!(
            find_device_and_chip_id(&response, "beacon-dev", "beacon-chip").unwrap(),
            (7, 1001, "beacon-dev")
        );
        let err = find_device_and_chip_id(&response, "beacon-dev", "wrong-chip").unwrap_err();
        assert_eq!(err.to_string(), "Chip not found: wrong-chip");
        let err = find_device_and_chip_id(&response, "wrong-dev", "beacon-chip").unwrap_err();
        assert_eq!(err.to_string(), "Device not found: wrong-dev");
    }

    #[test]
    fn test_find_device_and_chip_id_by_adb_serial_preserves_canonical_name() {
        let response = ListDeviceResponse {
            devices: vec![Device {
                id: 7,
                name: "beacon-dev".to_string(),
                chips: vec![Chip {
                    id: 1001,
                    name: "beacon-chip".to_string(),
                    ..Default::default()
                }],
                device_info: Some(DeviceInfo {
                    adb_serial: "emulator-5554".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
        };
        assert_eq!(
            find_device_and_chip_id(&response, "emulator-5554", "beacon-chip").unwrap(),
            (7, 1001, "beacon-dev")
        );
    }

    #[test]
    fn test_find_device_by_adb_serial() {
        let same_template = ListDeviceResponse {
            devices: vec![
                Device {
                    id: 1,
                    name: "Pixel_6".to_string(),
                    device_info: Some(DeviceInfo {
                        adb_serial: "emulator-5554".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Device {
                    id: 2,
                    name: "Pixel_6".to_string(),
                    device_info: Some(DeviceInfo {
                        adb_serial: "emulator-5556".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(find_device(&same_template, "emulator-5556").unwrap().id, 2);
    }

    #[test]
    fn test_find_device_rejects_duplicate_display_name() {
        let same_template = ListDeviceResponse {
            devices: vec![
                Device {
                    id: 1,
                    name: "Pixel_6".to_string(),
                    device_info: Some(DeviceInfo {
                        adb_serial: "emulator-5554".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Device {
                    id: 2,
                    name: "Pixel_6".to_string(),
                    device_info: Some(DeviceInfo {
                        adb_serial: "emulator-5556".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
        };
        let err = find_device(&same_template, "Pixel_6").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Multiple devices match name 'Pixel_6'; specify the ADB serial instead"
        );
    }

    #[test]
    fn test_find_device_rejects_duplicate_adb_serial() {
        let duplicate_serials = ListDeviceResponse {
            devices: vec![
                Device {
                    id: 1,
                    name: "Pixel_6".to_string(),
                    device_info: Some(DeviceInfo {
                        adb_serial: "emulator-5554".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Device {
                    id: 2,
                    name: "Pixel_7".to_string(),
                    device_info: Some(DeviceInfo {
                        adb_serial: "emulator-5554".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
        };
        let err = find_device(&duplicate_serials, "emulator-5554").unwrap_err();
        assert_eq!(err.to_string(), "Multiple devices match ADB serial 'emulator-5554'");
    }

    #[test]
    fn test_find_device_exact_name_precedence_over_adb_serial() {
        let precedence = ListDeviceResponse {
            devices: vec![
                Device {
                    id: 10,
                    name: "other".to_string(),
                    device_info: Some(DeviceInfo {
                        adb_serial: "emulator-5554".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Device {
                    id: 20,
                    name: "emulator-5554".to_string(),
                    device_info: Some(DeviceInfo {
                        adb_serial: "emulator-5556".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(find_device(&precedence, "emulator-5554").unwrap().id, 20);
    }

    #[test]
    fn test_find_device_unset_adb_serial_rejects_empty_selector() {
        let unset_serials = ListDeviceResponse {
            devices: vec![
                Device {
                    id: 30,
                    name: "Pixel_6".to_string(),
                    device_info: Some(DeviceInfo::default()),
                    ..Default::default()
                },
                Device { id: 31, name: "Pixel_7".to_string(), ..Default::default() },
            ],
        };
        assert_eq!(find_device(&unset_serials, "").unwrap_err().to_string(), "Device not found: ");
    }

    #[test]
    fn test_find_device_unset_adb_serial_rejects_unmatched_selector() {
        let unset_serials = ListDeviceResponse {
            devices: vec![
                Device {
                    id: 30,
                    name: "Pixel_6".to_string(),
                    device_info: Some(DeviceInfo::default()),
                    ..Default::default()
                },
                Device { id: 31, name: "Pixel_7".to_string(), ..Default::default() },
            ],
        };
        assert_eq!(
            find_device(&unset_serials, "emulator-5554").unwrap_err().to_string(),
            "Device not found: emulator-5554"
        );
    }

    #[test]
    fn test_beacon_rest_rejects_vsock_and_port() {
        for (argv, expected_subcmd) in [
            (vec!["netsim-cli", "--port", "8554", "beacon", "create", "ble"], "beacon create ble"),
            (
                vec!["netsim-cli", "--vsock", "3:8554", "beacon", "create", "ble"],
                "beacon create ble",
            ),
            (
                vec!["netsim-cli", "--port", "8554", "beacon", "patch", "ble", "dev", "chip"],
                "beacon patch ble",
            ),
            (
                vec!["netsim-cli", "--vsock", "3:8554", "beacon", "patch", "ble", "dev", "chip"],
                "beacon patch ble",
            ),
            (vec!["netsim-cli", "--port", "8554", "beacon", "remove", "dev"], "beacon remove"),
            (vec!["netsim-cli", "--vsock", "3:8554", "beacon", "remove", "dev"], "beacon remove"),
        ] {
            let args = NetsimArgs::parse_from(argv);
            let err = run(args).unwrap_err();
            let expected = format!(
                "--vsock and --port are not supported for '{expected_subcmd}'; it uses the REST API"
            );
            assert_eq!(err.to_string(), expected);
        }

        let uwb_args =
            NetsimArgs::parse_from(["netsim-cli", "--port", "8554", "beacon", "create", "uwb"]);
        assert!(validate_beacon_rest_args(&uwb_args).is_ok());

        let ble_args = NetsimArgs::parse_from(["netsim-cli", "beacon", "create", "ble"]);
        assert!(validate_beacon_rest_args(&ble_args).is_ok());
    }

    fn spawn_capture_server() -> (String, thread::JoinHandle<Vec<(String, String)>>) {
        const DETACHED: &str = r#"{"chip_id":1000,"chip_kind":"WIFI","device_name":"pixel-old","enabled":false,"valid":false,"records_written":2,"bytes_written":64,"seconds":1,"nanos":0}"#;
        const LIVE: &str = r#"{"chip_id":1001,"chip_kind":"WIFI","device_name":"pixel-live","enabled":false,"valid":true,"records_written":0,"bytes_written":0,"seconds":2,"nanos":0}"#;
        let (listener, addr) = listen();
        let handle = thread::spawn(move || {
            let mut requests = Vec::new();
            let list_body = format!(r#"{{"captures":[{DETACHED},{LIVE}]}}"#);
            while let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream);
                let (mut req_line, mut content_len) = (String::new(), 0usize);
                if reader.read_line(&mut req_line).unwrap() == 0 {
                    return requests;
                }
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0, "unexpected EOF in headers");
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; content_len];
                reader.read_exact(&mut body).unwrap();
                let req_line = req_line.trim_end().to_owned();
                let (status, resp_body) = match req_line.as_str() {
                    "GET /v1/captures HTTP/1.1" => ("200 OK", list_body.as_str()),
                    "PATCH /v1/captures/1001 HTTP/1.1" => ("200 OK", LIVE),
                    _ => ("400 Bad Request", "cannot enable detached capture"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                reader.get_mut().write_all(resp.as_bytes()).unwrap();
                requests.push((req_line, String::from_utf8(body).unwrap()));
            }
            requests
        });
        (addr, handle)
    }

    #[test]
    fn test_patch_and_filter_captures_handle_detached() {
        for (state, expected_body) in
            [(OnOffState::On, r#"{"state":true}"#), (OnOffState::Off, r#"{"state":false}"#)]
        {
            let (addr, server) = spawn_capture_server();
            let rest = NetsimRestClient::from_addr(addr.clone());
            let captures = filtered_captures(&rest, &[]).unwrap();
            assert_eq!(
                captures.iter().map(|c| c.chip_id).collect::<Vec<_>>(),
                [ChipId(1000), ChipId(1001)]
            );
            patch_captures(&rest, &PatchCapture { state, patterns: Vec::new() }, false).unwrap();
            drop(TcpStream::connect(&addr).unwrap());
            let requests = server.join().unwrap();
            assert_eq!(
                requests,
                vec![
                    ("GET /v1/captures HTTP/1.1".to_owned(), String::new()),
                    ("GET /v1/captures HTTP/1.1".to_owned(), String::new()),
                    ("PATCH /v1/captures/1001 HTTP/1.1".to_owned(), expected_body.to_owned()),
                ]
            );
        }
    }
}
