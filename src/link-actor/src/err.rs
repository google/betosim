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

//! Typed error codes for the `link-actor` crate (`20000..=29999`,
//! `code % 1000` sub-band `+800..+999`).
//!
//! Pass these as `code = err::Code::Variant as u32` to `error!` / `warn!` so
//! `ErrorStatsLayer` counts them in `NetsimStats.error_stats`. Codes are
//! stable telemetry IDs: never renumber or reuse an existing code.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Code {
    // +6000..+7999: Internal & State
    /// Updating a radio chip's link list via `ChipClient` failed.
    LinkUpdateFailed = 26_800,
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::Code;

    const ALL_CODES: &[Code] = &[Code::LinkUpdateFailed];

    #[test]
    fn test_error_code_values() {
        let mut seen = HashSet::with_capacity(ALL_CODES.len());
        for &code in ALL_CODES {
            let val = code as u32;
            assert!(
                (20_000..=29_999).contains(&val),
                "{code:?} ({val}) must lie in 20_000..=29_999"
            );
            assert!(
                (800..=999).contains(&(val % 1000)),
                "{code:?} ({val}) must lie in sub-band 800..=999"
            );
            assert!(seen.insert(val), "duplicate error code {val} on {code:?}");
        }
    }
}
