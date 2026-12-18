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

use netsim_model::{Ap, ApCreate};
use netsim_packets::MacAddr;

use crate::{
    ap_actor::ApState,
    types::{ApConfig, DEFAULT_AP_BSSID, Position, WifiMode, ZERO_BSSID},
};

pub fn to_ap_position(pos: netsim_model::Position) -> Position {
    Position { x: pos.x, y: pos.y, z: pos.z }
}

fn to_ap_wifi_mode(mode: netsim_model::WifiMode) -> WifiMode {
    match mode {
        netsim_model::WifiMode::A => WifiMode::A,
        netsim_model::WifiMode::B => WifiMode::B,
        netsim_model::WifiMode::G => WifiMode::G,
        netsim_model::WifiMode::N => WifiMode::N,
        netsim_model::WifiMode::Ac => WifiMode::Ac,
        netsim_model::WifiMode::Ax => WifiMode::Ax,
    }
}

fn to_model_wifi_mode(mode: WifiMode) -> netsim_model::WifiMode {
    match mode {
        WifiMode::A => netsim_model::WifiMode::A,
        WifiMode::B => netsim_model::WifiMode::B,
        WifiMode::G => netsim_model::WifiMode::G,
        WifiMode::N => netsim_model::WifiMode::N,
        WifiMode::Ac => netsim_model::WifiMode::Ac,
        WifiMode::Ax => netsim_model::WifiMode::Ax,
    }
}

fn ap_config_to_create(val: ApConfig) -> ApCreate {
    let bssid = if val.bssid == DEFAULT_AP_BSSID || val.bssid == ZERO_BSSID {
        String::new()
    } else {
        val.bssid.to_string()
    };
    ApCreate {
        ssid: val.ssid,
        bssid,
        channel: val.channel,
        hw_mode: to_model_wifi_mode(val.hw_mode),
        wpa_passphrase: val.wpa_passphrase,
        beacon_interval: val.beacon_interval,
        country_code: val.country_code,
        dtim_period: val.dtim_period,
        hidden_ssid: val.hidden_ssid,
        sae: val.sae,
        wmm_enabled: val.wmm_enabled,
        enterprise_enabled: val.enterprise_enabled,
        mac_acl_mode: val.mac_acl_mode,
        mac_acl_list: val.mac_acl_list.into_iter().map(|s| s.to_string()).collect(),
        ftm_responder_enabled: val.ftm_responder_enabled,
    }
}

pub fn ap_config_from_create(val: ApCreate) -> Result<ApConfig, String> {
    let defaults = ApConfig::default();
    let bssid = if val.bssid.is_empty() {
        defaults.bssid
    } else {
        let parsed: MacAddr = val.bssid.parse().map_err(|e| format!("invalid BSSID: {e}"))?;
        if parsed == ZERO_BSSID {
            return Err("invalid BSSID: all zeros not permitted".to_string());
        }
        parsed
    };
    Ok(ApConfig {
        ssid: if val.ssid.is_empty() { defaults.ssid } else { val.ssid },
        bssid,
        channel: if val.channel == 0 { defaults.channel } else { val.channel },
        hw_mode: to_ap_wifi_mode(val.hw_mode),
        wpa_passphrase: val.wpa_passphrase,
        beacon_interval: if val.beacon_interval == 0 {
            defaults.beacon_interval
        } else {
            val.beacon_interval
        },
        country_code: val.country_code,
        dtim_period: if val.dtim_period == 0 { defaults.dtim_period } else { val.dtim_period },
        hidden_ssid: val.hidden_ssid,
        sae: val.sae,
        wmm_enabled: val.wmm_enabled,
        enterprise_enabled: val.enterprise_enabled,
        mac_acl_mode: val.mac_acl_mode,
        mac_acl_list: val
            .mac_acl_list
            .into_iter()
            .map(|s| s.parse().map_err(|e| format!("Invalid MAC in ACL: {e}")))
            .collect::<Result<Vec<_>, _>>()?,
        ftm_responder_enabled: val.ftm_responder_enabled,
        position: Position::default(),
    })
}

pub fn ap_state_to_model(state: ApState) -> Ap {
    Ap {
        id: state.id.0,
        config: ap_config_to_create(state.config),
        associations: {
            // `ApState::associations` is a `HashSet<MacAddr>`, so format each
            // `MacAddr` and sort to keep the JSON array order stable across calls.
            let mut associations: Vec<String> =
                state.associations.into_iter().map(|m| m.to_string()).collect();
            associations.sort();
            associations
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::types::{ApId, DEFAULT_WIFI_SSID};

    #[test]
    fn test_default_ssid_matches_model() {
        assert_eq!(DEFAULT_WIFI_SSID, netsim_model::DEFAULT_WIFI_SSID);
    }

    #[test]
    fn test_ap_state_to_model() {
        let config = ApConfig {
            bssid: MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]),
            ..Default::default()
        };
        let mut state = ApState::new(ApId(42), config, Duration::ZERO, 0);
        state.associations.insert(MacAddr::new([0x00, 0x11, 0x22, 0x33, 0x44, 0xbb]));
        state.associations.insert(MacAddr::new([0x00, 0x11, 0x22, 0x33, 0x44, 0xaa]));

        let ap = ap_state_to_model(state);
        assert_eq!(ap.id, 42);
        assert_eq!(ap.config.bssid, "02:11:22:33:44:55");
        assert_eq!(
            ap.associations,
            vec!["00:11:22:33:44:AA".to_string(), "00:11:22:33:44:BB".to_string()]
        );
    }

    #[test]
    fn test_zero_bssid_validation() {
        let create = ApCreate { bssid: "00:00:00:00:00:00".to_string(), ..Default::default() };
        let err = ap_config_from_create(create).unwrap_err();
        assert!(err.contains("invalid BSSID: all zeros not permitted"));

        let config = ApConfig { bssid: ZERO_BSSID, ..Default::default() };
        let create = ap_config_to_create(config);
        assert_eq!(create.bssid, "");
    }

    #[test]
    fn test_wifi_mode_roundtrip_and_display_parity() {
        let all_modes = [
            netsim_model::WifiMode::A,
            netsim_model::WifiMode::B,
            netsim_model::WifiMode::G,
            netsim_model::WifiMode::N,
            netsim_model::WifiMode::Ac,
            netsim_model::WifiMode::Ax,
        ];
        for mode in all_modes {
            let ap_mode = to_ap_wifi_mode(mode);
            assert_eq!(to_model_wifi_mode(ap_mode), mode);
            assert_eq!(ap_mode.to_string(), mode.to_string());
        }
    }

    #[test]
    fn test_to_ap_position() {
        let pos = to_ap_position(netsim_model::Position { x: 1.5, y: -2.25, z: 3.75 });
        assert_eq!(pos, Position { x: 1.5, y: -2.25, z: 3.75 });
    }

    #[test]
    fn test_ap_config_from_create_empty_and_zero_fields_use_defaults() {
        let fallback = ap_config_from_create(ApCreate {
            ssid: String::new(),
            bssid: String::new(),
            channel: 0,
            beacon_interval: 0,
            dtim_period: 0,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(fallback.ssid, "AndroidWifi");
        assert_eq!(fallback.bssid, DEFAULT_AP_BSSID);
        assert_eq!(fallback.channel, 6);
        assert_eq!(fallback.beacon_interval, 200);
        assert_eq!(fallback.dtim_period, 2);
    }

    #[test]
    fn test_ap_config_from_create_maps_custom_fields_and_acl() {
        let custom = ap_config_from_create(ApCreate {
            ssid: "LabAP".to_string(),
            bssid: "02:11:22:33:44:55".to_string(),
            channel: 36,
            hw_mode: netsim_model::WifiMode::Ax,
            beacon_interval: 100,
            dtim_period: 3,
            mac_acl_list: vec!["02:00:00:00:00:11".to_string()],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(custom.ssid, "LabAP");
        assert_eq!(custom.bssid, MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]));
        assert_eq!(custom.channel, 36);
        assert_eq!(custom.hw_mode, WifiMode::Ax);
        assert_eq!(custom.beacon_interval, 100);
        assert_eq!(custom.dtim_period, 3);
        assert_eq!(custom.mac_acl_list, vec![MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11])]);
    }

    #[test]
    fn test_ap_config_from_create_rejects_invalid_macs() {
        let cases = [
            (ApCreate { bssid: "not-a-mac".to_string(), ..Default::default() }, "invalid BSSID:"),
            (
                ApCreate { mac_acl_list: vec!["bad-mac".to_string()], ..Default::default() },
                "Invalid MAC in ACL:",
            ),
        ];
        for (create, expected_err) in cases {
            let err = ap_config_from_create(create).unwrap_err();
            assert!(err.contains(expected_err), "expected '{expected_err}' in '{err}'");
        }
    }
}
