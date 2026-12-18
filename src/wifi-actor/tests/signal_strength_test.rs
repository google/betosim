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

use netsim_model::{ChipClient, ChipId, ChipUpdate, PoseUpdate, Position};
use netsim_packets::{MacAddress, TxRate};

use crate::world::{TEST_AP_PERM_MAC, World};

const TEST_AP_ALIASED_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x03, 0xe9, 0x00];
const DEFAULT_ORIGIN_TX_COOKIE: u64 = 42;
const UNUSED_TX_RATE: TxRate = TxRate { idx: 0xff, count: 0 };

async fn two_chip_world() -> (World, u32, u32, MacAddress, MacAddress) {
    let mut world = World::new().await;
    let (c1, c2) = (world.given_a_chip(1).await, world.given_a_chip(2).await);
    let (m1, m2) = (MacAddress::new(world.chips[0].mac), MacAddress::new(world.chips[1].mac));
    world.then_station_appears_in_list(m1).await;
    world.then_station_appears_in_list(m2).await;
    (world, c1, c2, m1, m2)
}

#[tokio::test]
async fn test_link_rssi_override_is_directional_and_beats_snr() {
    // Scenario: A per-link RSSI override wins over SNR in one direction only
    // Given two chips with an SNR override of 40 between them
    let (mut world, chip1_id, chip2_id, mac1, mac2) = two_chip_world().await;
    world.wifi_client.set_snr(mac1, mac2, 40).await.unwrap();
    // When chip 1 sets a -73 dBm link RSSI to chip 2 and both chips send unicast
    let patch = ChipUpdate { links: Some(vec![(ChipId(chip2_id), -73)]), ..Default::default() };
    world.wifi_client.update(ChipId(chip1_id), patch).await.unwrap();
    world.when_chip_transmits_unicast(0, 1, "a-to-b").await;
    world.when_chip_transmits_unicast(1, 0, "b-to-a").await;
    // Then chip 2 hears -73 dBm while chip 1 still hears the SNR-derived level
    assert_eq!(world.then_chip_receives_signal_dbm(1, b"a-to-b").await, -73);
    assert_eq!(world.then_chip_receives_signal_dbm(0, b"b-to-a").await, -51);
}

#[tokio::test]
async fn test_set_position_and_tx_power_clear_snr_override_for_3d_fspl() {
    // Scenario: SetPosition and SetTxPower clear the SNR override and use 3D FSPL
    // Given two chips with an SNR override of 35 between them
    let (mut world, chip1_id, _, mac1, mac2) = two_chip_world().await;
    world.wifi_client.set_snr(mac1, mac2, 35).await.unwrap();
    // When chip 1 moves 10 m away and sends unicast
    let moved = Position { x: 6.0, y: 8.0, z: 0.0 };
    world.wifi_client.set_position(mac1, moved).await.unwrap();
    world.when_chip_transmits_unicast(0, 1, "after-move").await;
    // Then chip 2 hears the 3D FSPL level and chip 1's pose matches the new position
    assert_eq!(world.then_chip_receives_signal_dbm(1, b"after-move").await, -50);
    assert_eq!(world.wifi_client.read(ChipId(chip1_id)).await.unwrap().pose.position, moved);

    // When a new SNR override is set, then chip 1 raises tx power to 20 dBm
    world.wifi_client.set_snr(mac1, mac2, 20).await.unwrap();
    world.wifi_client.set_tx_power(mac1, 20).await.unwrap();
    world.when_chip_transmits_unicast(0, 1, "after-tx-power").await;
    // Then chip 2 hears the 3D FSPL level for the new tx power
    assert_eq!(world.then_chip_receives_signal_dbm(1, b"after-tx-power").await, -40);
}

#[tokio::test]
async fn test_chip_update_pose_updates_3d_fspl_rssi() {
    // Scenario: A ChipUpdate pose change updates the 3D FSPL RSSI
    // Given two chips and a pose that puts chip 1 10 m away
    let (mut world, chip1_id, _, _, _) = two_chip_world().await;
    let pose =
        PoseUpdate { position: Some(Position { x: 6.0, y: 8.0, z: 0.0 }), ..Default::default() };
    // When chip 1 applies the pose through ChipUpdate and sends unicast
    world
        .wifi_client
        .update(ChipId(chip1_id), ChipUpdate { pose, ..Default::default() })
        .await
        .unwrap();
    world.when_chip_transmits_unicast(0, 1, "pose-move").await;
    // Then chip 2 hears the 3D FSPL level for the new distance
    assert_eq!(world.then_chip_receives_signal_dbm(1, b"pose-move").await, -50);
}

#[tokio::test]
async fn test_hosted_ap_aliased_set_tx_power_updates_downlink_rssi() {
    // Scenario: SetTxPower on the hosted AP's aliased MAC updates downlink RSSI
    // Given a hosted AP and one guest chip, with the AP listed as a station
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_a_chip(1).await;
    world.then_station_appears_in_list(MacAddress::new(TEST_AP_PERM_MAC)).await;
    // When tx power is set to 20 dBm via the AP's aliased MAC and the AP sends unicast
    world.wifi_client.set_tx_power(MacAddress::new(TEST_AP_ALIASED_MAC), 20).await.unwrap();
    world.when_infra_transmits_unicast(0, "ch1-20dbm").await;
    // Then the guest chip hears the AP at the new downlink level
    assert_eq!(world.then_chip_receives_signal_dbm(0, b"ch1-20dbm").await, -20);
}

#[tokio::test]
async fn test_default_origin_unicast_reports_single_attempt_and_minus_30_dbm() {
    // Scenario: Default origin 2.4 GHz RX is -30 dBm and ACK uses one attempt
    // Given two chips at the default origin with no signal overrides
    let (mut world, _, _, _, _) = two_chip_world().await;
    let rates =
        [TxRate { idx: 7, count: 4 }, TxRate { idx: 5, count: 3 }, UNUSED_TX_RATE, UNUSED_TX_RATE];
    // When chip 1 transmits unicast on 2412 MHz with multi-entry retry counts
    world
        .when_chip_transmits_unicast_with_tx_info(
            0,
            1,
            "default-origin",
            DEFAULT_ORIGIN_TX_COOKIE,
            &rates,
        )
        .await;
    // Then chip 2 hears -30 dBm and the ACK marks only the first rate used
    assert_eq!(world.then_chip_receives_signal_dbm(1, b"default-origin").await, -30);
    assert_eq!(
        world.then_chip_receives_acked_tx_rates(0, DEFAULT_ORIGIN_TX_COOKIE).await,
        [TxRate { idx: 7, count: 1 }, UNUSED_TX_RATE, UNUSED_TX_RATE, UNUSED_TX_RATE]
    );
}
