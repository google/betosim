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

use std::time::Duration;

use ap_actor::{ApConfig, Position, WifiMode};
use netsim_packets::MacAddr;

use crate::world::ApWorld;

// ============================================================================
// Feature: System Resilience and Lifecycle Management
//
// As a system administrator, I want the AP services to gracefully handle
// system events and resource cleanup to prevent leaks or zombie processes.
// ============================================================================

// Scenario: Actor shuts down when the input stream is closed
// Given a registered AP
// When the input stream is closed
// Then the actor task should exit
#[tokio::test]
async fn test_actor_shutdown_on_stream_close() {
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap("LifecycleAP").await;

    // When
    world.when_input_stream_closed().await;

    // Then
    world.then_actor_shuts_down().await;
}

// Scenario: Actor shuts down when the sink errors (closed)
// Given a registered AP
// When the output sink is closed
// Then the actor task should exit (upon next write attempt)
#[tokio::test]
async fn test_actor_shutdown_on_sink_error() {
    let mut world = ApWorld::new().await;
    world.given_a_registered_ap("SinkErrorAP").await;

    // When
    world.when_sink_closed().await;

    // Then
    world.then_actor_shuts_down().await;
}

// Scenario: Create Duplicate BSSID
// Given a running Actor
// When two APs are created with the same BSSID
// Then both creations succeed (System allows overwriting/sharing)
#[tokio::test]
async fn test_create_duplicate_bssid() {
    let mut world = ApWorld::new().await;

    // Create AP1
    let config1 = ap_actor::ApConfig {
        ssid: "Dup1".to_string(),
        bssid: "02:AA:00:00:00:01".try_into().unwrap(),
        channel: 1,
        hw_mode: WifiMode::G,
        wpa_passphrase: None,
        beacon_interval: 100,
        country_code: None,
        dtim_period: 2,
        hidden_ssid: false,
        sae: false,
        wmm_enabled: true,
        enterprise_enabled: false,
        mac_acl_mode: 0,
        mac_acl_list: vec![],
        ftm_responder_enabled: true,
        position: Position::default(),
    };

    // Create AP2 (Same BSSID)
    let config2 = ap_actor::ApConfig {
        ssid: "Dup2".to_string(),
        bssid: "02:AA:00:00:00:01".try_into().unwrap(),
        channel: 6,
        hw_mode: WifiMode::G,
        wpa_passphrase: None,
        beacon_interval: 100,
        country_code: None,
        dtim_period: 2,
        hidden_ssid: false,
        sae: false,
        wmm_enabled: true,
        enterprise_enabled: false,
        mac_acl_mode: 0,
        mac_acl_list: vec![],
        ftm_responder_enabled: true,
        position: Position::default(),
    };

    // Direct client usage as ApWorld helpers might mask IDs or return types
    let id1 = 1001;
    let id2 = 1002;
    let res1 = world.client.create_ap(Some(id1), config1).await;
    let res2 = world.client.create_ap(Some(id2), config2).await;

    assert!(res1.is_ok(), "First AP creation failed");
    assert!(res2.is_ok(), "Second AP creation with duplicate BSSID failed");
}

// Scenario: Delete Non-Existent AP
// Given a running Actor
// When deleting an AP ID that does not exist
// Then the operation succeeds (Idempotent / No Error)
#[tokio::test]
async fn test_delete_non_existent_ap() {
    let world = ApWorld::new().await;

    // Delete random ID
    let result = world.client.destroy_ap(9999).await;

    assert!(result.is_ok(), "Deleting non-existent AP should not return error");
}

// Scenario: AP Lifecycle CRUD (Create, Read, Update, Delete)
// Given a running Actor
// When an AP is Created, Retrieved, Updated, Listed, and Deleted
// Then all operations reflect the expected state changes
#[tokio::test]
async fn test_ap_lifecycle_crud() {
    let mut world = ApWorld::new().await;

    // 1. Create
    world.given_a_registered_ap("CrudAP").await;
    let id = world.ap_id.expect("AP ID missing");

    // 2. Get
    let ap_state = world.client.get_ap(id).await.expect("Get failed").expect("AP not found");
    assert_eq!(ap_state.config.ssid, "CrudAP");

    // 3. Update
    let updated_state = world
        .client
        .update_ap(id, Some("UpdatedAP".to_string()), None)
        .await
        .expect("Update failed");
    assert_eq!(updated_state.config.ssid, "UpdatedAP");

    // Verify Update with Get
    let ap_state_new = world.client.get_ap(id).await.expect("Get failed").expect("AP not found");
    assert_eq!(ap_state_new.config.ssid, "UpdatedAP");

    // 4. List
    world.given_a_registered_ap("SecondAP").await;
    let list = world.client.list_aps().await.expect("List failed");
    assert!(list.len() >= 2);
    assert!(list.iter().any(|(_, ap)| ap.config.ssid == "UpdatedAP"));
    assert!(list.iter().any(|(_, ap)| ap.config.ssid == "SecondAP"));

    // 5. Delete
    world.when_ap_is_deleted().await; // Deletes the stored ap_id (SecondAP)
    let list_after = world.client.list_aps().await.expect("List failed");
    assert!(!list_after.iter().any(|(_, ap)| ap.config.ssid == "SecondAP"));
    assert!(list_after.iter().any(|(_, ap)| ap.config.ssid == "UpdatedAP")); // First
    // one still
    // there
}

// Scenario: Reset Restores Default AP and Clears Dynamic APs
//   Given a running AP Actor with a custom initial Default AP (id: 0)
//   And the Default AP is mutated with altered SSID, channel, and
//   disabled state
//   And a dynamic AP (id: 1) is created with station keys populated
//   When the AP client reset action is called
//   Then dynamic APs should be removed
//   And the Default AP should be restored to its initial configuration
//   And shared key store sessions and dynamic BSSIDs should be cleared
//   And the next dynamic AP ID should reset to 1
#[tokio::test]
async fn test_reset_restores_default_ap_and_clears_dynamic_aps() {
    let world = ApWorld::new().await;

    // Given
    let initial_config = ap_actor::ApConfig {
        ssid: "InitialWifi".to_string(),
        channel: 11,
        ..ap_actor::ApConfig::default()
    };
    let id0 =
        world.client.create_ap(Some(0), initial_config).await.expect("Failed to create default AP");
    assert_eq!(id0, 0);

    // Mutate default AP
    world
        .client
        .update_ap_config(0, Some("MutatedWifi".to_string()), Some(1), None, Some(false))
        .await
        .expect("Failed to update default AP");

    // Create dynamic AP
    let dynamic_config = ap_actor::ApConfig {
        ssid: "DynamicAP".to_string(),
        channel: 6,
        ..ap_actor::ApConfig::default()
    };
    let dyn_id =
        world.client.create_ap(None, dynamic_config).await.expect("Failed to create dynamic AP");
    assert_eq!(dyn_id, 1);
    let dynamic_bssid =
        world.client.get_ap(dyn_id).await.unwrap().expect("Dynamic AP missing").config.bssid;

    // Populate station keys
    let sta_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x55]);
    world.shared_keys.set_station_bssid(sta_mac, ap_actor::expected_default_ap_bssid());
    world.shared_keys.add_session(sta_mac, vec![0x42; 16]);

    // When
    world.client.reset().await.expect("Failed to reset AP client");

    // Then
    assert!(world.client.get_ap(1).await.unwrap().is_none());
    let default_ap = world.client.get_ap(0).await.unwrap().expect("Default AP missing after reset");
    assert_eq!(default_ap.config.ssid, "InitialWifi");
    assert_eq!(default_ap.config.channel, 11);
    assert!(default_ap.associations.is_empty());

    assert!(world.shared_keys.has_bssid(&ap_actor::expected_default_ap_bssid()));
    assert!(!world.shared_keys.has_bssid(&dynamic_bssid));
    assert!(world.shared_keys.get_station_bssid(&sta_mac).is_none());

    let next_dynamic_config = ap_actor::ApConfig {
        ssid: "NewDynamicAP".to_string(),
        channel: 36,
        ..ap_actor::ApConfig::default()
    };
    let new_dyn_id = world
        .client
        .create_ap(None, next_dynamic_config)
        .await
        .expect("Failed to create new dynamic AP");
    assert_eq!(new_dyn_id, 1);

    // Verify deleting DEFAULT_AP_ID (0) and calling reset() recreates
    // DEFAULT_AP_ID (0) with baseline config
    world.client.destroy_ap(0).await.expect("Failed to destroy default AP");
    assert!(world.client.get_ap(0).await.unwrap().is_none());
    assert!(!world.shared_keys.has_bssid(&ap_actor::expected_default_ap_bssid()));

    world.client.reset().await.expect("Failed to reset AP client");
    let restored_default_ap = world
        .client
        .get_ap(0)
        .await
        .unwrap()
        .expect("Default AP missing after reset following deletion");
    assert_eq!(restored_default_ap.config.ssid, "InitialWifi");
    assert!(world.shared_keys.has_bssid(&ap_actor::expected_default_ap_bssid()));

    // Verify deleting DEFAULT_AP_ID (0) and recreating it with a new config
    // updates default_ap_config
    world.client.destroy_ap(0).await.expect("Failed to destroy default AP before recreation");
    assert!(world.client.get_ap(0).await.unwrap().is_none());

    let recreated_config = ap_actor::ApConfig {
        ssid: "RecreatedDefault".to_string(),
        channel: 6,
        ..ap_actor::ApConfig::default()
    };
    let rec_id = world
        .client
        .create_ap(Some(0), recreated_config)
        .await
        .expect("Failed to recreate default AP");
    assert_eq!(rec_id, 0);

    // Mutate recreated default AP
    world
        .client
        .update_ap_config(0, Some("MutatedRecreated".to_string()), Some(1), None, Some(false))
        .await
        .expect("Failed to update recreated default AP");
    let mutated_recreated =
        world.client.get_ap(0).await.unwrap().expect("Recreated AP missing after update");
    assert_eq!(mutated_recreated.config.ssid, "MutatedRecreated");

    // Calling reset() restores "RecreatedDefault"
    world.client.reset().await.expect("Failed to reset AP client after recreation");
    let reset_recreated =
        world.client.get_ap(0).await.unwrap().expect("Default AP missing after second reset");
    assert_eq!(reset_recreated.config.ssid, "RecreatedDefault");
    assert_eq!(reset_recreated.config.channel, 6);
}

/// Scenario: AP create, channel update, delete, and reset keep `SharedKeyStore` BSSID frequencies in sync.
#[tokio::test]
async fn test_ap_lifecycle_updates_shared_key_store_bssid_freq() {
    // Given: A running AP Actor with a default AP on channel 11 and a dynamic AP on channel 36.
    let world = ApWorld::new().await;
    let default_cfg = ap_actor::ApConfig { channel: 11, ..ap_actor::ApConfig::default() };
    world.client.create_ap(Some(0), default_cfg).await.expect("create default AP");
    let default_bssid = ap_actor::expected_default_ap_bssid();

    let dyn_cfg = ap_actor::ApConfig { channel: 36, ..ap_actor::ApConfig::default() };
    let dyn_id = world.client.create_ap(None, dyn_cfg).await.expect("create dyn AP");
    let dyn_bssid = world.client.get_ap(dyn_id).await.unwrap().expect("dyn AP").config.bssid;

    assert_eq!(world.shared_keys.get_bssid_freq(&default_bssid), Some(2462));
    assert_eq!(world.shared_keys.get_bssid_freq(&dyn_bssid), Some(5180));

    // When: The dynamic AP changes channel, is deleted, and the default AP is mutated and reset.
    world.client.update_ap_config(dyn_id, None, Some(44), None, None).await.unwrap();
    assert_eq!(world.shared_keys.get_bssid_freq(&dyn_bssid), Some(5220));

    world.client.destroy_ap(dyn_id).await.unwrap();
    assert_eq!(world.shared_keys.get_bssid_freq(&dyn_bssid), None);

    world.client.update_ap_config(0, None, Some(1), None, None).await.unwrap();
    assert_eq!(world.shared_keys.get_bssid_freq(&default_bssid), Some(2412));

    world.client.reset().await.unwrap();

    // Then: The default AP BSSID frequency is restored to channel 11 (2462 MHz).
    assert_eq!(world.shared_keys.get_bssid_freq(&default_bssid), Some(2462));
}

/// Scenario: Deleting a duplicate-BSSID AP restores the surviving AP's frequency and port mode.
#[tokio::test]
async fn test_delete_duplicate_bssid_restores_surviving_ap_state() {
    let world = ApWorld::new().await;
    let bssid = MacAddr::new([0x02, 0xAA, 0x00, 0x00, 0x00, 0x02]);
    let cfg1 = ap_actor::ApConfig { bssid, channel: 1, ..ap_actor::ApConfig::default() };
    let cfg2 = ap_actor::ApConfig { channel: 36, enterprise_enabled: true, ..cfg1.clone() };
    world.client.create_ap(Some(1), cfg1).await.unwrap();
    world.client.create_ap(Some(2), cfg2).await.unwrap();
    assert_eq!(world.shared_keys.get_bssid_freq(&bssid), Some(5180));
    world.client.destroy_ap(2).await.unwrap();
    assert_eq!(world.shared_keys.get_bssid_freq(&bssid), Some(2412));
    assert!(!world.shared_keys.requires_controlled_port(&bssid));
}

/// Scenario: Resetting the AP service after a default AP channel change preserves the
/// frequency tagged on an already-queued deauth frame while restoring the shared table.
#[tokio::test]
async fn test_reset_after_default_ap_channel_update_preserves_queued_deauth_freq() {
    // Given: A registered default AP on channel 1 with an associated station.
    let mut world = ApWorld::new().await;
    let bssid = ap_actor::expected_default_ap_bssid();
    world.create_default_ap(ApConfig { bssid, channel: 1, ..ApConfig::default() }).await;
    let sta_mac = "02:00:00:00:00:44";
    world.given_station_is_associated(sta_mac).await;

    // When: The default AP switches to channel 36, disconnects the station, and resets.
    world.client.update_ap_config(0, None, Some(36), None, None).await.unwrap();
    world.when_disconnect_is_requested_for(sta_mac).await;
    world.when_ap_service_is_reset().await;

    // Then: SharedKeyStore returns to 2412 MHz while the queued deauth still carries 5180 MHz.
    assert_eq!(world.shared_keys.get_bssid_freq(&bssid), Some(2412));
    world.then_single_queued_deauth_has_freq(5180);
}

/// Scenario: Associating a WPA2 station schedules delayed EAPOL M1 before a slow beacon tick.
#[tokio::test]
async fn test_wpa2_eapol_m1_scheduled_before_slow_beacon_interval() {
    // Given: A WPA2 AP with a 1 s beacon interval whose initial beacon has been consumed.
    let mut world = ApWorld::new().await;
    world
        .given_a_registered_ap_with_wpa_and_interval(
            "SlowBeaconWpa",
            "CorrectPassword",
            Duration::from_secs(1),
        )
        .await;
    world.then_beacon_is_received("SlowBeaconWpa").await;

    // When: A station associates with the AP.
    let sta_mac_str = "02:00:00:00:00:55";
    let sta_mac: MacAddr = sta_mac_str.parse().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    world.given_station_is_associated(sta_mac_str).await;

    // Then: EAPOL M1 arrives at its 150 ms deadline well before the next 1 s beacon.
    world.then_station_receives_eapol_before(sta_mac, deadline).await;
}
