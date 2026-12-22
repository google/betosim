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

//! Sans-I/O IEEE 802.11 Access Point state machine, WPA2/WPA3-SAE/EAP
//! authenticators, and shared CCMP key store.

#[deny(unsafe_code)]
mod eap_auth;
#[deny(unsafe_code)]
mod engine;
#[deny(unsafe_code)]
pub mod err;
#[deny(unsafe_code)]
mod error;
#[doc(hidden)]
pub mod ffi;
#[deny(unsafe_code)]
mod ftm;
#[deny(unsafe_code)]
mod rsn;
#[deny(unsafe_code)]
mod sae;
#[deny(unsafe_code)]
mod shared;
#[deny(unsafe_code)]
mod types;
#[deny(unsafe_code)]
mod wpa_auth;

pub use crate::{
    engine::{ApEngine, ApPatch, ApState, TxFrame, TxFrameKind},
    error::ApError,
    sae::SaeStateMachine,
    shared::{
        ApStationInfo, DownlinkPortAction, HostedRxPolicy, MAX_BUFFERED_FRAMES_PER_STATION,
        PortAuthorizedEvent, SharedKeyStore,
    },
    types::{
        ApConfig, ApDownlinkFrame, ApId, ApUplinkFrame, DEFAULT_AP_BSSID, DEFAULT_WIFI_SSID,
        EXPECTED_DEFAULT_AP_BSSID, Position, WifiMode, ZERO_BSSID, channel_to_freq,
        expected_default_ap_bssid,
    },
};
