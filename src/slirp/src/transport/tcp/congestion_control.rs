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

//! RFC 6298 RTT estimation and RFC 5681/6582 NewReno congestion control.
//!
//! NewReno is the simplest RFC-standard loss recovery without SACK; CUBIC
//! targets high-BDP paths and BBR needs pacing, neither of which fits a
//! single-hop virtual link where the host OS owns upstream congestion control.

use std::time::Duration;

use super::{
    DEFAULT_MSS_V4, INITIAL_RTO, MAX_RTO, MIN_RTO, TCP_BUFFER_SIZE,
    seq::{Mss, Seq},
};

/// Derived segment-count cap (`TCP_BUFFER_SIZE / DEFAULT_MSS_V4` = 245) bounding
/// per-RTT and per-poll frame bursts for tiny-MSS peers (CVE-2019-11479) without
/// restricting throughput for standard `MSS >= 536` guests.
pub const MAX_SEGMENTS_IN_FLIGHT: usize = TCP_BUFFER_SIZE.div_ceil(DEFAULT_MSS_V4 as usize);

// RFC 6928 section 2 initial congestion window (10 segments).
const INITIAL_CWND_SEGMENTS: usize = 10;
// RFC 5681 section 3.2 duplicate-ACK threshold triggering fast retransmit.
const DUP_ACK_THRESHOLD: u8 = 3;
// Caps exponential shift (1 s * 2^16 is well above MAX_RTO) while preventing `u32` shift overflow.
const MAX_RTO_BACKOFF: u32 = 16;
const SRTT_GAIN_DENOM: u32 = 8;
const RTTVAR_GAIN_DENOM: u32 = 4;
// RFC 6298 section 5.7: reinitialize data RTO to 3 s after a SYN/SYN-ACK timeout below 3 s.
const SYN_TIMEOUT_DATA_RTO: Duration = Duration::from_secs(3);
const RTO_RTTVAR_MULT: u32 = 4;

#[derive(Clone, Copy)]
enum RttEstimate {
    Uninitialized { initial_rto: Duration },
    Measured { srtt: Duration, rttvar: Duration, rto: Duration },
}

#[derive(Clone, Copy)]
enum RttSample {
    Idle,
    Timing { end_seq: Seq, sent_at: Duration },
}

pub struct RttEstimator {
    estimate: RttEstimate,
    backoff: u32,
    sample: RttSample,
}

impl RttEstimator {
    pub const fn new(initial_end: Seq, now: Duration) -> Self {
        Self {
            estimate: RttEstimate::Uninitialized { initial_rto: INITIAL_RTO },
            backoff: 0,
            sample: RttSample::Timing { end_seq: initial_end, sent_at: now },
        }
    }

    pub const fn base_rto(&self) -> Duration {
        match self.estimate {
            RttEstimate::Uninitialized { initial_rto } => initial_rto,
            RttEstimate::Measured { rto, .. } => rto,
        }
    }

    pub fn current_rto(&self) -> Duration {
        let shift = self.backoff.min(MAX_RTO_BACKOFF);
        self.base_rto().saturating_mul(1u32 << shift).clamp(MIN_RTO, MAX_RTO)
    }

    pub fn record(&mut self, ack: Seq, now: Duration) -> bool {
        let RttSample::Timing { end_seq, sent_at } = self.sample else {
            return false;
        };
        if ack.is_before(end_seq) {
            return false;
        }
        self.sample = RttSample::Idle;
        let measured = now.saturating_sub(sent_at);
        let (srtt, rttvar) = match self.estimate {
            RttEstimate::Uninitialized { .. } => (measured, measured / 2),
            RttEstimate::Measured { srtt, rttvar, .. } => {
                let delta = srtt.abs_diff(measured);
                (
                    srtt.saturating_mul(SRTT_GAIN_DENOM - 1).saturating_add(measured)
                        / SRTT_GAIN_DENOM,
                    rttvar.saturating_mul(RTTVAR_GAIN_DENOM - 1).saturating_add(delta)
                        / RTTVAR_GAIN_DENOM,
                )
            }
        };
        let rto =
            srtt.saturating_add(rttvar.saturating_mul(RTO_RTTVAR_MULT)).clamp(MIN_RTO, MAX_RTO);
        self.estimate = RttEstimate::Measured { srtt, rttvar, rto };
        true
    }

    pub const fn arm_sample(&mut self, end_seq: Seq, now: Duration) {
        if matches!(self.sample, RttSample::Idle) {
            self.sample = RttSample::Timing { end_seq, sent_at: now };
        }
    }

    pub const fn clear_sample(&mut self) {
        self.sample = RttSample::Idle;
    }

    pub const fn reset_backoff(&mut self) {
        self.backoff = 0;
    }

    pub fn on_timeout(&mut self) -> Duration {
        self.sample = RttSample::Idle;
        self.backoff = self.backoff.saturating_add(1);
        self.current_rto()
    }

    /// RFC 6298 section 5.7: reinitialize data RTO to 3 s after a SYN/SYN-ACK timeout below 3 s.
    pub const fn on_syn_timeout_complete(&mut self) {
        if matches!(self.estimate, RttEstimate::Uninitialized { .. }) && self.backoff > 0 {
            self.estimate = RttEstimate::Uninitialized { initial_rto: SYN_TIMEOUT_DATA_RTO };
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recovery {
    Open { dup_acks: u8 },
    Recovering { recover: Seq, retransmit_pending: bool, dup_acks: u8 },
    // RFC 5681 section 3.1 / RFC 6582 section 3.2 step 4: slow start from
    // `next_retx` while suppressing fast retransmit until `recover` is acked.
    AfterTimeout { recover: Seq, next_retx: Seq },
}

/// Sequence cursor and recovery ceiling for post-RTO slow-start retransmission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetransmitWindow {
    pub next: Seq,
    pub recover: Seq,
}

pub struct CongestionControl {
    mss: Mss,
    cwnd: usize,
    ssthresh: usize,
    bytes_acked: usize,
    recovery: Recovery,
}

impl CongestionControl {
    pub fn new(mss: Mss) -> Self {
        Self {
            mss,
            cwnd: INITIAL_CWND_SEGMENTS * mss.as_usize(),
            ssthresh: TCP_BUFFER_SIZE,
            bytes_acked: 0,
            recovery: Recovery::Open { dup_acks: 0 },
        }
    }

    pub const fn mss(&self) -> Mss {
        self.mss
    }

    pub fn effective_window(&self, snd_wnd: u32) -> usize {
        let seg_cap = MAX_SEGMENTS_IN_FLIGHT.saturating_mul(self.mss.as_usize());
        self.cwnd.min(snd_wnd as usize).min(seg_cap)
    }

    pub fn take_fast_retransmit(&mut self) -> bool {
        match &mut self.recovery {
            Recovery::Recovering { retransmit_pending, .. } => std::mem::take(retransmit_pending),
            Recovery::Open { .. } | Recovery::AfterTimeout { .. } => false,
        }
    }

    pub const fn next_timeout_retransmit(&self) -> Option<RetransmitWindow> {
        match self.recovery {
            Recovery::AfterTimeout { recover, next_retx } => {
                Some(RetransmitWindow { next: next_retx, recover })
            }
            Recovery::Open { .. } | Recovery::Recovering { .. } => None,
        }
    }

    pub const fn advance_timeout_retransmit(&mut self, new_next: Seq) {
        if let Recovery::AfterTimeout { next_retx, .. } = &mut self.recovery {
            *next_retx = new_next;
        }
    }

    fn grow_cwnd(&mut self, acked_data: usize) {
        if acked_data == 0 {
            return;
        }
        let mss = self.mss.as_usize();
        if self.cwnd < self.ssthresh {
            self.bytes_acked = 0;
            self.cwnd = self.cwnd.saturating_add(acked_data.min(mss));
        } else {
            // RFC 3465 section 2.1 Appropriate Byte Counting: carry fractional credit
            // across ACKs and grow by 1 MSS once a full cwnd has been acknowledged.
            self.bytes_acked = self.bytes_acked.saturating_add(acked_data);
            while self.bytes_acked >= self.cwnd {
                self.bytes_acked -= self.cwnd;
                self.cwnd = self.cwnd.saturating_add(mss).min(TCP_BUFFER_SIZE);
                if self.cwnd == TCP_BUFFER_SIZE {
                    self.bytes_acked = 0;
                    break;
                }
            }
        }
        self.cwnd = self.cwnd.min(TCP_BUFFER_SIZE);
    }

    /// Returns `true` when `ack` covers a partial/retransmitted range (clear RTT sample).
    pub fn on_ack(&mut self, ack: Seq, acked_data: usize, remaining_flight: usize) -> bool {
        let mss = self.mss.as_usize();
        match self.recovery {
            Recovery::Recovering { recover, dup_acks, .. } if ack.is_before(recover) => {
                // RFC 6582 partial ACK: immediately retransmit the next lost segment.
                let deflated = self.cwnd.saturating_sub(acked_data);
                let bonus = if acked_data >= mss { mss } else { 0 };
                self.cwnd = deflated.saturating_add(bonus).max(mss);
                self.recovery =
                    Recovery::Recovering { recover, retransmit_pending: true, dup_acks };
                true
            }
            Recovery::Recovering { .. } => {
                self.recovery = Recovery::Open { dup_acks: 0 };
                self.bytes_acked = 0;
                // RFC 6582 section 3.2: deflate cwnd to avoid a burst on recovery exit.
                self.cwnd = self.ssthresh.min(remaining_flight.max(mss).saturating_add(mss));
                false
            }
            Recovery::AfterTimeout { recover, next_retx } => {
                self.grow_cwnd(acked_data);
                if ack.is_before(recover) {
                    let clamped = if next_retx.is_before(ack) { ack } else { next_retx };
                    self.recovery = Recovery::AfterTimeout { recover, next_retx: clamped };
                    true
                } else {
                    self.recovery = Recovery::Open { dup_acks: 0 };
                    false
                }
            }
            Recovery::Open { .. } => {
                self.recovery = Recovery::Open { dup_acks: 0 };
                self.grow_cwnd(acked_data);
                false
            }
        }
    }

    /// Returns `true` when the third duplicate ACK enters fast recovery.
    pub fn on_dup_ack(&mut self, snd_nxt: Seq, in_flight: usize) -> bool {
        let mss = self.mss.as_usize();
        match &mut self.recovery {
            Recovery::Open { dup_acks } => {
                *dup_acks = dup_acks.saturating_add(1);
                if *dup_acks == DUP_ACK_THRESHOLD {
                    self.ssthresh = (in_flight / 2).max(2 * mss);
                    self.cwnd = self.ssthresh.saturating_add(usize::from(DUP_ACK_THRESHOLD) * mss);
                    self.bytes_acked = 0;
                    self.recovery = Recovery::Recovering {
                        recover: snd_nxt,
                        retransmit_pending: true,
                        dup_acks: DUP_ACK_THRESHOLD,
                    };
                    true
                } else {
                    false
                }
            }
            Recovery::Recovering { dup_acks, .. } => {
                *dup_acks = dup_acks.saturating_add(1);
                if *dup_acks > DUP_ACK_THRESHOLD {
                    self.cwnd = self.cwnd.saturating_add(mss).min(TCP_BUFFER_SIZE);
                }
                false
            }
            Recovery::AfterTimeout { .. } => false,
        }
    }

    pub fn on_timeout(&mut self, in_flight: usize, snd_una: Seq, recover_target: Option<Seq>) {
        let mss = self.mss.as_usize();
        let first_timeout = !matches!(self.recovery, Recovery::AfterTimeout { .. });
        self.recovery = if let Some(recover) = recover_target {
            if first_timeout {
                self.ssthresh = (in_flight / 2).max(2 * mss);
            }
            Recovery::AfterTimeout { recover, next_retx: snd_una }
        } else {
            Recovery::Open { dup_acks: 0 }
        };
        self.cwnd = mss;
        self.bytes_acked = 0;
    }

    pub fn debug_assert_invariants(&self, snd_una: Seq, snd_nxt: Seq) {
        debug_assert!(self.cwnd >= self.mss.as_usize());
        if let Recovery::AfterTimeout { recover, next_retx } = self.recovery {
            debug_assert!(!next_retx.is_before(snd_una));
            debug_assert!(!next_retx.is_after(snd_nxt));
            debug_assert!(!recover.is_after(snd_nxt));
        }
    }
}

#[derive(Clone, Copy)]
pub enum SendTimer {
    Idle,
    Retransmit { at: Duration },
    Persist { at: Duration, delay: Duration },
}
