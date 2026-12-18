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

//! Typed error codes for `device-actor` (`20000..=29999`,
//! `err_bases::DEVICE_ACTOR`).
//!
//! Category band boundaries:
//! - `+2000..+3999` (OS & System I/O): filesystem stats persistence I/O
//!   (`StatsWriteFailed`, `StatsFileReplaceFailed`).
//! - `+4000..+5999` (Client & Transport): actor-client / mailbox IPC
//!   `ClientError` failures on non-entity channels (`DeviceClient`,
//!   `LinkClient`, `CaptureSender`, and global/service stats queries).
//! - `+6000..+7999` (Internal & State): actor wiring invariants, task
//!   panics/`JoinError`s, internal protobuf decode failures, and per-entity
//!   chip/device lifecycle errors (`ChipDeleteFailed` and `ChipResetFailed` for
//!   non-`ChipNotFound` `ChipClient` failures, plus `ChipDeviceResetFailed`).

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Code {
    // +2000..+3999: OS & System I/O
    StatsWriteFailed = 22_000,
    StatsFileReplaceFailed = 22_001,

    // +4000..+5999: Client & Transport
    StatsAutosaveFailed = 24_000,
    ActorShutdownFailed = 24_001,
    GlobalRadioStatsQueryFailed = 24_002,
    CaptureStartFailed = 24_003,
    LinkNotifyOnDeviceDeleteFailed = 24_004,
    LinkResetFailed = 24_005,
    LinkNotifyOnChipRemoveFailed = 24_006,
    LinkNotifyOnChipAddFailed = 24_007,
    NfcServiceStatsQueryFailed = 24_008,
    CaptureDetachFailed = 24_009,
    CaptureDeleteFailed = 24_010,
    CapturePruneFailed = 24_011,

    // +6000..+7999: Internal & State
    StartedWithoutSelfClient = 26_000,
    ShutdownWithoutSelfClient = 26_001,
    TaskPanicked = 26_002,
    StatsPreviousWriteFailed = 26_003,
    StatsShutdownFlushFailed = 26_004,
    RadioStatsParseFailed = 26_005,
    NfcServiceStatsParseFailed = 26_006,
    ChipDeleteFailed = 26_007,
    ChipResetFailed = 26_008,
    ChipDeviceResetFailed = 26_009,
}

pub(crate) fn is_expected_shutdown_actor_error(
    err: &netsim_model::ClientError,
    shutting_down: bool,
) -> bool {
    use actor_framework::FrameworkError::{self, ActorClosed, ActorDropped};
    let netsim_model::ClientError::Framework(fw) = err else { return false };
    shutting_down
        && matches!(
            fw.downcast_ref::<FrameworkError<crate::DeviceError>>(),
            Some(ActorClosed(_) | ActorDropped(_))
        )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::Code;

    const ALL_CODES: &[Code] = &[
        Code::StatsWriteFailed,
        Code::StatsFileReplaceFailed,
        Code::StatsAutosaveFailed,
        Code::ActorShutdownFailed,
        Code::GlobalRadioStatsQueryFailed,
        Code::CaptureStartFailed,
        Code::LinkNotifyOnDeviceDeleteFailed,
        Code::LinkResetFailed,
        Code::LinkNotifyOnChipRemoveFailed,
        Code::LinkNotifyOnChipAddFailed,
        Code::NfcServiceStatsQueryFailed,
        Code::CaptureDetachFailed,
        Code::CaptureDeleteFailed,
        Code::CapturePruneFailed,
        Code::StartedWithoutSelfClient,
        Code::ShutdownWithoutSelfClient,
        Code::TaskPanicked,
        Code::StatsPreviousWriteFailed,
        Code::StatsShutdownFlushFailed,
        Code::RadioStatsParseFailed,
        Code::NfcServiceStatsParseFailed,
        Code::ChipDeleteFailed,
        Code::ChipResetFailed,
        Code::ChipDeviceResetFailed,
    ];

    #[test]
    fn test_codes_in_device_actor_subband_and_unique() {
        let mut seen = HashSet::with_capacity(ALL_CODES.len());
        for &code in ALL_CODES {
            let val = code as u32;
            assert!((20_001..=29_999).contains(&val), "{code:?} ({val}) must lie in 20001..=29999");
            assert!(val % 1000 < 500, "{code:?} ({val}) must lie in sub-band +000..+499");
            assert!(seen.insert(val), "duplicate error code {val} on {code:?}");
        }
        let actual: Vec<u32> = ALL_CODES.iter().map(|&code| code as u32).collect();
        let expected: Vec<u32> =
            (22_000..=22_001).chain(24_000..=24_011).chain(26_000..=26_009).collect();
        assert_eq!(actual, expected);
    }
}
