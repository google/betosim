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

//! Typed error codes for the `packet-stream` crate (`30_001..=39_999`,
//! `code % 1000` sub-band `+000..=+499`; `30_000` is reserved for untyped
//! `ERROR` fallback via `err_bases::PACKET_STREAM`, and `+500..=+999` is
//! reserved for `model`).
//!
//! Pass these as `code = err::Code::Variant as u32` to `error!` / `warn!` so
//! `ErrorStatsLayer` counts them in `NetsimStats.error_stats`. Codes are
//! stable telemetry IDs: never renumber or reuse an existing code.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
#[cfg_attr(not(all(unix, feature = "cuttlefish")), allow(dead_code))]
pub(crate) enum Code {
    // +0001..+1999: Config & Input (`+000..=+499`; `30_000` is reserved fallback)
    /// Invalid HCI H4 indicator byte triggered recovery; counted once per
    /// continuous recovery episode until an HCI Reset resyncs the stream.
    H4InvalidType = 30001,
    /// `Streams` listener accept rejected a malformed `InitInfo` handshake or
    /// invalid configuration.
    ListenerHandshakeInvalid = 30002,
    /// `DualFdListener` skipped an endpoint with an unsupported chip kind or
    /// invalid configuration.
    DualFdInvalidConfig = 30003,
    /// Invalid UCI packet header triggered recovery; counted once per
    /// continuous recovery episode until `CORE_DEVICE_RESET_CMD` resyncs the
    /// stream.
    UciInvalidHeader = 30004,

    // +2000..+3999: OS & System I/O (`+000..=+499`)
    /// `Streams` listener `accept()` failed with an OS or socket I/O error.
    ListenerAcceptFailed = 32000,
    /// OS FD setup failed while creating transport for a static `DualFdListener`
    /// endpoint.
    StaticFdTransportCreateFailed = 32001,
    /// `accept4` failed on a `DualFdListener` listening socket.
    DualFdAccept4Failed = 32002,
    /// OS FD setup failed while creating transport for an accepted
    /// `DualFdListener` connection.
    AcceptedFdTransportCreateFailed = 32003,

    // +6000..+7999: Internal & State (`+000..=+499`)
    /// Shutting down a `Streams` listener exceeded the shutdown timeout.
    ListenerShutdownTimeout = 36000,
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use super::*;

    const ALL_CODES: &[Code] = &[
        Code::H4InvalidType,
        Code::ListenerHandshakeInvalid,
        Code::DualFdInvalidConfig,
        Code::UciInvalidHeader,
        Code::ListenerAcceptFailed,
        Code::StaticFdTransportCreateFailed,
        Code::DualFdAccept4Failed,
        Code::AcceptedFdTransportCreateFailed,
        Code::ListenerShutdownTimeout,
    ];

    // No wildcard: a new variant fails to compile here; also add it to
    // ALL_CODES so its range is checked.
    fn category_band(code: Code) -> RangeInclusive<u32> {
        match code {
            Code::H4InvalidType
            | Code::ListenerHandshakeInvalid
            | Code::DualFdInvalidConfig
            | Code::UciInvalidHeader => 30_001..=31_999,
            Code::ListenerAcceptFailed
            | Code::StaticFdTransportCreateFailed
            | Code::DualFdAccept4Failed
            | Code::AcceptedFdTransportCreateFailed => 32_000..=33_999,
            Code::ListenerShutdownTimeout => 36_000..=37_999,
        }
    }

    #[test]
    fn test_codes_in_packet_stream_subband() {
        // Uniqueness is enforced at compile time by rustc (E0081).
        for &code in ALL_CODES {
            let val = code as u32;
            assert!((30_001..=39_999).contains(&val), "{code:?} ({val}) out of PACKET_STREAM band");
            assert!(
                (val % 10_000) < 8_000,
                "{code:?} ({val}) in External Backend / FFI band (+8000..+9999)"
            );
            assert!(
                (val % 1000) < 500,
                "{code:?} ({val}) out of packet-stream sub-band (+000..=+499)"
            );
            let band = category_band(code);
            assert!(band.contains(&val), "{code:?} ({val}) out of category band {band:?}");
        }
    }
}
