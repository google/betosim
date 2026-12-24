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

//! Host-to-guest TCP send state, send buffer, congestion control, and RTT tracking.

use std::{collections::VecDeque, time::Duration};

use bytes::Bytes;

use super::{
    INITIAL_RTO, MAX_RTO, MIN_RTO, TCP_BUFFER_SIZE, TCP_CHUNK_SIZE, TCP_INITIAL_READ_CREDITS,
    congestion_control::{CongestionControl, RetransmitWindow, RttEstimator, SendTimer},
    frame::InboundSegment,
    queue::SendQueue,
    seq::{Mss, Seq, WindowScale},
    session::PendingSyn,
};
use crate::{
    actions::{HostAction, TcpAction, TcpFlowKey},
    stats::DropReason,
};

/// Parameters describing the next fresh downlink data segment to transmit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingSegment {
    pub offset: usize,
    pub len: usize,
    pub end_of_buf: bool,
    pub piggy_fin: bool,
}

/// Owns send-side sequence numbers, peer send window, congestion/RTT state, and
/// queued downlink data.
pub struct SendState {
    peer_wscale: Option<WindowScale>,
    una: Seq,
    nxt: Seq,
    wnd: u32,
    wl1: Seq,
    wl2: Seq,
    cc: CongestionControl,
    rtt: RttEstimator,
    pending_downlink: VecDeque<Bytes>,
    outstanding_read_credits: usize,
    buf: SendQueue,
    host_eof: bool,
    // Set when a 1-byte zero-window persist probe was sent at `nxt` without
    // advancing `nxt`, allowing an ACK of `nxt + 1` if the guest accepts it.
    persist_probe_sent: bool,
    timer: SendTimer,
}

impl SendState {
    pub fn new(syn: &PendingSyn, iss: Seq, mss: Mss, now: Duration) -> Self {
        let nxt = iss.add(1);
        Self {
            peer_wscale: syn.syn_options.wscale,
            una: iss,
            nxt,
            wnd: u32::from(syn.peer_wnd),
            wl1: syn.syn_seq,
            wl2: iss,
            cc: CongestionControl::new(mss),
            rtt: RttEstimator::new(nxt, now),
            pending_downlink: VecDeque::new(),
            outstanding_read_credits: 0,
            buf: SendQueue::default(),
            host_eof: false,
            persist_probe_sent: false,
            timer: SendTimer::Retransmit { at: now.saturating_add(INITIAL_RTO) },
        }
    }

    pub const fn una(&self) -> Seq {
        self.una
    }

    pub const fn nxt(&self) -> Seq {
        self.nxt
    }

    pub fn max_ackable(&self) -> Seq {
        if self.persist_probe_sent && !self.buf.is_empty() { self.nxt.add(1) } else { self.nxt }
    }

    pub fn has_buffered_data(&self) -> bool {
        !self.buf.is_empty()
    }

    pub const fn mark_persist_probe_sent(&mut self) {
        self.persist_probe_sent = true;
    }

    pub const fn mss(&self) -> Mss {
        self.cc.mss()
    }

    pub const fn timer(&self) -> SendTimer {
        self.timer
    }

    pub const fn queue(&self) -> &SendQueue {
        &self.buf
    }

    pub fn has_unacked(&self) -> bool {
        self.una != self.nxt
    }

    pub fn data_in_flight(&self, is_syn_received: bool, unacked_fin: bool) -> usize {
        if is_syn_received {
            return 0;
        }
        let seq_in_flight = self.nxt.wrapping_diff(self.una) as usize;
        seq_in_flight.saturating_sub(usize::from(unacked_fin))
    }

    pub fn effective_window(&self) -> usize {
        self.cc.effective_window(self.wnd)
    }

    pub fn push_host_data(&mut self, data: Bytes) -> Result<(), DropReason> {
        if self.host_eof || self.outstanding_read_credits == 0 || data.len() > TCP_CHUNK_SIZE {
            return Err(DropReason::InvalidHostEvent);
        }
        self.outstanding_read_credits -= 1;
        self.pending_downlink.push_back(data);
        Ok(())
    }

    pub const fn mark_host_eof(&mut self) {
        self.host_eof = true;
    }

    pub const fn clear_rtt_sample(&mut self) {
        self.rtt.clear_sample();
    }

    pub const fn clear_timer(&mut self) {
        self.timer = SendTimer::Idle;
        self.persist_probe_sent = false;
    }

    pub fn rearm_retransmit_timer(&mut self, now: Duration) {
        self.timer = SendTimer::Retransmit { at: now.saturating_add(self.rtt.current_rto()) };
    }

    pub fn on_handshake_ack(
        &mut self,
        key: TcpFlowKey,
        seg: &InboundSegment,
        ack: Seq,
        now: Duration,
        actions: &mut Vec<HostAction>,
    ) {
        self.rtt.record(ack, now);
        self.rtt.on_syn_timeout_complete();
        self.rtt.reset_backoff();
        self.una = ack;
        self.wnd = WindowScale::scale_opt(self.peer_wscale, seg.window);
        self.wl1 = seg.seq;
        self.wl2 = ack;
        self.timer = SendTimer::Idle;
        self.outstanding_read_credits =
            self.outstanding_read_credits.saturating_add(TCP_INITIAL_READ_CREDITS);
        actions.push(HostAction::Tcp(TcpAction::GrantReadCredits {
            key,
            chunks: TCP_INITIAL_READ_CREDITS,
        }));
    }

    fn update_window(&mut self, seq: Seq, ack: Seq, raw_wnd: u16) -> u32 {
        let old = self.wnd;
        if self.wl1.is_before(seq) || (self.wl1 == seq && self.wl2.is_at_or_before(ack)) {
            self.wnd = WindowScale::scale_opt(self.peer_wscale, raw_wnd);
            self.wl1 = seq;
            self.wl2 = ack;
        }
        old
    }

    /// Processes a cumulative ACK strictly after `una`. Returns `true` when it
    /// also acknowledges an outstanding FIN.
    pub fn on_new_ack(
        &mut self,
        now: Duration,
        seg: &InboundSegment,
        ack: Seq,
        unacked_fin: bool,
    ) -> bool {
        self.persist_probe_sent = false;
        let recorded_rtt = self.rtt.record(ack, now);
        let acked = ack.wrapping_diff(self.una) as usize;
        if ack.is_after(self.nxt) {
            debug_assert_eq!(acked, 1);
            self.nxt = ack;
        }
        let in_flight = self.data_in_flight(false, unacked_fin);
        let acked_data = acked.min(in_flight);
        self.buf.drain_front(acked_data);
        let acked_fin = acked > acked_data && unacked_fin;
        self.una = ack;
        let _ = self.update_window(seg.seq, ack, seg.window);
        let partial_recovery = self.cc.on_ack(ack, acked_data, in_flight - acked_data);
        if partial_recovery {
            self.rtt.clear_sample();
        }
        // Karn's algorithm (RFC 6298 section 5.5): keep the backed-off RTO after a
        // retransmission until an unambiguous RTT sample is measured on fresh data.
        if recorded_rtt {
            self.rtt.reset_backoff();
        }
        self.timer = if self.has_unacked() {
            SendTimer::Retransmit { at: now.saturating_add(self.rtt.current_rto()) }
        } else {
            SendTimer::Idle
        };
        acked_fin
    }

    pub fn on_dup_ack(&mut self, now: Duration, seg: &InboundSegment, ack: Seq, unacked_fin: bool) {
        let old_wnd = self.update_window(seg.seq, ack, seg.window);
        if self.wnd > 0 && matches!(self.timer, SendTimer::Persist { .. }) {
            self.timer = SendTimer::Idle;
        }
        let pure_ack = seg.payload_len() == 0 && !seg.is_fin();
        if pure_ack
            && self.has_unacked()
            && old_wnd == self.wnd
            && self.cc.on_dup_ack(self.nxt, self.data_in_flight(false, unacked_fin))
        {
            self.rtt.clear_sample();
            self.timer = SendTimer::Retransmit { at: now.saturating_add(self.rtt.current_rto()) };
        }
    }

    pub fn take_fast_retransmit(&mut self) -> bool {
        self.cc.take_fast_retransmit()
    }

    pub const fn next_timeout_retransmit(&self) -> Option<RetransmitWindow> {
        self.cc.next_timeout_retransmit()
    }

    pub const fn advance_timeout_retransmit(&mut self, new_next: Seq) {
        self.cc.advance_timeout_retransmit(new_next);
    }

    pub fn on_rto_timeout(&mut self, now: Duration, is_syn_received: bool, unacked_fin: bool) {
        self.persist_probe_sent = false;
        let recover_target = (!is_syn_received).then_some(self.nxt);
        self.cc.on_timeout(
            self.data_in_flight(is_syn_received, unacked_fin),
            self.una,
            recover_target,
        );
        let rto = self.rtt.on_timeout();
        self.timer = SendTimer::Retransmit { at: now.saturating_add(rto) };
    }

    pub fn stage_downlink(&mut self, key: TcpFlowKey, actions: &mut Vec<HostAction>) {
        let mut released_credits = 0usize;
        while self.buf.len() < TCP_BUFFER_SIZE {
            let Some(mut front) = self.pending_downlink.pop_front() else {
                break;
            };
            let space = TCP_BUFFER_SIZE - self.buf.len();
            if front.len() <= space {
                self.buf.push(front);
                released_credits += 1;
            } else {
                let take = front.split_to(space);
                self.buf.push(take);
                self.pending_downlink.push_front(front);
                break;
            }
        }
        if released_credits > 0 {
            self.outstanding_read_credits =
                self.outstanding_read_credits.saturating_add(released_credits);
            actions.push(HostAction::Tcp(TcpAction::GrantReadCredits {
                key,
                chunks: released_credits,
            }));
        }
    }

    /// Returns the slice and FIN/PSH metadata for the next fresh data segment.
    pub fn next_new_segment(&self, unacked_fin: bool, fin_sent: bool) -> Option<PendingSegment> {
        let in_flight = self.data_in_flight(false, unacked_fin);
        let unsent = self.buf.len().saturating_sub(in_flight);
        let avail = self.effective_window().saturating_sub(in_flight);
        let len = unsent.min(avail).min(self.cc.mss().as_usize());
        if len == 0 {
            return None;
        }
        let end_of_buf = in_flight + len == self.buf.len();
        let piggy_fin = end_of_buf && len < avail && self.has_unsent_fin(fin_sent);
        Some(PendingSegment { offset: in_flight, len, end_of_buf, piggy_fin })
    }

    fn has_unsent_fin(&self, fin_sent: bool) -> bool {
        self.host_eof && self.pending_downlink.is_empty() && !fin_sent
    }

    pub fn should_send_fin(&self, unacked_fin: bool, fin_sent: bool) -> bool {
        let in_flight = self.data_in_flight(false, unacked_fin);
        self.has_unsent_fin(fin_sent)
            && in_flight == self.buf.len()
            && self.effective_window() > in_flight
    }

    pub fn on_new_sent(&mut self, seq_len: usize, now: Duration) {
        self.persist_probe_sent = false;
        self.nxt = self.nxt.add_usize(seq_len);
        self.rtt.arm_sample(self.nxt, now);
        if !matches!(self.timer, SendTimer::Retransmit { .. }) {
            self.timer = SendTimer::Retransmit { at: now.saturating_add(self.rtt.current_rto()) };
        }
    }

    pub fn needs_persist(&self, fin_sent: bool) -> bool {
        !self.has_unacked()
            && self.wnd == 0
            && (!self.buf.is_empty() || self.has_unsent_fin(fin_sent))
    }

    pub const fn arm_persist_if_unarmed(&mut self, now: Duration) {
        if !matches!(self.timer, SendTimer::Persist { .. }) {
            let delay = self.rtt.base_rto();
            self.timer = SendTimer::Persist { at: now.saturating_add(delay), delay };
        }
    }

    pub fn advance_persist(&mut self, now: Duration, delay: Duration) {
        let next_delay = delay.saturating_mul(2).clamp(MIN_RTO, MAX_RTO);
        self.timer = SendTimer::Persist { at: now.saturating_add(next_delay), delay: next_delay };
    }

    pub const fn clear_persist(&mut self) {
        if matches!(self.timer, SendTimer::Persist { .. }) {
            self.timer = SendTimer::Idle;
        }
    }

    pub fn debug_assert_invariants(
        &self,
        is_syn_received: bool,
        unacked_fin: bool,
        terminal: bool,
    ) {
        debug_assert!(self.data_in_flight(is_syn_received, unacked_fin) <= self.buf.len());
        debug_assert!(self.nxt.wrapping_diff(self.una) <= (TCP_BUFFER_SIZE as u32) + 1);
        debug_assert!(!self.persist_probe_sent || (self.una == self.nxt && !self.buf.is_empty()));
        let expected_credits = if is_syn_received { 0 } else { TCP_INITIAL_READ_CREDITS };
        debug_assert_eq!(
            self.pending_downlink.len() + self.outstanding_read_credits,
            expected_credits
        );
        self.cc.debug_assert_invariants(self.una, self.nxt);
        if terminal {
            debug_assert!(matches!(self.timer, SendTimer::Idle));
        }
    }
}
