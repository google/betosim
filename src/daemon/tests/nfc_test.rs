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

use futures::StreamExt;
use netsim_proto::nfc_service::{GetStatusRequest, PollRequest, SendApduRequest, SetPowerRequest};

use crate::world::World;

#[tokio::test]
async fn test_grpc_nfc_service() {
    let mut world = World::new().await;
    world.when_spawn_daemon().await;

    // Test 1: GetStatus for all NFC chips (chip_id = 0)
    let mut get_status_req = GetStatusRequest::new();
    get_status_req.chip_id = 0;
    let get_status_resp = world
        .nfc_client
        .get_status_async(&get_status_req)
        .expect("Failed to call get_status_async")
        .await
        .expect("Failed to get status response");
    assert!(get_status_resp.chips.is_empty());

    // Test 2: SetPower on default fallback chip 0
    let mut set_power_req = SetPowerRequest::new();
    set_power_req.chip_id = 0;
    set_power_req.power_on = false;
    let set_power_resp = world
        .nfc_client
        .set_power_async(&set_power_req)
        .expect("Failed to call set_power_async")
        .await
        .expect("Failed to get set power response");
    let chip = set_power_resp.chip.0.expect("Expected chip in response");
    assert_eq!(chip.id, 0);
    assert_eq!(chip.name, "nfc-default");

    // Test 3: Poll on default fallback chip 0
    let mut poll_req = PollRequest::new();
    poll_req.chip_id = 0;
    let mut poll_stream = world.nfc_client.poll(&poll_req).expect("Failed to call poll");
    let poll_resp = poll_stream
        .next()
        .await
        .expect("Expected poll item")
        .expect("Expected successful poll response");
    assert_eq!(poll_resp.target_id, 1);
    assert_eq!(poll_resp.tag_data, vec![0x04, 0x00]);

    // Test 4: SendApdu on default fallback chip 0
    let mut apdu_req = SendApduRequest::new();
    apdu_req.chip_id = 0;
    apdu_req.apdu = vec![0x00, 0x11, 0x22, 0x33];
    let apdu_resp = world
        .nfc_client
        .send_apdu_async(&apdu_req)
        .expect("Failed to call send_apdu_async")
        .await
        .expect("Failed to get apdu response");
    assert_eq!(apdu_resp.response, vec![0x90, 0x00]);
}

// Scenario: Start two Cuttlefish NFC instances via -s inherited FDs and isolate NCI and power
#[cfg(all(unix, feature = "cuttlefish"))]
#[test]
fn test_multi_instance_cuttlefish_fd_startup_str_nfc_isolation() {
    const INSTANCE_0: &str = "cvd-nfc-0";
    const INSTANCE_1: &str = "cvd-nfc-1";

    // Given two Cuttlefish NFC instances passed to netsimd via -s with distinct fdIn/fdOut FDs
    let scenario = |mut world: World| async move {
        // Then both instances register distinct powered-on NFC chips
        let (chip0_id, chip1_id) = world.then_two_cuttlefish_nfc_chips_registered().await;
        assert_ne!(chip0_id, chip1_id);
        world.then_nfc_chip_power_is(chip0_id, true).await;
        world.then_nfc_chip_power_is(chip1_id, true).await;

        // When each instance sends NCI CORE_RESET while both chips are powered on
        // Then each instance receives its own reset response and notification without cross-talk
        world.when_guest_sends_nci_core_reset(0).await;
        world.then_guest_receives_nci_reset(0).await;
        world.then_guest_receives_no_nci(1).await;

        world.when_guest_sends_nci_core_reset(1).await;
        world.then_guest_receives_nci_reset(1).await;
        world.then_guest_receives_no_nci(0).await;

        // When chip 0 is powered off via NfcService
        world.when_set_nfc_power(chip0_id, false).await;

        // Then only chip 0 reports powered off
        world.then_nfc_chip_power_is(chip0_id, false).await;
        world.then_nfc_chip_power_is(chip1_id, true).await;

        // When both instances send NCI CORE_RESET after chip 0 powers off
        // Completing instance 1's round-trip gives the daemon time to process instance 0's
        // reset before probing silence on instance 0.
        world.when_guest_sends_nci_core_reset(0).await;
        world.when_guest_sends_nci_core_reset(1).await;

        // Then instance 1 receives its reset response and notification while instance 0 stays silent
        world.then_guest_receives_nci_reset(1).await;
        world.then_guest_receives_no_nci(0).await;
        world.then_guest_receives_no_nci(1).await;
    };

    // SAFETY: This is a synchronous `#[test]` entry point. In the parent test binary the helper
    // only creates socketpairs and spawns an isolated child with `--exact ... --test-threads=1`;
    // when that child re-enters this test, this call runs before any code in the child process
    // starts a Tokio runtime or claims ownership of any FD > 2.
    unsafe {
        World::when_run_isolated_cuttlefish_fd_startup_nfc_test(
            module_path!(),
            "test_multi_instance_cuttlefish_fd_startup_str_nfc_isolation",
            &[INSTANCE_0, INSTANCE_1],
            scenario,
        );
    }
}

#[cfg(unix)]
fn short_rf_socket_dir() -> tempfile::TempDir {
    // Headroom below macOS (104-byte) and Linux (108-byte) `sun_path` limits.
    let make = |p| tempfile::Builder::new().prefix("nsr_").tempdir_in(p);
    make(std::env::temp_dir().as_path())
        .ok()
        .filter(|d| d.path().join(".rffff000/s").as_os_str().len() < 100)
        .unwrap_or_else(|| make(std::path::Path::new("/tmp")).expect("short /tmp rf dir"))
}

// Scenario: Daemon --casimir-rf-path omits the socket from netsim.ini,
// forwards framed RF packets between peers, and removes the socket on shutdown
#[cfg(unix)]
#[tokio::test]
async fn test_daemon_casimir_rf_path_serves_rf_and_cleans_up_on_shutdown() {
    use daemon::casimir_rf_testing::{BROADCAST_RECEIVER, RfFrame, RfPeer};

    const SPOOFED_SENDER: u16 = 0x1234;
    const SHUTDOWN_DEADLINE_MS: u64 = 5000;

    // Given a short UDS path declared before World so the daemon drops before the directory
    let socket_dir = short_rf_socket_dir();
    let socket_path = socket_dir.path().join("rf.sock");
    let socket_path_str = socket_path.to_str().expect("socket_path must be valid UTF-8");

    // When netsimd starts with --casimir-rf-path and holds a keepalive lease
    let mut world = World::new_with_cli_args(&["--casimir-rf-path", socket_path_str]).await;
    world.when_spawn_daemon().await;
    world.when_open_keepalive().await;

    // Then the compatibility socket is not advertised in netsim.ini
    let ini_path = world.get_temp_dir().join(common::util::ini_file::get_ini_filename(1));
    let ini = std::fs::read_to_string(&ini_path).expect("read netsim.ini");
    assert!(!ini.contains("casimir") && !ini.contains(socket_path_str), "unexpected in {ini}");

    // When two RF peers connect and peer 1 sends a broadcast Data RfPacket
    let mut peer1 = RfPeer::connect(&socket_path).await;
    let mut peer2 = RfPeer::connect(&socket_path).await;
    let peer1_id = peer1.wait_until_attached(&mut peer2).await;
    peer1.send(&RfFrame::data(SPOOFED_SENDER, BROADCAST_RECEIVER, b"ping".to_vec())).await;
    let received = peer2.recv_non_sync().await;

    // Then peer 2 receives the frame with the sender field rewritten and payload preserved
    assert_ne!(received.sender, SPOOFED_SENDER);
    assert_eq!((received.sender, received.payload.as_slice()), (peer1_id, b"ping".as_slice()));

    // When the keepalive lease closes so the daemon shuts down cleanly
    world.when_close_keepalive();
    world.then_daemon_shutdown(SHUTDOWN_DEADLINE_MS).await;

    // Then the compatibility socket path is removed
    let kind = std::fs::symlink_metadata(&socket_path).expect_err("socket removed").kind();
    assert_eq!(kind, std::io::ErrorKind::NotFound);
}

// Scenario: Daemon rejects --casimir-rf-path on an existing regular file without deleting it
#[cfg(unix)]
#[tokio::test]
async fn test_daemon_casimir_rf_path_rejects_regular_file() {
    // Given an existing regular file at the requested socket path
    let target_dir = short_rf_socket_dir();
    let target_file = target_dir.path().join("existing");
    std::fs::write(&target_file, b"keep").expect("write sentinel file");

    // When netsimd starts with --casimir-rf-path pointing to that regular file
    // Then startup fails mentioning the non-socket path, leaves no .ini file, and keeps the file
    World::then_casimir_rf_start_fails(&target_file, None, "non-socket").await;
    assert_eq!(std::fs::read(&target_file).expect("read sentinel file"), b"keep");
}

// Scenario: Daemon rejects --casimir-rf-path when it aliases --grpc-uds-path
#[cfg(unix)]
#[tokio::test]
async fn test_daemon_casimir_rf_path_rejects_matching_grpc_uds_path() {
    // Given a non-lexical `..` path alias for both socket flags
    let socket_dir = short_rf_socket_dir();
    std::fs::create_dir(socket_dir.path().join("sub")).expect("create subdir");
    let shared_path = socket_dir.path().join("rf.sock");
    let alias_path = socket_dir.path().join("sub").join("..").join("rf.sock");

    // When netsimd starts with both flags resolving to the same socket
    // Then startup fails without creating the socket or netsim.ini
    World::then_casimir_rf_start_fails(&alias_path, Some(&shared_path), "--grpc-uds-path").await;
    let kind = std::fs::symlink_metadata(&shared_path).expect_err("socket absent").kind();
    assert_eq!(kind, std::io::ErrorKind::NotFound);
}
