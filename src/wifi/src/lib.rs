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

//! Sans-I/O Wi-Fi medium, FTM/PMSR ranging, and radio telemetry state machine.

#![deny(unsafe_code)]

pub mod err;
mod error;
mod ftm;
mod key_store;
pub mod medium;
pub mod pmsr;
mod stats;
mod types;

pub use error::{WifiError, WifiResult};
pub use ftm::{handle_ftm_request, is_ftm_action_frame, parse_ftm_request};
pub use key_store::{ApStationInfo, HostedRxPolicy, KeyStore};
pub use medium::{Medium, Station, create_hwsim_msg_from_frame};
pub use stats::{WifiApi, WifiApiArray, WifiCounts, WifiStats};
pub use types::{DebugArgs, Position};
