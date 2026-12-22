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

use bytes::Bytes;
use netsim_packets::MacAddress;

/// An 802.11 uplink frame paired with its originating `mac80211_hwsim`
/// transmitter address, when present.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApUplinkFrame {
    pub frame: Bytes,
    pub hwsim_addr: Option<MacAddress>,
}

/// Standard Ethernet II header length in bytes: 6B dst MAC + 6B src MAC + 2B EtherType.
pub const ETHERNET_HEADER_LEN: usize = 6 + 6 + 2;

/// Synchronous outcome of [`crate::Medium::handle_downlink_ethernet`].
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownlinkEthernetOutcome {
    Handled,
    PacketTooShort,
}

/// 3D coordinates in meters for Wi-Fi stations, path loss, RTT/FTM, and PMSR.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Position {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

/// Hosted AP state supplied by an async caller to resolve an intercepted
/// unicast FTM Request frame targeting that AP's BSSID.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ApFtmTarget {
    pub bssid: MacAddress,
    pub position: Position,
    pub enabled: bool,
    pub ftm_responder_enabled: bool,
}

#[derive(Default, Debug, Clone)]
pub struct DebugArgs {
    pub debug_no_traffic: bool,
    pub debug_no_network: bool,
    pub debug_no_wmedium: bool,
    pub debug_no_mdns_wmedium: bool,
    pub debug_no_guest_to_host_mdns: bool,
}
