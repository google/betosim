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

//! Typed error codes for the `ap-actor` crate (`70_001..=79_999`).
//!
//! `ap-actor` shares the `AP` subsystem block (`70_000` fallback in
//! `common::util::netsim_logger::err_bases::AP`) with `ap`: legacy codes are
//! partitioned by variant without renumbering, and new codes use
//! `code % 1000` sub-band `+000..=+499` (`+500..=+999` is reserved for `ap`).
//!
//! Pass these as `code = crate::err::Code::Variant as u32` to `error!` /
//! `warn!` so `ErrorStatsLayer` counts them in `NetsimStats.error_stats`.
//! Codes are stable telemetry IDs: never renumber or reuse an existing code.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Code {
    // +4000..+5999: Client & Transport
    DelayedFrameSinkClosed = 74001,
    BeaconSinkClosed = 74002,
    StreamUnknownId = 74003,
    UnicastResponseSinkClosed = 74004,
    DeauthSendFailed = 74005,
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    const ALL_CODES: &[Code] = &[
        Code::DelayedFrameSinkClosed,
        Code::BeaconSinkClosed,
        Code::StreamUnknownId,
        Code::UnicastResponseSinkClosed,
        Code::DeauthSendFailed,
    ];

    #[test]
    fn test_codes_disjoint_from_core_and_in_band() {
        let core_codes: HashSet<u32> =
            crate::core_err::ALL_CODES.iter().map(|&c| c as u32).collect();
        for &code in ALL_CODES {
            match code {
                Code::DelayedFrameSinkClosed
                | Code::BeaconSinkClosed
                | Code::StreamUnknownId
                | Code::UnicastResponseSinkClosed
                | Code::DeauthSendFailed => {}
            }
            let val = code as u32;
            assert!((70_001..=79_999).contains(&val), "{code:?} ({val}) out of AP band");
            assert!((val % 1000) < 500, "{code:?} ({val}) out of ap-actor sub-band (+000..=+499)");
            assert!(!core_codes.contains(&val), "{code:?} ({val}) collides with core_err::Code");
        }
    }
}
