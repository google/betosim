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

//! Typed error codes for the `wifi` crate (`60_001..=69_999`).
//!
//! `wifi` shares the `WIFI` subsystem block (`60_000` fallback in
//! `common::util::netsim_logger::err_bases::WIFI`) with `wifi-actor`: legacy
//! codes (`+001..=+012`) are partitioned by variant without renumbering, and
//! new codes use `code % 1000` sub-band `+500..=+999` (`+000..=+499` is
//! reserved for `wifi-actor`).
//!
//! Pass these as `code = crate::err::Code::Variant as u32` to `error!` /
//! `warn!` so `ErrorStatsLayer` counts them in `NetsimStats.error_stats`.
//! Codes are stable telemetry IDs: never renumber or reuse an existing code.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Code {
    // +0001..+1999: Config, Input & Frame
    StatsFrameError = 60001,

    // +4000..+5999: Client, Transport & Stream
    StatsNetworkError = 64001,
    StatsClientError = 64002,
    StatsHostapdError = 64007,

    // +6000..+7999: Internal, State, Medium & FTM
    StatsTransmissionError = 66001,
    StatsOtherError = 66003,
    StatsInternalError = 66004,
    MediumClientMissing = 66005,
    MediumP2pTxClientMissing = 66006,
    MediumP2pRxClientMissing = 66007,
    #[deprecated(note = "Demoted to debug log (b/582875796); produces no ErrorStats")]
    #[allow(dead_code)]
    MediumUnicastUnknownStation = 66008,
    TxEncryptedFrameDecodeFailed = 66009,
    FtmInvalidDistance = 66010,
}

#[cfg(any(test, feature = "testing"))]
#[allow(deprecated)]
pub const ALL_CODES: &[Code] = &[
    Code::StatsFrameError,
    Code::StatsNetworkError,
    Code::StatsClientError,
    Code::StatsHostapdError,
    Code::StatsTransmissionError,
    Code::StatsOtherError,
    Code::StatsInternalError,
    Code::MediumClientMissing,
    Code::MediumP2pTxClientMissing,
    Code::MediumP2pRxClientMissing,
    Code::MediumUnicastUnknownStation,
    Code::TxEncryptedFrameDecodeFailed,
    Code::FtmInvalidDistance,
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[allow(deprecated)]
    fn is_legacy_code(code: Code) -> bool {
        match code {
            Code::StatsFrameError
            | Code::StatsNetworkError
            | Code::StatsClientError
            | Code::StatsHostapdError
            | Code::StatsTransmissionError
            | Code::StatsOtherError
            | Code::StatsInternalError
            | Code::MediumClientMissing
            | Code::MediumP2pTxClientMissing
            | Code::MediumP2pRxClientMissing
            | Code::MediumUnicastUnknownStation
            | Code::TxEncryptedFrameDecodeFailed
            | Code::FtmInvalidDistance => true,
        }
    }

    #[test]
    #[allow(deprecated)]
    fn test_codes_in_wifi_band_and_unique() {
        let mut seen = HashSet::with_capacity(ALL_CODES.len());
        for &code in ALL_CODES {
            let val = code as u32;
            assert!((60_001..=69_999).contains(&val), "{code:?} ({val}) out of WIFI band");
            assert!(seen.insert(val), "duplicate error code {val} on {code:?}");
            if !is_legacy_code(code) {
                assert!(
                    (500..=999).contains(&(val % 1000)),
                    "{code:?} ({val}) must lie in new wifi sub-band (+500..=+999)"
                );
            }
        }
    }
}
