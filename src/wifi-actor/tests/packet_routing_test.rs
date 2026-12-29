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

use ap_actor::ApDownlinkFrame;
use bytes::Bytes;
use netsim_model::ChipId;
use netsim_packets::FrameDirection;
use tracing::info;

use crate::world::{
    AP_BSSID, BROADCAST_MAC, MDNS_IPV6_MULTICAST_MAC, MDNS_MULTICAST_MAC, P2P_GROUP_CAP_GO,
    P2P_GROUP_CAP_NONE, Raw3AddrDataFrame, TEST_PTK_KEY, TestApId, WIFI_CHANNEL_1_FREQ_MHZ,
    WIFI_CHANNEL_6_FREQ_MHZ, WIFI_CHANNEL_11_FREQ_MHZ, WIFI_CHANNEL_36_FREQ_MHZ, WRONG_PTK_KEY,
    World, recv_next_tx_info_ack,
};

// ============================================================================
// Feature: Wi-Fi Direct (Peer-to-Peer)
// ============================================================================

// Scenario: A Station (Chip) sends a unicast packet to another Station (Chip)
// (Peer-to-Peer / WiFi Direct) Given a Wifi Medium with two provisioned chips
// (Sender and Receiver) When the Sender transmits a unicast frame addressed to
// the Receiver (Direct Link) Then the Receiver should receive the packet with
// the expected payload
#[tokio::test]
async fn test_p2p_wifi_direct_flow() {
    let mut world = World::new().await;
    let _sender = world.given_a_chip(1).await; // ID 1
    let _receiver = world.given_a_chip(2).await; // ID 2

    // Explicitly verify WiFi Direct (Ad-hoc/P2P) data path
    world.when_chip_transmits_unicast(0, 1, "Direct P2P Hello").await;
    world.then_chip_receives_payload(1, "Direct P2P Hello").await;
}

// Scenario: A Station (Chip) sends a broadcast packet
// Given a Wifi Medium with two provisioned chips
// And the Receiver has previously registered its presence (via transmission)
// When the Sender transmits a broadcast frame
// Then the Receiver should receive the packet
#[tokio::test]
async fn test_broadcast_flow_real() {
    let mut world = World::new().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    world.when_chip_transmits_broadcast(0, "Broadcast Message").await;
    world.then_chip_receives_payload(1, "Broadcast Message").await;
}

// Scenario: A Station registered with multiple virtual MACs on the same channel receives a single
//   copy of a broadcast frame (medium/tx.rs:66-73, related to b/525133105)
// Given a Wifi Medium with a Sender chip and a Receiver chip registered across 3 virtual MACs
//   sharing the same hwsim_addr on channel 2412
// When the Sender transmits a broadcast frame
// Then the Receiver receives a single deduplicated copy (1 copy, not 3) and no further duplicates
#[tokio::test]
async fn test_virtual_mac_broadcast_deduplication() {
    // Given: A Sender chip and a Receiver chip registered across 3 virtual MACs
    // sharing the same hwsim_addr on channel 2412.
    let mut world = World::new().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    world
        .given_chip_registers_virtual_macs(
            1,
            0,
            &[
                ([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02], 2412),
                ([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x03], 2412),
            ],
        )
        .await;

    // When: Sender transmits a single broadcast frame.
    world.when_chip_transmits_broadcast(0, "SingleBroadcastCopy").await;

    // Then: Receiver receives a single copy (1 copy, not 3) and no further duplicates.
    world.then_chip_receives_payload(1, "SingleBroadcastCopy").await;
    world.then_chip_receives_nothing_within(1, 250).await;
}

// Scenario: A Station registered on multiple channels receives a single copy of a broadcast frame
//   deduplicated by client_id / hwsim_addr (medium/tx.rs:66-73, b/525133105)
// Given a Wifi Medium with a Sender chip and a Receiver chip registered on channels 2412 and 5180
// When the Sender transmits a broadcast frame
// Then the Receiver receives a single copy (1 copy, not 2) and no further duplicates
#[tokio::test]
#[ignore = "b/525133105: resolve_targets dedups by (hwsim_addr, freq)"]
async fn test_multichannel_broadcast_deduplication_by_client_id() {
    // Given: A Sender chip and a Receiver chip registered on both 2412 MHz and 5180 MHz.
    let mut world = World::new().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    world
        .given_chip_registers_virtual_macs(1, 0, &[([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x04], 5180)])
        .await;

    // When: Sender transmits a single broadcast frame.
    world.when_chip_transmits_broadcast(0, "SingleMultiChannelBroadcast").await;

    // Then: Receiver should receive a single copy across all channels, not duplicates.
    world.then_chip_receives_payload(1, "SingleMultiChannelBroadcast").await;
    world.then_chip_receives_nothing_within(1, 250).await;
}

// ============================================================================
// Feature: Access Point Connectivity (Infrastructure)
// ============================================================================

// Scenario: The Access Point (Infra) sends a Management/Control frame to a
// Station (Chip) Given a Wifi Medium with a provisioned chip (Receiver)
// And the AP stream is active
// When the AP injects a unicast management frame (e.g., Auth response)
// addressed to the Receiver Then the Receiver should receive the packet
#[tokio::test]
async fn test_infra_flow_real() {
    let mut world = World::new().await;
    let _receiver = world.given_a_chip(2).await;

    world.when_infra_transmits_unicast(0, "Infra Management").await;
    world.then_chip_receives_payload(0, "Infra Management").await;
}

// ============================================================================
// Feature: Internet Connectivity (Uplink/Downlink)
// ============================================================================

// Scenario: A Station (Chip) sends a data packet destined for the internet
// (Slirp) Given a Wifi Medium with an AP and a provisioned chip (Sender)
// And the Sender is enabled (for Slirp)
// When the Sender transmits a Data Frame (ToDS=1) aimed at the Internet
// Then the Slirp Actor should receive the packet (Verified via successful
// transmission/no error)
#[tokio::test]
async fn test_uplink_data_flow_stub() {
    let mut world = World::new().await;
    world.given_an_ap().await;
    let _sender = world.given_a_chip(1).await;

    // Send Data Frame to Internet Gateway
    world.when_chip_transmits_data_to_slirp(0).await;

    // Verification: We assume if no error, routing succeeded.
    // Ideally we would mock Slirp, but testing end-to-end Slirp is covered in
    // integration_test.rs. This test ensures the Medium correctly routes
    // "Internet" traffic to the Slirp target.
}

// ============================================================================
// Feature: WiFi to Ethernet Multicast (Station to Slirp)
// ============================================================================

// Scenario: A Station (Chip) sends a multicast packet (e.g. mDNS) which should
// also go to Slirp (Gateway) Given a Wifi Medium with an AP and a provisioned
// chip (Sender) When the Sender transmits a Multicast Frame (mDNS)
// Then the Slirp Actor should receive the packet (via Multicast logic)
#[tokio::test]
async fn test_uplink_multicast_flow() {
    let mut world = World::new().await;
    world.given_an_ap().await;
    let _sender = world.given_a_chip(1).await;

    // Sender transmits mDNS (Multicast)
    world.when_chip_transmits_mdns(0, "mDNS Query").await;

    // No explicit Slirp mocked check, but we rely on no panic/routing success.
    // If routing failed or targeted None, it wouldn't send to Slirp.
    // This verifies the path exists logic-wise.
}

// ============================================================================
// Feature: WiFi to WiFi Multicast & Broadcast (Service Discovery)
// ============================================================================

// Scenario: A Station (Chip) sends an mDNS query/announcement
// Given a Wifi Medium with multiple chips
// When a Chip transmits an mDNS multicast packet
// Then ALL other chips should receive it
#[tokio::test]
async fn test_mdns_discovery_flow() {
    let mut world = World::new().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;
    let _other = world.given_a_chip(3).await;

    // Sender transmits mDNS
    world.when_chip_transmits_mdns(0, "Service Discovery").await;

    // Both receivers should get it
    world.then_chip_receives_payload(1, "Service Discovery").await;
    world.then_chip_receives_payload(2, "Service Discovery").await;
}

// Scenario: A Station (Chip) sends an mDNS query/announcement to the AP
// Given a Wifi Medium with an AP and multiple chips
// When a Chip transmits an mDNS multicast packet
// Then ALL other chips should receive it via AP reflection
#[tokio::test]
async fn test_mdns_discovery_infrastructure_flow() {
    let mut world = World::new().await;
    world.given_an_ap().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;
    let _other = world.given_a_chip(3).await;

    // Sender transmits mDNS
    world.when_chip_transmits_infra_mdns(0, "Infra Service Discovery").await;

    // Both receivers should get it
    world.then_chip_receives_payload(1, "Infra Service Discovery").await;
    world.then_chip_receives_payload(2, "Infra Service Discovery").await;
}

// Scenario: The Internet (Slirp) sends a packet to a Station (Chip)
// Given a Wifi Medium with a provisioned chip (Receiver)
// When the Slirp Actor sends an Ethernet frame addressed to the Receiver
// Then the Receiver should receive an 802.11 Data Frame (FromDS=1)
#[tokio::test]
#[ignore = "unimplemented stub; body is commented out"]
async fn test_downlink_data_flow_stub() {
    // let mut world = World::new().await;
    // let receiver = world.given_a_chip(1).await;
    // world.when_slirp_sends_packet(receiver_mac);
    // world.then_chip_receives_from_ds_frame(receiver);
}

// ============================================================================
// Feature: Access Point Connectivity (Infrastructure)
// ============================================================================

// Scenario: A Station (Chip) sends a management frame (Assoc Req) to the AP
// Given a Wifi Medium with an AP and a Chip
// When the Chip transmits a Management Frame (ToDS=1 or 0) to the AP BSSID
// Then the AP Actor should receive the frame (verified via lack of error)
#[tokio::test]
async fn test_station_to_ap_mgmt_stub() {
    let mut world = World::new().await;
    let _ap = world.given_an_ap().await;
    let _chip = world.given_a_chip(1).await;

    // Send Mgmt Frame (Assoc Req)
    world.when_chip_transmits_mgmt_to_ap(0).await;

    // No assertion on AP state (requires mock), but ensures no panic and
    // routing execution.
}

// ============================================================================
// Feature: Client-to-Client Communication (Infrastructure)
// ============================================================================

// Scenario: A Station (Chip) sends a packet to another Station (Chip) via the
// AP (Infrastructure Mode) Given a Wifi Medium with two provisioned chips
// (Sender and Receiver) And "simulate_ap_reflection" is enabled
// When the Sender transmits a Data Frame (ToDS=1) to the AP BSSID, with
// Destination=Receiver Then the Receiver should receive a Data Frame (FromDS=1)
// from the AP BSSID
#[tokio::test]
async fn test_ap_reflection_flow_stub() {
    let mut world = World::new().await;
    // Initialize AP for reflection
    world.given_an_ap().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    // Send ToDS unicast (Sender -> AP -> Receiver)
    world.when_chip_transmits_to_ds_unicast(0, 1, "ToDS Data Packet").await;

    // Receiver should get it. Logic in Medium rewrites it to FromDS.
    world.then_chip_receives_payload(1, "ToDS Data Packet").await;
}

// ============================================================================
// Feature: Radio Control (Enable/Disable)
// ============================================================================

// Scenario: A disabled Station (Chip) should not receive packets
// Given a Wifi Medium with a disabled chip (Receiver)
// When a Sender transmits a packet to the Receiver
// Then the Receiver should NOT receive the packet
#[tokio::test]
async fn test_disabled_client_drop_stub() {
    let mut world = World::new().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    // Verify reception when enabled
    world.when_chip_transmits_unicast(0, 1, "Should Receive").await;
    world.then_chip_receives_payload(1, "Should Receive").await;

    // Disable receiver
    world.given_chip_is_disabled(1).await;

    // Transmit again
    world.when_chip_transmits_unicast(0, 1, "Should Drop").await;

    // Check no reception
    world.then_chip_receives_nothing(1).await;
}

// ============================================================================
// Feature: Ethernet to WiFi Multicast & Broadcast
// ============================================================================

// Scenario: The Infrastructure sends a multicast packet (e.g. Beacon or MDNS)
// Given a Wifi Medium with multiple provisioned chips
// When the AP or Slirp sends a Multicast Ethernet/Mgmt frame
// Then ALL chips should receive the frame
#[tokio::test]
async fn test_infra_multicast_stub() {
    let mut world = World::new().await;
    // Initialize AP for infra multicast
    world.given_an_ap().await;
    let _rx1 = world.given_a_chip(1).await;
    let _rx2 = world.given_a_chip(2).await;

    world.when_infra_transmits_multicast("Infra Multicast").await;

    // Both receivers should get it
    world.then_chip_receives_payload(0, "Infra Multicast").await;
    world.then_chip_receives_payload(1, "Infra Multicast").await;
}
// Scenario: The Infrastructure (Slirp) sends a packet to an unknown MAC address
// (e.g. DHCP Offer to initial random MAC) Given a Wifi Medium with multiple
// provisioned chips When the Infra sends a Unicast Ethernet frame to an unknown
// MAC Then ALL chips should receive the frame (Flooding) AND the destination
// MAC should be rewritten to match each chip's MAC
#[tokio::test]
async fn test_unknown_unicast_flooding() {
    let mut world = World::new().await;
    // Initialize AP
    world.given_an_ap().await;
    let _rx1 = world.given_a_chip(1).await;
    let _rx2 = world.given_a_chip(2).await;

    // Transmit to generic unknown MAC
    let unknown_mac = [0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x01];
    world.when_infra_transmits_unicast_to_mac(unknown_mac, "Unknown Unicast").await;

    // Get actual MACs
    let rx1_mac = world.chips[0].mac;
    let rx2_mac = world.chips[1].mac;

    // Verify both receive it with their own MAC as destination
    world.then_chip_receives_payload_and_dst(0, "Unknown Unicast", rx1_mac).await;
    world.then_chip_receives_payload_and_dst(1, "Unknown Unicast", rx2_mac).await;
}

// ============================================================================
// Feature: Multicast-to-Unicast (M2U) Encryption Fallback
// ============================================================================

// Scenario: Verify that broadcast frames fall back to standard broadcast when
// encryption keys are not yet established.
//
// Given an Access Point and an associated station
// When a shared infrastructure packet (e.g. DHCPOFFER) is received
// And the station's pairwise encryption keys (PTK) are not yet ready
// Then the packet must be delivered as a broadcast frame to ensure
// compatibility
#[tokio::test]
async fn test_dhcp_m2u_race_condition() {
    let mut world = World::new().await;
    world.given_a_secure_ap().await;
    let _rx = world.given_a_chip(1).await;
    let rx_mac = world.chips[0].mac;

    // Trigger association to set GTK in SharedKeyStore
    world.when_chip_transmits_mgmt_to_ap(0).await;

    let timeout_assoc = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout_assoc);

    loop {
        tokio::select! {
            Some(bytes) = world.chips[0].stream_rx.recv() => {
                if let Ok(hwsim_msg) = netsim_packets::HwsimMsg::decode_full(&bytes) {
                    if let Ok(frame) = netsim_packets::HwsimFrame::parse(&hwsim_msg) {
                        let ieee80211 = frame.ieee80211;
                        if ieee80211.is_mgmt() && ieee80211.stype() == 1 {
                            tracing::info!("Received Association Response");
                            break;
                        }
                    }
                }
            }
            _ = &mut timeout_assoc => {
                panic!("Timeout waiting for Association Response");
            }
        }
    }

    // Simulation: The station is associated but we simulate a handshake delay
    // by not installing the PTK in the SharedKeyStore.

    tracing::info!("Injecting Broadcast DHCPOFFER from Infra...");
    world.when_infra_transmits_multicast("DHCPOFFER").await;

    let chip = &mut world.chips[0];
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            Some(bytes) = chip.stream_rx.recv() => {
                if let Some(ieee) = crate::hwsim_helper::unwrap_hwsim_to_ieee80211(&bytes) {
                    if ieee.is_data() {
                        if ieee.is_eapol().unwrap_or(false) {
                            continue;
                        }
                        if ieee.needs_decryption() {
                            let dst = ieee.get_destination();
                            let broadcast_mac = [0xFF; 6];
                            if dst == netsim_packets::MacAddress::new(broadcast_mac) {
                                tracing::info!("CORRECT: DHCPOFFER remained encrypted BROADCAST");
                                return;
                            }
                            if dst == netsim_packets::MacAddress::new(rx_mac) {
                                 panic!("REPRODUCED: DHCPOFFER was incorrectly M2U converted to UNICAST");
                            }
                        }
                    }
                }
            }
            _ = &mut timeout => {
                panic!("Timeout waiting for DHCPOFFER");
            }
        }
    }
}

// Scenario: Verify that P2P traffic bypasses M2U and encryption logic,
// acting as a transparent air proxy.
//
// Given a Wifi Medium with two chips
// When a P2P frame is transmitted
// Then the packet must be delivered without modifications (e.g. no M2U
// conversion)
#[tokio::test]
async fn test_p2p_transparent_proxy() {
    let mut world = World::new().await;
    let _ap = world.given_a_chip(1).await; // ID 1
    let _rx = world.given_a_chip(2).await; // ID 2
    let rx_mac = world.chips[1].mac;

    info!("Injecting Broadcast DHCPOFFER from Chip 1...");
    world.when_chip_transmits_broadcast(0, "DHCPOFFER").await;

    // Verify that the frame is delivered as a BROADCAST frame (FF:FF:FF:FF:FF:FF)
    // because unicast encryption is not yet available.

    let chip = &mut world.chips[1];
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            Some(bytes) = chip.stream_rx.recv() => {
                if let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes) {
                    if eth.windows(9).any(|w| w == b"DHCPOFFER") {
                        let dst_mac = &eth[0..6];
                        info!("Received DHCPOFFER with dst_mac: {:02X?}", dst_mac);

                        // If it's the bug, it will be Unicast (rx_mac)
                        if dst_mac == rx_mac {
                            panic!("REPRODUCED: P2P DHCPOFFER was incorrectly converted to UNENCRYPTED UNICAST (dst={:02X?})", dst_mac);
                        }

                        // If it's correct, it should be Broadcast (at least if unencrypted)
                        let broadcast = [0xFF; 6];
                        if dst_mac == broadcast {
                             info!("CORRECT: P2P DHCPOFFER remained BROADCAST");
                             return;
                        }
                    }
                }
            }
            _ = &mut timeout => {
                panic!("Timeout waiting for DHCPOFFER");
            }
        }
    }
}

// Scenario: Verify that mDNS multicast frames are converted to unicast (M2U)
// on an open network and delivered unencrypted.
#[tokio::test]
async fn test_open_network_mdns_m2u() {
    let mut world = World::new().await;
    world.given_an_ap().await; // Creates Open AP by default
    let _rx = world.given_a_chip(1).await;
    let rx_mac = world.chips[0].mac;

    tracing::info!("Injecting mDNS Multicast packet from Infra on Open Network...");

    let src_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00]; // AP
    let mdns_mac = [0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB]; // mDNS IPv4

    let mut eth = Vec::new();
    eth.extend_from_slice(&mdns_mac); // DA
    eth.extend_from_slice(&src_mac); // SA
    eth.extend_from_slice(&[0x08, 0x00]); // EtherType IPv4
    eth.extend_from_slice(b"MDNSPACKET");

    if eth.len() < 60 {
        eth.resize(60, 0);
    }

    let bssid = netsim_packets::MacAddress::new(src_mac);
    let ieee80211 = netsim_packets::Ieee80211::from_ieee8023_qos(
        &eth,
        bssid,
        netsim_packets::FrameDirection::FromAp,
        true,
        100,
    )
    .unwrap();
    let bytes = ieee80211.encode_to_vec().unwrap();
    world
        .ap_injector
        .send(ApDownlinkFrame::new(bytes::Bytes::from(bytes), None))
        .expect("Failed to inject mDNS packet");

    let chip = &mut world.chips[0];
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            Some(bytes) = chip.stream_rx.recv() => {
                if let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes) {
                    if eth.windows(10).any(|w| w == b"MDNSPACKET") {
                        let dst_mac = &eth[0..6];
                        tracing::info!("Received mDNS with dst_mac: {:02X?}", dst_mac);

                        // mDNS should be M2U'd to unicast (rx_mac)
                        if dst_mac == rx_mac {
                            tracing::info!("CORRECT: mDNS was converted to UNICAST on Open Network");
                            return;
                        }

                        if dst_mac == mdns_mac {
                             panic!("FAILED: mDNS remained MULTICAST on Open Network");
                        }
                    }
                }
            }
            _ = &mut timeout => {
                panic!("Timeout waiting for mDNS packet");
            }
        }
    }
}

// Scenario: Verify that non-allowlisted multicast frames (like a placeholder
// DHCPOFFER) remain broadcast on an open network.
#[tokio::test]
async fn test_open_network_non_mdns_remains_broadcast() {
    let mut world = World::new().await;
    world.given_an_ap().await; // Creates Open AP by default
    let _rx = world.given_a_chip(1).await;
    let rx_mac = world.chips[0].mac;

    tracing::info!("Injecting Broadcast DHCPOFFER (Placeholder) from Infra on Open Network...");
    world.when_infra_transmits_multicast("DHCPOFFER").await;

    let chip = &mut world.chips[0];
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            Some(bytes) = chip.stream_rx.recv() => {
                if let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes) {
                    if eth.windows(9).any(|w| w == b"DHCPOFFER") {
                        let dst_mac = &eth[0..6];
                        tracing::info!("Received DHCPOFFER with dst_mac: {:02X?}", dst_mac);

                        // Non-allowlisted multicast must remain broadcast
                        if dst_mac == [0xFF; 6] {
                            tracing::info!("CORRECT: Placeholder DHCPOFFER remained BROADCAST on Open Network");
                            return;
                        }

                        if dst_mac == rx_mac {
                             panic!("FAILED: Placeholder DHCPOFFER was converted to UNICAST on Open Network");
                        }
                    }
                }
            }
            _ = &mut timeout => {
                panic!("Timeout waiting for DHCPOFFER");
            }
        }
    }
}

// Scenario: Verify that real DHCP broadcast frames remain broadcast
// on an open network to ensure compatibility with guest DHCP clients.
#[tokio::test]
async fn test_open_network_dhcp() {
    let mut world = World::new().await;
    world.given_an_ap().await; // Creates Open AP by default
    let _rx = world.given_a_chip(1).await;
    let rx_mac = world.chips[0].mac;

    tracing::info!("Injecting Real DHCP DHCPOFFER from Infra on Open Network...");

    // Construct a real placeholder DHCP packet (with IP/UDP headers)
    // Ethernet: 14, IP: 20, UDP: 8
    let src_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00]; // AP
    let dst_mac = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]; // Broadcast

    let mut eth = Vec::new();
    eth.extend_from_slice(&dst_mac); // DA
    eth.extend_from_slice(&src_mac); // SA
    eth.extend_from_slice(&[0x08, 0x00]); // EtherType IPv4

    // IP Header (20 bytes)
    let ip_hdr = [
        0x45, 0x00, 0x00, 0x2D, // Ver/IHL/TOS/Len (45 bytes total)
        0x00, 0x00, 0x00, 0x00, // ID/Flags/Frag
        0x40, 0x11, 0x00, 0x00, // TTL/Protocol(17)/Checksum
        0x00, 0x00, 0x00, 0x00, // Src IP
        0xFF, 0xFF, 0xFF, 0xFF, // Dst IP (Broadcast)
    ];
    eth.extend_from_slice(&ip_hdr);

    // UDP Header (8 bytes)
    let udp_hdr = [
        0x00, 0x43, // Src Port 67
        0x00, 0x44, // Dst Port 68
        0x00, 0x11, // Length (17 bytes)
        0x00, 0x00, // Checksum
    ];
    eth.extend_from_slice(&udp_hdr);
    eth.extend_from_slice(b"DHCPOFFER"); // Payload

    if eth.len() < 60 {
        eth.resize(60, 0);
    }

    let bssid = netsim_packets::MacAddress::new(src_mac);
    let ieee80211 = netsim_packets::Ieee80211::from_ieee8023_qos(
        &eth,
        bssid,
        netsim_packets::FrameDirection::FromAp,
        true,
        100,
    )
    .unwrap();
    let bytes = ieee80211.encode_to_vec().unwrap();

    // Inject directly into AP injector to bypass
    // world.when_infra_transmits_multicast payload helper
    world
        .ap_injector
        .send(ApDownlinkFrame::new(bytes::Bytes::from(bytes), None))
        .expect("Failed to inject DHCP packet");

    let chip = &mut world.chips[0];
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            Some(bytes) = chip.stream_rx.recv() => {
                if let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes) {
                    if eth.windows(9).any(|w| w == b"DHCPOFFER") {
                        let dst_mac = &eth[0..6];
                        tracing::info!("Received DHCP DHCPOFFER with dst_mac: {:02X?}", dst_mac);

                        // For Open Networks, DHCP should remain broadcast
                        if dst_mac == [0xFF; 6] {
                            tracing::info!("CORRECT: DHCP DHCPOFFER remained BROADCAST on Open Network");
                            return;
                        }

                        if dst_mac == rx_mac {
                             panic!("FAILED: DHCP DHCPOFFER was converted to UNICAST on Open Network");
                        }
                    }
                }
            }
            _ = &mut timeout => {
                panic!("Timeout waiting for DHCP DHCPOFFER");
            }
        }
    }
}

// Scenario: Verify that DHCPv4, DHCPv6, and RA remain broadcast (encrypted with
// GTK) on a secure network, while non-critical multicast (like mDNS) is
// converted to unicast (M2U) and encrypted with PTK.
#[tokio::test]
async fn test_secure_network_dhcp_broadcast() {
    let mut world = World::new().await;
    world.given_a_secure_ap().await;
    let _rx = world.given_a_chip(1).await;
    let rx_mac = world.chips[0].mac;
    let bssid = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00];

    // Trigger association to set GTK
    world.when_chip_transmits_mgmt_to_ap(0).await;

    // Wait for association response
    let timeout_assoc = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout_assoc);
    loop {
        tokio::select! {
            Some(bytes) = world.chips[0].stream_rx.recv() => {
                if let Some(ieee80211) = crate::hwsim_helper::unwrap_hwsim_to_ieee80211(&bytes) {
                    if ieee80211.is_mgmt() && ieee80211.stype() == 1 {
                        break;
                    }
                }
            }
            _ = &mut timeout_assoc => {
                panic!("Timeout waiting for Association Response");
            }
        }
    }

    // Install PTK (Session Key) in the SharedKeyStore
    let rx_mac_addr = netsim_packets::MacAddress::new(rx_mac);
    let dummy_ptk = vec![0x11; 16];
    world.shared_keys.add_session(rx_mac_addr, dummy_ptk);

    // 1. Inject a DHCPv4 packet (critical multicast)
    let mut eth_dhcp = Vec::new();
    let broadcast_mac = [0xFF; 6];
    eth_dhcp.extend_from_slice(&broadcast_mac);
    eth_dhcp.extend_from_slice(&bssid);
    eth_dhcp.extend_from_slice(&[0x08, 0x00]); // IPv4
    let ip_hdr = [
        0x45, 0x00, 0x00, 0x2D, 0x00, 0x00, 0x00, 0x00, 0x40, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    eth_dhcp.extend_from_slice(&ip_hdr);
    let udp_hdr = [0x00, 0x43, 0x00, 0x44, 0x00, 0x11, 0x00, 0x00];
    eth_dhcp.extend_from_slice(&udp_hdr);
    eth_dhcp.extend_from_slice(b"DHCPOFFER");
    if eth_dhcp.len() < 60 {
        eth_dhcp.resize(60, 0);
    }

    let ieee_dhcp = netsim_packets::Ieee80211::from_ieee8023_qos(
        &eth_dhcp,
        netsim_packets::MacAddress::new(bssid),
        FrameDirection::FromAp,
        true,
        101,
    )
    .unwrap();
    world
        .ap_injector
        .send(ApDownlinkFrame::new(Bytes::from(ieee_dhcp.encode_to_vec().unwrap()), None))
        .unwrap();

    // 2. Inject an IPv6 Router Advertisement (critical multicast)
    let mut eth_ra = Vec::new();
    let ra_mac = [0x33, 0x33, 0x00, 0x00, 0x00, 0x01];
    eth_ra.extend_from_slice(&ra_mac);
    eth_ra.extend_from_slice(&bssid);
    eth_ra.extend_from_slice(&[0x86, 0xDD]); // IPv6
    let ip6_hdr = [
        0x60, 0x00, 0x00, 0x00, 0x00, 0x08, 0x3A, 0x40, 0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 1, 0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
    ];
    eth_ra.extend_from_slice(&ip6_hdr);
    let icmp6_hdr = [134, 0, 0, 0, 0, 0, 0, 0]; // Type 134 (RA)
    eth_ra.extend_from_slice(&icmp6_hdr);
    if eth_ra.len() < 60 {
        eth_ra.resize(60, 0);
    }

    let ieee_ra = netsim_packets::Ieee80211::from_ieee8023_qos(
        &eth_ra,
        netsim_packets::MacAddress::new(bssid),
        FrameDirection::FromAp,
        true,
        102,
    )
    .unwrap();
    world
        .ap_injector
        .send(ApDownlinkFrame::new(Bytes::from(ieee_ra.encode_to_vec().unwrap()), None))
        .unwrap();

    // 3. Inject a non-DHCP multicast packet (mDNS) (should be M2U'd to unicast)
    let mut eth_mdns = Vec::new();
    let mdns_mac = [0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB];
    eth_mdns.extend_from_slice(&mdns_mac);
    eth_mdns.extend_from_slice(&bssid);
    eth_mdns.extend_from_slice(&[0x08, 0x00]); // IPv4
    eth_mdns.extend_from_slice(b"MDNSPACKET");
    if eth_mdns.len() < 60 {
        eth_mdns.resize(60, 0);
    }

    let ieee_mdns = netsim_packets::Ieee80211::from_ieee8023_qos(
        &eth_mdns,
        netsim_packets::MacAddress::new(bssid),
        FrameDirection::FromAp,
        true,
        103,
    )
    .unwrap();
    world
        .ap_injector
        .send(ApDownlinkFrame::new(Bytes::from(ieee_mdns.encode_to_vec().unwrap()), None))
        .unwrap();

    let chip = &mut world.chips[0];
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout);

    let mut dhcp_verified = false;
    let mut ra_verified = false;
    let mut mdns_m2u_verified = false;

    loop {
        tokio::select! {
            Some(bytes) = chip.stream_rx.recv() => {
                if let Some(ieee) = crate::hwsim_helper::unwrap_hwsim_to_ieee80211(&bytes) {
                    if ieee.is_data() {
                        if ieee.is_eapol().unwrap_or(false) {
                            continue;
                        }
                        if ieee.needs_decryption() {
                            let dst = ieee.get_destination();
                            if dst == netsim_packets::MacAddress::new(broadcast_mac) {
                                tracing::info!("CORRECT: DHCP remained Broadcast");
                                dhcp_verified = true;
                            } else if dst == netsim_packets::MacAddress::new(ra_mac) {
                                tracing::info!("CORRECT: RA remained Multicast");
                                ra_verified = true;
                            } else if dst == netsim_packets::MacAddress::new(rx_mac) {
                                tracing::info!("CORRECT: mDNS was M2U'd to Unicast");
                                mdns_m2u_verified = true;
                            }
                        }
                    }
                }
                if dhcp_verified && ra_verified && mdns_m2u_verified {
                    return;
                }
            }
            _ = &mut timeout => {
                panic!("Timeout: dhcp: {}, ra: {}, mdns: {}", dhcp_verified, ra_verified, mdns_m2u_verified);
            }
        }
    }
}

#[tokio::test]
async fn test_hwsim_tx_stat_ack_conditional() {
    let mut world = World::new().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    // Drain initial registration TxInfoFrames from both chips
    while world.chips[0].stream_rx.try_recv().is_ok() {}
    while world.chips[1].stream_rx.try_recv().is_ok() {}

    // 1. Same-channel unicast (both on 2412 MHz) -> ACK bit must be set
    world.when_chip_transmits_unicast(0, 1, "SameChannel").await;
    assert!(recv_next_tx_info_ack(&mut world.chips[0]).await, "Expected ACK on same channel");
    world.then_chip_receives_payload(1, "SameChannel").await;

    // 2. Move receiver to 2462 MHz (non-scan frame)
    let src_mac = world.chips[1].mac;
    let dst_mac = world.chips[0].mac;
    let ap_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
    let eth = World::create_ethernet_frame(&src_mac, &dst_mac, b"MoveTo2462");
    let msg_2462 =
        crate::hwsim_helper::wrap_ethernet_in_hwsim(&eth, &ap_mac, &dst_mac, &src_mac, 2462)
            .unwrap();
    world.chips[1].sink_tx.send(Bytes::from(msg_2462)).await.unwrap();
    let _ = recv_next_tx_info_ack(&mut world.chips[1]).await;
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    // Sender transmits on 2412 MHz while receiver is on 2462 MHz -> ACK bit must be cleared
    world.when_chip_transmits_unicast(0, 1, "OffChannel").await;
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no ACK when peer is off-channel"
    );

    // 3. Disable receiver -> ACK bit must be cleared even on matching channel
    world.given_chip_is_disabled(1).await;
    let sender_mac = world.chips[0].mac;
    let receiver_mac = world.chips[1].mac;
    let eth_disabled = World::create_ethernet_frame(&sender_mac, &receiver_mac, b"DisabledPeer");
    let msg_disabled = crate::hwsim_helper::wrap_ethernet_in_hwsim(
        &eth_disabled,
        &ap_mac,
        &receiver_mac,
        &sender_mac,
        2462,
    )
    .unwrap();
    world.chips[0].sink_tx.send(Bytes::from(msg_disabled)).await.unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no ACK when peer is disabled"
    );
}

/// Scenario: An in-flight unicast frame transmitted after AP deletion receives a
/// TX NACK and does not increment wifi_stats.other_errors.
///
/// Given a single-station topology connected to an AP
/// And baseline global stats have been captured
/// And chip RX queue has been drained
/// When the AP is deleted
/// And the chip transmits data addressed to the deleted AP
/// Then the chip receives a TX NACK
/// And wifi_stats.other_errors is not incremented
#[tokio::test]
async fn test_ap_deletion_undelivered_unicast_tx_nack_no_other_errors() {
    // Given
    let mut world = World::new().await;
    let ap_id = world.given_an_ap().await;
    let _chip = world.given_a_chip(1).await;
    world.when_global_stats_are_captured().await;
    world.when_chip_rx_is_drained(0).await;

    // When
    world.when_ap_is_deleted(ap_id).await;
    world.when_chip_transmits_data_to_slirp(0).await;

    // Then
    world.then_chip_receives_tx_nack(0).await;
    world.then_other_errors_increased_by(0).await;
}

#[tokio::test]
async fn test_p2p_listen_channel_ack_and_unknown_unicast_routing() {
    use netsim_packets::{
        FrameControl, Ieee80211, MacAddr, MacAddress, MacHeader3Addr, SequenceControl,
    };
    use zerocopy::IntoBytes;

    let mut world = World::new().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    while world.chips[0].stream_rx.try_recv().is_ok() {}
    while world.chips[1].stream_rx.try_recv().is_ok() {}

    let sender_mac = world.chips[0].mac;
    let receiver_mac = world.chips[1].mac;
    let unknown_p2p_mac = [0x02, 0x00, 0x00, 0x00, 0x02, 0x99];
    let bssid_p2p = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];

    // Receiver sends a broadcast P2P Probe Request advertising Listen Channel 6 (2437 MHz).
    let probe_hdr = MacHeader3Addr {
        frame_control: FrameControl::new(0x0040), // Management: Probe Request (stype=4)
        duration_id: zerocopy::U16::new(0),
        addr1: MacAddr::new([0xFF; 6]),
        addr2: MacAddr::new(receiver_mac),
        addr3: MacAddr::new([0xFF; 6]),
        sequence_control: SequenceControl::new(0),
    };
    let p2p_ie = [0xDD, 12, 0x50, 0x6F, 0x9A, 0x09, 6, 5, 0, b'X', b'X', 0x04, 81, 6];
    let mut probe_bytes = Vec::new();
    probe_bytes.extend_from_slice(probe_hdr.as_bytes());
    probe_bytes.extend_from_slice(&p2p_ie);
    let probe_ieee = Ieee80211::decode(&probe_bytes).unwrap();

    // 1. Mid-scan on Channel 1 (2412 MHz): Receiver is actively on 2412 MHz, NOT yet on 2437 MHz.
    let probe_2412 = wifi::create_hwsim_msg_from_frame(
        &probe_ieee,
        &MacAddress::new([0xFF; 6]),
        2412,
        Some(&MacAddress::new(receiver_mac)),
    )
    .unwrap();
    world.chips[1].sink_tx.send(Bytes::from(probe_2412.encode_to_vec().unwrap())).await.unwrap();
    assert!(recv_next_tx_info_ack(&mut world.chips[1]).await);
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    let eth = World::create_ethernet_frame(&sender_mac, &unknown_p2p_mac, b"P2PFrame");
    let msg_2437 = crate::hwsim_helper::wrap_ethernet_in_hwsim(
        &eth,
        &bssid_p2p,
        &unknown_p2p_mac,
        &sender_mac,
        2437,
    )
    .unwrap();
    world.chips[0].sink_tx.send(Bytes::from(msg_2437.clone())).await.unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no ACK on Listen Channel 2437 MHz while peer is mid-scan on 2412 MHz"
    );
    while world.chips[1].stream_rx.try_recv().is_ok() {}

    // 2. End of social scan on Channel 11 (2462 MHz): Receiver enters passive Listen on 2437 MHz.
    let probe_2462 = wifi::create_hwsim_msg_from_frame(
        &probe_ieee,
        &MacAddress::new([0xFF; 6]),
        2462,
        Some(&MacAddress::new(receiver_mac)),
    )
    .unwrap();
    world.chips[1].sink_tx.send(Bytes::from(probe_2462.encode_to_vec().unwrap())).await.unwrap();
    assert!(recv_next_tx_info_ack(&mut world.chips[1]).await);
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    // Unicast to unlearned P2P interface MAC on Listen Channel 2437 MHz is routed and ACKed,
    // while stale scan channel 2462 MHz is NOT ACKed.
    world.chips[0].sink_tx.send(Bytes::from(msg_2437)).await.unwrap();
    assert!(
        recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected ACK on peer's P2P Listen channel 2437 MHz"
    );
    world.then_chip_receives_payload_and_dst(1, "P2PFrame", unknown_p2p_mac).await;

    let msg_2462 = crate::hwsim_helper::wrap_ethernet_in_hwsim(
        &eth,
        &bssid_p2p,
        &unknown_p2p_mac,
        &sender_mac,
        2462,
    )
    .unwrap();
    world.chips[0].sink_tx.send(Bytes::from(msg_2462)).await.unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no ACK on scan channel 2462 MHz after peer entered Listen on 2437 MHz"
    );
}

#[tokio::test]
async fn test_p2p_action_nack_recovery_non_p2p_scan_and_hosted_ap_nullfunc() {
    use netsim_packets::{
        FrameControl, Ieee80211, MacAddr, MacAddress, MacHeader3Addr, SequenceControl,
    };
    use zerocopy::IntoBytes;

    let mut world = World::new().await;
    world.given_an_ap().await;
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    while world.chips[0].stream_rx.try_recv().is_ok() {}
    while world.chips[1].stream_rx.try_recv().is_ok() {}

    let sender_mac = world.chips[0].mac;
    let receiver_mac = world.chips[1].mac;
    let unknown_p2p_mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x88];
    let hosted_ap_bssid = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
    let p2p_bssid = [0x02, 0x00, 0x00, 0x00, 0x99, 0x99];

    // 1. Hosted AP BSSID NullFunc/data frame (ftype=2 Data, stype=4 Nodata, ToDS=1 -> 0x0148)
    // is ACKed via initial acked path in wifi_actor.rs.
    let nullfunc_hdr = MacHeader3Addr {
        frame_control: FrameControl::new(0x0148),
        duration_id: zerocopy::U16::new(0),
        addr1: MacAddr::new(hosted_ap_bssid),
        addr2: MacAddr::new(sender_mac),
        addr3: MacAddr::new(hosted_ap_bssid),
        sequence_control: SequenceControl::new(1),
    };
    let nullfunc_ieee = Ieee80211::decode(nullfunc_hdr.as_bytes()).unwrap();
    let nullfunc_msg = wifi::create_hwsim_msg_from_frame(
        &nullfunc_ieee,
        &MacAddress::new(hosted_ap_bssid),
        2412,
        Some(&MacAddress::new(sender_mac)),
    )
    .unwrap();
    world.chips[0].sink_tx.send(Bytes::from(nullfunc_msg.encode_to_vec().unwrap())).await.unwrap();
    assert!(
        recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected ACK for NullFunc frame sent to hosted AP BSSID"
    );

    // 2. Non-P2P multicast Probe Request on Channel 11 (2462 MHz) does NOT enter P2P Listen.
    let probe_hdr = MacHeader3Addr {
        frame_control: FrameControl::new(0x0040), // Management: Probe Request (stype=4)
        duration_id: zerocopy::U16::new(0),
        addr1: MacAddr::new([0xFF; 6]),
        addr2: MacAddr::new(receiver_mac),
        addr3: MacAddr::new([0xFF; 6]),
        sequence_control: SequenceControl::new(2),
    };
    let p2p_ie = [0xDD, 12, 0x50, 0x6F, 0x9A, 0x09, 6, 5, 0, b'X', b'X', 0x04, 81, 6];
    let mut p2p_probe_bytes = Vec::new();
    p2p_probe_bytes.extend_from_slice(probe_hdr.as_bytes());
    p2p_probe_bytes.extend_from_slice(&p2p_ie);
    let p2p_probe_ieee = Ieee80211::decode(&p2p_probe_bytes).unwrap();

    // Send an off-channel-11 P2P Probe Request on 2412 MHz (opens an 80 ms scan window without setting P2P Listen).
    let p2p_probe_2412 = wifi::create_hwsim_msg_from_frame(
        &p2p_probe_ieee,
        &MacAddress::new([0xFF; 6]),
        2412,
        Some(&MacAddress::new(receiver_mac)),
    )
    .unwrap();
    world.chips[1]
        .sink_tx
        .send(Bytes::from(p2p_probe_2412.encode_to_vec().unwrap()))
        .await
        .unwrap();
    assert!(recv_next_tx_info_ack(&mut world.chips[1]).await);
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    // Now send a regular (non-P2P) broadcast Probe Request on 2462 MHz.
    let mut regular_probe_bytes = Vec::new();
    regular_probe_bytes.extend_from_slice(probe_hdr.as_bytes());
    regular_probe_bytes.extend_from_slice(&[0, 4, b't', b'e', b's', b't']); // SSID IE only
    let regular_probe_ieee = Ieee80211::decode(&regular_probe_bytes).unwrap();
    let regular_probe_2462 = wifi::create_hwsim_msg_from_frame(
        &regular_probe_ieee,
        &MacAddress::new([0xFF; 6]),
        2462,
        Some(&MacAddress::new(receiver_mac)),
    )
    .unwrap();
    world.chips[1]
        .sink_tx
        .send(Bytes::from(regular_probe_2462.encode_to_vec().unwrap()))
        .await
        .unwrap();
    assert!(recv_next_tx_info_ack(&mut world.chips[1]).await);
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    // Receiver should still be strictly on 2462 MHz, NOT in P2P Listen on 2437 MHz.
    let eth = World::create_ethernet_frame(&sender_mac, &receiver_mac, b"CheckFreq");
    let msg_2437_unicast = crate::hwsim_helper::wrap_ethernet_in_hwsim(
        &eth,
        &p2p_bssid,
        &receiver_mac,
        &sender_mac,
        2437,
    )
    .unwrap();
    world.chips[0].sink_tx.send(Bytes::from(msg_2437_unicast.clone())).await.unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no ACK on 2437 MHz after regular non-P2P Probe Request on 2462 MHz"
    );

    // 3. Category 3 (Block Ack) vs Category 4 (Public Action) on `p2p_action` and NACK recovery:
    // First put receiver into P2P Listen on 2437 MHz (end of scan on 2462 MHz).
    let p2p_probe_2462 = wifi::create_hwsim_msg_from_frame(
        &p2p_probe_ieee,
        &MacAddress::new([0xFF; 6]),
        2462,
        Some(&MacAddress::new(receiver_mac)),
    )
    .unwrap();
    world.chips[1]
        .sink_tx
        .send(Bytes::from(p2p_probe_2462.encode_to_vec().unwrap()))
        .await
        .unwrap();
    assert!(recv_next_tx_info_ack(&mut world.chips[1]).await);
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    // Receiver sends an off-channel Category 3 (Block Ack) Action frame on 2412 MHz to unknown_p2p_mac (NACKed).
    // Because Category 3 clears `p2p_listen` as `TxActivity::Other`, receiver stays on 2412 MHz and does NOT return to 2437 MHz.
    let action_to_unknown_hdr = MacHeader3Addr {
        frame_control: FrameControl::new(0x00D0), // Management: Action (stype=13)
        duration_id: zerocopy::U16::new(0),
        addr1: MacAddr::new(unknown_p2p_mac),
        addr2: MacAddr::new(receiver_mac),
        addr3: MacAddr::new(unknown_p2p_mac),
        sequence_control: SequenceControl::new(3),
    };
    let mut block_ack_bytes = Vec::new();
    block_ack_bytes.extend_from_slice(action_to_unknown_hdr.as_bytes());
    block_ack_bytes.extend_from_slice(&[3, 0]); // Category 3 (Block Ack)
    let block_ack_ieee = Ieee80211::decode(&block_ack_bytes).unwrap();
    let block_ack_2412 = wifi::create_hwsim_msg_from_frame(
        &block_ack_ieee,
        &MacAddress::new(unknown_p2p_mac),
        2412,
        Some(&MacAddress::new(receiver_mac)),
    )
    .unwrap();
    world.chips[1]
        .sink_tx
        .send(Bytes::from(block_ack_2412.encode_to_vec().unwrap()))
        .await
        .unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[1]).await,
        "Expected NACK for Category 3 Block Ack frame to offline MAC on 2412 MHz"
    );
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    // Because Category 3 cleared `p2p_listen` as `TxActivity::Other`, receiver is ONLY on 2412 MHz, NOT on 2437 MHz.
    world.chips[0].sink_tx.send(Bytes::from(msg_2437_unicast.clone())).await.unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no ACK on 2437 MHz after Category 3 Block Ack frame on 2412 MHz"
    );

    // 4. Now re-enter P2P Listen on 2437 MHz and send an off-channel Category 4 (Public Action) frame
    // on 2412 MHz to `unknown_p2p_mac` (NACKed). Because Category 4 sets `p2p_action` while preserving `p2p_listen`,
    // `ack_frame` with `!acked` clears `p2p_action` so the unexpired `p2p_listen` (2437 MHz) applies.
    world.chips[1]
        .sink_tx
        .send(Bytes::from(p2p_probe_2462.encode_to_vec().unwrap()))
        .await
        .unwrap();
    assert!(recv_next_tx_info_ack(&mut world.chips[1]).await);
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    let mut public_action_unknown_bytes = Vec::new();
    public_action_unknown_bytes.extend_from_slice(action_to_unknown_hdr.as_bytes());
    public_action_unknown_bytes.extend_from_slice(&[4, 9, 0x50, 0x6F, 0x9A, 0x09]);
    let public_action_unknown_ieee = Ieee80211::decode(&public_action_unknown_bytes).unwrap();
    let public_action_unknown_2412 = wifi::create_hwsim_msg_from_frame(
        &public_action_unknown_ieee,
        &MacAddress::new(unknown_p2p_mac),
        2412,
        Some(&MacAddress::new(receiver_mac)),
    )
    .unwrap();
    world.chips[1]
        .sink_tx
        .send(Bytes::from(public_action_unknown_2412.encode_to_vec().unwrap()))
        .await
        .unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[1]).await,
        "Expected NACK for off-channel Public Action frame on 2412 MHz when peer is on 2437 MHz"
    );
    while world.chips[0].stream_rx.try_recv().is_ok() {}

    // Because `ack_frame` with `!acked` cleared `p2p_action` while preserving `p2p_listen`,
    // receiver is reachable on `p2p_listen` (2437 MHz) and NOT reachable on failed TX channel 2412 MHz.
    world.chips[0].sink_tx.send(Bytes::from(msg_2437_unicast)).await.unwrap();
    assert!(
        recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected ACK on Listen Channel 2437 MHz after NACKed Public Action restored listen state"
    );
    world.then_chip_receives_payload_and_dst(1, "CheckFreq", receiver_mac).await;

    let msg_2412_unicast = crate::hwsim_helper::wrap_ethernet_in_hwsim(
        &eth,
        &p2p_bssid,
        &receiver_mac,
        &sender_mac,
        2412,
    )
    .unwrap();
    world.chips[0].sink_tx.send(Bytes::from(msg_2412_unicast)).await.unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no ACK on failed TX channel 2412 MHz after NACK recovery to Listen Channel"
    );

    // 5. Unrouted/dropped frame (destination 00:00:00:00:00:00 on non-hosted BSSID) is NACKed.
    let zero_dst = [0x00; 6];
    let eth_zero = World::create_ethernet_frame(&sender_mac, &zero_dst, b"Dropped");
    let msg_zero = crate::hwsim_helper::wrap_ethernet_in_hwsim(
        &eth_zero,
        &p2p_bssid,
        &zero_dst,
        &sender_mac,
        2412,
    )
    .unwrap();
    world.chips[0].sink_tx.send(Bytes::from(msg_zero)).await.unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no ACK for unrouted frame addressed to 00:00:00:00:00:00"
    );

    // 6. In a 3-device topology (2 peer stations), flooding an unknown non-infra unicast frame
    // does NOT return a false ACK when an unrelated peer is on-channel (targets_len > 1).
    let _third_chip = world.given_a_chip(3).await;
    while world.chips[2].stream_rx.try_recv().is_ok() {}
    while world.chips[0].stream_rx.try_recv().is_ok() {}
    while world.chips[1].stream_rx.try_recv().is_ok() {}

    let eth_unknown = World::create_ethernet_frame(&sender_mac, &unknown_p2p_mac, b"Flooded3Peers");
    let msg_unknown_2412 = crate::hwsim_helper::wrap_ethernet_in_hwsim(
        &eth_unknown,
        &p2p_bssid,
        &unknown_p2p_mac,
        &sender_mac,
        2412,
    )
    .unwrap();
    world.chips[0].sink_tx.send(Bytes::from(msg_unknown_2412)).await.unwrap();
    assert!(
        !recv_next_tx_info_ack(&mut world.chips[0]).await,
        "Expected no false ACK when flooding unknown unicast across multiple peers (targets_len > 1)"
    );
}

/// Scenario: Station-to-station Data packet with Action subtype and FTM request bytes
/// is not intercepted as an FTM Request and is delivered to the destination station.
#[tokio::test]
async fn test_p2p_data_frame_with_ftm_bytes_not_intercepted() {
    let mut world = World::new().await;

    // Given: Sender and Receiver chips provisioned on the Wi-Fi medium
    let _sender = world.given_a_chip(1).await;
    let _receiver = world.given_a_chip(2).await;

    // When: Sender transmits a DataSubType::QosCfAck frame carrying FTM bytes
    world.when_chip_transmits_qos_cf_ack_with_ftm_bytes(0, 1).await;

    // Then: Receiver receives the DataSubType::QosCfAck frame instead of being intercepted/dropped
    world.then_chip_receives_data_subtype(1, netsim_packets::DataSubType::QosCfAck).await;
}

// ============================================================================
// Feature: WPA2/WPA3 Infrastructure Management Frames
// ============================================================================

/// Scenario: Beacons broadcast from a secure AP remain plaintext even after
/// association installs a group temporal key.
#[tokio::test]
async fn test_secure_ap_beacons_remain_plaintext() {
    // Given
    let mut world = World::new().await;
    world.given_a_secure_ap().await;
    let _chip = world.given_a_chip(1).await;

    // When
    world.when_chip_transmits_mgmt_to_ap(0).await;
    world.then_chip_receives_assoc_response(0).await;

    // Then
    world
        .then_chip_receives_plaintext_mgmt_with_ssid(
            0,
            netsim_packets::management_subtype::BEACON,
            b"TestAP",
        )
        .await;
}

/// Scenario: Probe Responses unicast from a secure AP to an associated station
/// remain plaintext even when a pairwise temporal key session exists.
#[tokio::test]
async fn test_secure_ap_probe_responses_remain_plaintext() {
    // Given
    let mut world = World::new().await;
    world.given_a_secure_ap().await;
    let _chip = world.given_a_chip(1).await;

    // When
    world.when_chip_transmits_mgmt_to_ap(0).await;
    world.then_chip_receives_assoc_response(0).await;
    world.when_chip_installs_ptk_session(0);
    world.when_chip_transmits_probe_request(0).await;

    // Then
    world
        .then_chip_receives_plaintext_mgmt_with_ssid(
            0,
            netsim_packets::management_subtype::PROBE_RESPONSE,
            b"TestAP",
        )
        .await;
}

// ============================================================================
// Feature: Host mDNS Multicast Forwarding (--forward-host-mdns)
// ============================================================================

const HOST_MDNS_CHIP_ID: ChipId = ChipId(1);
const HOST_MDNS_STA_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x41];
const HOST_MDNS_HWSIM_ADDR: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x42];
const HOST_MDNS_FREQ_2412: u32 = 2412;
const HOST_MDNS_WPA2_PTK: [u8; 16] = [0x42; 16];

// Scenario: Host mDNS UDP datagram reaches an open-AP station as a FromDS QoS Data frame
#[tokio::test]
async fn test_host_mdns_forwarded_to_open_ap_station() {
    // Given a WifiActor with host mDNS forwarding, an open AP, and a registered station
    let mut world = World::new_with_host_mdns_forwarder().await;
    world.given_an_ap().await;
    world
        .given_raw_chip_registered_with_nullfunc(
            HOST_MDNS_CHIP_ID.0,
            HOST_MDNS_STA_MAC,
            HOST_MDNS_HWSIM_ADDR,
            AP_BSSID,
            HOST_MDNS_FREQ_2412,
        )
        .await;

    // When the host emits an mDNS UDP datagram
    world.when_host_emits_mdns_datagram(b"host-mdns-open-ap").await;

    // Then the station receives a plaintext FromDS QoS Data frame with rewritten mDNS payload
    world.then_raw_chip_receives_host_mdns_frame(HOST_MDNS_CHIP_ID, b"host-mdns-open-ap").await;
    world.then_host_mdns_stats_clean().await;
}

// Scenario: Host mDNS UDP datagram is CCMP-encrypted with the station PTK on a WPA2 AP
#[tokio::test]
async fn test_host_mdns_forwarded_to_wpa2_station_encrypted_with_ptk() {
    // Given a WifiActor with host mDNS forwarding, a WPA2 AP, and a station with an installed PTK
    let mut world = World::new_with_host_mdns_forwarder().await;
    world.given_a_secure_ap().await;
    world
        .given_raw_chip_associated_to_ap(
            HOST_MDNS_CHIP_ID.0,
            HOST_MDNS_STA_MAC,
            HOST_MDNS_HWSIM_ADDR,
            AP_BSSID,
            HOST_MDNS_FREQ_2412,
        )
        .await;
    world.given_station_ptk(HOST_MDNS_STA_MAC, &HOST_MDNS_WPA2_PTK);

    // When the host emits an mDNS UDP datagram
    world.when_host_emits_mdns_datagram(b"host-mdns-wpa2-ap").await;

    // Then the station receives a CCMP-encrypted FromDS QoS Data frame decryptable with its PTK
    world
        .then_raw_chip_receives_encrypted_host_mdns_frame(
            HOST_MDNS_CHIP_ID,
            &HOST_MDNS_WPA2_PTK,
            b"host-mdns-wpa2-ap",
        )
        .await;
    world.then_host_mdns_stats_clean().await;
}

const UNLEARNED_P2P_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x88];
const P2P_LISTEN_CH_1: u8 = 1;
const P2P_LISTEN_CH_6: u8 = 6;
const P2P_LISTEN_CH_11: u8 = 11;

/// Scenario: A non-P2P hardware scan probe clears an active P2P Listen window and falls back to
/// `radio_freq` once the scan dwell expires.
#[tokio::test]
async fn test_non_p2p_hw_scan_clears_listen_and_expires_to_radio_freq() {
    // Given: Two chips on a medium with chip 0's home radio on channel 6 and P2P Listen on ch 1.
    let mut world = World::new().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let scanner_mac = world.chips[0].mac;

    world.when_chip_sends_beacon(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;
    world.when_chip_sends_p2p_listen_probe_ch11(0, P2P_LISTEN_CH_1).await;
    world.then_chip_receives_tx_ack(0).await;

    // When: At 1,010 ms chip 0 transmits a regular non-P2P scan Probe Request on channel 11.
    world.given_mock_clock_millis(1_010);
    world.when_chip_sends_scan_probe_request(0, b"ScanNet", WIFI_CHANNEL_11_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // Then: During the 80 ms scan dwell chip 0 is reachable only on channel 11, and after expiry
    // it falls back to radio_freq (channel 6) without restoring channel 1.
    world.then_chip_reachability_at(1, scanner_mac, 1_050, WIFI_CHANNEL_1_FREQ_MHZ, false).await;
    world.then_chip_reachability_at(1, scanner_mac, 1_050, WIFI_CHANNEL_11_FREQ_MHZ, true).await;
    world.then_chip_reachability_at(1, scanner_mac, 1_090, WIFI_CHANNEL_11_FREQ_MHZ, false).await;
    world.then_chip_reachability_at(1, scanner_mac, 1_090, WIFI_CHANNEL_6_FREQ_MHZ, true).await;
}

/// Scenario: A non-GO P2P Probe Response opens a 1,000 ms Listen window and falls back to
/// `radio_freq` after expiration.
#[tokio::test]
async fn test_non_go_p2p_probe_response_listen_expires_after_1000ms() {
    // Given: Chip 0's home radio is on channel 6 at 1,000 ms.
    let mut world = World::new().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let responder_mac = world.chips[0].mac;
    let peer_mac = world.chips[1].mac;

    world.when_chip_sends_beacon(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // When: Chip 0 sends a standalone non-GO P2P Probe Response on channel 1.
    world
        .when_chip_sends_p2p_probe_response(
            0,
            peer_mac,
            P2P_GROUP_CAP_NONE,
            WIFI_CHANNEL_1_FREQ_MHZ,
        )
        .await;
    world.then_chip_receives_tx_ack(0).await;

    // Then: Peer frames on channel 1 ACK within the 1,000 ms window and NACK after expiry.
    world.then_chip_reachability_at(1, responder_mac, 1_500, WIFI_CHANNEL_1_FREQ_MHZ, true).await;
    world.then_chip_reachability_at(1, responder_mac, 2_050, WIFI_CHANNEL_1_FREQ_MHZ, false).await;
    world.then_chip_reachability_at(1, responder_mac, 2_050, WIFI_CHANNEL_6_FREQ_MHZ, true).await;
}

/// Scenario: A NACKed P2P Public Action clears only `p2p_action` so an unexpired `p2p_listen`
/// window stays reachable until its TTL expires.
#[tokio::test]
async fn test_nacked_p2p_action_restores_unexpired_listen_then_expires() {
    use netsim_packets::p2p;

    // Given: Chip 1 is off channel 1 and chip 0 opens a 308 ms P2P Listen window on channel 6 at 1,000 ms.
    let mut world = World::new().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let initiator_mac = world.chips[0].mac;

    world.when_chip_sends_beacon(1, WIFI_CHANNEL_11_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(1).await;
    world.when_chip_sends_p2p_listen_probe_ch11(0, P2P_LISTEN_CH_6).await;
    world.then_chip_receives_tx_ack(0).await;

    // When: At 1,050 ms chip 0 sends an off-channel GO Negotiation Request to an unlearned peer on channel 1.
    world.given_mock_clock_millis(1_050);
    world
        .when_chip_sends_p2p_public_action(
            0,
            UNLEARNED_P2P_MAC,
            p2p::action_type::GO_NEG_REQ,
            WIFI_CHANNEL_1_FREQ_MHZ,
        )
        .await;
    world.then_chip_receives_tx_nack(0).await;

    // Then: Chip 0 remains reachable on channel 6 within the Listen window and becomes unreachable after expiry.
    world.then_chip_reachability_at(1, initiator_mac, 1_200, WIFI_CHANNEL_6_FREQ_MHZ, true).await;
    world.then_chip_reachability_at(1, initiator_mac, 1_350, WIFI_CHANNEL_6_FREQ_MHZ, false).await;
}

/// Scenario: A P2P Group Owner Probe Response clears any prior P2P Listen window and updates
/// `radio_freq`.
#[tokio::test]
async fn test_p2p_go_probe_response_clears_listen() {
    // Given: Chip 0 opens an active P2P Listen window on channel 1 at 1,000 ms.
    let mut world = World::new().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let go_mac = world.chips[0].mac;

    world.when_chip_sends_p2p_listen_probe_ch11(0, P2P_LISTEN_CH_1).await;
    world.then_chip_receives_tx_ack(0).await;

    // When: At 1,050 ms chip 0 transmits a P2P Group Owner Probe Response on channel 6.
    world.given_mock_clock_millis(1_050);
    world
        .when_chip_sends_p2p_probe_response(
            0,
            BROADCAST_MAC,
            P2P_GROUP_CAP_GO,
            WIFI_CHANNEL_6_FREQ_MHZ,
        )
        .await;
    world.then_chip_receives_tx_ack(0).await;

    // Then: Chip 0 is no longer reachable on channel 1 and is reachable on channel 6.
    world.then_chip_reachability_at(1, go_mac, 1_100, WIFI_CHANNEL_1_FREQ_MHZ, false).await;
    world.then_chip_reachability_at(1, go_mac, 1_100, WIFI_CHANNEL_6_FREQ_MHZ, true).await;
}

/// Scenario: Hosted-AP QoS Data traffic on the home AP channel updates `radio_freq` without
/// clearing an active P2P Action window on the social channel.
#[tokio::test]
async fn test_p2p_action_survives_hosted_ap_traffic_within_ttl() {
    use netsim_packets::p2p;

    // Given: A medium with a hosted AP, chip 1 listening on ch 11, and chip 0 opening a P2P Action window on ch 11.
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let initiator_mac = world.chips[0].mac;
    let peer_mac = world.chips[1].mac;

    world.when_chip_sends_p2p_listen_probe_ch11(1, P2P_LISTEN_CH_11).await;
    world.then_chip_receives_tx_ack(1).await;
    world
        .when_chip_sends_p2p_public_action(
            0,
            peer_mac,
            p2p::action_type::GO_NEG_REQ,
            WIFI_CHANNEL_11_FREQ_MHZ,
        )
        .await;
    world.then_chip_receives_tx_ack(0).await;

    // When: At 1,100 ms chip 0 transmits hosted-AP QoS Data on channel 6.
    world.given_mock_clock_millis(1_100);
    world.when_chip_sends_hosted_ap_qos_data_pm0(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // Then: At 1,200 ms chip 1's GO Negotiation Response on channel 11 still ACKs while p2p_action is active.
    world.given_mock_clock_millis(1_200);
    world
        .when_chip_sends_p2p_public_action(
            1,
            initiator_mac,
            p2p::action_type::GO_NEG_RESP,
            WIFI_CHANNEL_11_FREQ_MHZ,
        )
        .await;
    world.then_chip_receives_tx_ack(1).await;
}

/// Scenario: Hosted-AP `ToDS=1` traffic addressed to an off-channel peer reflects through the AP
/// and ACKs while the peer is in P2P Listen.
#[tokio::test]
async fn test_hosted_ap_tods_reflection_acks_during_peer_p2p_listen() {
    // Given: A medium with a hosted AP on channel 1 and chip 1 in an off-channel P2P Listen window on channel 6.
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let peer_mac = world.chips[1].mac;

    world.when_chip_sends_p2p_listen_probe_ch11(1, P2P_LISTEN_CH_6).await;
    world.then_chip_receives_tx_ack(1).await;

    // When: At 1,100 ms chip 0 sends a ToDS=1 infrastructure frame to AP_BSSID addressed to chip 1 on channel 1.
    world.given_mock_clock_millis(1_100);
    world
        .when_chip_sends_to_ap_ethernet(0, peer_mac, b"ViaHostedAp", WIFI_CHANNEL_1_FREQ_MHZ)
        .await;

    // Then: Chip 0 receives a TxInfoFrame ACK because the hosted AP ACKs ToDS traffic regardless of peer channel.
    world.then_chip_receives_tx_ack(0).await;
}

/// Scenario: A direct `ToDS=0` unicast management frame carrying the hosted AP BSSID in `Addr3`
/// still NACKs when the destination peer is off-channel.
#[tokio::test]
async fn test_non_tods_hosted_bssid_frame_nacks_for_off_channel_peer() {
    // Given: A medium with a hosted AP, chip 0 on channel 6, and chip 1 in off-channel P2P Listen on channel 1.
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let chip0_mac = world.chips[0].mac;
    let peer_mac = world.chips[1].mac;

    world.when_chip_sends_beacon(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;
    world.when_chip_sends_p2p_listen_probe_ch11(1, P2P_LISTEN_CH_1).await;
    world.then_chip_receives_tx_ack(1).await;

    // When: At 1,100 ms chip 0 sends a ToDS=0 Public Action frame to peer_mac with AP_BSSID in Addr3 on channel 6.
    world.given_mock_clock_millis(1_100);
    world.when_chip_sends_intrabss_action(0, peer_mac, AP_BSSID, WIFI_CHANNEL_6_FREQ_MHZ).await;

    // Then: Chip 1 receives the delivered Action frame, while chip 0 receives a TxInfoFrame NACK
    // because non-ToDS frames require peer frequency reachability.
    world.then_chip_receives_intrabss_action(1, chip0_mac, AP_BSSID).await;
    world.then_chip_receives_tx_nack(0).await;
}

const CONCURRENT_P2P_GO_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x91];
const CONCURRENT_P2P_GC_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x92];

/// Scenario: Hosted-AP `wlan0` traffic on channel 6 does not overwrite an active P2P Group Owner
/// virtual interface on channel 11.
#[tokio::test]
async fn test_concurrent_hosted_ap_traffic_preserves_active_p2p_go_channel() {
    // Given: A hosted AP and chip 0 running an active P2P GO virtual interface on channel 11.
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let wlan0_mac = world.chips[0].mac;

    world
        .when_chip_sends_p2p_go_beacon_from(0, CONCURRENT_P2P_GO_MAC, WIFI_CHANNEL_11_FREQ_MHZ)
        .await;
    world.then_chip_receives_tx_ack(0).await;

    // When: Chip 0 transmits hosted-AP wlan0 QoS Data on channel 6.
    world.given_mock_clock_millis(1_050);
    world.when_chip_sends_hosted_ap_qos_data_pm0(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // Then: Chip 0 remains reachable on both channel 11 (P2P GO) and channel 6 (wlan0), while channel 1 NACKs.
    world
        .then_chip_reachability_at(1, CONCURRENT_P2P_GO_MAC, 1_100, WIFI_CHANNEL_11_FREQ_MHZ, true)
        .await;
    world.then_chip_reachability_at(1, wlan0_mac, 1_100, WIFI_CHANNEL_6_FREQ_MHZ, true).await;
    world
        .then_chip_reachability_at(1, CONCURRENT_P2P_GO_MAC, 1_100, WIFI_CHANNEL_1_FREQ_MHZ, false)
        .await;
}

/// Scenario: Hosted-AP `wlan0` traffic on channel 6 does not overwrite a silent P2P Group Client
/// virtual interface on channel 11.
#[tokio::test]
async fn test_concurrent_hosted_ap_traffic_preserves_active_p2p_gc_channel() {
    // Given: A hosted AP, a peer P2P GO on chip 1 channel 11, and chip 0 with an active P2P GC
    // virtual interface on channel 11.
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let peer_go_mac = world.chips[1].mac;

    world.when_chip_sends_p2p_go_beacon_from(1, peer_go_mac, WIFI_CHANNEL_11_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(1).await;
    world
        .when_chip_sends_p2p_data_from(
            0,
            CONCURRENT_P2P_GC_MAC,
            peer_go_mac,
            peer_go_mac,
            b"GcGroupData",
            WIFI_CHANNEL_11_FREQ_MHZ,
        )
        .await;
    world.then_chip_receives_tx_ack(0).await;

    // When: Chip 0 sends hosted-AP wlan0 QoS Data on channel 6 without transmitting again on the GC interface.
    world.given_mock_clock_millis(1_050);
    world.when_chip_sends_hosted_ap_qos_data_pm0(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // Then: Peer traffic to the P2P GC on channel 11 still ACKs while off-channel frames on channel 1 NACK.
    world
        .then_chip_reachability_at(1, CONCURRENT_P2P_GC_MAC, 1_100, WIFI_CHANNEL_11_FREQ_MHZ, true)
        .await;
    world
        .then_chip_reachability_at(1, CONCURRENT_P2P_GC_MAC, 1_100, WIFI_CHANNEL_1_FREQ_MHZ, false)
        .await;
}

/// Scenario: An 80 ms `wlan0` hardware scan on channel 1 does not shadow a concurrent active P2P
/// group interface on channel 11.
#[tokio::test]
async fn test_wlan0_scan_probe_preserves_concurrent_p2p_group_channel() {
    // Given: A peer P2P GO on chip 1 channel 11 and chip 0 active on wlan0 channel 6 and P2P GC channel 11.
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let wlan0_mac = world.chips[0].mac;
    let peer_go_mac = world.chips[1].mac;

    world.when_chip_sends_p2p_go_beacon_from(1, peer_go_mac, WIFI_CHANNEL_11_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(1).await;
    world.when_chip_sends_hosted_ap_qos_data_pm0(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;
    world
        .when_chip_sends_p2p_data_from(
            0,
            CONCURRENT_P2P_GC_MAC,
            peer_go_mac,
            peer_go_mac,
            b"GcGroupData",
            WIFI_CHANNEL_11_FREQ_MHZ,
        )
        .await;
    world.then_chip_receives_tx_ack(0).await;

    // When: At 1,010 ms wlan0 sends a regular non-P2P scan Probe Request on channel 1.
    world.given_mock_clock_millis(1_010);
    world.when_chip_sends_scan_probe_request(0, b"ScanNet", WIFI_CHANNEL_1_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // Then: During the 80 ms scan dwell channel 11 stays reachable alongside channel 1, and after
    // expiry channel 1 NACKs while both channel 6 and channel 11 remain reachable.
    world
        .then_chip_reachability_at(1, CONCURRENT_P2P_GC_MAC, 1_050, WIFI_CHANNEL_11_FREQ_MHZ, true)
        .await;
    world.then_chip_reachability_at(1, wlan0_mac, 1_050, WIFI_CHANNEL_1_FREQ_MHZ, true).await;
    world.then_chip_reachability_at(1, wlan0_mac, 1_090, WIFI_CHANNEL_1_FREQ_MHZ, false).await;
    world.then_chip_reachability_at(1, wlan0_mac, 1_090, WIFI_CHANNEL_6_FREQ_MHZ, true).await;
    world
        .then_chip_reachability_at(1, CONCURRENT_P2P_GC_MAC, 1_090, WIFI_CHANNEL_11_FREQ_MHZ, true)
        .await;
}

/// Scenario: `HWSIM_CMD_DEL_MAC_ADDR` retires a closed P2P virtual interface channel while keeping
/// `wlan0`'s home channel reachable.
#[tokio::test]
async fn test_del_mac_addr_retires_p2p_vif_channel_while_keeping_wlan0() {
    // Given: Chip 0 active on wlan0 channel 6 and an added P2P GO virtual interface on channel 11.
    let mut world = World::new().await;
    world.given_an_ap().await;
    world.given_two_chips_with_drained_rx().await;
    world.given_mock_clock_millis(1_000);
    let wlan0_mac = world.chips[0].mac;

    world.when_chip_sends_hwsim_add_mac_addr(0, CONCURRENT_P2P_GO_MAC).await;
    world.when_chip_sends_hosted_ap_qos_data_pm0(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;
    world
        .when_chip_sends_p2p_go_beacon_from(0, CONCURRENT_P2P_GO_MAC, WIFI_CHANNEL_11_FREQ_MHZ)
        .await;
    world.then_chip_receives_tx_ack(0).await;

    // When: Chip 0 sends HWSIM_CMD_DEL_MAC_ADDR for the closed P2P GO interface followed by a
    // same-chip barrier frame on wlan0 so the control command is processed before chip 1 probes.
    world.when_chip_sends_hwsim_del_mac_addr(0, CONCURRENT_P2P_GO_MAC).await;
    world.when_chip_sends_hosted_ap_qos_data_pm0(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;

    // Then: Channel 11 immediately NACKs while wlan0 on channel 6 remains reachable.
    world
        .then_chip_reachability_at(1, CONCURRENT_P2P_GO_MAC, 1_050, WIFI_CHANNEL_11_FREQ_MHZ, false)
        .await;
    world.then_chip_reachability_at(1, wlan0_mac, 1_050, WIFI_CHANNEL_6_FREQ_MHZ, true).await;
}

async fn given_ap_with_peer_and_wlan0_on_ch6(peer_mac: [u8; 6], wlan0_mac: [u8; 6]) -> World {
    let mut world = World::new().await;
    world.given_an_open_ap_on_channel(TestApId::new(1001), "TestAP", AP_BSSID, CH_6).await;
    world.given_a_chip_with_mac(ChipId(1), peer_mac).await;
    world.then_chip_receives_tx_ack(0).await;
    world.given_a_chip_with_mac(ChipId(2), wlan0_mac).await;
    world.then_chip_receives_tx_ack(1).await;
    world.when_chip_rx_is_drained(0).await;
    world.when_chip_rx_is_drained(1).await;
    world.when_chip_sends_hosted_ap_qos_data_pm0(0, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(0).await;
    world
}

// Scenario: Stale randomized scan MACs without DEL_MAC_ADDR do not displace active wlan0 for peer
// IPv4 and IPv6 mDNS delivery on the same channel.
#[tokio::test]
async fn test_stale_scan_mac_does_not_displace_active_wlan0_for_peer_mdns() {
    const STALE_SCAN_MAC_COUNT: u8 = 12;
    const PEER_MAC: [u8; 6] = [0x02, 0x36, 0xF3, 0x00, 0x00, 0x01];
    const WLAN0_MAC: [u8; 6] = [0x02, 0x36, 0xF3, 0x00, 0x00, 0x02];
    const IPV4_MDNS_PAYLOAD: &str = "PeerMdnsIpv4";
    const IPV6_MDNS_PAYLOAD: &str = "PeerMdnsIpv6";

    // Given a hosted AP, peer chip 0, chip 1 with wlan0_mac strictly above 12 stale scan MACs
    // without DEL_MAC_ADDR, and active ToAp traffic from chip 1's wlan0 on channel 6.
    let mut world = given_ap_with_peer_and_wlan0_on_ch6(PEER_MAC, WLAN0_MAC).await;

    for idx in 0..STALE_SCAN_MAC_COUNT {
        // Every scan MAC sorts strictly below WLAN0_MAC so byte tie-breaking alone fails.
        let scan_mac = [0x02, 0x10, 0x00, 0x00, 0x00, idx];
        world
            .when_chip_sends_scan_probe_from_mac(1, scan_mac, b"ScanSsid", WIFI_CHANNEL_6_FREQ_MHZ)
            .await;
        world.then_chip_receives_tx_ack(1).await;
    }
    world.when_chip_sends_hosted_ap_qos_data_pm0(1, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(1).await;
    world.when_chip_rx_is_drained(1).await;

    // When peer chip 0 transmits IPv4 and IPv6 infra mDNS frames on channel 6.
    world
        .when_chip_transmits_infra_mdns_on_freq(
            0,
            MDNS_MULTICAST_MAC,
            netsim_packets::ether_type::IPV4,
            IPV4_MDNS_PAYLOAD,
            WIFI_CHANNEL_6_FREQ_MHZ,
        )
        .await;
    world
        .when_chip_transmits_infra_mdns_on_freq(
            0,
            MDNS_IPV6_MULTICAST_MAC,
            netsim_packets::ether_type::IPV6,
            IPV6_MDNS_PAYLOAD,
            WIFI_CHANNEL_6_FREQ_MHZ,
        )
        .await;

    // Then chip 1 receives both M2U mDNS frames addressed to its active wlan0 MAC on channel 6.
    world
        .then_chip_receives_downlink_on_freq(
            1,
            IPV4_MDNS_PAYLOAD,
            WLAN0_MAC,
            WIFI_CHANNEL_6_FREQ_MHZ,
        )
        .await;
    world
        .then_chip_receives_downlink_on_freq(
            1,
            IPV6_MDNS_PAYLOAD,
            WLAN0_MAC,
            WIFI_CHANNEL_6_FREQ_MHZ,
        )
        .await;
}

// Scenario: Active MAC selection on channel 6 ignores a same-channel scan MAC while preserving a
// concurrent P2P GO virtual interface mDNS target on channel 11.
#[tokio::test]
async fn test_active_mac_selection_preserves_concurrent_other_channel_vif() {
    const PEER_MAC: [u8; 6] = [0x02, 0x36, 0xF3, 0x00, 0x00, 0x01];
    const WLAN0_MAC: [u8; 6] = [0x02, 0x36, 0xF3, 0x00, 0x00, 0x02];
    const ACTIVE_SCAN_MAC: [u8; 6] = [0x02, 0x10, 0x00, 0x00, 0x00, 0x77];
    const CONCURRENT_MDNS_PAYLOAD: &str = "ConcurrentVifMdns";

    // Given a hosted AP, peer chip 0, and chip 1 active on wlan0 channel 6, a concurrent P2P GO
    // VIF on channel 11, and a randomized scan probe on channel 6 without DEL_MAC_ADDR.
    let mut world = given_ap_with_peer_and_wlan0_on_ch6(PEER_MAC, WLAN0_MAC).await;

    world.when_chip_sends_hosted_ap_qos_data_pm0(1, WIFI_CHANNEL_6_FREQ_MHZ).await;
    world.then_chip_receives_tx_ack(1).await;
    world
        .when_chip_sends_p2p_go_beacon_from(1, CONCURRENT_P2P_GO_MAC, WIFI_CHANNEL_11_FREQ_MHZ)
        .await;
    world.then_chip_receives_tx_ack(1).await;
    world
        .when_chip_sends_scan_probe_from_mac(1, ACTIVE_SCAN_MAC, b"TestAP", WIFI_CHANNEL_6_FREQ_MHZ)
        .await;
    world.then_chip_receives_tx_ack(1).await;
    world.when_chip_rx_is_drained(1).await;

    // When peer chip 0 transmits an infra IPv4 mDNS frame on channel 6.
    world
        .when_chip_transmits_infra_mdns_on_freq(
            0,
            MDNS_MULTICAST_MAC,
            netsim_packets::ether_type::IPV4,
            CONCURRENT_MDNS_PAYLOAD,
            WIFI_CHANNEL_6_FREQ_MHZ,
        )
        .await;

    // Then chip 1 receives mDNS targets addressed to both wlan0 and the concurrent channel 11 VIF.
    world
        .then_chip_receives_downlink_dsts(
            1,
            CONCURRENT_MDNS_PAYLOAD,
            &[WLAN0_MAC, CONCURRENT_P2P_GO_MAC],
        )
        .await;
}

const AP_24_BSSID: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x24, 0x06];
const AP_5_BSSID: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x50, 0x36];
const STA_24_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x24, 0x01];
const STA_5_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x50, 0x02];
const UNSEEN_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x00, 0x03];
const CH_6: u8 = 6;
const CH_36: u8 = 36;
const QUIET_MS: u64 = 250;

/// Scenario: Active Probe Requests on 2.4 GHz and 5 GHz receive only matching-channel AP Probe
/// Responses stamped with each AP's configured channel frequency.
#[tokio::test]
async fn test_ap_probe_response_stamps_ap_freq_and_isolates_bands() {
    // Given: AndroidWifi on ch 6 (2437 MHz), VirtWifi on ch 36 (5180 MHz), and two stations.
    let mut world = World::new().await;
    let (a24, a5) = (AP_24_BSSID, AP_5_BSSID);
    let (c1, c2) = (ChipId(1), ChipId(2));
    let (f6, f36) = (WIFI_CHANNEL_6_FREQ_MHZ, WIFI_CHANNEL_36_FREQ_MHZ);
    let pr = netsim_packets::management_subtype::PROBE_RESPONSE;
    world.given_an_open_ap_on_channel(TestApId::new(101), "AndroidWifi", a24, CH_6).await;
    world.given_an_open_ap_on_channel(TestApId::new(102), "VirtWifi", a5, CH_36).await;
    world.given_raw_chip(1, STA_24_MAC).await;
    world.given_raw_chip(2, STA_5_MAC).await;
    // When: Chip 1 probes 2437 MHz and Chip 2 probes 5180 MHz.
    world.when_raw_chip_probes(c1, STA_24_MAC, f6).await;
    world.when_raw_chip_probes(c2, STA_5_MAC, f36).await;
    // Then: Each station receives only its matching-band Probe Response stamped with AP freq.
    world.then_raw_chip_gets_mgmt_with_freq(c1, pr, a24, f6, Some(a5), None).await;
    world.then_raw_chip_gets_mgmt_with_freq(c2, pr, a5, f36, Some(a24), None).await;
    world.then_raw_chip_gets_no_mgmt(c1, pr, a5, QUIET_MS).await;
    world.then_raw_chip_gets_no_mgmt(c2, pr, a24, QUIET_MS).await;
}

/// Scenario: Updating an AP's channel re-stamps outbound beacons with the new frequency and
/// stops Probe Response delivery to stations tuned to the old channel.
#[tokio::test]
async fn test_ap_channel_update_restamps_beacons_and_isolates_stations() {
    // Given: An AP initially on ch 6, with Chip 1 tuned to 2437 MHz and Chip 2 to 5180 MHz.
    let mut world = World::new().await;
    let ap_id = TestApId::new(103);
    let (c1, c2) = (ChipId(1), ChipId(2));
    let (f6, f36) = (WIFI_CHANNEL_6_FREQ_MHZ, WIFI_CHANNEL_36_FREQ_MHZ);
    let bcn = netsim_packets::management_subtype::BEACON;
    let pr = netsim_packets::management_subtype::PROBE_RESPONSE;
    world.given_an_open_ap_on_channel(ap_id, "DynamicAP", AP_24_BSSID, CH_6).await;
    world.given_raw_chip_registered_with_nullfunc(1, STA_24_MAC, STA_24_MAC, AP_24_BSSID, f6).await;
    world.given_raw_chip_registered_with_nullfunc(2, STA_5_MAC, STA_5_MAC, AP_24_BSSID, f36).await;
    // When: The AP moves dynamically from ch 6 to ch 36 (5180 MHz).
    world.when_ap_channel_is_updated(ap_id, CH_36).await;
    // Then: Chip 2 receives 5180 MHz beacons (draining any in-flight 2437 MHz beacon); Chip 1
    // probing 2437 MHz gets no ProbeResp and sees passive beacons re-stamped to 5180 MHz.
    world.then_raw_chip_gets_mgmt_with_freq(c2, bcn, AP_24_BSSID, f36, None, Some(f6)).await;
    world.then_raw_chip_gets_mgmt_with_freq(c2, bcn, AP_24_BSSID, f36, None, None).await;
    world.when_raw_chip_rx_drained(1);
    world.when_raw_chip_probes(c1, STA_24_MAC, f6).await;
    world.then_raw_chip_gets_no_mgmt(c1, pr, AP_24_BSSID, QUIET_MS).await;
    world.then_raw_chip_gets_mgmt_with_freq(c1, bcn, AP_24_BSSID, f36, None, None).await;
}

/// Scenario: Unseen (`freq == 0`) and 2.4 GHz-tuned stations both receive passive 5 GHz beacons
/// stamped with the AP's configured channel frequency (required for NO-IR / passive-scan channels).
#[tokio::test]
async fn test_unseen_station_receives_passive_beacons_stamped_with_ap_freq() {
    // Given: APs on ch 6 (2437 MHz) and ch 36 (5180 MHz), plus an unseen station.
    let mut world = World::new().await;
    let c3 = ChipId(3);
    let (f6, f36) = (WIFI_CHANNEL_6_FREQ_MHZ, WIFI_CHANNEL_36_FREQ_MHZ);
    let bcn = netsim_packets::management_subtype::BEACON;
    world.given_an_open_ap_on_channel(TestApId::new(104), "AndroidWifi", AP_24_BSSID, CH_6).await;
    world.given_an_open_ap_on_channel(TestApId::new(105), "VirtWifi", AP_5_BSSID, CH_36).await;
    world.given_raw_chip(3, UNSEEN_MAC).await;
    // When: The station registers with `HWSIM_ATTR_FREQ = 0`.
    world.when_raw_chip_probes(c3, UNSEEN_MAC, 0).await;
    world.when_raw_chip_rx_drained(3);
    // Then: Passive beacons from both APs arrive stamped with 2437 MHz and 5180 MHz (not 0),
    // and 5180 MHz passive beacons continue arriving even after a 2437 MHz TX.
    world.then_raw_chip_gets_mgmt_with_freq(c3, bcn, AP_24_BSSID, f6, None, None).await;
    world.then_raw_chip_gets_mgmt_with_freq(c3, bcn, AP_5_BSSID, f36, None, None).await;
    world.when_raw_chip_probes(c3, UNSEEN_MAC, f6).await;
    world.when_raw_chip_rx_drained(3);
    world.then_raw_chip_gets_mgmt_with_freq(c3, bcn, AP_5_BSSID, f36, None, None).await;
}

// ============================================================================
// Feature: IEEE 802.1X Controlled Port Medium Routing
// ============================================================================

const DROP_WAIT: Duration = Duration::from_millis(100);

// Scenario: Blocked station uplink plaintext data on an enterprise AP is dropped before the gateway
#[tokio::test]
async fn test_controlled_port_drops_uplink_data_while_blocked() {
    // Given an enterprise AP station with its controlled port blocked
    let mut world = World::given_mock_gateway_station(true, None).await;
    // When the station transmits plaintext uplink data toward the gateway
    world.when_chip_transmits_data_to_gateway(0, "BlockedUplinkPayload", None).await;
    // Then the gateway receives no packet
    world.then_gateway_receives_no_packet(DROP_WAIT).await;
}

// Scenario: Undecrypted protected uplink data with a wrong PTK is dropped even when authorized
#[tokio::test]
async fn test_authorized_wpa2_station_drops_undecrypted_protected_uplink_with_wrong_ptk() {
    // Given an authorized WPA2 station with TEST_PTK_KEY installed
    let mut world = World::given_mock_gateway_station(false, Some(TEST_PTK_KEY)).await;
    // When the station transmits a CCMP-protected uplink data frame encrypted with the wrong PTK
    world.when_chip_transmits_data_to_gateway(0, "BadPtkUplink", Some(WRONG_PTK_KEY)).await;
    // Then the undecrypted frame is dropped and the gateway receives no packet
    world.then_gateway_receives_no_packet(DROP_WAIT).await;
}

// Scenario: EAPOL handshake frames to the AP BSSID remain allowed while the port is blocked
#[tokio::test]
async fn test_controlled_port_allows_eapol_uplink_while_blocked() {
    // Given a station associated to a secure AP whose controlled port is blocked
    let mut world = World::given_associated_ap_chips(false, 1).await;
    // When the station replies to EAPOL-Key M1 with M2 while its port is blocked
    world.when_chip_replies_to_eapol_m1_while_blocked(0).await;
    // Then the AP advances the handshake and delivers EAPOL-Key M3 while still blocked
    world.then_chip_receives_eapol_m3_while_blocked(0).await;
}

// Scenario: PAE group-addressed EAPOL-Start frames reach ap-actor without leaking to peer STAs
#[tokio::test]
async fn test_controlled_port_allows_pae_group_eapol_uplink_while_blocked() {
    // Given two stations associated to an enterprise AP with blocked controlled ports
    let mut world = World::given_associated_ap_chips(true, 2).await;
    // When the sender transmits an EAPOL-Start addressed to the IEEE 802.1X PAE group MAC
    world.when_chip_sends_pae_group_eapol_start(0).await;
    // Then the sender receives EAP-Request/Identity and the peer receives no leaked frames
    world.then_chip_receives_eap_identity_request(0).await;
    world.then_chip_receives_no_eapol_or_data_frames(1, DROP_WAIT).await;
}

// Scenario: Encrypted uplink data reaches the gateway once the station controlled port opens
#[tokio::test]
async fn test_controlled_port_delivers_encrypted_uplink_data_once_authorized() {
    // Given an authorized WPA2 station with TEST_PTK_KEY installed and a mock gateway
    let mut world = World::given_mock_gateway_station(false, Some(TEST_PTK_KEY)).await;
    // When the station transmits a CCMP-encrypted uplink frame toward the gateway
    world.when_chip_transmits_data_to_gateway(0, "AuthUplink", Some(TEST_PTK_KEY)).await;
    // Then the gateway receives the decrypted uplink payload
    world.then_gateway_receives_payload("AuthUplink").await;
}

// Scenario: Authorized station plaintext uplink data is still dropped on a secure AP
#[tokio::test]
async fn test_controlled_port_drops_plaintext_uplink_data_on_secure_ap_when_authorized() {
    // Given an authorized WPA2 station associated to a secure AP with TEST_PTK_KEY installed
    let mut world = World::given_mock_gateway_station(false, Some(TEST_PTK_KEY)).await;
    // When the station transmits an unencrypted uplink data frame toward the gateway
    world.when_chip_transmits_data_to_gateway(0, "PlaintextOnWpa2", None).await;
    // Then the gateway receives no packet
    world.then_gateway_receives_no_packet(DROP_WAIT).await;
}

// ============================================================================
// Feature: Guest-Hosted Access Point (Hotspot / Wi-Fi Direct GO) Routing
// ============================================================================

const GUEST_AP_MAC: [u8; 6] = [0x02, 0x20, 0xAA, 0x00, 0x00, 0x01];
const GUEST_STA_A_MAC: [u8; 6] = [0x02, 0x20, 0xAA, 0x00, 0x00, 0x02];
const GUEST_STA_B_MAC: [u8; 6] = [0x02, 0x20, 0xAA, 0x00, 0x00, 0x03];
const GUEST_EXTERNAL_MAC: [u8; 6] = [0x02, 0x20, 0xAA, 0x00, 0x00, 0xFE];
const GUEST_CIPHER_PAYLOAD: [u8; 8] = [0xCA, 0xFE, 0xBA, 0xBE, 0x01, 0x02, 0x03, 0x04];
const GUEST_AP_CHIP_ID: u32 = 1;
const GUEST_STA_A_CHIP_ID: u32 = 2;
const GUEST_STA_B_CHIP_ID: u32 = 3;

async fn given_guest_hotspot_and_two_clients() -> World {
    let mut world = World::new().await;
    let freq = WIFI_CHANNEL_36_FREQ_MHZ;
    world.given_raw_chip(GUEST_AP_CHIP_ID, GUEST_AP_MAC).await;
    world.given_raw_chip(GUEST_STA_A_CHIP_ID, GUEST_STA_A_MAC).await;
    world.given_raw_chip(GUEST_STA_B_CHIP_ID, GUEST_STA_B_MAC).await;
    world.when_raw_chip_probes(ChipId(GUEST_AP_CHIP_ID), GUEST_AP_MAC, freq).await;
    world.when_raw_chip_probes(ChipId(GUEST_STA_A_CHIP_ID), GUEST_STA_A_MAC, freq).await;
    world.when_raw_chip_probes(ChipId(GUEST_STA_B_CHIP_ID), GUEST_STA_B_MAC, freq).await;
    world.when_raw_chip_rx_drained(GUEST_AP_CHIP_ID);
    world.when_raw_chip_rx_drained(GUEST_STA_A_CHIP_ID);
    world.when_raw_chip_rx_drained(GUEST_STA_B_CHIP_ID);
    world
}

// Scenario: Guest hotspot ToDS=1 unicast, broadcast, and mDNS frames deliver only to the guest AP without peer bypass or frame mutation
#[tokio::test]
async fn test_guest_hotspot_tods_routes_only_to_guest_ap() {
    // Given a guest AP radio and two client stations on 5180 MHz with no built-in ap-actor BSSID
    let mut world = given_guest_hotspot_and_two_clients().await;
    let freq = WIFI_CHANNEL_36_FREQ_MHZ;

    for dst in [GUEST_STA_B_MAC, BROADCAST_MAC, MDNS_MULTICAST_MAC] {
        let frame = Raw3AddrDataFrame {
            direction: FrameDirection::ToAp,
            protected: true,
            addrs: [GUEST_AP_MAC, GUEST_STA_A_MAC, dst],
            payload: &GUEST_CIPHER_PAYLOAD,
        };
        // When client A transmits a protected ToDS=1 frame addressed to the guest AP
        world.when_raw_chip_sends_3addr_data(ChipId(GUEST_STA_A_CHIP_ID), freq, &frame).await;

        // Then the guest AP receives the untouched ToDS=1 frame and peer client B receives nothing
        world.then_raw_chip_receives_exact_data(ChipId(GUEST_AP_CHIP_ID), &frame).await;
    }
    world.then_raw_chip_receives_no_frames(GUEST_STA_B_CHIP_ID).await;
}

// Scenario: Guest hotspot bridged FromDS=1 unicast, broadcast, and protected mDNS frames resolve transmitter by Addr2 and preserve Addr1 without self-loopback
#[tokio::test]
async fn test_guest_hotspot_fromds_bridges_and_preserves_protected_mdns() {
    // Given a guest AP radio and two client stations on 5180 MHz
    let mut world = given_guest_hotspot_and_two_clients().await;
    let freq = WIFI_CHANNEL_36_FREQ_MHZ;

    // When the guest AP bridges a FromDS=1 unicast frame from an external MAC to client A
    let bridged = Raw3AddrDataFrame {
        direction: FrameDirection::FromAp,
        protected: false,
        addrs: [GUEST_STA_A_MAC, GUEST_AP_MAC, GUEST_EXTERNAL_MAC],
        payload: &GUEST_CIPHER_PAYLOAD,
    };
    world.when_raw_chip_sends_3addr_data(ChipId(GUEST_AP_CHIP_ID), freq, &bridged).await;
    // Then client A receives the untouched FromDS=1 unicast frame
    world.then_raw_chip_receives_exact_data(ChipId(GUEST_STA_A_CHIP_ID), &bridged).await;

    // When the guest AP reflects broadcast and protected IPv4/IPv6 mDNS FromDS=1 frames
    for (protected, dst) in
        [(false, BROADCAST_MAC), (true, MDNS_MULTICAST_MAC), (true, MDNS_IPV6_MULTICAST_MAC)]
    {
        let frame = Raw3AddrDataFrame {
            direction: FrameDirection::FromAp,
            protected,
            addrs: [dst, GUEST_AP_MAC, GUEST_STA_A_MAC],
            payload: &GUEST_CIPHER_PAYLOAD,
        };
        world.when_raw_chip_sends_3addr_data(ChipId(GUEST_AP_CHIP_ID), freq, &frame).await;

        // Then both client A and client B receive the untouched FromDS=1 frames and the AP receives no self-loopback
        for client_id in [GUEST_STA_A_CHIP_ID, GUEST_STA_B_CHIP_ID] {
            world.then_raw_chip_receives_exact_data(ChipId(client_id), &frame).await;
        }
    }
    world.then_raw_chip_receives_no_frames(GUEST_AP_CHIP_ID).await;
}
