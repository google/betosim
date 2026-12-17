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

use crate::world::World;

// Scenario: Global Reset Isolation
//   Given a running Netsim Daemon
//   And a built-in Default AP exists
//   And the built-in Default AP is mutated
//   And an internal CoffeeShop AP is created
//   And an internal mock device is created
//   When the global reset RPC is called
//   Then the internal CoffeeShop AP should be deleted
//   And the internal mock device should be deleted
//   And the built-in Default AP should be restored to its initial configuration
#[tokio::test]
#[cfg(not(feature = "cuttlefish"))]
async fn test_global_reset_isolation() {
    let mut world = World::new().await;
    world.when_spawn_daemon().await;

    // Verify Default AP exists (Built-in)
    world.then_access_point_exists_by_ssid("AndroidWifi").await;

    // Mutate the built-in Default AP (id: 0)
    world.when_update_access_point(0, Some("MutatedWifi"), Some(11)).await;
    world.then_access_point_exists(0, "MutatedWifi").await;

    // Create an internal CoffeeShop AP
    let coffeeshop_ap_id = world.when_create_access_point("CoffeeShop", 36, "a").await;

    // Create an internal mock device (No GUID)
    let mock_device_id = world.when_create_device("mock-device", "beacon").await;

    // Verify all exist before reset
    world.then_access_point_in_list(coffeeshop_ap_id).await;
    world.then_device_list_contains(mock_device_id, "mock-device").await;

    // When I call the reset RPC
    world.when_reset_is_called().await;

    // Then the internal CoffeeShop AP should be deleted
    world.then_access_point_not_in_list(coffeeshop_ap_id).await;

    // And the internal mock device should be deleted
    world.then_device_list_does_not_contain(mock_device_id).await;

    // And the built-in Default AP should be restored to its initial
    // configuration
    world.then_access_point_exists(0, "AndroidWifi").await;
    world.then_access_point_exists_by_ssid("AndroidWifi").await;
}

// Scenario: Repeated CRUD and global reset cycles restore daemon baseline counts
//   Given a running Netsim Daemon with baseline device, AP, task, and (on Linux) FD counts
//   When dynamic devices and APs are created, mutated, optionally deleted, and reset across 5 cycles
//   Then each reset restores devices and the default AP, and keeps alive tasks and (on Linux) open FDs at or below baseline
#[tokio::test(flavor = "current_thread")]
async fn test_crud_and_global_reset_soak_restores_baseline() {
    // Isolate on Linux so process-wide /proc/self/fd excludes sibling test threads.
    #[cfg(target_os = "linux")]
    if World::when_delegated_to_isolated_child(
        module_path!(),
        "test_crud_and_global_reset_soak_restores_baseline",
    ) {
        return;
    }

    // Pass a non-default IP-literal DNS server (RFC 5737) so the native slirp
    // backend skips async host DNS discovery before spawning its worker tasks.
    // Packet capture stays disabled; --pcap FD cleanup is tracked in b/597513067.
    let mut world = World::new_with_cli_args(&["--no-shutdown", "--host-dns=192.0.2.53"]).await;
    world.when_spawn_daemon().await;
    world.when_wait_for_slirp_initialized().await;

    let mut baseline_device_ids: Vec<u32> =
        world.when_list_devices().await.into_iter().map(|d| d.id).collect();
    baseline_device_ids.sort_unstable();
    let baseline_aps = world.when_list_access_points().await;
    assert_eq!(baseline_aps.len(), 1, "Expected only Default AP at baseline");
    // Sample after the initial RPCs so the shared gRPC channel is already connected.
    let baseline_tasks = World::alive_task_count();
    #[cfg(target_os = "linux")]
    let baseline_fds = World::open_fd_count();

    for cycle in 0..5 {
        let ap_id = world.when_create_access_point(&format!("SoakAp-{cycle}"), 36, "a").await;
        world.when_update_access_point(0, Some("MutatedSoak"), Some(11)).await;
        let device_id = world.when_create_device(&format!("soak-device-{cycle}"), "beacon").await;

        if cycle % 2 == 0 {
            world.when_delete_device(device_id).await;
            world.then_device_list_does_not_contain(device_id).await;
            world.when_delete_access_point(ap_id).await;
            world.then_access_point_not_in_list(ap_id).await;
        }

        world.when_reset_is_called().await;

        let mut after_device_ids: Vec<u32> =
            world.when_list_devices().await.into_iter().map(|d| d.id).collect();
        after_device_ids.sort_unstable();
        assert_eq!(
            after_device_ids, baseline_device_ids,
            "Cycle {cycle}: expected baseline device IDs {baseline_device_ids:?} after reset, got {after_device_ids:?}"
        );
        let aps_after = world.when_list_access_points().await;
        let baseline_ap_len = baseline_aps.len();
        let aps_after_len = aps_after.len();
        assert_eq!(
            aps_after_len, baseline_ap_len,
            "Cycle {cycle}: expected AP count {baseline_ap_len} after reset, got {aps_after_len}"
        );
        assert_eq!(aps_after[0].id, 0);
        assert_eq!(aps_after[0].ssid, "AndroidWifi");
        assert_eq!(aps_after[0].channel, baseline_aps[0].channel);

        let context = format!("Cycle {cycle}");
        world.then_alive_tasks_within(baseline_tasks, &context).await;
        #[cfg(target_os = "linux")]
        World::then_open_fds_within(baseline_fds, &context).await;
    }
}
