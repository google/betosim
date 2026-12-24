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

//! TCP flow table, targeted dirty/deadline scheduling, and deterministic ISN generation.

use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
    ops::{Bound, Range},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use netsim_packets::MacAddr;

use super::{
    MAX_PENDING_CONNECTS, MAX_TCP_SESSIONS, TCP_HANDSHAKE_TIMEOUT,
    frame::{
        InboundKind, InboundSegment, ParsedInboundSegment, ResetTarget, TX_FRAME_SLAB_SIZE, TxCtx,
    },
    seq::Seq,
    session::{PendingSyn, SessionStep, TcpSession},
};
use crate::{
    actions::{
        HostAction, IpPair, QuotedPacket, SocketPair, TcpAction, TcpConnectResult, TcpEvent,
        TcpFlowKey,
    },
    core::CoreCtx,
    ip::icmp::{DstUnreachableKind, IcmpErrorKind},
    stats::DropReason,
};

enum TcpFlow {
    Connecting(PendingSyn),
    Active(Box<TcpSession>),
}

impl TcpFlow {
    fn key(&self) -> TcpFlowKey {
        match self {
            Self::Connecting(p) => p.key,
            Self::Active(s) => s.key,
        }
    }

    fn guest_mac(&self) -> MacAddr {
        match self {
            Self::Connecting(p) => p.guest_mac,
            Self::Active(s) => s.guest_mac,
        }
    }

    const fn is_pending_handshake(&self) -> bool {
        match self {
            Self::Connecting(_) => true,
            Self::Active(session) => session.is_syn_received(),
        }
    }

    fn time_wait_reap_at(&self) -> Option<Duration> {
        match self {
            Self::Connecting(_) => None,
            Self::Active(session) => session.time_wait_reap_at(),
        }
    }

    fn next_deadline(&self) -> Option<Duration> {
        match self {
            Self::Connecting(pending) => Some(pending.expires_at),
            Self::Active(session) => session.next_deadline(),
        }
    }
}

struct FlowEntry {
    flow: TcpFlow,
    deadline: Option<Duration>,
}

struct InboundSegmentCtx<'a> {
    guest_mac: MacAddr,
    parsed: ParsedInboundSegment,
    raw_l3: &'a Bytes,
}

/// Manages active and pending TCP flows, pumping only touched or due flows.
pub struct TcpProxy {
    flows: BTreeMap<SocketPair, FlowEntry>,
    dirty: BTreeSet<SocketPair>,
    deadlines: BTreeSet<(Duration, SocketPair)>,
    pending_connects: usize,
    next_generation: u64,
    next_ipv4_id: u16,
    random_seed: u64,
    tx_slab: BytesMut,
}

/// Parsed guest L3 frame slice carrying a TCP segment to [`TcpProxy`].
pub struct InboundTcpPacket<'a> {
    pub guest_mac: MacAddr,
    pub addrs: IpPair,
    pub raw_l3: &'a Bytes,
    pub tcp_range: Range<usize>,
}

impl TcpProxy {
    pub fn new(random_seed: u64) -> Self {
        Self {
            flows: BTreeMap::new(),
            dirty: BTreeSet::new(),
            deadlines: BTreeSet::new(),
            pending_connects: 0,
            next_generation: 0,
            next_ipv4_id: 1,
            random_seed,
            tx_slab: BytesMut::with_capacity(TX_FRAME_SLAB_SIZE),
        }
    }

    fn tx_ctx<'s, 'c, 'a>(&'s mut self, core: &'c mut CoreCtx<'a>) -> TxCtx<'s, 'c, 'a> {
        TxCtx { slab: &mut self.tx_slab, next_ipv4_id: &mut self.next_ipv4_id, core }
    }

    fn insert_flow(&mut self, pair: SocketPair, flow: TcpFlow) {
        let _ = self.remove_flow(&pair);
        if flow.is_pending_handshake() {
            self.pending_connects += 1;
        }
        let deadline = flow.next_deadline();
        if let Some(at) = deadline {
            self.deadlines.insert((at, pair));
        }
        self.flows.insert(pair, FlowEntry { flow, deadline });
    }

    fn remove_flow(&mut self, pair: &SocketPair) -> Option<TcpFlow> {
        let entry = self.flows.remove(pair)?;
        if entry.flow.is_pending_handshake() {
            self.pending_connects = self.pending_connects.saturating_sub(1);
        }
        if let Some(at) = entry.deadline {
            self.deadlines.remove(&(at, *pair));
        }
        self.dirty.remove(pair);
        Some(entry.flow)
    }

    fn sync_deadline(&mut self, pair: SocketPair) {
        let Some(entry) = self.flows.get_mut(&pair) else {
            return;
        };
        let next = entry.flow.next_deadline();
        if next == entry.deadline {
            return;
        }
        if let Some(prev) = entry.deadline {
            self.deadlines.remove(&(prev, pair));
        }
        if let Some(at) = next {
            self.deadlines.insert((at, pair));
        }
        entry.deadline = next;
    }

    fn mark_dirty(&mut self, pair: SocketPair) {
        self.dirty.insert(pair);
    }

    fn active_session_mut(&mut self, key: TcpFlowKey) -> Result<&mut TcpSession, DropReason> {
        match self.flows.get_mut(&key.pair) {
            Some(FlowEntry { flow: TcpFlow::Active(session), .. }) if session.key == key => {
                Ok(session)
            }
            _ => Err(DropReason::StaleHostEvent),
        }
    }

    pub fn handle_guest_segment(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        pkt: InboundTcpPacket<'_>,
    ) -> Result<(), DropReason> {
        let InboundTcpPacket { guest_mac, addrs, raw_l3, tcp_range } = pkt;
        let parsed = InboundSegment::parse(addrs, raw_l3, tcp_range)?;
        let input = InboundSegmentCtx { guest_mac, parsed, raw_l3 };
        let res = match self.flows.get(&input.parsed.pair) {
            Some(entry) if entry.flow.guest_mac() != guest_mac => {
                Err(DropReason::MismatchedGuestMac)
            }
            Some(FlowEntry { flow: TcpFlow::Connecting(_), .. }) => {
                self.on_connecting_segment(ctx, &input)
            }
            Some(FlowEntry { flow: TcpFlow::Active(_), .. }) => self.on_active_segment(ctx, &input),
            None => self.on_unknown_segment(ctx, &input),
        };
        self.debug_assert_invariants();
        res
    }

    fn on_connecting_segment(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        input: &InboundSegmentCtx<'_>,
    ) -> Result<(), DropReason> {
        let ParsedInboundSegment { pair, segment: seg } = &input.parsed;
        let Some(FlowEntry { flow: TcpFlow::Connecting(pending), .. }) = self.flows.get_mut(pair)
        else {
            return Ok(());
        };
        if let InboundKind::Syn { options } = seg.kind
            && seg.ack.is_none()
        {
            let offending_l3 =
                QuotedPacket::from_l3(input.raw_l3).ok_or(DropReason::MalformedFrame)?;
            pending.syn_seq = seg.seq;
            pending.syn_rst_ack = seg.seq.add(seg.seg_len());
            pending.syn_options = options;
            pending.peer_wnd = seg.window;
            pending.offending_l3 = offending_l3;
            Ok(())
        } else if seg.kind == InboundKind::Rst {
            if seg.seq != pending.syn_rst_ack && seg.seq != pending.syn_seq {
                return Err(DropReason::UnexpectedTcpSegment);
            }
            let key = pending.key;
            let _ = self.remove_flow(pair);
            ctx.actions.push(HostAction::Tcp(TcpAction::Close { key }));
            Ok(())
        } else {
            Err(DropReason::UnexpectedTcpSegment)
        }
    }

    fn on_active_segment(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        input: &InboundSegmentCtx<'_>,
    ) -> Result<(), DropReason> {
        let ParsedInboundSegment { pair, segment: seg } = &input.parsed;
        let Some(FlowEntry { flow: TcpFlow::Active(session), .. }) = self.flows.get_mut(pair)
        else {
            return Ok(());
        };
        let key = session.key;
        let was_pending = session.is_syn_received();
        let step = {
            let mut tx =
                TxCtx { slab: &mut self.tx_slab, next_ipv4_id: &mut self.next_ipv4_id, core: ctx };
            session.on_segment(seg, input.raw_l3, &mut tx)
        };
        if was_pending && !session.is_syn_received() {
            self.pending_connects = self.pending_connects.saturating_sub(1);
        }
        match step {
            SessionStep::Close => {
                let _ = self.remove_flow(pair);
                ctx.actions.push(HostAction::Tcp(TcpAction::Close { key }));
            }
            SessionStep::Keep => {
                self.mark_dirty(*pair);
            }
        }
        Ok(())
    }

    fn emit_rst_for(&mut self, ctx: &mut CoreCtx<'_>, input: &InboundSegmentCtx<'_>) {
        self.tx_ctx(ctx).emit_rst_for_segment(
            input.parsed.pair,
            input.guest_mac,
            &input.parsed.segment,
        );
    }

    fn evict_flow(&mut self, pair: SocketPair, actions: &mut Vec<HostAction>) -> bool {
        if let Some(flow) = self.remove_flow(&pair) {
            actions.push(HostAction::Tcp(TcpAction::Close { key: flow.key() }));
            return true;
        }
        false
    }

    fn evict_oldest_time_wait(&mut self, actions: &mut Vec<HostAction>) -> bool {
        let victim = self
            .flows
            .iter()
            .filter_map(|(&pair, entry)| entry.flow.time_wait_reap_at().map(|at| (at, pair)))
            .min_by_key(|&(at, _)| at)
            .map(|(_, pair)| pair);
        victim.is_some_and(|pair| self.evict_flow(pair, actions))
    }

    /// Reclaims the oldest half-open handshake from whichever guest holds at
    /// least two more pending handshakes than `incoming_mac`, preventing one
    /// flooding guest from locking out other guests without oscillating when
    /// `MAX_PENDING_CONNECTS` splits unevenly across peers.
    fn evict_heaviest_pending_handshake(
        &mut self,
        incoming_mac: MacAddr,
        actions: &mut Vec<HostAction>,
    ) -> bool {
        struct GuestPendingSummary {
            count: usize,
            oldest_generation: u64,
            oldest_pair: SocketPair,
        }

        let mut by_mac: BTreeMap<[u8; MacAddr::LEN], GuestPendingSummary> = BTreeMap::new();
        for (&pair, entry) in &self.flows {
            if !entry.flow.is_pending_handshake() {
                continue;
            }
            let mac = entry.flow.guest_mac().bytes;
            let generation = entry.flow.key().generation;
            by_mac
                .entry(mac)
                .and_modify(|summary| {
                    summary.count += 1;
                    if generation < summary.oldest_generation {
                        summary.oldest_generation = generation;
                        summary.oldest_pair = pair;
                    }
                })
                .or_insert(GuestPendingSummary {
                    count: 1,
                    oldest_generation: generation,
                    oldest_pair: pair,
                });
        }
        let incoming_count = by_mac.get(&incoming_mac.bytes).map_or(0, |s| s.count);
        let victim = by_mac
            .into_values()
            .filter(|s| s.count > incoming_count + 1)
            .max_by(|a, b| {
                a.count.cmp(&b.count).then_with(|| b.oldest_generation.cmp(&a.oldest_generation))
            })
            .map(|s| s.oldest_pair);
        victim.is_some_and(|pair| self.evict_flow(pair, actions))
    }

    fn ensure_syn_capacity(&mut self, guest_mac: MacAddr, actions: &mut Vec<HostAction>) -> bool {
        if self.pending_connects >= MAX_PENDING_CONNECTS
            && !self.evict_heaviest_pending_handshake(guest_mac, actions)
        {
            return false;
        }
        if self.flows.len() >= MAX_TCP_SESSIONS && !self.evict_oldest_time_wait(actions) {
            return false;
        }
        true
    }

    fn on_unknown_segment(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        input: &InboundSegmentCtx<'_>,
    ) -> Result<(), DropReason> {
        let pair = input.parsed.pair;
        let seg = &input.parsed.segment;
        if ctx.config.is_non_unicast_ip(pair.dest_ip()) {
            return Err(DropReason::NonUnicastDestination);
        }
        let InboundKind::Syn { options } = seg.kind else {
            if seg.kind != InboundKind::Rst {
                self.emit_rst_for(ctx, input);
            }
            return Ok(());
        };
        if seg.ack.is_some() {
            self.emit_rst_for(ctx, input);
            return Ok(());
        }
        let Some(route) = ctx.config.resolve_tcp_connect_route(pair.dest()) else {
            self.emit_rst_for(ctx, input);
            return Err(DropReason::UnroutableDestination);
        };
        if !self.ensure_syn_capacity(input.guest_mac, ctx.actions) {
            self.emit_rst_for(ctx, input);
            return Err(DropReason::SessionLimitReached);
        }
        let offending_l3 = QuotedPacket::from_l3(input.raw_l3).ok_or(DropReason::MalformedFrame)?;
        self.next_generation = self.next_generation.wrapping_add(1);
        let key = TcpFlowKey { pair, generation: self.next_generation };
        let pending = PendingSyn {
            key,
            guest_mac: input.guest_mac,
            syn_seq: seg.seq,
            syn_rst_ack: seg.seq.add(seg.seg_len()),
            syn_options: options,
            peer_wnd: seg.window,
            offending_l3,
            expires_at: ctx.now.saturating_add(TCP_HANDSHAKE_TIMEOUT),
        };
        self.insert_flow(pair, TcpFlow::Connecting(pending));
        ctx.actions.push(HostAction::Tcp(TcpAction::Connect { key, route }));
        Ok(())
    }

    pub fn handle_event(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        event: TcpEvent,
    ) -> Result<(), DropReason> {
        match event {
            TcpEvent::ConnectFinished { key, result } => self.on_connected(ctx, key, result),
            TcpEvent::Data { key, data } => {
                self.active_session_mut(key)?.push_host_data(data)?;
                self.mark_dirty(key.pair);
                Ok(())
            }
            TcpEvent::Eof { key } => {
                self.active_session_mut(key)?.on_host_eof();
                self.mark_dirty(key.pair);
                Ok(())
            }
            TcpEvent::WriteReady { key } => {
                self.active_session_mut(key)?.on_write_ready();
                self.mark_dirty(key.pair);
                Ok(())
            }
            TcpEvent::Reset { key } => {
                let _ = self.active_session_mut(key)?;
                let removed = self.remove_flow(&key.pair);
                if let Some(TcpFlow::Active(session)) = removed {
                    if !session.is_terminal() {
                        let mut tx = self.tx_ctx(ctx);
                        session.emit_reset(&mut tx);
                    }
                    ctx.actions.push(HostAction::Tcp(TcpAction::Close { key }));
                }
                Ok(())
            }
        }
    }

    fn on_connected(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        key: TcpFlowKey,
        result: TcpConnectResult,
    ) -> Result<(), DropReason> {
        let is_matching = matches!(
            self.flows.get(&key.pair),
            Some(FlowEntry { flow: TcpFlow::Connecting(p), .. }) if p.key == key
        );
        if !is_matching {
            if result == TcpConnectResult::Connected {
                ctx.actions.push(HostAction::Tcp(TcpAction::Close { key }));
            }
            return Err(DropReason::StaleHostEvent);
        }
        let Some(TcpFlow::Connecting(pending)) = self.remove_flow(&key.pair) else {
            return Err(DropReason::StaleHostEvent);
        };

        match result {
            TcpConnectResult::Failed => {
                self.tx_ctx(ctx).emit_rst(&ResetTarget {
                    pair: key.pair,
                    dst_mac: pending.guest_mac,
                    seq: Seq(0),
                    ack: Some(pending.syn_rst_ack),
                });
            }
            TcpConnectResult::HostUnreachable | TcpConnectResult::NetworkUnreachable => {
                let kind = if result == TcpConnectResult::HostUnreachable {
                    DstUnreachableKind::Host
                } else {
                    DstUnreachableKind::Net
                };
                IcmpErrorKind::DestUnreachable(kind).send(
                    ctx,
                    key.pair.guest_ip(),
                    pending.guest_mac,
                    pending.offending_l3.as_bytes(),
                );
            }
            TcpConnectResult::Connected => {
                let iss = self.generate_isn(key);
                let mut session = TcpSession::new(&pending, iss, ctx.now);
                {
                    let mut tx = self.tx_ctx(ctx);
                    let _ = session.emit_syn_ack(&mut tx);
                }
                self.insert_flow(key.pair, TcpFlow::Active(Box::new(session)));
            }
        }
        self.debug_assert_invariants();
        Ok(())
    }

    pub fn remove_guest_mac(&mut self, mac: MacAddr, actions: &mut Vec<HostAction>) {
        let pairs: Vec<SocketPair> = self
            .flows
            .iter()
            .filter_map(|(&pair, entry)| (entry.flow.guest_mac() == mac).then_some(pair))
            .collect();
        for pair in pairs {
            self.evict_flow(pair, actions);
        }
        self.debug_assert_invariants();
    }

    pub fn is_dirty(&self) -> bool {
        !self.dirty.is_empty()
    }

    pub fn flush_if_dirty(&mut self, ctx: &mut CoreCtx<'_>) {
        while let Some(pair) = self.dirty.pop_first() {
            self.pump_flow(ctx, pair);
        }
    }

    pub fn poll(&mut self, ctx: &mut CoreCtx<'_>) {
        self.flush_if_dirty(ctx);
        let mut floor = None;
        loop {
            let next = match floor {
                None => self.deadlines.first().copied(),
                Some(prev) => {
                    self.deadlines.range((Bound::Excluded(prev), Bound::Unbounded)).next().copied()
                }
            };
            let Some((at, pair)) = next else {
                break;
            };
            if at > ctx.now {
                break;
            }
            self.pump_flow(ctx, pair);
            if self.deadlines.contains(&(at, pair)) {
                floor = Some((at, pair));
            }
        }
        self.debug_assert_invariants();
    }

    fn pump_flow(&mut self, ctx: &mut CoreCtx<'_>, pair: SocketPair) {
        let Some(entry) = self.flows.get_mut(&pair) else {
            return;
        };
        let (close_key, timed_out_pending) = match &mut entry.flow {
            TcpFlow::Connecting(pending) if ctx.now >= pending.expires_at => {
                (Some(pending.key), Some((pending.guest_mac, pending.syn_rst_ack)))
            }
            TcpFlow::Connecting(_) => (None, None),
            TcpFlow::Active(session) => {
                let mut tx = TxCtx {
                    slab: &mut self.tx_slab,
                    next_ipv4_id: &mut self.next_ipv4_id,
                    core: ctx,
                };
                let close = (session.pump(&mut tx) == SessionStep::Close).then_some(session.key);
                (close, None)
            }
        };
        if let Some((dst_mac, syn_rst_ack)) = timed_out_pending {
            ctx.stats.record_tcp_timeout();
            self.tx_ctx(ctx).emit_rst(&ResetTarget {
                pair,
                dst_mac,
                seq: Seq(0),
                ack: Some(syn_rst_ack),
            });
        }
        if let Some(key) = close_key {
            let _ = self.remove_flow(&pair);
            ctx.actions.push(HostAction::Tcp(TcpAction::Close { key }));
        } else {
            self.sync_deadline(pair);
        }
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        self.deadlines.first().map(|&(at, _)| at)
    }

    fn debug_assert_invariants(&self) {
        debug_assert_eq!(
            self.pending_connects,
            self.flows.values().filter(|e| e.flow.is_pending_handshake()).count()
        );
        debug_assert_eq!(
            self.deadlines.len(),
            self.flows.values().filter(|e| e.deadline.is_some()).count()
        );
    }
    fn generate_isn(&self, key: TcpFlowKey) -> Seq {
        let mut hasher = DefaultHasher::new();
        (self.random_seed, key).hash(&mut hasher);
        Seq(hasher.finish() as u32)
    }
}
