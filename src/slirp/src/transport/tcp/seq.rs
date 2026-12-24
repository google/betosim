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

//! Modular TCP sequence numbers, stream offsets, window scaling, and MSS negotiation.

use std::num::NonZeroU16;

use netsim_packets::TCP_MAX_WINDOW_SCALE;

use super::TCP_BUFFER_SIZE;

// RFC 9293 section 3.7.1 MUST-16: never exceed any nonzero peer-advertised MSS.
pub const MIN_MSS: NonZeroU16 = NonZeroU16::new(1).expect("MIN_MSS is non-zero");

/// Wrapping 32-bit TCP sequence number (no `Ord`, as modular order is non-transitive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seq(pub u32);

impl Seq {
    #[must_use]
    pub const fn add(self, n: u32) -> Self {
        Self(self.0.wrapping_add(n))
    }

    #[must_use]
    pub fn add_usize(self, n: usize) -> Self {
        self.add(u32::try_from(n).unwrap_or(u32::MAX))
    }

    #[must_use]
    pub const fn sub(self, n: u32) -> Self {
        Self(self.0.wrapping_sub(n))
    }

    #[must_use]
    pub const fn wrapping_diff(self, earlier: Self) -> u32 {
        self.0.wrapping_sub(earlier.0)
    }

    pub const fn is_before(self, other: Self) -> bool {
        self.wrapping_diff(other).cast_signed() < 0
    }

    pub const fn is_at_or_before(self, other: Self) -> bool {
        self.wrapping_diff(other).cast_signed() <= 0
    }

    pub const fn is_after(self, other: Self) -> bool {
        other.is_before(self)
    }

    pub const fn is_at_or_after(self, other: Self) -> bool {
        other.is_at_or_before(self)
    }

    /// Checks RFC 9293 section 3.4 window acceptability using unsigned modular
    /// distance so segments near the opposite half-space (`+2 GiB`) are rejected.
    pub fn accepts_segment(self, rcv_wnd: u32, seg_seq: Self, seg_len: u32) -> bool {
        if rcv_wnd == 0 {
            return seg_len == 0 && seg_seq == self;
        }
        if seg_len == 0 {
            return seg_seq.wrapping_diff(self) < rcv_wnd;
        }
        let last = seg_seq.add(seg_len - 1);
        seg_seq.wrapping_diff(self) < rcv_wnd
            || last.wrapping_diff(self) < rcv_wnd
            || self.wrapping_diff(seg_seq) < seg_len
    }
}

/// Monotonic 64-bit byte offset in the guest-to-host TCP stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct StreamPos(u64);

impl StreamPos {
    #[must_use]
    pub fn add_u32(self, n: u32) -> Self {
        Self(self.0.saturating_add(u64::from(n)))
    }

    #[must_use]
    pub const fn add_usize(self, n: usize) -> Self {
        Self(self.0.saturating_add(n as u64))
    }

    #[must_use]
    pub const fn saturating_diff(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowScale(u8);

impl WindowScale {
    pub const RECV: Self = Self(Self::shift_for_buffer(TCP_BUFFER_SIZE));

    const fn shift_for_buffer(buf_bytes: usize) -> u8 {
        let mut shift = 0u8;
        while shift < TCP_MAX_WINDOW_SCALE && (u16::MAX as usize) << shift < buf_bytes {
            shift += 1;
        }
        shift
    }

    pub fn clamped(raw: u8) -> Self {
        Self(raw.min(TCP_MAX_WINDOW_SCALE))
    }

    pub const fn shift(self) -> u8 {
        self.0
    }

    pub fn scale_opt(ws: Option<Self>, raw: u16) -> u32 {
        u32::from(raw) << ws.map_or(0, Self::shift)
    }

    pub fn unscale_opt(ws: Option<Self>, wnd: u32) -> u16 {
        u16::try_from(wnd >> ws.map_or(0, Self::shift)).unwrap_or(u16::MAX)
    }

    pub fn step_opt(ws: Option<Self>) -> u32 {
        1u32 << ws.map_or(0, Self::shift)
    }

    pub fn unscaled_initial_window(ws: Option<Self>) -> u16 {
        let raw = u16::try_from(TCP_BUFFER_SIZE.min(usize::from(u16::MAX))).unwrap_or(u16::MAX);
        let mask = (1u16 << ws.map_or(0, Self::shift)) - 1;
        raw & !mask
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mss(NonZeroU16);

impl Mss {
    pub fn negotiate(peer: Option<u16>, default: u16, max: u16) -> Self {
        // Treat MSS=0 as absent, matching RFC 9293 section 3.7.1 / Linux.
        let clamped = peer.filter(|&m| m != 0).unwrap_or(default).clamp(MIN_MSS.get(), max);
        Self(NonZeroU16::new(clamped).unwrap_or(MIN_MSS))
    }

    pub fn as_usize(self) -> usize {
        usize::from(self.0.get())
    }

    pub fn as_u32(self) -> u32 {
        u32::from(self.0.get())
    }
}
