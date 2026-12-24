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

//! Guest-to-host TCP receive state, window tracking, and uplink buffering.

use bytes::Bytes;

use super::{
    TCP_BUFFER_SIZE,
    frame::InboundSegment,
    queue::{ReassemblyQueue, UplinkQueue},
    seq::{Mss, Seq, StreamPos, WindowScale},
};
use crate::{
    actions::{HostAction, TcpFlowKey},
    stats::{DropReason, SlirpStats},
};

struct FinRecord {
    touched: bool,
    ooo_fin: bool,
}

#[derive(Clone, Copy)]
pub struct UplinkDrainPolicy {
    pub announce_window: bool,
    pub guest_fin_received: bool,
    pub mss: Mss,
}

/// Owns receive-side sequence progress so `nxt`, `stream_pos`, and the
/// advertised right window edge stay consistent.
pub struct RecvState {
    nxt: Seq,
    adv_edge: Seq,
    stream_pos: StreamPos,
    wscale: Option<WindowScale>,
    uplink: UplinkQueue,
    reassembly: ReassemblyQueue,
    ack_needed: bool,
    // RFC 5681 section 4.2: count out-of-order gap ACKs received within a single
    // batched poll so non-SACK guests still observe 3 duplicate ACKs and trigger
    // fast retransmit instead of waiting for an RTO.
    pending_dup_acks: u8,
}

enum TrimmedPayload<'a> {
    Data(StreamPos, &'a [u8]),
    DuplicateOnly,
    Empty,
}

impl RecvState {
    pub fn new(syn_seq: Seq, peer_wscale: Option<WindowScale>) -> Self {
        let wscale = peer_wscale.map(|_| WindowScale::RECV);
        let nxt = syn_seq.add(1);
        let initial_wnd = u32::from(WindowScale::unscaled_initial_window(wscale));
        Self {
            nxt,
            adv_edge: nxt.add(initial_wnd),
            stream_pos: StreamPos::default(),
            wscale,
            uplink: UplinkQueue::default(),
            reassembly: ReassemblyQueue::default(),
            ack_needed: false,
            pending_dup_acks: 0,
        }
    }

    pub const fn nxt(&self) -> Seq {
        self.nxt
    }

    pub const fn wscale(&self) -> Option<WindowScale> {
        self.wscale
    }

    pub const fn ack_needed(&self) -> bool {
        self.ack_needed || self.pending_dup_acks > 0
    }

    pub const fn request_ack(&mut self) {
        self.ack_needed = true;
    }

    pub const fn on_advancing_ack_emitted(&mut self) {
        self.ack_needed = false;
    }

    pub const fn on_pure_ack_emitted(&mut self) {
        if self.ack_needed {
            self.ack_needed = false;
        } else {
            self.pending_dup_acks = self.pending_dup_acks.saturating_sub(1);
        }
    }

    pub const fn is_drained(&self) -> bool {
        self.uplink.is_drained()
    }

    pub const fn on_write_ready(&mut self) {
        self.uplink.on_write_ready();
    }

    fn max_advertised_window(&self) -> u32 {
        WindowScale::scale_opt(self.wscale, u16::MAX)
    }

    pub const fn current_right_window(&self) -> u32 {
        if self.adv_edge.is_after(self.nxt) { self.adv_edge.wrapping_diff(self.nxt) } else { 0 }
    }

    pub fn advertised_window(&self) -> u32 {
        let used = self.uplink.buffered().saturating_add(self.reassembly.bytes());
        let avail = u32::try_from(TCP_BUFFER_SIZE.saturating_sub(used)).unwrap_or(u32::MAX);
        let max_wnd = self.max_advertised_window();
        let step = WindowScale::step_opt(self.wscale);
        let rounded = (avail.min(max_wnd) / step) * step;
        // RFC 9293 section 3.8.6.2.2: avoid shrinking the advertised right edge.
        rounded.max(self.current_right_window()).min(max_wnd)
    }

    pub fn preview_header_window(&self, is_syn_ack: bool) -> u16 {
        if is_syn_ack {
            // RFC 7323 section 2.2: the window field in SYN-ACK is never scaled.
            WindowScale::unscaled_initial_window(self.wscale)
        } else {
            WindowScale::unscale_opt(self.wscale, self.advertised_window())
        }
    }

    pub fn commit_header_window(&mut self, header_window: u16, is_syn_ack: bool) {
        let wnd = if is_syn_ack {
            u32::from(header_window)
        } else {
            WindowScale::scale_opt(self.wscale, header_window)
        };
        let edge = self.nxt.add(wnd);
        if edge.is_after(self.adv_edge) {
            self.adv_edge = edge;
        }
    }

    pub fn accepts(&self, rcv_wnd: u32, seg_seq: Seq, seg_len: u32) -> bool {
        self.nxt.accepts_segment(rcv_wnd, seg_seq, seg_len)
    }

    /// Detects RFC 9293 section 3.8.4 keep-alive and section 3.8.6.1 zero-window probes.
    pub fn is_probe(&self, rcv_wnd: u32, seg_seq: Seq, seg_len: u32) -> bool {
        (seg_seq == self.nxt.sub(1) && seg_len <= 1)
            || (rcv_wnd == 0 && seg_seq == self.nxt && seg_len == 1)
    }

    fn advance(&mut self, len: usize) {
        self.nxt = self.nxt.add_usize(len);
        self.stream_pos = self.stream_pos.add_usize(len);
        self.pending_dup_acks = 0;
    }

    fn drain_reassembly(&mut self) {
        while let Some(bytes) = self.reassembly.pop_next_contiguous(self.stream_pos) {
            self.uplink.push(&bytes);
            self.advance(bytes.len());
        }
    }

    fn record_segment_fin(&mut self, seg: &InboundSegment, rcv_wnd: u32) -> FinRecord {
        if !seg.is_fin() {
            return FinRecord { touched: false, ooo_fin: false };
        }
        let fin_rel = seg.seq.add_usize(seg.payload_len()).wrapping_diff(self.nxt);
        if fin_rel >= rcv_wnd {
            return FinRecord { touched: false, ooo_fin: false };
        }
        let fin_pos = self.stream_pos.add_u32(fin_rel);
        FinRecord {
            touched: self.reassembly.record_fin(fin_pos),
            ooo_fin: fin_pos > self.stream_pos,
        }
    }

    fn trim_in_window<'a>(
        &self,
        seg: &InboundSegment,
        raw_l3: &'a Bytes,
        rcv_wnd: u32,
    ) -> TrimmedPayload<'a> {
        let orig_len = seg.payload_len();
        let skip = if seg.seq.wrapping_diff(self.nxt) >= rcv_wnd {
            self.nxt.wrapping_diff(seg.seq) as usize
        } else {
            0
        };
        if skip >= orig_len {
            return if orig_len > 0 {
                TrimmedPayload::DuplicateOnly
            } else {
                TrimmedPayload::Empty
            };
        }
        let rel = seg.seq.add_usize(skip).wrapping_diff(self.nxt);
        if rel >= rcv_wnd {
            return TrimmedPayload::Empty;
        }
        let keep = (orig_len - skip).min((rcv_wnd - rel) as usize);
        let Some(slice) = seg.payload_slice(raw_l3, skip, keep) else {
            return TrimmedPayload::Empty;
        };
        let start_pos = self.stream_pos.add_u32(rel);
        let clamped = self.reassembly.clamp_to_fin(start_pos, slice);
        if clamped.is_empty() {
            TrimmedPayload::Empty
        } else {
            TrimmedPayload::Data(start_pos, clamped)
        }
    }

    /// Ingests an in-window segment's FIN marker and payload bytes. Returns `true`
    /// when new guest data or a new FIN was accepted (caller should refresh liveness).
    pub fn ingest(
        &mut self,
        seg: &InboundSegment,
        raw_l3: &Bytes,
        rcv_wnd: u32,
        stats: &mut SlirpStats,
    ) -> bool {
        let FinRecord { touched, ooo_fin } = self.record_segment_fin(seg, rcv_wnd);
        let (start_pos, slice) = match self.trim_in_window(seg, raw_l3, rcv_wnd) {
            TrimmedPayload::Data(start_pos, slice) => (start_pos, slice),
            TrimmedPayload::DuplicateOnly => {
                if ooo_fin {
                    self.pending_dup_acks = self.pending_dup_acks.saturating_add(1);
                } else {
                    self.ack_needed = true;
                }
                return touched;
            }
            TrimmedPayload::Empty => {
                if ooo_fin {
                    self.pending_dup_acks = self.pending_dup_acks.saturating_add(1);
                }
                return touched;
            }
        };

        if start_pos == self.stream_pos {
            self.uplink.push(slice);
            self.advance(slice.len());
            self.drain_reassembly();
            self.ack_needed = true;
        } else {
            // Detach OOO bytes from the guest frame allocation so overlapping or
            // padded frames cannot pin oversized backing slabs in ReassemblyQueue.
            if !self.reassembly.insert(start_pos, Bytes::copy_from_slice(slice)) {
                stats.record_drop(DropReason::ReassemblyFailed);
            }
            self.pending_dup_acks = self.pending_dup_acks.saturating_add(1);
        }
        true
    }

    pub fn take_ready_fin(&mut self) -> bool {
        if !self.reassembly.take_ready_fin(self.stream_pos) {
            return false;
        }
        self.advance(1);
        self.ack_needed = true;
        true
    }

    pub fn drain_uplink(
        &mut self,
        key: TcpFlowKey,
        policy: UplinkDrainPolicy,
        actions: &mut Vec<HostAction>,
    ) {
        let prev_wnd = self.current_right_window();
        self.uplink.drain_to_host(key, actions);
        if policy.announce_window {
            let next_wnd = self.advertised_window();
            let reopen = prev_wnd < policy.mss.as_u32() && next_wnd >= policy.mss.as_u32();
            let half_wnd = self.max_advertised_window().min(TCP_BUFFER_SIZE as u32) / 2;
            if reopen || next_wnd.saturating_sub(prev_wnd) >= half_wnd {
                self.ack_needed = true;
            }
        }
        self.uplink.maybe_shutdown(key, policy.guest_fin_received, actions);
    }
}
