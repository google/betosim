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

use netsim_model::Position;
use netsim_packets::{HwsimCmd, MacAddress};

use crate::world::{AP_BSSID, TEST_AP_PERM_MAC, World};

const GUEST_PERM_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x01, 0x00];
const GUEST_VIF_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x01, 0x01];

// Scenario: Guest radio registered via AddMacAddr appears in ListStations before any TX frame
#[tokio::test]
async fn test_add_mac_addr_listed_before_first_frame_without_tx_info() {
    // Given a raw Wi-Fi chip registered with the actor
    let mut world = World::with_error_stats().await;
    world.given_raw_chip(1, GUEST_PERM_MAC).await;
    // When the chip sends HwsimCmd::AddMacAddr with its permanent and VIF MAC addresses
    world.send_mac_addr(1, HwsimCmd::AddMacAddr, GUEST_PERM_MAC, GUEST_VIF_MAC).await;
    // Then the guest radio is listed immediately with no frames or errors emitted
    let guest = world.then_station_appears_in_list(MacAddress::new(GUEST_PERM_MAC)).await;
    assert_eq!((guest.hwsim_addr, guest.is_ap), (MacAddress::new(GUEST_PERM_MAC), false));
    world.then_raw_chip_receives_no_frames(1).await;
    world.then_error_stats_are_empty();
}

// Scenario: Hosted AP appears in ListStations with its BSSID and channel frequency
#[tokio::test]
async fn test_hosted_ap_listed_in_station_directory() {
    // Given a running WifiActor world
    let mut world = World::new().await;
    // When a hosted AP is created
    world.given_an_ap().await;
    // Then the hosted AP appears in ListStations with its BSSID and 2412 MHz frequency
    let ap = world.then_station_appears_in_list(MacAddress::new(TEST_AP_PERM_MAC)).await;
    assert_eq!((ap.is_ap, ap.hwsim_addr, ap.freq), (true, MacAddress::new(AP_BSSID), 2412));
}

// Scenario: AddMacAddr and DelMacAddr manage guest VIF stations without TX info or errors
#[tokio::test]
async fn test_add_and_del_mac_addr_without_tx_info_or_errors() {
    // Given a guest chip with an active VIF station registered via AddMacAddr and a NullFunc frame
    let mut world = World::with_error_stats().await;
    world.given_an_ap().await;
    world.given_raw_chip_with_vif(1, GUEST_PERM_MAC, GUEST_VIF_MAC).await;
    world.when_raw_chip_sends_nullfunc(1, GUEST_PERM_MAC, AP_BSSID, 2412).await;
    world.then_station_appears_in_list(MacAddress::new(GUEST_VIF_MAC)).await;
    // When the chip sends HwsimCmd::DelMacAddr for the VIF
    world.send_mac_addr(1, HwsimCmd::DelMacAddr, GUEST_PERM_MAC, GUEST_VIF_MAC).await;
    // Then the VIF is removed, the eager perm-MAC station remains, and no errors occur
    world.then_station_appears_in_list(MacAddress::new(GUEST_PERM_MAC)).await;
    world.then_station_not_in_list(MacAddress::new(GUEST_VIF_MAC)).await;
    world.then_error_stats_are_empty();
}

// Scenario: Patching a hosted AP updates its frequency and position in ListStations
#[tokio::test]
async fn test_ap_patch_updates_station_directory_frequency_and_position() {
    // Given a hosted AP in the WifiActor world
    let mut world = World::new().await;
    let ap_id = world.given_an_ap().await;
    let new_pos = Position { x: 3.0, y: 4.0, z: 5.0 };
    // When the AP is patched to a new 3D position and channel 36
    world.when_ap_is_patched(ap_id, new_pos, 36).await;
    // Then ListStations reports the updated 5180 MHz frequency and position
    let ap = world.then_station_appears_in_list(MacAddress::new(TEST_AP_PERM_MAC)).await;
    assert_eq!((ap.freq, ap.position), (5180, wifi_actor::WifiPosition { x: 3.0, y: 4.0, z: 5.0 }));
}

// Scenario: Deleting a hosted AP removes it from ListStations
#[tokio::test]
async fn test_ap_delete_removes_ap_from_station_directory() {
    // Given a hosted AP currently listed in ListStations
    let mut world = World::new().await;
    let ap_id = world.given_an_ap().await;
    world.then_station_appears_in_list(MacAddress::new(TEST_AP_PERM_MAC)).await;
    // When the hosted AP is deleted
    world.when_ap_is_deleted(ap_id).await;
    // Then the AP no longer appears in ListStations
    world.then_station_not_in_list(MacAddress::new(TEST_AP_PERM_MAC)).await;
}
