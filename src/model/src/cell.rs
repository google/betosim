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

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::chip::ChipId;

pub const MODEM_STATE_DOWN: &str = "down";
pub const MODEM_STATE_RINGING: &str = "ringing";
pub const MODEM_STATE_IDLE: &str = "idle";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellNetworkConfig {
    pub ip_address: IpAddr,
    pub prefixlen: u8,
    pub gateway: IpAddr,
    pub dns: IpAddr,
}

/// Parameters for creating a Cellular chip.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct CellCreate {
    pub sim_type: Option<i32>,
    pub sim_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone_override: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_configs: Vec<CellNetworkConfig>,
}

/// Quirks for compatibility with different guest-side implementations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quirks {
    /// Flag for compatibility with Goldfish RIL in SDK 37 and earlier.
    pub goldfish_ril_37_or_earlier: bool,
    /// Flag indicating whether `AT+CGDCONT?` should populate field 4
    /// (`<PDP_addr>`) with the allocated `<ip>/<prefixlen>`.
    ///
    /// Required by `libgoldfish-rild` on Android Emulator API 31-35, which
    /// configures `eth0`'s IP address from `AT+CGDCONT?` field 4 (only reading
    /// DNS and gateway from `AT+CGCONTRDP`) and leaves `eth0` down when field 4
    /// is empty.
    #[serde(default)]
    pub cgdcont_include_ip: bool,
    /// Flag indicating whether `AT+COPS?` should emit unquoted operator fields
    /// (`+COPS: <mode>,<format>,<oper>` instead of `"<oper>"`).
    ///
    /// Required by shipped Android 16 and early Android 17 (API 36-37)
    /// `android.hardware.radio-service.ranchu`, whose `AtResponse::COPS::parse`
    /// predates quote stripping and preserves literal quotes in
    /// `gsm.operator.alpha` and `gsm.operator.numeric`, causing
    /// `CellIdentityLte` to drop MCC and MNC to `null`. Newer API 37+ builds
    /// with `stripQuotes` also accept unquoted operator strings cleanly.
    #[serde(default)]
    pub cops_unquoted_operator: bool,
    /// Flag indicating if the guest device is Cuttlefish.
    pub is_cuttlefish: bool,
    /// Flag indicating whether CTZV (NITZ time zone reporting) should be
    /// enabled by default.
    pub auto_ctzv: bool,
    /// Flag indicating whether %CTZV appends the Android emulator
    /// `:Area!Location` timezone name extension.
    #[serde(default)]
    pub ctzv_tz_name: bool,
    /// Flag indicating whether IPv6 PDP contexts should fall back to IPv4
    /// when only IPv4 network configurations are available.
    pub allow_ipv4_for_ipv6: bool,
    /// Flag indicating whether to dynamically allocate a SLIRP IP lease
    /// when network configuration is not pre-provisioned by the host.
    #[serde(default)]
    pub dynamic_slirp_lease: bool,
}

impl Quirks {
    /// Constructs Quirks from device kind and sdk_version strings.
    fn from_kind_and_sdk_version(kind: &str, sdk_version: &str) -> Self {
        let is_cuttlefish = kind.eq_ignore_ascii_case("CUTTLEFISH");
        let is_emulator = kind.eq_ignore_ascii_case("EMULATOR");
        let sdk_major =
            sdk_version.split('.').next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
        Self {
            goldfish_ril_37_or_earlier: is_emulator && sdk_major < 38,
            cgdcont_include_ip: is_emulator && (31..=35).contains(&sdk_major),
            cops_unquoted_operator: is_emulator && (36..=37).contains(&sdk_major),
            is_cuttlefish,
            auto_ctzv: is_cuttlefish || is_emulator,
            ctzv_tz_name: is_cuttlefish || is_emulator,
            allow_ipv4_for_ipv6: is_cuttlefish || is_emulator,
            dynamic_slirp_lease: is_emulator,
        }
    }

    /// Constructs Quirks from optional DeviceInfo.
    pub fn from_device_info(device_info: Option<&crate::device::DeviceInfo>) -> Self {
        device_info
            .map(|d| Self::from_kind_and_sdk_version(&d.kind, &d.sdk_version))
            .unwrap_or_default()
    }
}

/// Cellular technology specific chip information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cell {
    #[serde(default)]
    pub radio: crate::chip::Radio,
    /// A string representing the current state of the cellular modem.
    pub state: String,
    /// SIM card type (0 = No SIM, 1 = Normal SIM, etc.).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sim_type: Option<i32>,
    /// XML SIM ICC profile content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sim_profile: Option<String>,
    /// Phone number (MSISDN) override for cellular chip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    /// Per-device IANA timezone override for the cellular modem (e.g. "America/Los_Angeles").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone_override: Option<String>,
    /// Quirks for compatibility with different guest-side implementations.
    #[serde(default)]
    pub quirks: Quirks,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_configs: Vec<CellNetworkConfig>,
    #[serde(default)]
    pub sms_count: u32,
    #[serde(default)]
    pub rssi: u32,
    #[serde(default)]
    pub ber: u32,
    #[serde(default)]
    pub voice_registration: RegistrationStatus,
    #[serde(default)]
    pub data_registration: RegistrationStatus,
    #[serde(default)]
    pub active_calls: Vec<Call>,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            radio: crate::chip::Radio::default(),
            state: "idle".to_string(),
            sim_type: None,
            sim_profile: None,
            phone_number: None,
            timezone_override: None,
            quirks: Quirks::default(),
            network_configs: Vec::new(),
            sms_count: 0,
            rssi: 0,
            ber: 0,
            voice_registration: RegistrationStatus::default(),
            data_registration: RegistrationStatus::default(),
            active_calls: Vec::new(),
        }
    }
}

impl Cell {
    /// Clears creation-only provisioning fields that are not part of live modem state.
    pub fn clear_provisioning(&mut self) {
        self.sim_type = None;
        self.sim_profile = None;
        self.phone_number = None;
        self.timezone_override = None;
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize)]
pub struct Call {
    pub number: String,
    pub state: CallState,
    pub direction: CallDirection,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize, Default)]
pub enum CallState {
    #[default]
    Unknown = 0,
    Active = 1,
    Holding = 2,
    Dialing = 3,
    Alerting = 4,
    Incoming = 5,
    Waiting = 6,
}

/// Standard 3GPP terms for Outgoing (Mobile Originated) and Incoming (Mobile
/// Terminated) calls
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize, Default)]
pub enum CallDirection {
    #[default]
    Unknown = 0,
    MobileOriginated = 1,
    MobileTerminated = 2,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize, Default)]
pub enum RegistrationStatus {
    #[default]
    NotRegistered = 0,
    RegisteredHome = 1,
    Searching = 2,
    Denied = 3,
    Unknown = 4,
    Roaming = 5,
    RegisteredSmsOnlyHome = 6,
    RegisteredSmsOnlyRoaming = 7,
    Emergency = 8,
}

impl RegistrationStatus {
    /// Returns true if registered for normal voice/data service (Home or
    /// Roaming).
    pub fn is_registered(self) -> bool {
        matches!(self, Self::RegisteredHome | Self::Roaming)
    }

    /// Returns true if attached for emergency bearer services only.
    pub fn is_emergency_only(self) -> bool {
        matches!(self, Self::Emergency)
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub enum RadioTechnology {
    Unknown = 0,
    Gsm = 1,
    Lte = 2,
    Nr = 3,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ModemAction {
    ProcessAtCommand { id: ChipId, command: Vec<u8> },
    SetSignalStrength { id: ChipId, rssi: u8, ber: u8 },
    SetVoiceRegistration { id: ChipId, status: RegistrationStatus },
    SetDataRegistration { id: ChipId, status: RegistrationStatus },
    IncomingCall { target_id: ChipId, number: String },
    RemoteAnswer { id: ChipId },
    RemoteHold { id: ChipId, on_hold: bool },
    RemoteHangup { id: ChipId },
    IncomingSms { id: ChipId, sender: String, text: String },
    IncomingPdu { id: ChipId, pdu: String },
    InjectCellBroadcast { id: ChipId, serial_number: u16, message_id: u16, dcs: u8, text: String },
    UpdatePhysicalChannelConfigs { id: ChipId },
    UpdateNetworkTime { id: ChipId },
    SetNetworkTimezone { id: ChipId, timezone: String },
    SetSimStatus { id: ChipId, present: bool },
    SetNetworkTechnology { id: ChipId, tech: RadioTechnology },
    SetOperator { id: ChipId, operator: String },
    SetPhoneNumber { id: ChipId, number: String },
}

/// Cellular specific chip updates.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CellUpdate {
    #[serde(default)]
    pub radio: crate::chip::RadioUpdate,
    pub state: Option<String>,
    /// Cellular network configurations for future data calls.
    ///
    /// Note: do not signal changes via `+CGEV` (b/562098771).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_configs: Option<Vec<CellNetworkConfig>>,
}

impl CellUpdate {
    pub fn apply(&self, cell: &mut Cell) {
        self.radio.apply(&mut cell.radio);
        if let Some(state) = &self.state {
            cell.state.clone_from(state);
        }
        if let Some(cfgs) = &self.network_configs {
            cell.network_configs.clone_from(cfgs);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chip::{Radio, RadioUpdate};

    #[test]
    fn test_cell_serde_json_roundtrip() {
        let cell = Cell {
            radio: Radio { state: Some(true), range: 0.0, tx_count: 10, rx_count: 20 },
            state: MODEM_STATE_IDLE.to_string(),
            rssi: 15,
            ber: 1,
            sms_count: 2,
            voice_registration: RegistrationStatus::RegisteredHome,
            data_registration: RegistrationStatus::Roaming,
            active_calls: vec![Call {
                number: "12345".to_string(),
                state: CallState::Active,
                direction: CallDirection::MobileOriginated,
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&cell).unwrap();
        let decoded: Cell = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, cell);
    }

    #[test]
    fn test_cell_update_serde_json_roundtrip() {
        let update = CellUpdate {
            radio: RadioUpdate { state: Some(false) },
            state: Some(MODEM_STATE_DOWN.to_string()),
            network_configs: None,
        };
        let json = serde_json::to_string(&update).unwrap();
        let decoded: CellUpdate = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, update);
    }

    #[test]
    fn test_quirks_from_device_info() {
        let default_quirks = Quirks::from_device_info(None);
        assert_eq!(default_quirks, Quirks::default());
        assert!(!default_quirks.ctzv_tz_name);

        let cuttlefish_info = crate::device::DeviceInfo {
            kind: "cuttlefish".to_string(),
            sdk_version: "35".to_string(),
            ..Default::default()
        };
        let cuttlefish_quirks = Quirks::from_device_info(Some(&cuttlefish_info));
        assert!(cuttlefish_quirks.is_cuttlefish);
        assert!(cuttlefish_quirks.auto_ctzv);
        assert!(cuttlefish_quirks.ctzv_tz_name);
        assert!(cuttlefish_quirks.allow_ipv4_for_ipv6);
        assert!(!cuttlefish_quirks.goldfish_ril_37_or_earlier);
        assert!(!cuttlefish_quirks.cgdcont_include_ip);
        assert!(!cuttlefish_quirks.cops_unquoted_operator);
        assert!(!cuttlefish_quirks.dynamic_slirp_lease);

        // Regression coverage for < 38 emulator SDK versions; the behavioral
        // change is guarded by the 38.1 case below.
        let emu_37_info = crate::device::DeviceInfo {
            kind: "EMULATOR".to_string(),
            sdk_version: "37.2".to_string(),
            ..Default::default()
        };
        let emu_37_quirks = Quirks::from_device_info(Some(&emu_37_info));
        assert!(emu_37_quirks.goldfish_ril_37_or_earlier);
        assert!(!emu_37_quirks.cgdcont_include_ip);
        assert!(emu_37_quirks.cops_unquoted_operator);
        assert!(emu_37_quirks.auto_ctzv);
        assert!(emu_37_quirks.ctzv_tz_name);
        assert!(emu_37_quirks.allow_ipv4_for_ipv6);
        assert!(emu_37_quirks.dynamic_slirp_lease);

        let emu_30_info = crate::device::DeviceInfo {
            kind: "EMULATOR".to_string(),
            sdk_version: "30".to_string(),
            ..Default::default()
        };
        let emu_30_quirks = Quirks::from_device_info(Some(&emu_30_info));
        assert!(!emu_30_quirks.cgdcont_include_ip);
        assert!(!emu_30_quirks.cops_unquoted_operator);

        for sdk in ["31", "35"] {
            let info = crate::device::DeviceInfo {
                kind: "EMULATOR".to_string(),
                sdk_version: sdk.to_string(),
                ..Default::default()
            };
            let quirks = Quirks::from_device_info(Some(&info));
            assert!(quirks.cgdcont_include_ip, "sdk={sdk}");
            assert!(!quirks.cops_unquoted_operator, "sdk={sdk}");
            assert!(quirks.goldfish_ril_37_or_earlier, "sdk={sdk}");
        }

        for sdk in ["36", "36.1"] {
            let info = crate::device::DeviceInfo {
                kind: "EMULATOR".to_string(),
                sdk_version: sdk.to_string(),
                ..Default::default()
            };
            let quirks = Quirks::from_device_info(Some(&info));
            assert!(!quirks.cgdcont_include_ip, "sdk={sdk}");
            assert!(quirks.cops_unquoted_operator, "sdk={sdk}");
            assert!(quirks.goldfish_ril_37_or_earlier, "sdk={sdk}");
        }

        let emu_38_info = crate::device::DeviceInfo {
            kind: "emulator".to_string(),
            sdk_version: "38.1".to_string(),
            ..Default::default()
        };
        let emu_38_quirks = Quirks::from_device_info(Some(&emu_38_info));
        assert!(!emu_38_quirks.goldfish_ril_37_or_earlier);
        assert!(!emu_38_quirks.cgdcont_include_ip);
        assert!(!emu_38_quirks.cops_unquoted_operator);
        assert!(emu_38_quirks.auto_ctzv);
        assert!(emu_38_quirks.ctzv_tz_name);
        assert!(emu_38_quirks.allow_ipv4_for_ipv6);
        assert!(emu_38_quirks.dynamic_slirp_lease);
    }
}
