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

//! Typed error codes for the `wifi-actor` crate (`60_001..=69_999`).
//!
//! `wifi-actor` shares the `WIFI` subsystem block (`60_000` fallback in
//! `common::util::netsim_logger::err_bases::WIFI`) with `wifi`: legacy codes
//! (`+001..=+012`) are partitioned by variant without renumbering, and new
//! codes use `code % 1000` sub-band `+000..=+499` (`+500..=+999` is reserved
//! for `wifi`).
//!
//! Pass these as `code = crate::err::Code::Variant as u32` to `error!` /
//! `warn!` so `ErrorStatsLayer` counts them in `NetsimStats.error_stats`.
//! Codes are stable telemetry IDs: never renumber or reuse an existing code.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Code {
    // +0001..+1999: Config, Input & Frame
    SlirpPktTooShort = 60002,
    TapPktTooShort = 60003,

    // +2000..+3999: OS, System I/O, TAP & mDNS
    TapNotSupportedFallback = 62001,
    TapReadFailed = 62002,
    TapDevTunOpenFailed = 62003,
    TapAttachFailed = 62004,
    TapAttachNotSupportedNonLinux = 62005,
    MdnsTxSendFailed = 62006,
    MdnsIpv6NotSupported = 62007,
    MdnsSocketRecvFailed = 62008,
    LifecycleMdnsForwarderFailed = 62009,

    // +4000..+5999: Client, Transport & Stream
    SlirpRegisterFailed = 64003,
    LifecycleApClientRegisterFailed = 64004,
    LifecycleStreamClosedDeleteFailed = 64005,
    LifecycleTaskClosedDeleteFailed = 64006,

    // +6000..+7999: Internal & State
    StatsChipError = 66002,
    #[deprecated(note = "Demoted to debug log (b/582875796); produces no ErrorStats")]
    #[allow(dead_code)]
    SlirpUnicastUnknownStation = 66011,
    #[deprecated(note = "Demoted to debug log (b/582875796); produces no ErrorStats")]
    #[allow(dead_code)]
    TapUnicastUnknownStation = 66012,
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[allow(deprecated)]
    const ALL_CODES: &[Code] = &[
        Code::SlirpPktTooShort,
        Code::TapPktTooShort,
        Code::TapNotSupportedFallback,
        Code::TapReadFailed,
        Code::TapDevTunOpenFailed,
        Code::TapAttachFailed,
        Code::TapAttachNotSupportedNonLinux,
        Code::MdnsTxSendFailed,
        Code::MdnsIpv6NotSupported,
        Code::MdnsSocketRecvFailed,
        Code::LifecycleMdnsForwarderFailed,
        Code::SlirpRegisterFailed,
        Code::LifecycleApClientRegisterFailed,
        Code::LifecycleStreamClosedDeleteFailed,
        Code::LifecycleTaskClosedDeleteFailed,
        Code::StatsChipError,
        Code::SlirpUnicastUnknownStation,
        Code::TapUnicastUnknownStation,
    ];

    #[test]
    #[allow(deprecated)]
    fn test_codes_disjoint_from_core_and_in_band() {
        let core_codes: HashSet<u32> =
            crate::core_err::ALL_CODES.iter().map(|&c| c as u32).collect();
        for &code in ALL_CODES {
            match code {
                Code::SlirpPktTooShort
                | Code::TapPktTooShort
                | Code::TapNotSupportedFallback
                | Code::TapReadFailed
                | Code::TapDevTunOpenFailed
                | Code::TapAttachFailed
                | Code::TapAttachNotSupportedNonLinux
                | Code::MdnsTxSendFailed
                | Code::MdnsIpv6NotSupported
                | Code::MdnsSocketRecvFailed
                | Code::LifecycleMdnsForwarderFailed
                | Code::SlirpRegisterFailed
                | Code::LifecycleApClientRegisterFailed
                | Code::LifecycleStreamClosedDeleteFailed
                | Code::LifecycleTaskClosedDeleteFailed
                | Code::StatsChipError
                | Code::SlirpUnicastUnknownStation
                | Code::TapUnicastUnknownStation => {}
            }
            let val = code as u32;
            assert!((60_001..=69_999).contains(&val), "{code:?} ({val}) out of WIFI band");
            assert!(
                (val % 1000) < 500,
                "{code:?} ({val}) out of wifi-actor sub-band (+000..=+499)"
            );
            assert!(!core_codes.contains(&val), "{code:?} ({val}) collides with core_err::Code");
        }
    }
}
