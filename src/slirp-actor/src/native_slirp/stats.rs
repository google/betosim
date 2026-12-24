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

//! Core and async I/O drop counter snapshots for the native SLIRP wrapper.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use bytes::Bytes;
use slirp::SlirpStats;
use tokio::sync::watch;
use tracing::debug;

use super::channel::{GuestInputSender, SendOutcome};

/// Cumulative I/O queue and flow-dispatch drop counters in the async wrapper.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlirpIoStats {
    pub uplink_queue_full: u64,
    pub downlink_queue_full: u64,
    pub datagram_queue_full: u64,
    pub udp_queue_full: u64,
    pub udp_io_errors: u64,
    pub dns_concurrency_limit: u64,
    /// Counts writes targeting a missing, closed, or write-shut-down TCP flow.
    pub tcp_write_unknown_flow: u64,
}

/// Snapshot of protocol-core and async I/O drop counters for a running native SLIRP backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlirpRuntimeStats {
    pub core: SlirpStats,
    pub io: SlirpIoStats,
}

#[derive(Default)]
pub struct IoDropCounters {
    pub uplink_queue_full: AtomicU64,
    pub downlink_queue_full: AtomicU64,
    pub datagram_queue_full: AtomicU64,
    pub udp_queue_full: AtomicU64,
    pub udp_io_errors: AtomicU64,
    pub dns_concurrency_limit: AtomicU64,
    pub tcp_write_unknown_flow: AtomicU64,
}

impl IoDropCounters {
    fn snapshot(&self) -> SlirpIoStats {
        SlirpIoStats {
            uplink_queue_full: self.uplink_queue_full.load(Ordering::Relaxed),
            downlink_queue_full: self.downlink_queue_full.load(Ordering::Relaxed),
            datagram_queue_full: self.datagram_queue_full.load(Ordering::Relaxed),
            udp_queue_full: self.udp_queue_full.load(Ordering::Relaxed),
            udp_io_errors: self.udp_io_errors.load(Ordering::Relaxed),
            dns_concurrency_limit: self.dns_concurrency_limit.load(Ordering::Relaxed),
            tcp_write_unknown_flow: self.tcp_write_unknown_flow.load(Ordering::Relaxed),
        }
    }
}

/// Lightweight snapshot reader held by `SlirpActor` to inspect live native backend stats.
#[derive(Clone)]
pub struct NativeStatsHandle {
    core_rx: watch::Receiver<SlirpStats>,
    io: Arc<IoDropCounters>,
}

impl NativeStatsHandle {
    pub fn snapshot(&self) -> SlirpRuntimeStats {
        SlirpRuntimeStats { core: *self.core_rx.borrow(), io: self.io.snapshot() }
    }

    pub fn try_send_uplink(&self, tx: &GuestInputSender, frame: Bytes) -> SendOutcome {
        let outcome = tx.try_send_frame(frame);
        if outcome == SendOutcome::Full {
            self.io.uplink_queue_full.fetch_add(1, Ordering::Relaxed);
            debug!("Dropping native SLIRP uplink frame: bounded queue full");
        }
        outcome
    }
}

/// Writer side paired with [`NativeStatsHandle`] and owned by `run_native_slirp`.
pub struct NativeStatsWriter {
    core_tx: watch::Sender<SlirpStats>,
    pub io: Arc<IoDropCounters>,
    last_core: SlirpStats,
}

impl NativeStatsWriter {
    pub fn publish_core(&mut self, stats: &SlirpStats) {
        if *stats != self.last_core {
            self.last_core = *stats;
            self.core_tx.send_replace(*stats);
        }
    }
}

/// Paired reader/writer ends of a native SLIRP stats watch channel.
pub struct StatsChannel {
    pub handle: NativeStatsHandle,
    pub writer: NativeStatsWriter,
}

impl StatsChannel {
    pub fn new() -> Self {
        let (core_tx, core_rx) = watch::channel(SlirpStats::default());
        let io = Arc::new(IoDropCounters::default());
        Self {
            handle: NativeStatsHandle { core_rx, io: Arc::clone(&io) },
            writer: NativeStatsWriter { core_tx, io, last_core: SlirpStats::default() },
        }
    }
}

#[cfg(test)]
mod tests {
    use slirp::DropReason;

    use super::*;
    use crate::native_slirp::channel::GuestInputChannel;

    #[test]
    fn stats_handle_counts_uplink_queue_full() {
        let StatsChannel { handle, .. } = StatsChannel::new();
        let GuestInputChannel { sender: tx, receiver: _rx } = GuestInputChannel::new(1);
        handle.try_send_uplink(&tx, Bytes::from_static(b"1"));
        handle.try_send_uplink(&tx, Bytes::from_static(b"2"));
        assert_eq!(handle.snapshot().io.uplink_queue_full, 1);
    }

    #[test]
    fn stats_writer_publishes_updated_core_counters() {
        let StatsChannel { handle, mut writer } = StatsChannel::new();
        let mut core_stats = SlirpStats::default();
        core_stats.record_drop(DropReason::BadChecksum);
        writer.publish_core(&core_stats);
        assert_eq!(handle.snapshot().core.drop_count(DropReason::BadChecksum), 1);
    }
}
