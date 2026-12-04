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

use netsim_packets::management_subtype;

use crate::world::{AP_BSSID, TestApId, World};

const OPEN_AUTH_SEQ1_BODY: [u8; 6] = [0x00, 0x00, 0x01, 0x00, 0x00, 0x00];
const ASSOC_REQ_BODY: [u8; 4] = [0x11, 0x04, 0x0a, 0x00];
const DISASSOC_REASON_STA_LEAVING: [u8; 2] = [0x08, 0x00];
const ASSOC_STATUS_SUCCESS: u16 = 0;
const ASSOC_STATUS_DENIED: u16 = 1;
const CANDIDATE_AP_ID: TestApId = TestApId::new(1002);
const CANDIDATE_BSSID: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x09];

#[derive(Clone, Copy)]
enum AssocKind {
    Assoc,
    Reassoc { current_ap: [u8; 6] },
}

const fn build_reassoc_req_body(current_ap: [u8; 6]) -> [u8; 10] {
    let [c0, c1, l0, l1] = ASSOC_REQ_BODY;
    let [m0, m1, m2, m3, m4, m5] = current_ap;
    [c0, c1, l0, l1, m0, m1, m2, m3, m4, m5]
}

async fn send_assoc_and_expect_status(
    world: &mut World,
    chip_idx: usize,
    sta_mac: [u8; 6],
    hw_mac: [u8; 6],
    bssid: [u8; 6],
    kind: AssocKind,
    expected_status: u16,
) {
    let reassoc_body;
    let (req_subtype, body): (_, &[u8]) = match kind {
        AssocKind::Assoc => (management_subtype::ASSOCIATION_REQUEST, &ASSOC_REQ_BODY),
        AssocKind::Reassoc { current_ap } => {
            reassoc_body = build_reassoc_req_body(current_ap);
            (management_subtype::REASSOCIATION_REQUEST, &reassoc_body)
        }
    };
    world
        .when_chip_sends_mgmt_with_hwsim(chip_idx, req_subtype, sta_mac, hw_mac, bssid, body)
        .await;
    match kind {
        AssocKind::Assoc => {
            world.then_chip_receives_assoc_resp_status(chip_idx, bssid, expected_status).await;
        }
        AssocKind::Reassoc { .. } => {
            world.then_chip_receives_reassoc_resp_status(chip_idx, bssid, expected_status).await;
        }
    }
}

async fn associate_chip_with_hwsim(
    world: &mut World,
    chip_idx: usize,
    sta_mac: [u8; 6],
    hw_mac: [u8; 6],
    bssid: [u8; 6],
    kind: AssocKind,
) {
    world
        .when_chip_sends_mgmt_with_hwsim(
            chip_idx,
            management_subtype::AUTHENTICATION,
            sta_mac,
            hw_mac,
            bssid,
            &OPEN_AUTH_SEQ1_BODY,
        )
        .await;
    world
        .then_chip_receives_mgmt_from_bssid(chip_idx, management_subtype::AUTHENTICATION, bssid)
        .await;

    send_assoc_and_expect_status(
        world,
        chip_idx,
        sta_mac,
        hw_mac,
        bssid,
        kind,
        ASSOC_STATUS_SUCCESS,
    )
    .await;
}

async fn assert_failed_roam_preserves_prior_ap_hwsim_alias(
    randomized_mac: [u8; 6],
    hw_mac: [u8; 6],
    roam_kind: AssocKind,
) {
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_a_deny_acl_ap(CANDIDATE_AP_ID, CANDIDATE_BSSID, vec![randomized_mac]).await;
    world.given_a_chip(1).await;

    associate_chip_with_hwsim(&mut world, 0, randomized_mac, hw_mac, AP_BSSID, AssocKind::Assoc)
        .await;

    send_assoc_and_expect_status(
        &mut world,
        0,
        randomized_mac,
        hw_mac,
        CANDIDATE_BSSID,
        roam_kind,
        ASSOC_STATUS_DENIED,
    )
    .await;

    world.then_shared_keys_maps_mac_to_bssid(randomized_mac, AP_BSSID);
    world.then_hwsim_alias_maps_to(hw_mac, randomized_mac, AP_BSSID);
}

// ============================================================================
// Feature: SLIRP Dual MAC Mapping (Randomized 802.11 SA vs HWSIM Transmitter MAC)
// ============================================================================

// Scenario: SlirpGateway delivers downlink traffic addressed to a station's HWSIM MAC when using a
//   randomized 802.11 MAC
// Given a Wifi World with an active AP and a station whose 802.11 SA (00:00:00:00:00:02) differs
//   from its HWSIM MAC (00:00:00:00:00:03)
// When the station transmits an uplink frame establishing the dual mapping and SlirpGateway
//   receives a downlink Ethernet frame addressed to the HWSIM MAC
// Then SharedKeyStore maps both MACs to the AP BSSID and SlirpGateway::handle_incoming resolves
//   the BSSID and forwards the frame to the station without dropping it
#[tokio::test]
async fn test_slirp_does_not_drop_with_dual_mapping() {
    // Given: A World with an active AP and a station using a randomized 802.11 MAC
    // distinct from its HWSIM hardware MAC.
    let mut world = World::new().await;
    world.given_an_ap().await;

    let randomized_mac = [0x00, 0x00, 0x00, 0x00, 0x00, 0x02];
    let hw_mac = [0x00, 0x00, 0x00, 0x00, 0x00, 0x03];

    // When: The station transmits an uplink frame establishing the dual mapping in SharedKeyStore.
    world.given_a_chip_with_randomized_mac(1, randomized_mac, hw_mac).await;

    // Then: Both the randomized MAC and hardware MAC are mapped to the AP BSSID in SharedKeyStore,
    // and SlirpGateway::handle_incoming resolves hw_mac via SharedKeyStore::get_station_bssid and
    // delivers the downlink payload to the station without dropping.
    world.then_shared_keys_maps_mac_to_bssid(randomized_mac, AP_BSSID);
    world.then_shared_keys_maps_mac_to_bssid(hw_mac, AP_BSSID);
    world.then_slirp_gateway_delivers_downlink_to_mac(0, hw_mac, "Hello Dual Mapping");
}

// Scenario: Accepting an AssocReq with a randomized MAC promotes the staged hwsim_aliases mapping
// Given a Wifi World with an active AP and an unassociated station whose 802.11 SA differs from
//   its HWSIM transmitter MAC
// When the station completes open Auth and AssocReq through WifiActor and ApActor accepts
// Then SharedKeyStore promotes hwsim_aliases[hw_mac] -> randomized_mac bound to AP_BSSID
#[tokio::test]
async fn test_assoc_req_with_randomized_mac_promotes_hwsim_alias_on_acceptance() {
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_a_chip(1).await;

    let randomized_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x22];
    let hw_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x23];

    associate_chip_with_hwsim(&mut world, 0, randomized_mac, hw_mac, AP_BSSID, AssocKind::Assoc)
        .await;

    world.then_hwsim_alias_maps_to(hw_mac, randomized_mac, AP_BSSID);
}

// Scenario: Failed roam AssocReq to an ACL-denying candidate AP preserves prior AP hwsim_aliases
// Given a station with randomized SA != hw_mac associated to AP_BSSID and a candidate AP denying
//   that station via MAC ACL
// When the station sends an AssocReq to the candidate AP and receives a rejected AssocResp
// Then both randomized_mac and hw_mac remain mapped to AP_BSSID via hwsim_aliases
#[tokio::test]
async fn test_failed_roam_assoc_with_randomized_mac_preserves_prior_ap_hwsim_alias() {
    let randomized_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x32];
    let hw_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x33];
    assert_failed_roam_preserves_prior_ap_hwsim_alias(randomized_mac, hw_mac, AssocKind::Assoc)
        .await;
}

// Scenario: Prior randomized MAC Disassoc does not clear the active roamed hwsim_aliases mapping
// Given a radio (hw_mac) associated to AP_BSSID as sta_1 and then roamed to CANDIDATE_BSSID as
//   sta_2 under per-SSID MAC randomization
// When sta_1 sends a Disassociation frame to AP_BSSID using hw_mac
// Then sta_1 is removed from SharedKeyStore while hwsim_aliases[hw_mac] stays mapped to sta_2 on
//   CANDIDATE_BSSID
#[tokio::test]
async fn test_prior_randomized_mac_disassoc_preserves_active_hwsim_alias() {
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_an_open_ap(CANDIDATE_AP_ID, CANDIDATE_BSSID).await;
    world.given_a_chip(1).await;

    let sta_1 = [0x02, 0x00, 0x00, 0x00, 0x00, 0x41];
    let sta_2 = [0x02, 0x00, 0x00, 0x00, 0x00, 0x42];
    let hw_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x43];

    associate_chip_with_hwsim(&mut world, 0, sta_1, hw_mac, AP_BSSID, AssocKind::Assoc).await;
    associate_chip_with_hwsim(&mut world, 0, sta_2, hw_mac, CANDIDATE_BSSID, AssocKind::Assoc)
        .await;

    world
        .when_chip_sends_mgmt_with_hwsim(
            0,
            management_subtype::DISASSOCIATION,
            sta_1,
            hw_mac,
            AP_BSSID,
            &DISASSOC_REASON_STA_LEAVING,
        )
        .await;

    world.then_station_removed_from_shared_keys(sta_1).await;
    world.then_hwsim_alias_maps_to(hw_mac, sta_2, CANDIDATE_BSSID);
}

// Scenario: Prior randomized MAC NullData before Disassoc does not overwrite active hwsim_aliases
// Given a radio (hw_mac) associated to AP_BSSID as sta_1 and then roamed to CANDIDATE_BSSID as
//   sta_2 under per-SSID MAC randomization
// When sta_1 sends a hosted NullData frame followed by Disassociation to AP_BSSID using hw_mac
// Then sta_1 is removed from SharedKeyStore while hwsim_aliases[hw_mac] stays mapped to sta_2 on
//   CANDIDATE_BSSID
#[tokio::test]
async fn test_prior_randomized_mac_nodata_preserves_active_hwsim_alias() {
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_an_open_ap(CANDIDATE_AP_ID, CANDIDATE_BSSID).await;
    world.given_a_chip(1).await;

    let sta_1 = [0x02, 0x00, 0x00, 0x00, 0x00, 0x51];
    let sta_2 = [0x02, 0x00, 0x00, 0x00, 0x00, 0x52];
    let hw_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x53];

    associate_chip_with_hwsim(&mut world, 0, sta_1, hw_mac, AP_BSSID, AssocKind::Assoc).await;
    associate_chip_with_hwsim(&mut world, 0, sta_2, hw_mac, CANDIDATE_BSSID, AssocKind::Assoc)
        .await;

    world.when_chip_sends_nodata_with_hwsim(0, sta_1, hw_mac, AP_BSSID).await;
    world
        .when_chip_sends_mgmt_with_hwsim(
            0,
            management_subtype::DISASSOCIATION,
            sta_1,
            hw_mac,
            AP_BSSID,
            &DISASSOC_REASON_STA_LEAVING,
        )
        .await;

    world.then_station_removed_from_shared_keys(sta_1).await;
    world.then_hwsim_alias_maps_to(hw_mac, sta_2, CANDIDATE_BSSID);
}

// Scenario: Accepting a ReassocReq with a randomized MAC promotes the staged hwsim_aliases mapping
// Given a Wifi World with an active AP and an unassociated station whose 802.11 SA differs from
//   its HWSIM transmitter MAC
// When the station completes open Auth and ReassocReq through WifiActor and ApActor accepts
// Then SharedKeyStore promotes hwsim_aliases[hw_mac] -> randomized_mac bound to AP_BSSID
#[tokio::test]
async fn test_reassoc_req_with_randomized_mac_promotes_hwsim_alias_on_acceptance() {
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_a_chip(1).await;

    let randomized_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x62];
    let hw_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x63];

    associate_chip_with_hwsim(
        &mut world,
        0,
        randomized_mac,
        hw_mac,
        AP_BSSID,
        AssocKind::Reassoc { current_ap: AP_BSSID },
    )
    .await;

    world.then_hwsim_alias_maps_to(hw_mac, randomized_mac, AP_BSSID);
}

// Scenario: Failed roam ReassocReq to an ACL-denying candidate AP preserves prior AP hwsim_aliases
// Given a station with randomized SA != hw_mac associated to AP_BSSID and a candidate AP denying
//   that station via MAC ACL
// When the station sends a ReassocReq to the candidate AP and receives a rejected ReassocResp
// Then both randomized_mac and hw_mac remain mapped to AP_BSSID via hwsim_aliases
#[tokio::test]
async fn test_failed_roam_reassoc_with_randomized_mac_preserves_prior_ap_hwsim_alias() {
    let randomized_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x72];
    let hw_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x73];
    assert_failed_roam_preserves_prior_ap_hwsim_alias(
        randomized_mac,
        hw_mac,
        AssocKind::Reassoc { current_ap: AP_BSSID },
    )
    .await;
}
