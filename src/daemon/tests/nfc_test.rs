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
#[cfg(all(target_os = "linux", feature = "cuttlefish"))]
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
