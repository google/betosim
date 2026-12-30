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

//! Typed error codes for the core `ap` state machine (`70_001..=79_999`).
//!
//! `ap` shares the `AP` subsystem block (`70_000` fallback in
//! `common::util::netsim_logger::err_bases::AP`) with `ap-actor`: legacy codes
//! are partitioned by variant without renumbering, and new codes use
//! `code % 1000` sub-band `+500..=+999` (`+000..=+499` is reserved for
//! `ap-actor`).
//!
//! Pass these as `code = crate::err::Code::Variant as u32` to `error!` /
//! `warn!` so `ErrorStatsLayer` counts them in `NetsimStats.error_stats`.
//! Codes are stable telemetry IDs: never renumber or reuse an existing code.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Code {
    // +0001..+1999: Config & Input
    FrameDecodeFailed = 70001,
    AuthFrameTooShort = 70002,
    AuthFixedFieldsInvalid = 70003,
    AuthSaeNotEnabled = 70004,
    AuthSaePayloadMissing = 70005,
    EapolStartEnterpriseDisabled = 70006,
    StreamFrameParseFailed = 70007,
    SaeCommitTooShort = 70008,
    SaeUnsupportedGroup = 70009,
    SaePeerElementLenInvalid = 70010,
    SaeConfirmTooShort = 70011,
    ForceDisconnectInvalidMac = 70012,
    ForceDisconnectUnknownMac = 70013,
    DeleteApNotFound = 70014,
    DisconnectUnknownMac = 70015,

    // +6000..+7999: Internal & State
    EapStartFailed = 76001,
    EapHandleFailed = 76002,
    WpaHandleEapolFailed = 76003,
    SaeOwnElementLenInvalid = 76004,
    SaeKPointLenInvalid = 76005,
    SaeKdfOutputLenInvalid = 76006,
    SaeKckMissing = 76007,
    // Counted to surface guest passphrase mismatches and PTK/EAPOL bugs.
    WpaM2MicInvalid = 76008,
    WpaM4MicInvalid = 76009,

    // +8000..+9999: External Backend / FFI
    SaePweDeriveFailed = 78001,
    SaeCommitGenerateFailed = 78002,
    SaePeerScalarMulFailed = 78003,
    SaePointAddFailed = 78004,
    SaeKComputeFailed = 78005,
    CcmpDecryptFailed = 78006,
    RandBytesFailed = 78501,
    SaeScalarSumFailed = 78502,
    SaeScalarSampleExhausted = 78503,
}

#[cfg(any(test, feature = "testing"))]
pub const ALL_CODES: &[Code] = &[
    Code::FrameDecodeFailed,
    Code::AuthFrameTooShort,
    Code::AuthFixedFieldsInvalid,
    Code::AuthSaeNotEnabled,
    Code::AuthSaePayloadMissing,
    Code::EapolStartEnterpriseDisabled,
    Code::StreamFrameParseFailed,
    Code::SaeCommitTooShort,
    Code::SaeUnsupportedGroup,
    Code::SaePeerElementLenInvalid,
    Code::SaeConfirmTooShort,
    Code::ForceDisconnectInvalidMac,
    Code::ForceDisconnectUnknownMac,
    Code::DeleteApNotFound,
    Code::DisconnectUnknownMac,
    Code::EapStartFailed,
    Code::EapHandleFailed,
    Code::WpaHandleEapolFailed,
    Code::SaeOwnElementLenInvalid,
    Code::SaeKPointLenInvalid,
    Code::SaeKdfOutputLenInvalid,
    Code::SaeKckMissing,
    Code::WpaM2MicInvalid,
    Code::WpaM4MicInvalid,
    Code::SaePweDeriveFailed,
    Code::SaeCommitGenerateFailed,
    Code::SaePeerScalarMulFailed,
    Code::SaePointAddFailed,
    Code::SaeKComputeFailed,
    Code::CcmpDecryptFailed,
    Code::RandBytesFailed,
    Code::SaeScalarSumFailed,
    Code::SaeScalarSampleExhausted,
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    impl Code {
        fn is_legacy(self) -> bool {
            match self {
                Self::FrameDecodeFailed
                | Self::AuthFrameTooShort
                | Self::AuthFixedFieldsInvalid
                | Self::AuthSaeNotEnabled
                | Self::AuthSaePayloadMissing
                | Self::EapolStartEnterpriseDisabled
                | Self::StreamFrameParseFailed
                | Self::SaeCommitTooShort
                | Self::SaeUnsupportedGroup
                | Self::SaePeerElementLenInvalid
                | Self::SaeConfirmTooShort
                | Self::ForceDisconnectInvalidMac
                | Self::ForceDisconnectUnknownMac
                | Self::DeleteApNotFound
                | Self::DisconnectUnknownMac
                | Self::EapStartFailed
                | Self::EapHandleFailed
                | Self::WpaHandleEapolFailed
                | Self::SaeOwnElementLenInvalid
                | Self::SaeKPointLenInvalid
                | Self::SaeKdfOutputLenInvalid
                | Self::SaeKckMissing
                | Self::WpaM2MicInvalid
                | Self::WpaM4MicInvalid
                | Self::SaePweDeriveFailed
                | Self::SaeCommitGenerateFailed
                | Self::SaePeerScalarMulFailed
                | Self::SaePointAddFailed
                | Self::SaeKComputeFailed
                | Self::CcmpDecryptFailed => true,
                Self::RandBytesFailed
                | Self::SaeScalarSumFailed
                | Self::SaeScalarSampleExhausted => false,
            }
        }
    }

    #[test]
    fn test_codes_in_ap_band_and_unique() {
        let mut seen = HashSet::with_capacity(ALL_CODES.len());
        for &code in ALL_CODES {
            let val = code as u32;
            assert!((70_001..=79_999).contains(&val), "{code:?} ({val}) out of AP band");
            assert!(seen.insert(val), "duplicate error code {val} on {code:?}");
            if !code.is_legacy() {
                assert!(
                    (500..=999).contains(&(val % 1000)),
                    "{code:?} ({val}) must lie in new ap sub-band (+500..=+999)"
                );
            }
        }
    }
}
