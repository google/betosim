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

//! Per-connection TCP state machine implementing RFC 9293 segment processing and timers.

use std::time::Duration;

use bytes::Bytes;
use netsim_packets::{IPV6_MIN_MTU, Ipv6Header, MAX_ETHERNET_IP_MTU, MacAddr, TcpHeader};

use super::{
    DEFAULT_MSS_V4, MAX_MSS_V4, MAX_RTO, TCP_HANDSHAKE_TIMEOUT,
    congestion_control::{RetransmitWindow, SendTimer},
    frame::{
        InboundKind, InboundSegment, OutboundFrame, OutboundKind, ParsedSynOptions, PayloadRef,
        ResetTarget, SynOptions, TxCtx,
    },
    recv::{RecvState, UplinkDrainPolicy},
    send::{PendingSegment, SendState},
    seq::{Mss, Seq},
};
use crate::{
    actions::{QuotedPacket, SocketPair, TcpFlowKey},
    stats::DropReason,
};

/// RFC 9293 section 3.7.1 default IPv6 MSS (`1280 - 40 - 20`) when the peer omits the MSS option.
pub const DEFAULT_MSS_V6: u16 = (IPV6_MIN_MTU - Ipv6Header::LEN - TcpHeader::LEN) as u16;
pub const MAX_MSS_V6: u16 = (MAX_ETHERNET_IP_MTU - Ipv6Header::LEN - TcpHeader::LEN) as u16;
// Matches RFC 6298 section 2.5 MAX_RTO (60 s), the slowest zero-window probe spacing.
const TCP_KEEP_ALIVE: Duration = MAX_RTO;
// 4x the 60 s probe spacing (240 s, matching UDP_IDLE_TIMEOUT and above RFC 9293
// section 3.8.3's 100 s minimum) so at least three probes fit before closing.
const TCP_ESTABLISHED_TIMEOUT: Duration = Duration::from_secs(4 * TCP_KEEP_ALIVE.as_secs());
// Deliberate single-hop deviation: brief 10 ms grace window for back-to-back
// duplicate FINs so reused-port bursts do not stall behind a multi-second
// TIME-WAIT on the virtual link.
const TIME_WAIT_DURATION: Duration = Duration::from_millis(10);

pub struct PendingSyn {
    pub key: TcpFlowKey,
    pub guest_mac: MacAddr,
    pub syn_seq: Seq,
    pub syn_rst_ack: Seq,
    pub syn_options: ParsedSynOptions,
    pub peer_wnd: u16,
    pub offending_l3: QuotedPacket,
    pub expires_at: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TcpState {
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait { reap_at: Duration, force_reap_at: Duration },
    Closed { force_reap_at: Duration },
}

impl TcpState {
    const fn guest_fin_received(self) -> bool {
        matches!(
            self,
            Self::CloseWait
                | Self::Closing
                | Self::LastAck
                | Self::TimeWait { .. }
                | Self::Closed { .. }
        )
    }

    const fn fin_sent(self) -> bool {
        matches!(
            self,
            Self::FinWait1
                | Self::FinWait2
                | Self::Closing
                | Self::LastAck
                | Self::TimeWait { .. }
                | Self::Closed { .. }
        )
    }

    const fn fin_acked(self) -> bool {
        matches!(self, Self::FinWait2 | Self::TimeWait { .. } | Self::Closed { .. })
    }

    const fn unacked_fin(self) -> bool {
        self.fin_sent() && !self.fin_acked()
    }

    const fn is_terminal(self) -> bool {
        matches!(self, Self::TimeWait { .. } | Self::Closed { .. })
    }

    const fn can_send_data(self) -> bool {
        matches!(self, Self::Established | Self::CloseWait)
    }

    const fn sends_keepalive(self) -> bool {
        matches!(self, Self::Established | Self::CloseWait | Self::FinWait2)
    }

    fn timeout_duration(self) -> Duration {
        if self == Self::SynReceived { TCP_HANDSHAKE_TIMEOUT } else { TCP_ESTABLISHED_TIMEOUT }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SessionStep {
    Keep,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerKind {
    Reap,
    ForceReap,
    IdleTimeout,
    Retransmit,
    Persist { delay: Duration },
    KeepAlive,
}

#[derive(Clone, Copy)]
struct ActiveTimer {
    kind: TimerKind,
    at: Duration,
}

#[derive(Clone, Copy)]
enum EmitPayload {
    Empty,
    SendRange { offset: usize, len: usize },
}

enum ControlStep {
    Continue,
    Done(SessionStep),
}

pub struct TcpSession {
    pub key: TcpFlowKey,
    pub guest_mac: MacAddr,
    state: TcpState,
    local_mss: u16,
    send: SendState,
    recv: RecvState,
    last_rx_at: Duration,
    last_keepalive_at: Duration,
}

impl TcpSession {
    pub fn new(syn: &PendingSyn, iss: Seq, now: Duration) -> Self {
        let is_v4 = matches!(syn.key.pair, SocketPair::V4 { .. });
        let (local_mss, default_mss) =
            if is_v4 { (MAX_MSS_V4, DEFAULT_MSS_V4) } else { (MAX_MSS_V6, DEFAULT_MSS_V6) };
        let mss = Mss::negotiate(syn.syn_options.mss, default_mss, local_mss);
        let peer_wscale = syn.syn_options.wscale;
        Self {
            key: syn.key,
            guest_mac: syn.guest_mac,
            state: TcpState::SynReceived,
            local_mss,
            send: SendState::new(syn, iss, mss, now),
            recv: RecvState::new(syn.syn_seq, peer_wscale),
            last_rx_at: now,
            last_keepalive_at: now,
        }
    }

    pub const fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }

    pub fn push_host_data(&mut self, data: Bytes) -> Result<(), DropReason> {
        if self.state.is_terminal() {
            return Err(DropReason::InvalidHostEvent);
        }
        self.send.push_host_data(data)
    }

    pub const fn on_host_eof(&mut self) {
        self.send.mark_host_eof();
    }

    pub const fn on_write_ready(&mut self) {
        self.recv.on_write_ready();
    }

    pub fn emit_reset(&self, tx: &mut TxCtx<'_, '_, '_>) {
        tx.emit_rst(&ResetTarget {
            pair: self.key.pair,
            dst_mac: self.guest_mac,
            seq: self.send.nxt(),
            // Include RCV.NXT so guests still in SYN-SENT accept the RST (RFC 9293 section 3.10.7.3).
            ack: Some(self.recv.nxt()),
        });
    }

    pub fn emit_syn_ack(&mut self, tx: &mut TxCtx<'_, '_, '_>) -> bool {
        let options = SynOptions { mss: self.local_mss, wscale: self.recv.wscale() };
        self.emit(tx, OutboundKind::Syn { options }, self.send.una(), EmitPayload::Empty)
    }

    /// Returns all currently armed timers in firing-priority order. Both
    /// [`Self::next_deadline`] and [`Self::pump`] read exclusively from here.
    fn active_timers(&self) -> [Option<ActiveTimer>; 2] {
        match self.state {
            TcpState::Closed { force_reap_at } => {
                let timer = if self.recv.is_drained() {
                    ActiveTimer { kind: TimerKind::Reap, at: Duration::ZERO }
                } else {
                    ActiveTimer { kind: TimerKind::ForceReap, at: force_reap_at }
                };
                return [Some(timer), None];
            }
            TcpState::TimeWait { reap_at, force_reap_at } => {
                let timer = if self.recv.is_drained() {
                    ActiveTimer { kind: TimerKind::Reap, at: reap_at.min(force_reap_at) }
                } else {
                    ActiveTimer { kind: TimerKind::ForceReap, at: force_reap_at }
                };
                return [Some(timer), None];
            }
            TcpState::SynReceived
            | TcpState::Established
            | TcpState::FinWait1
            | TcpState::FinWait2
            | TcpState::CloseWait
            | TcpState::Closing
            | TcpState::LastAck => {}
        }
        let idle = ActiveTimer {
            kind: TimerKind::IdleTimeout,
            at: self.last_rx_at.saturating_add(self.state.timeout_duration()),
        };
        let secondary = match self.send.timer() {
            SendTimer::Retransmit { at } => Some(ActiveTimer { kind: TimerKind::Retransmit, at }),
            SendTimer::Persist { at, delay } => {
                Some(ActiveTimer { kind: TimerKind::Persist { delay }, at })
            }
            SendTimer::Idle if self.state.sends_keepalive() && !self.send.has_unacked() => {
                Some(ActiveTimer {
                    kind: TimerKind::KeepAlive,
                    at: self.last_keepalive_at.max(self.last_rx_at).saturating_add(TCP_KEEP_ALIVE),
                })
            }
            SendTimer::Idle => None,
        };
        [Some(idle), secondary]
    }

    fn due_timer(&self, now: Duration) -> Option<TimerKind> {
        self.active_timers()
            .into_iter()
            .flatten()
            .find_map(|timer| (now >= timer.at).then_some(timer.kind))
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        self.active_timers().into_iter().flatten().map(|timer| timer.at).min()
    }

    const fn enter_time_wait(&mut self, now: Duration) {
        let force_reap_at = match self.state {
            TcpState::TimeWait { force_reap_at, .. } => force_reap_at,
            TcpState::SynReceived
            | TcpState::Established
            | TcpState::FinWait1
            | TcpState::FinWait2
            | TcpState::CloseWait
            | TcpState::Closing
            | TcpState::LastAck
            | TcpState::Closed { .. } => now.saturating_add(TCP_ESTABLISHED_TIMEOUT),
        };
        self.state =
            TcpState::TimeWait { reap_at: now.saturating_add(TIME_WAIT_DURATION), force_reap_at };
        self.send.clear_timer();
    }

    const fn enter_closed(&mut self, now: Duration) {
        self.state =
            TcpState::Closed { force_reap_at: now.saturating_add(TCP_ESTABLISHED_TIMEOUT) };
        self.send.clear_timer();
    }

    fn mark_fin_sent(&mut self) {
        self.state =
            if self.state == TcpState::CloseWait { TcpState::LastAck } else { TcpState::FinWait1 };
    }

    const fn touch_rx(&mut self, now: Duration) {
        self.last_rx_at = now;
        self.last_keepalive_at = now;
    }

    pub const fn is_syn_received(&self) -> bool {
        matches!(self.state, TcpState::SynReceived)
    }

    pub fn time_wait_reap_at(&self) -> Option<Duration> {
        match self.state {
            TcpState::TimeWait { reap_at, force_reap_at }
                if self.recv.is_drained() && !self.recv.ack_needed() =>
            {
                Some(reap_at.min(force_reap_at))
            }
            _ => None,
        }
    }

    /// Processes an inbound guest segment (RFC 9293 section 3.10.7.4).
    pub fn on_segment(
        &mut self,
        seg: &InboundSegment,
        raw_l3: &Bytes,
        tx: &mut TxCtx<'_, '_, '_>,
    ) -> SessionStep {
        if self.state == TcpState::SynReceived {
            let syn_step = self.on_syn_received(seg, tx);
            if let ControlStep::Done(step) = syn_step {
                return step;
            }
        }
        let rcv_wnd = self.recv.advertised_window();
        if !self.check_sequence(seg, rcv_wnd, tx.now()) {
            return SessionStep::Keep;
        }
        let ctrl_step = self.handle_rst_and_syn(seg);
        if let ControlStep::Done(step) = ctrl_step {
            return step;
        }
        if !self.handle_ack(seg, tx.now()) {
            return SessionStep::Keep;
        }
        self.handle_payload_and_fin(seg, raw_l3, rcv_wnd, tx);
        self.debug_assert_invariants();
        SessionStep::Keep
    }

    /// Handles segments arriving while in `SYN-RECEIVED` (RFC 9293 section 3.10.7.4).
    fn on_syn_received(&mut self, seg: &InboundSegment, tx: &mut TxCtx<'_, '_, '_>) -> ControlStep {
        let rcv_wnd = self.recv.current_right_window();
        match seg.kind {
            InboundKind::Rst => {
                let step = if self.recv.accepts(rcv_wnd, seg.seq, 0) {
                    SessionStep::Close
                } else {
                    SessionStep::Keep
                };
                return ControlStep::Done(step);
            }
            InboundKind::Syn { .. } => {
                if seg.ack.is_none() && seg.seq.add(1) == self.recv.nxt() {
                    self.send.clear_rtt_sample();
                    if self.emit_syn_ack(tx) {
                        tx.core.stats.record_tcp_retransmit();
                        self.send.rearm_retransmit_timer(tx.now());
                    }
                } else {
                    // RFC 9293 section 3.10.7.4 / RFC 5961 section 4.2: out-of-window and
                    // unexpected in-window SYN/SYN-ACK elicit a challenge ACK rather than RST.
                    self.recv.request_ack();
                }
                return ControlStep::Done(SessionStep::Keep);
            }
            InboundKind::Data | InboundKind::Fin => {}
        }
        let Some(ack) = seg.ack else {
            return ControlStep::Done(SessionStep::Keep);
        };
        if !self.recv.accepts(rcv_wnd, seg.seq, seg.seg_len()) {
            self.recv.request_ack();
            return ControlStep::Done(SessionStep::Keep);
        }
        if ack != self.send.nxt() {
            tx.emit_rst(&ResetTarget {
                pair: self.key.pair,
                dst_mac: self.guest_mac,
                seq: ack,
                ack: None,
            });
            return ControlStep::Done(SessionStep::Keep);
        }
        let now = tx.now();
        self.send.on_handshake_ack(self.key, seg, ack, now, tx.core.actions);
        self.touch_rx(now);
        self.state = TcpState::Established;
        ControlStep::Continue
    }

    /// Step 1 of RFC 9293 section 3.10.7.4: sequence number acceptability check.
    fn check_sequence(&mut self, seg: &InboundSegment, rcv_wnd: u32, now: Duration) -> bool {
        let seg_len = if seg.kind == InboundKind::Rst { 0 } else { seg.seg_len() };
        if self.recv.accepts(rcv_wnd, seg.seq, seg_len) {
            return true;
        }
        if seg.kind != InboundKind::Rst
            && self.recv.is_probe(rcv_wnd, seg.seq, seg_len)
            && seg.ack.is_some_and(|a| {
                a.is_at_or_after(self.send.una()) && a.is_at_or_before(self.send.max_ackable())
            })
        {
            self.touch_rx(now);
        }
        if seg.kind != InboundKind::Rst {
            self.recv.request_ack();
            if matches!(self.state, TcpState::TimeWait { .. }) && seg.is_fin() {
                self.enter_time_wait(now);
            }
        }
        false
    }

    /// Steps 2 and 4 of RFC 9293 section 3.10.7.4: RST and in-window SYN checks.
    const fn handle_rst_and_syn(&mut self, seg: &InboundSegment) -> ControlStep {
        match seg.kind {
            InboundKind::Rst => {
                let step =
                    if self.state.is_terminal() { SessionStep::Keep } else { SessionStep::Close };
                ControlStep::Done(step)
            }
            InboundKind::Syn { .. } => {
                self.recv.request_ack();
                ControlStep::Done(SessionStep::Keep)
            }
            InboundKind::Data | InboundKind::Fin => ControlStep::Continue,
        }
    }

    /// Step 5 of RFC 9293 section 3.10.7.4: ACK validation, window update, and FIN ACK.
    fn handle_ack(&mut self, seg: &InboundSegment, now: Duration) -> bool {
        let Some(ack) = seg.ack else {
            return false;
        };
        if ack.is_after(self.send.max_ackable()) {
            self.recv.request_ack();
            return false;
        }
        if ack.is_at_or_after(self.send.una()) {
            self.touch_rx(now);
        }
        let unacked_fin = self.state.unacked_fin();
        if self.send.una().is_before(ack) {
            if self.send.on_new_ack(now, seg, ack, unacked_fin) {
                match self.state {
                    TcpState::FinWait1 => self.state = TcpState::FinWait2,
                    TcpState::Closing => self.enter_time_wait(now),
                    TcpState::LastAck => self.enter_closed(now),
                    TcpState::SynReceived
                    | TcpState::Established
                    | TcpState::FinWait2
                    | TcpState::CloseWait
                    | TcpState::TimeWait { .. }
                    | TcpState::Closed { .. } => {}
                }
            }
        } else if ack == self.send.una() {
            self.send.on_dup_ack(now, seg, ack, unacked_fin);
        }
        true
    }

    /// Steps 7 and 8 of RFC 9293 section 3.10.7.4: segment payload and FIN delivery.
    fn handle_payload_and_fin(
        &mut self,
        seg: &InboundSegment,
        raw_l3: &Bytes,
        rcv_wnd: u32,
        tx: &mut TxCtx<'_, '_, '_>,
    ) {
        let now = tx.now();
        if self.state.guest_fin_received() {
            if seg.is_fin() {
                self.recv.request_ack();
                if matches!(self.state, TcpState::TimeWait { .. }) {
                    self.enter_time_wait(now);
                }
            }
            return;
        }
        if self.recv.ingest(seg, raw_l3, rcv_wnd, tx.core.stats) {
            self.touch_rx(now);
        }
        if !self.recv.take_ready_fin() {
            return;
        }
        match self.state {
            TcpState::Established => self.state = TcpState::CloseWait,
            TcpState::FinWait1 => self.state = TcpState::Closing,
            TcpState::FinWait2 => self.enter_time_wait(now),
            TcpState::SynReceived
            | TcpState::CloseWait
            | TcpState::Closing
            | TcpState::LastAck
            | TcpState::TimeWait { .. }
            | TcpState::Closed { .. } => {}
        }
    }

    fn emit(
        &mut self,
        tx: &mut TxCtx<'_, '_, '_>,
        kind: OutboundKind,
        seq: Seq,
        payload: EmitPayload,
    ) -> bool {
        let is_syn = matches!(kind, OutboundKind::Syn { .. });
        let window = self.recv.preview_header_window(is_syn);
        let payload_ref = match payload {
            EmitPayload::Empty => PayloadRef::Empty,
            EmitPayload::SendRange { offset, len } => {
                PayloadRef::SendRange { buf: self.send.queue(), offset, len }
            }
        };
        let frame = OutboundFrame {
            pair: self.key.pair,
            dst_mac: self.guest_mac,
            seq,
            ack: Some(self.recv.nxt()),
            window,
            kind,
            payload: payload_ref,
        };
        if !tx.emit_tcp_frame(&frame) {
            return false;
        }
        self.recv.commit_header_window(window, is_syn);
        if !is_syn {
            self.recv.on_advancing_ack_emitted();
        }
        true
    }

    fn emit_fin_only(&mut self, tx: &mut TxCtx<'_, '_, '_>, seq: Seq) -> bool {
        self.emit(tx, OutboundKind::Fin { psh: false }, seq, EmitPayload::Empty)
    }

    fn emit_probe(&mut self, tx: &mut TxCtx<'_, '_, '_>) {
        let _ = self.emit(
            tx,
            OutboundKind::Data { psh: false },
            self.send.nxt().sub(1),
            EmitPayload::Empty,
        );
    }

    // RFC 9293 section 3.8.6.1: probe a zero window with 1 byte of unsent data
    // when available so strict guests acknowledge or reopen; fall back to an
    // empty probe at SND.NXT - 1 when only an unsent FIN is pending.
    fn emit_persist_probe(&mut self, tx: &mut TxCtx<'_, '_, '_>) {
        if self.send.has_buffered_data() {
            if self.emit(
                tx,
                OutboundKind::Data { psh: false },
                self.send.nxt(),
                EmitPayload::SendRange { offset: 0, len: 1 },
            ) {
                self.send.mark_persist_probe_sent();
            }
        } else {
            self.emit_probe(tx);
        }
    }

    fn emit_ack(&mut self, tx: &mut TxCtx<'_, '_, '_>) -> bool {
        let was_ack_needed = self.recv.ack_needed();
        if !was_ack_needed {
            return false;
        }
        let frame = OutboundFrame {
            pair: self.key.pair,
            dst_mac: self.guest_mac,
            seq: self.send.nxt(),
            ack: Some(self.recv.nxt()),
            window: self.recv.preview_header_window(false),
            kind: OutboundKind::Data { psh: false },
            payload: PayloadRef::Empty,
        };
        if !tx.emit_tcp_frame(&frame) {
            return false;
        }
        self.recv.commit_header_window(frame.window, false);
        self.recv.on_pure_ack_emitted();
        true
    }

    fn emit_unacked_at(
        &mut self,
        offset: usize,
        max_len: usize,
        tx: &mut TxCtx<'_, '_, '_>,
    ) -> usize {
        let unacked_fin = self.state.unacked_fin();
        let in_flight = self.send.data_in_flight(self.state == TcpState::SynReceived, unacked_fin);
        if offset < in_flight {
            let len = (in_flight - offset).min(max_len).min(self.send.mss().as_usize());
            if len == 0 {
                return 0;
            }
            let piggy_fin = offset + len == in_flight && unacked_fin && len < max_len;
            let kind = if piggy_fin {
                OutboundKind::Fin { psh: true }
            } else {
                OutboundKind::Data { psh: true }
            };
            let seq = self.send.una().add_usize(offset);
            if !self.emit(tx, kind, seq, EmitPayload::SendRange { offset, len }) {
                return 0;
            }
            len + usize::from(piggy_fin)
        } else if unacked_fin && offset == in_flight && max_len > 0 {
            usize::from(self.emit_fin_only(tx, self.send.una().add_usize(in_flight)))
        } else {
            0
        }
    }

    /// Drains uplink data, runs due timers, transmits downlink data, and flushes ACKs.
    pub fn pump(&mut self, tx: &mut TxCtx<'_, '_, '_>) -> SessionStep {
        let announce_window = !self.state.guest_fin_received()
            && self.state != TcpState::SynReceived
            && !self.state.is_terminal();
        self.recv.drain_uplink(
            self.key,
            UplinkDrainPolicy {
                announce_window,
                guest_fin_received: self.state.guest_fin_received(),
                mss: self.send.mss(),
            },
            tx.core.actions,
        );

        if self.state.is_terminal() {
            return self.pump_terminal(tx);
        }
        if self.due_timer(tx.now()) == Some(TimerKind::IdleTimeout) {
            tx.core.stats.record_tcp_timeout();
            if self.state != TcpState::SynReceived {
                self.emit_reset(tx);
            }
            return SessionStep::Close;
        }

        let rto_fired = self.run_retransmit(tx);
        self.transmit_timeout_retransmits(rto_fired, tx);
        if self.state.can_send_data() {
            self.send.stage_downlink(self.key, tx.core.actions);
            self.transmit_downlink(tx);
        }
        while self.recv.ack_needed() {
            if !self.emit_ack(tx) {
                break;
            }
        }
        self.sync_persist_and_keepalive(tx);
        self.debug_assert_invariants();
        SessionStep::Keep
    }

    fn pump_terminal(&mut self, tx: &mut TxCtx<'_, '_, '_>) -> SessionStep {
        if self.recv.ack_needed() {
            let _ = self.emit_ack(tx);
        }
        match self.due_timer(tx.now()) {
            Some(TimerKind::Reap) => SessionStep::Close,
            Some(TimerKind::ForceReap) => {
                tx.core.stats.record_tcp_timeout();
                SessionStep::Close
            }
            _ => SessionStep::Keep,
        }
    }

    fn run_retransmit(&mut self, tx: &mut TxCtx<'_, '_, '_>) -> bool {
        if self.send.take_fast_retransmit() {
            if self.emit_unacked_at(0, self.send.mss().as_usize(), tx) > 0 {
                tx.core.stats.record_tcp_retransmit();
            }
            return false;
        }
        if self.due_timer(tx.now()) != Some(TimerKind::Retransmit) {
            return false;
        }
        let is_syn_received = self.state == TcpState::SynReceived;
        if !is_syn_received && !self.send.has_unacked() {
            self.send.clear_timer();
            return false;
        }
        self.send.on_rto_timeout(tx.now(), is_syn_received, self.state.unacked_fin());
        if is_syn_received {
            if self.emit_syn_ack(tx) {
                tx.core.stats.record_tcp_retransmit();
            }
            false
        } else {
            true
        }
    }

    fn transmit_timeout_retransmits(&mut self, mut force_one: bool, tx: &mut TxCtx<'_, '_, '_>) {
        let mss = self.send.mss().as_usize();
        let effective_wnd = self.send.effective_window();
        while let Some(RetransmitWindow { next: next_retx, recover }) =
            self.send.next_timeout_retransmit()
        {
            let snd_una = self.send.una();
            let snd_nxt = self.send.nxt();
            let cur = if next_retx.is_before(snd_una) { snd_una } else { next_retx };
            let limit = if recover.is_before(snd_nxt) { recover } else { snd_nxt };
            if !cur.is_before(limit) {
                break;
            }
            let offset = cur.wrapping_diff(snd_una) as usize;
            let fresh = snd_nxt.wrapping_diff(limit) as usize;
            let remaining = limit.wrapping_diff(cur) as usize;
            let avail = effective_wnd.saturating_sub(offset.saturating_add(fresh));
            let max_len = if force_one { avail.max(mss) } else { avail }.min(remaining);
            let sent = self.emit_unacked_at(offset, max_len, tx);
            if sent == 0 {
                break;
            }
            tx.core.stats.record_tcp_retransmit();
            self.send.advance_timeout_retransmit(cur.add_usize(sent));
            force_one = false;
        }
    }

    fn transmit_downlink(&mut self, tx: &mut TxCtx<'_, '_, '_>) {
        let now = tx.now();
        while let Some(PendingSegment { offset, len, end_of_buf, piggy_fin }) =
            self.send.next_new_segment(self.state.unacked_fin(), self.state.fin_sent())
        {
            let kind = if piggy_fin {
                OutboundKind::Fin { psh: end_of_buf }
            } else {
                OutboundKind::Data { psh: end_of_buf }
            };
            if !self.emit(tx, kind, self.send.nxt(), EmitPayload::SendRange { offset, len }) {
                break;
            }
            self.send.on_new_sent(len + usize::from(piggy_fin), now);
            if piggy_fin {
                self.mark_fin_sent();
                break;
            }
        }
        if self.send.should_send_fin(self.state.unacked_fin(), self.state.fin_sent())
            && self.emit_fin_only(tx, self.send.nxt())
        {
            self.send.on_new_sent(1, now);
            self.mark_fin_sent();
        }
    }

    fn sync_persist_and_keepalive(&mut self, tx: &mut TxCtx<'_, '_, '_>) {
        let now = tx.now();
        if self.state.can_send_data() && self.send.needs_persist(self.state.fin_sent()) {
            if let Some(TimerKind::Persist { delay }) = self.due_timer(now) {
                self.emit_persist_probe(tx);
                self.send.advance_persist(now, delay);
            } else {
                self.send.arm_persist_if_unarmed(now);
            }
            return;
        }
        self.send.clear_persist();
        if self.due_timer(now) == Some(TimerKind::KeepAlive) {
            self.emit_probe(tx);
            self.last_keepalive_at = now;
        }
    }

    fn debug_assert_invariants(&self) {
        self.send.debug_assert_invariants(
            self.state == TcpState::SynReceived,
            self.state.unacked_fin(),
            self.state.is_terminal(),
        );
    }
}
