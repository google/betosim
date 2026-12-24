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

//! Bounded TCP send, coalescing uplink, and out-of-order reassembly queues.

use std::collections::{BTreeMap, VecDeque};

use bytes::{Buf, Bytes, BytesMut};

use super::{
    MAX_MSS_V4, TCP_BUFFER_SIZE, TCP_CHUNK_SIZE, TCP_MAX_WRITES_IN_FLIGHT, seq::StreamPos,
};
use crate::actions::{HostAction, TcpAction, TcpFlowKey};

pub const TCP_MAX_OOO_SEGMENTS: usize = TCP_BUFFER_SIZE / (MAX_MSS_V4 as usize);
// Coalesce sub-MSS host reads into a shared tail slab so 1-byte trickle writes
// against a stalled guest window cannot queue 131k VecDeque descriptors or cause
// O(N^2) scans in `copy_range`, while full-sized reads stay zero-copy.
const SEND_COALESCE_THRESHOLD: usize = MAX_MSS_V4 as usize;

/// Chunked downlink send buffer keeping full-sized host [`Bytes`] zero-copy while
/// coalescing small trickle writes into bounded slabs.
#[derive(Default)]
struct ChunkBuffer {
    chunks: VecDeque<Bytes>,
    tail: BytesMut,
}

impl ChunkBuffer {
    fn push_coalesced(&mut self, slice: &[u8]) {
        if self.tail.capacity().saturating_sub(self.tail.len()) < slice.len() {
            self.tail.reserve(TCP_CHUNK_SIZE.max(slice.len()));
        }
        self.tail.extend_from_slice(slice);
        while self.tail.len() >= TCP_CHUNK_SIZE {
            self.chunks.push_back(self.tail.split_to(TCP_CHUNK_SIZE).freeze());
        }
    }

    fn push_detached(&mut self, bytes: Bytes) {
        if !self.tail.is_empty() {
            self.chunks.push_back(self.tail.split().freeze());
        }
        self.chunks.push_back(bytes);
    }

    fn pop_next(&mut self) -> Option<Bytes> {
        self.chunks
            .pop_front()
            .or_else(|| (!self.tail.is_empty()).then(|| self.tail.split().freeze()))
    }
}

#[derive(Default)]
pub struct SendQueue {
    buf: ChunkBuffer,
    len: usize,
}

impl SendQueue {
    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[cfg(test)]
    pub fn chunk_count(&self) -> usize {
        self.buf.chunks.len() + usize::from(!self.buf.tail.is_empty())
    }

    pub fn push(&mut self, bytes: Bytes) {
        if bytes.is_empty() {
            return;
        }
        self.len = self.len.saturating_add(bytes.len());
        if bytes.len() < SEND_COALESCE_THRESHOLD {
            self.buf.push_coalesced(&bytes);
        } else {
            self.buf.push_detached(bytes);
        }
    }

    pub fn drain_front(&mut self, mut count: usize) {
        while count > 0 {
            let Some(front) = self.buf.chunks.front_mut() else {
                break;
            };
            if front.len() <= count {
                count -= front.len();
                self.len = self.len.saturating_sub(front.len());
                self.buf.chunks.pop_front();
            } else {
                let _ = front.split_to(count);
                self.len = self.len.saturating_sub(count);
                return;
            }
        }
        if count > 0 && !self.buf.tail.is_empty() {
            let take = count.min(self.buf.tail.len());
            if take == self.buf.tail.len() {
                self.buf.tail.clear();
            } else {
                self.buf.tail.advance(take);
            }
            self.len = self.len.saturating_sub(take);
        }
    }

    #[must_use]
    pub fn copy_range(&self, mut offset: usize, mut dst: &mut [u8]) -> bool {
        if offset > self.len || dst.len() > self.len - offset {
            return false;
        }
        for chunk in
            self.buf.chunks.iter().map(Bytes::as_ref).chain(std::iter::once(self.buf.tail.as_ref()))
        {
            if dst.is_empty() {
                break;
            }
            if offset >= chunk.len() {
                offset -= chunk.len();
                continue;
            }
            let take = (chunk.len() - offset).min(dst.len());
            let Some((head, rest)) = dst.split_at_mut_checked(take) else {
                return false;
            };
            let Some(src) = chunk.get(offset..offset + take) else {
                return false;
            };
            head.copy_from_slice(src);
            dst = rest;
            offset = 0;
        }
        dst.is_empty()
    }
}

/// Coalesces contiguous uplink bytes into up to [`TCP_CHUNK_SIZE`] host writes.
#[derive(Default)]
pub struct UplinkQueue {
    buf: ChunkBuffer,
    buffered: usize,
    writes_in_flight: usize,
    shutdown_sent: bool,
}

impl UplinkQueue {
    pub const fn buffered(&self) -> usize {
        self.buffered
    }

    pub fn push(&mut self, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        self.buf.push_coalesced(slice);
        self.buffered = self.buffered.saturating_add(slice.len());
    }

    pub fn drain_to_host(&mut self, key: TcpFlowKey, actions: &mut Vec<HostAction>) {
        while self.writes_in_flight < TCP_MAX_WRITES_IN_FLIGHT {
            let Some(chunk) = self.buf.pop_next() else {
                break;
            };
            self.buffered = self.buffered.saturating_sub(chunk.len());
            self.writes_in_flight += 1;
            actions.push(HostAction::Tcp(TcpAction::Send { key, data: chunk }));
        }
    }

    pub fn maybe_shutdown(
        &mut self,
        key: TcpFlowKey,
        guest_fin_received: bool,
        actions: &mut Vec<HostAction>,
    ) {
        if guest_fin_received && self.buffered == 0 && !self.shutdown_sent {
            self.shutdown_sent = true;
            actions.push(HostAction::Tcp(TcpAction::ShutdownWrite { key }));
        }
    }

    pub const fn on_write_ready(&mut self) {
        self.writes_in_flight = self.writes_in_flight.saturating_sub(1);
    }

    pub const fn is_drained(&self) -> bool {
        self.buffered == 0 && self.writes_in_flight == 0 && self.shutdown_sent
    }
}

struct ForwardOverlap {
    subsumed_count: usize,
    subsumed_bytes: usize,
    keep_len: usize,
}

#[derive(Default)]
pub struct ReassemblyQueue {
    segments: BTreeMap<StreamPos, Bytes>,
    bytes: usize,
    pending_fin: Option<StreamPos>,
}

impl ReassemblyQueue {
    pub const fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn record_fin(&mut self, fin_pos: StreamPos) -> bool {
        if self.pending_fin.is_some() {
            return false;
        }
        self.pending_fin = Some(fin_pos);
        self.trim_after(fin_pos);
        true
    }

    pub fn clamp_to_fin<'a>(&self, start: StreamPos, slice: &'a [u8]) -> &'a [u8] {
        let Some(fin_pos) = self.pending_fin else {
            return slice;
        };
        let allowed = usize::try_from(fin_pos.saturating_diff(start)).unwrap_or(slice.len());
        slice.get(..slice.len().min(allowed)).unwrap_or(slice)
    }

    fn trim_prev_overlap(&self, mut start: StreamPos, data: &mut Bytes) -> Option<StreamPos> {
        if let Some((&prev_start, prev)) = self.segments.range(..=start).next_back() {
            let prev_end = prev_start.add_usize(prev.len());
            if prev_end >= start.add_usize(data.len()) {
                return None;
            }
            if prev_end > start {
                let skip = usize::try_from(prev_end.saturating_diff(start)).unwrap_or(data.len());
                let _ = data.split_to(skip);
                start = prev_end;
            }
        }
        Some(start)
    }

    // Pre-scan any segments covered by `start..start+len` without mutating so a
    // capacity rejection never discards previously accepted OOO segments.
    fn scan_forward_overlap(&self, start: StreamPos, len: usize) -> ForwardOverlap {
        let mut subsumed_count = 0usize;
        let mut subsumed_bytes = 0usize;
        let mut keep_len = len;
        let end = start.add_usize(len);
        for (&next_start, next) in self.segments.range(start..) {
            if next_start >= end {
                break;
            }
            if next_start.add_usize(next.len()) <= end {
                subsumed_count += 1;
                subsumed_bytes += next.len();
            } else {
                keep_len = usize::try_from(next_start.saturating_diff(start)).unwrap_or(0);
                break;
            }
        }
        ForwardOverlap { subsumed_count, subsumed_bytes, keep_len }
    }

    fn remove_subsumed(&mut self, start: StreamPos, kept_end: StreamPos) {
        while let Some((&next_start, next)) = self.segments.range(start..).next() {
            if next_start >= kept_end || next_start.add_usize(next.len()) > kept_end {
                break;
            }
            if let Some(removed) = self.segments.remove(&next_start) {
                self.bytes = self.bytes.saturating_sub(removed.len());
            }
        }
    }

    /// Returns `false` when new out-of-order bytes were dropped due to queue limits.
    pub fn insert(&mut self, start: StreamPos, mut data: Bytes) -> bool {
        let original_len = data.len();
        let Some(start) = self.trim_prev_overlap(start, &mut data) else {
            return true;
        };
        let ForwardOverlap { subsumed_count, subsumed_bytes, keep_len } =
            self.scan_forward_overlap(start, data.len());
        if keep_len == 0 {
            return true;
        }
        let next_segments = self.segments.len() - subsumed_count;
        let next_bytes = self.bytes.saturating_sub(subsumed_bytes).saturating_add(keep_len);
        if next_segments >= TCP_MAX_OOO_SEGMENTS || next_bytes > TCP_BUFFER_SIZE {
            return false;
        }
        data.truncate(keep_len);
        if data.len() < original_len {
            data = Bytes::copy_from_slice(&data);
        }
        self.remove_subsumed(start, start.add_usize(data.len()));
        self.bytes += data.len();
        self.segments.insert(start, data);
        true
    }

    fn trim_after(&mut self, limit: StreamPos) {
        for (_, removed) in self.segments.extract_if(limit.., |_, _| true) {
            self.bytes = self.bytes.saturating_sub(removed.len());
        }
        if let Some((&start, bytes)) = self.segments.range_mut(..limit).next_back() {
            let keep = usize::try_from(limit.saturating_diff(start)).unwrap_or(bytes.len());
            if keep < bytes.len() {
                self.bytes = self.bytes.saturating_sub(bytes.len() - keep);
                bytes.truncate(keep);
                *bytes = Bytes::copy_from_slice(bytes);
            }
        }
    }

    pub fn pop_next_contiguous(&mut self, rcv_pos: StreamPos) -> Option<Bytes> {
        while let Some(entry) = self.segments.first_entry() {
            if *entry.key() > rcv_pos {
                break;
            }
            let (start, mut bytes) = entry.remove_entry();
            self.bytes = self.bytes.saturating_sub(bytes.len());
            let overlap = usize::try_from(rcv_pos.saturating_diff(start)).unwrap_or(bytes.len());
            if overlap < bytes.len() {
                if overlap > 0 {
                    let _ = bytes.split_to(overlap);
                }
                if let Some(fin_pos) = self.pending_fin {
                    let allowed =
                        usize::try_from(fin_pos.saturating_diff(rcv_pos)).unwrap_or(bytes.len());
                    bytes.truncate(allowed);
                }
                if !bytes.is_empty() {
                    return Some(bytes);
                }
            }
        }
        None
    }

    pub fn take_ready_fin(&mut self, rcv_pos: StreamPos) -> bool {
        if self.pending_fin != Some(rcv_pos) {
            return false;
        }
        self.pending_fin = None;
        self.segments.clear();
        self.bytes = 0;
        true
    }
}
