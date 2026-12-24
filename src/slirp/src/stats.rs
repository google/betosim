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

//! Cumulative drop and diagnostic counters exposed by the sans-IO SLIRP core.

macro_rules! define_drop_reasons {
    ($($variant:ident),+ $(,)?) => {
        /// Reason a guest frame, fragment, or host event was dropped.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(usize)]
        pub enum DropReason {
            $($variant,)+
        }

        impl DropReason {
            pub const COUNT: usize = [$(Self::$variant,)+].len();
            pub const ALL: [Self; Self::COUNT] = [$(Self::$variant,)+];

            const fn index(self) -> usize {
                self as usize
            }
        }
    };
}

define_drop_reasons!(
    MalformedFrame,
    NonUnicastSourceMac,
    NonUnicastSource,
    UnsupportedProtocol,
    UnsupportedIcmpMessage,
    BadChecksum,
    TtlExceeded,
    ReassemblyFailed,
    ReassemblyExpired,
    NonUnicastDestination,
    InvalidTcpFlagsOrPort,
    UnexpectedTcpSegment,
    MismatchedGuestMac,
    SessionLimitReached,
    UnroutableDestination,
    InvalidDnsQuery,
    DnsUnconfigured,
    StaleHostEvent,
    InvalidHostEvent,
);

/// Cumulative diagnostic counters recorded by the sans-IO SLIRP core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SlirpStats {
    drops: [u64; DropReason::COUNT],
    pub tcp_resets_sent: u64,
    pub tcp_retransmits: u64,
    pub tcp_timeouts: u64,
    pub icmp_errors_suppressed: u64,
}

impl SlirpStats {
    pub fn record_drop(&mut self, reason: DropReason) {
        self.record_drops(reason, 1);
    }

    pub fn record_drops(&mut self, reason: DropReason, count: u64) {
        if let Some(slot) = self.drops.get_mut(reason.index()) {
            *slot = slot.saturating_add(count);
        } else {
            debug_assert!(false, "DropReason index out of bounds: {reason:?}");
        }
    }

    pub const fn record_tcp_reset(&mut self) {
        self.tcp_resets_sent = self.tcp_resets_sent.saturating_add(1);
    }

    pub const fn record_tcp_retransmit(&mut self) {
        self.tcp_retransmits = self.tcp_retransmits.saturating_add(1);
    }

    pub const fn record_tcp_timeout(&mut self) {
        self.tcp_timeouts = self.tcp_timeouts.saturating_add(1);
    }

    pub const fn record_icmp_error_suppressed(&mut self) {
        self.icmp_errors_suppressed = self.icmp_errors_suppressed.saturating_add(1);
    }

    pub fn drop_count(&self, reason: DropReason) -> u64 {
        self.drops.get(reason.index()).copied().unwrap_or(0)
    }

    pub fn total_drops(&self) -> u64 {
        self.drops.iter().copied().fold(0u64, u64::saturating_add)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_one_drop_reason_does_not_affect_others() {
        for &target in &DropReason::ALL {
            let mut stats = SlirpStats::default();
            stats.record_drop(target);
            assert_eq!(stats.total_drops(), 1);
            for &reason in &DropReason::ALL {
                assert_eq!(stats.drop_count(reason), u64::from(reason == target));
            }
        }
    }

    #[test]
    fn stats_accumulate_per_reason_and_total() {
        let mut stats = SlirpStats::default();
        for &reason in &DropReason::ALL {
            stats.record_drop(reason);
        }
        stats.record_drops(DropReason::ReassemblyExpired, 2);
        stats.record_tcp_reset();
        stats.record_tcp_retransmit();
        stats.record_tcp_timeout();
        stats.record_icmp_error_suppressed();

        assert_eq!(stats.drop_count(DropReason::BadChecksum), 1);
        assert_eq!(stats.drop_count(DropReason::ReassemblyExpired), 3);
        assert_eq!(stats.total_drops(), DropReason::COUNT as u64 + 2);
        assert_eq!(stats.tcp_resets_sent, 1);
        assert_eq!(stats.tcp_retransmits, 1);
        assert_eq!(stats.tcp_timeouts, 1);
        assert_eq!(stats.icmp_errors_suppressed, 1);
    }
}
