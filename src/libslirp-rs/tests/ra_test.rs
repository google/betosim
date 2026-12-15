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
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use libslirp_rs::SlirpConfig;

use crate::world::World;

// Feature: IPv6 Router Advertisement Recovery and RDNSS
//
//   As a guest emulator client
//   I want LibSlirp to send bounded unsolicited Router Advertisements and RDNSS options
//   So that IPv6 SLAAC and DNS configuration recover after startup or packet loss

const EXPECTED_ROUTER_LIFETIME_SECS: u16 = 1800;
const EXPECTED_RDNSS_LIFETIME_SECS: u32 = 1800;
const CUSTOM_HOST_DNS: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 53), 53));

// Scenario: Startup idle timeout emits an unsolicited RA with fec0::/64 SLAAC prefix
#[test]
fn test_unsolicited_ra_sent_after_startup_idle_timeout() {
    // Given a LibSlirp stack with default IPv6-enabled configuration
    let mut world = World::new();
    world.given_default_slirp();

    // When waiting for the first startup unsolicited Router Advertisement (~3s)
    world.when_collect_ras(1, Duration::from_secs(6));

    // Then 1 RA arrived with fec0::/64 SLAAC prefix and 1800s router lifetime
    world.then_received_ra_count(1);
    world.then_last_ra_has_slaac_prefix(EXPECTED_ROUTER_LIFETIME_SECS);
}

// Scenario: Solicited RA announces RDNSS when custom host DNS is configured
#[test]
fn test_solicited_ra_includes_rdnss_when_host_dns_configured() {
    // Given a LibSlirp stack with custom host DNS and DNS enabled
    let mut world = World::new();
    world.given_slirp(SlirpConfig { host_dns: vec![CUSTOM_HOST_DNS], ..Default::default() });

    // When the guest sends a Router Solicitation
    world.when_send_router_solicitation();
    world.when_collect_ras(1, Duration::from_secs(2));

    // Then the RA announces fec0::3 RDNSS with 1800s lifetime
    world.then_received_ra_count(1);
    world.then_last_ra_has_rdnss(EXPECTED_RDNSS_LIFETIME_SECS, World::VNAMESERVER_IPV6);
}

// Scenario: Solicited RA omits RDNSS when DNS proxying is disabled
#[test]
fn test_solicited_ra_omits_rdnss_when_dns_disabled() {
    // Given a LibSlirp stack with custom host DNS and disable_dns=true
    let mut world = World::new();
    world.given_slirp(SlirpConfig {
        disable_dns: true,
        host_dns: vec![CUSTOM_HOST_DNS],
        ..Default::default()
    });

    // When the guest sends a Router Solicitation
    world.when_send_router_solicitation();
    world.when_collect_ras(1, Duration::from_secs(2));

    // Then the RA omits the RDNSS option
    world.then_received_ra_count(1);
    world.then_last_ra_omits_rdnss();
}
