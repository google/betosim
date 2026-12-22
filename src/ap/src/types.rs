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

use std::fmt;

use bytes::Bytes;
use netsim_packets::MacAddr;

const BAND_24GHZ_BASE_MHZ: u32 = 2407;
const BAND_24GHZ_CH14_MHZ: u32 = 2484;
const BAND_5GHZ_BASE_MHZ: u32 = 5000;
const CHANNEL_SPACING_MHZ: u32 = 5;
const MIN_24GHZ_CHANNEL: u8 = 1;
const MAX_24GHZ_LINEAR_CHANNEL: u8 = 13;
const CHANNEL_14: u8 = 14;
const MIN_5GHZ_CHANNEL: u8 = 32;
const MAX_5GHZ_CHANNEL: u8 = 177;

pub const fn channel_to_freq(channel: u8) -> Option<u32> {
    match channel {
        MIN_24GHZ_CHANNEL..=MAX_24GHZ_LINEAR_CHANNEL => {
            Some(BAND_24GHZ_BASE_MHZ + CHANNEL_SPACING_MHZ * (channel as u32))
        }
        CHANNEL_14 => Some(BAND_24GHZ_CH14_MHZ),
        MIN_5GHZ_CHANNEL..=MAX_5GHZ_CHANNEL => {
            Some(BAND_5GHZ_BASE_MHZ + CHANNEL_SPACING_MHZ * (channel as u32))
        }
        _ => None,
    }
}

/// IEEE 802.11 downlink frame paired with its originating AP channel frequency
/// in MHz.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApDownlinkFrame {
    pub frame: Bytes,
    pub freq_mhz: Option<u32>,
}

impl ApDownlinkFrame {
    pub const fn new(frame: Bytes, freq_mhz: Option<u32>) -> Self {
        Self { frame, freq_mhz }
    }

    pub const fn from_channel(frame: Bytes, channel: u8) -> Self {
        Self { frame, freq_mhz: channel_to_freq(channel) }
    }
}

/// IEEE 802.11 uplink frame paired with its originating `mac80211_hwsim`
/// transmitter address, when present.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApUplinkFrame {
    pub frame: Bytes,
    pub hwsim_addr: Option<MacAddr>,
}

impl ApUplinkFrame {
    pub const fn new(frame: Bytes, hwsim_addr: Option<MacAddr>) -> Self {
        Self { frame, hwsim_addr }
    }
}

pub const DEFAULT_WIFI_SSID: &str = "AndroidWifi";

/// Base MAC address for simulated Wi-Fi Access Points (`02:15:b2:00:00:00`).
pub const DEFAULT_AP_BSSID: MacAddr = MacAddr::new([0x02, 0x15, 0xb2, 0x00, 0x00, 0x00]);

pub const ZERO_BSSID: MacAddr = MacAddr::new([0; 6]);

/// Reserved ID for the built-in default AP created at daemon startup; dynamic AP IDs start at 1.
pub const DEFAULT_AP_ID: ApId = ApId(0);

/// Precomputed BSSID for the built-in default AP (ID 0).
pub const EXPECTED_DEFAULT_AP_BSSID: MacAddr = DEFAULT_AP_ID.bssid();

pub const DEFAULT_BEACON_INTERVAL_TUS: u16 = 200;
const DEFAULT_DTIM_PERIOD: u8 = 2;

/// 3D coordinates in meters for an Access Point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Position {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

/// Supported Wi-Fi 802.11 PHY modes.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum WifiMode {
    A,
    B,
    #[default]
    G,
    N,
    Ac,
    Ax,
}

impl fmt::Display for WifiMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::A => f.write_str("a"),
            Self::B => f.write_str("b"),
            Self::G => f.write_str("g"),
            Self::N => f.write_str("n"),
            Self::Ac => f.write_str("ac"),
            Self::Ax => f.write_str("ax"),
        }
    }
}

/// ID for an Access Point instance.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ApId(pub u32);

impl fmt::Display for ApId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u32> for ApId {
    fn from(id: u32) -> Self {
        Self(id)
    }
}

impl From<ApId> for u32 {
    fn from(id: ApId) -> Self {
        id.0
    }
}

impl ApId {
    /// Computes the unique BSSID for this AP based on its ID offset.
    pub const fn bssid(self) -> MacAddr {
        let offset_id = (self.0 as u16) + 1;
        let [b0, b1] = offset_id.to_be_bytes();
        let mut bytes = DEFAULT_AP_BSSID.bytes;
        let [.., b4, b5] = &mut bytes;
        *b4 = b0;
        *b5 = b1;
        MacAddr::new(bytes)
    }
}

/// Returns the expected BSSID for the built-in default AP (ID 0).
pub const fn expected_default_ap_bssid() -> MacAddr {
    EXPECTED_DEFAULT_AP_BSSID
}

/// Configuration for creating a new Access Point.
#[derive(Clone, Debug)]
pub struct ApConfig {
    pub ssid: String,
    pub bssid: MacAddr,
    pub channel: u8,
    pub hw_mode: WifiMode,
    pub wpa_passphrase: Option<String>,
    pub beacon_interval: u16,
    pub country_code: Option<String>,
    pub dtim_period: u8,
    pub hidden_ssid: bool,
    pub sae: bool,
    pub wmm_enabled: bool,
    pub enterprise_enabled: bool,
    pub mac_acl_mode: u8, // 0=Disable, 1=Deny, 2=Allow
    pub mac_acl_list: Vec<MacAddr>,
    pub ftm_responder_enabled: bool,
    pub position: Position,
}

impl ApConfig {
    pub const fn is_secure(&self) -> bool {
        self.wpa_passphrase.is_some()
    }
}

impl Default for ApConfig {
    fn default() -> Self {
        Self {
            ssid: DEFAULT_WIFI_SSID.to_string(),
            bssid: DEFAULT_AP_BSSID,
            channel: 6,
            hw_mode: WifiMode::G,
            wpa_passphrase: None,
            beacon_interval: DEFAULT_BEACON_INTERVAL_TUS,
            country_code: Some("US".to_string()),
            dtim_period: DEFAULT_DTIM_PERIOD,
            hidden_ssid: false,
            sae: false,
            wmm_enabled: true,
            enterprise_enabled: false,
            mac_acl_mode: 0,
            mac_acl_list: Vec::new(),
            ftm_responder_enabled: true,
            position: Position::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_channel_to_freq_converts_24ghz_5ghz_and_rejects_invalid() {
        let valid = [
            (1, 2412),
            (6, 2437),
            (11, 2462),
            (13, 2472),
            (14, 2484),
            (32, 5160),
            (36, 5180),
            (149, 5745),
            (177, 5885),
        ];
        for (ch, mhz) in valid {
            assert_eq!(channel_to_freq(ch), Some(mhz), "channel {ch}");
        }
        for ch in [0, 15, 31, 178, 255] {
            assert_eq!(channel_to_freq(ch), None, "channel {ch}");
        }
    }

    #[test]
    fn test_wifi_mode_display() {
        let cases = [
            (WifiMode::A, "a"),
            (WifiMode::B, "b"),
            (WifiMode::G, "g"),
            (WifiMode::N, "n"),
            (WifiMode::Ac, "ac"),
            (WifiMode::Ax, "ax"),
        ];
        for (mode, expected) in cases {
            assert_eq!(mode.to_string(), expected);
        }
    }
}
