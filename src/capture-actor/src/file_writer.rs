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

use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use bytes::Bytes;
use capture_api::Direction;
use futures::FutureExt;
use netsim_model::ChipId;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{error, warn};

use crate::writer::CaptureWriter;

/// Bounded per-chip file queue so slow disk I/O drops excess packets instead of stalling the actor.
/// Count-bounded at 4,096 packets (~2 s at 2,000 pkt/s, ~1-6 MiB typical; b/595216490).
pub const FILE_WRITER_QUEUE_CAPACITY: usize = 4096;

type Packet = (SystemTime, Direction, Bytes);

#[derive(Clone, Debug, Default)]
pub struct WriterStats(Arc<Mutex<(u64, u64)>>);

impl WriterStats {
    pub(crate) fn get(&self) -> (u64, u64) {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set(&self, stats: (u64, u64)) {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = stats;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenResult {
    Pending,
    Opened,
    Cancelled,
    Failed(io::ErrorKind, String),
}

#[derive(Clone, Debug)]
pub struct OpenWatch(watch::Receiver<OpenResult>);

impl OpenWatch {
    pub(crate) fn is_pending(&self) -> bool {
        self.0.has_changed().is_ok() && matches!(*self.0.borrow(), OpenResult::Pending)
    }

    pub(crate) fn state(&self) -> OpenResult {
        let closed = self.0.has_changed().is_err();
        let current = self.0.borrow().clone();
        if closed && matches!(current, OpenResult::Pending) {
            OpenResult::Cancelled
        } else {
            current
        }
    }

    pub(crate) fn same_channel(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }

    pub(crate) async fn wait(&mut self) -> OpenResult {
        match self.0.wait_for(|r| !matches!(r, OpenResult::Pending)).await {
            Ok(result) => result.clone(),
            Err(_) => OpenResult::Cancelled,
        }
    }
}

struct WriterTaskState {
    chip_id: ChipId,
    stats: WriterStats,
    has_warned_on_write: Arc<AtomicBool>,
    open_claimed: Arc<AtomicBool>,
    flush_notify: Arc<Notify>,
    dirty: bool,
}

struct OpenSignal(watch::Sender<OpenResult>, bool);
impl OpenSignal {
    fn send(&mut self, result: OpenResult) {
        self.1 = true;
        let _ = self.0.send(result);
    }
}
impl Drop for OpenSignal {
    fn drop(&mut self) {
        if !self.1 {
            let result = if std::thread::panicking() {
                OpenResult::Failed(io::ErrorKind::Other, "capture file opener panicked".into())
            } else {
                OpenResult::Cancelled
            };
            let _ = self.0.send(result);
        }
    }
}

struct CloseSignal(watch::Sender<bool>);
impl Drop for CloseSignal {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

pub fn log_write_error_once(chip_id: ChipId, has_warned: &AtomicBool, error: &io::Error) {
    if !has_warned.swap(true, Ordering::Relaxed) {
        error!(%error, "Packet capture write failed for chip {chip_id}; suppressing further errors");
    }
}

impl WriterTaskState {
    async fn write_one(&mut self, writer: &mut dyn CaptureWriter, (ts, dir, data): Packet) {
        let prev = writer.get_stats();
        if let Err(error) = writer.write_packet(ts, dir, &data).await {
            log_write_error_once(self.chip_id, &self.has_warned_on_write, &error);
            return;
        }
        let next = writer.get_stats();
        if next != prev {
            self.dirty = true;
            self.stats.set(next);
        }
    }

    async fn drain(&mut self, w: &mut dyn CaptureWriter, rx: &mut mpsc::Receiver<Packet>) -> bool {
        // Bound per-flush drain so sustained bursts cannot starve periodic flushes.
        for _ in 0..rx.max_capacity() {
            match rx.try_recv() {
                Ok(packet) => self.write_one(w, packet).await,
                Err(err) => return matches!(err, mpsc::error::TryRecvError::Disconnected),
            }
        }
        false
    }

    async fn flush_if_dirty(&mut self, writer: &mut dyn CaptureWriter) {
        if self.dirty
            && let Err(error) = writer.flush().await
        {
            warn!(%error, "Failed to flush writer for chip {}", self.chip_id);
            return;
        }
        self.dirty = false;
    }

    async fn run(
        mut self,
        prev_close: Option<watch::Receiver<bool>>,
        (open_tx, close_tx): (watch::Sender<OpenResult>, watch::Sender<bool>),
        opener: impl Future<Output = io::Result<Box<dyn CaptureWriter>>> + Send,
        mut rx: mpsc::Receiver<Packet>,
    ) {
        // Declared first so reverse drop order closes `writer` before signaling close_done.
        let _close_signal = CloseSignal(close_tx);
        let mut writer = {
            let mut open_signal = OpenSignal(open_tx, false);
            let mut cancelled = false;
            if let Some(mut prev) = prev_close {
                let _ = prev.wait_for(|&done| done).await;
                cancelled = rx.is_closed() && rx.is_empty();
            }
            // Skip opening if disabled empty before `prev` finished or superseded before open.
            if cancelled || self.open_claimed.swap(true, Ordering::AcqRel) {
                return;
            }
            match opener.await {
                Ok(writer) => {
                    open_signal.send(OpenResult::Opened);
                    writer
                }
                Err(error) => {
                    error!(%error, "Failed to create capture file for chip {}", self.chip_id);
                    drop(rx);
                    open_signal.send(OpenResult::Failed(error.kind(), error.to_string()));
                    return;
                }
            }
        };
        loop {
            tokio::select! {
                packet = rx.recv() => match packet {
                    Some(packet) => self.write_one(&mut *writer, packet).await,
                    None => break,
                },
                () = self.flush_notify.notified() => {
                    if self.drain(&mut *writer, &mut rx).await {
                        break;
                    }
                    self.flush_if_dirty(&mut *writer).await;
                }
            }
        }
        self.flush_if_dirty(&mut *writer).await;
    }
}

/// Per-chip background task owning file setup, writes, periodic flushes, and teardown.
#[must_use]
pub struct BackgroundFileWriter {
    chip_id: ChipId,
    chained: bool,
    tx: Option<mpsc::Sender<Packet>>,
    flush_notify: Arc<Notify>,
    has_warned_on_drop: bool,
    open_claimed: Arc<AtomicBool>,
    pub open_watch: OpenWatch,
    pub close_done: watch::Receiver<bool>,
    stats: WriterStats,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl BackgroundFileWriter {
    pub fn spawn_with_capacity(
        chip_id: ChipId,
        queue_capacity: usize,
        has_warned_on_write: Arc<AtomicBool>,
        prev_close: Option<watch::Receiver<bool>>,
        opener: impl Future<Output = io::Result<Box<dyn CaptureWriter>>> + Send + 'static,
    ) -> Self {
        debug_assert!(queue_capacity > 0);
        let chained = prev_close.is_some();
        let (tx, rx) = mpsc::channel(queue_capacity);
        let (flush_notify, stats, open_claimed) =
            (Arc::default(), WriterStats::default(), Arc::default());
        let ((open_tx, open_rx), (close_tx, close_done)) =
            (watch::channel(OpenResult::Pending), watch::channel(false));
        let state = WriterTaskState {
            chip_id,
            stats: stats.clone(),
            has_warned_on_write,
            open_claimed: Arc::clone(&open_claimed),
            flush_notify: Arc::clone(&flush_notify),
            dirty: false,
        };
        let task = tokio::spawn(state.run(prev_close, (open_tx, close_tx), opener, rx));
        Self {
            chip_id,
            chained,
            tx: Some(tx),
            flush_notify,
            has_warned_on_drop: false,
            open_claimed,
            open_watch: OpenWatch(open_rx),
            close_done,
            stats,
            task: Some(task),
        }
    }

    pub fn try_send_packet(&mut self, ts: SystemTime, dir: Direction, data: Bytes) {
        if let Some(tx) = self.tx.as_ref()
            && let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send((ts, dir, data))
            && !self.has_warned_on_drop
        {
            self.has_warned_on_drop = true;
            warn!(chip_id = %self.chip_id, "Capture file queue full; dropping excess packets");
        }
    }

    pub fn request_flush(&self) {
        self.flush_notify.notify_one();
    }

    pub fn is_closed(&self) -> bool {
        self.tx.as_ref().is_none_or(mpsc::Sender::is_closed)
            || matches!(self.open_watch.state(), OpenResult::Failed(..) | OpenResult::Cancelled)
    }

    pub fn stats(&self) -> &WriterStats {
        &self.stats
    }

    pub fn start_close(&mut self) {
        self.tx.take();
    }

    /// Cancels a chained empty writer pre-open; `false` if unchained, queued, or open started.
    pub fn try_cancel_unopened_empty(&mut self) -> bool {
        let eligible =
            self.chained && self.tx.as_ref().is_some_and(|tx| tx.capacity() == tx.max_capacity());
        if !eligible || self.open_claimed.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.abort_task();
        true
    }

    fn abort_task(&mut self) {
        self.tx.take();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    fn record_join(&mut self, result: Result<(), tokio::task::JoinError>) {
        if let Err(error) = result {
            error!(%error, chip_id = %self.chip_id, "Capture file writer task failed");
        }
        self.task = None;
    }

    pub fn try_reap(&mut self) -> bool {
        let Some(task) = self.task.as_mut() else { return true };
        let Some(res) = task.is_finished().then(|| task.now_or_never()).flatten() else {
            return false;
        };
        self.record_join(res);
        true
    }

    pub async fn finish(&mut self) {
        self.tx.take();
        if let Some(task) = self.task.as_mut() {
            let res = task.await;
            self.record_join(res);
        }
    }
}

impl Drop for BackgroundFileWriter {
    fn drop(&mut self) {
        self.abort_task();
    }
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    pub type BoxWriter = Box<dyn CaptureWriter>;
    pub type OpenerFuture = futures::future::BoxFuture<'static, io::Result<BoxWriter>>;
    pub type TestOpeners = std::sync::Mutex<std::collections::VecDeque<OpenerFuture>>;

    pub async fn wait<T>(fut: impl Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(2), fut).await.unwrap()
    }

    pub async fn assert_pending<T>(fut: impl Future<Output = T>) {
        assert!(tokio::time::timeout(std::time::Duration::from_millis(25), fut).await.is_err());
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Gate {
        None,
        Writes,
        Flushes,
    }

    #[derive(Default)]
    pub struct GatedWriterControl {
        pub gate: watch::Sender<bool>,
        pub entered: Notify,
        pub opened: AtomicBool,
        pub fail_next_write: AtomicBool,
        recorded: Mutex<Vec<Vec<u8>>>,
        pub flushed: AtomicBool,
    }

    impl GatedWriterControl {
        pub fn recorded(&self) -> Vec<Vec<u8>> {
            self.recorded.lock().unwrap().clone()
        }
    }

    pub struct GatedCaptureWriter {
        mode: Gate,
        open: watch::Receiver<bool>,
        ctrl: Arc<GatedWriterControl>,
    }

    impl GatedCaptureWriter {
        pub fn boxed(mode: Gate) -> (BoxWriter, Arc<GatedWriterControl>) {
            let ctrl = Arc::new(GatedWriterControl::default());
            if mode == Gate::None {
                ctrl.gate.send_replace(true);
            }
            let open = ctrl.gate.subscribe();
            (Box::new(Self { mode, open, ctrl: Arc::clone(&ctrl) }), ctrl)
        }

        async fn wait_if(&mut self, target: Gate) {
            if self.mode == target && !*self.open.borrow() {
                self.ctrl.entered.notify_one();
                let _ = self.open.wait_for(|&open| open).await;
            }
        }
    }

    #[async_trait::async_trait]
    impl CaptureWriter for GatedCaptureWriter {
        async fn write_packet(&mut self, _: SystemTime, _: Direction, d: &[u8]) -> io::Result<()> {
            self.wait_if(Gate::Writes).await;
            if self.ctrl.fail_next_write.swap(false, Ordering::SeqCst) {
                return Err(io::Error::other("simulated disk write failure"));
            }
            self.ctrl.recorded.lock().unwrap().push(d.to_vec());
            Ok(())
        }

        async fn flush(&mut self) -> io::Result<()> {
            self.wait_if(Gate::Flushes).await;
            self.ctrl.flushed.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn get_stats(&self) -> (u64, u64) {
            let r = self.ctrl.recorded.lock().unwrap();
            (r.len() as u64, r.iter().map(|p| p.len() as u64).sum())
        }
    }

    pub fn opener(gated: bool) -> (OpenerFuture, Arc<GatedWriterControl>) {
        let mode = if gated { Gate::Writes } else { Gate::None };
        let (writer, ctrl) = GatedCaptureWriter::boxed(mode);
        let (mut rx, c) = (ctrl.gate.subscribe(), Arc::clone(&ctrl));
        let fut = async move {
            c.entered.notify_one();
            let _ = rx.wait_for(|&open| open).await;
            c.opened.store(true, Ordering::SeqCst);
            Ok(writer)
        };
        (fut.boxed(), ctrl)
    }

    pub fn gated_failing_opener() -> (OpenerFuture, Arc<GatedWriterControl>) {
        let ctrl = Arc::new(GatedWriterControl::default());
        let (mut rx, c) = (ctrl.gate.subscribe(), Arc::clone(&ctrl));
        let fut = async move {
            c.entered.notify_one();
            let _ = rx.wait_for(|&open| open).await;
            Err(io::Error::other("denied"))
        };
        (fut.boxed(), ctrl)
    }

    pub fn spawn_writer(
        prev: Option<watch::Receiver<bool>>,
        opener: OpenerFuture,
    ) -> BackgroundFileWriter {
        let warned = Arc::new(AtomicBool::new(false));
        BackgroundFileWriter::spawn_with_capacity(ChipId(1), 4, warned, prev, opener)
    }

    pub fn send_pkt(w: &mut BackgroundFileWriter, data: &'static [u8]) {
        w.try_send_packet(SystemTime::UNIX_EPOCH, Direction::Sent, Bytes::from_static(data));
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};

    async fn spawn_gated(
        gate: Gate,
    ) -> (BackgroundFileWriter, Arc<GatedWriterControl>, Arc<AtomicBool>) {
        let ((g, ctrl), warned) = (GatedCaptureWriter::boxed(gate), Arc::default());
        let r = Arc::clone(&warned);
        let w = BackgroundFileWriter::spawn_with_capacity(ChipId(1), 4, r, None, async { Ok(g) });
        assert_eq!(wait(w.open_watch.clone().wait()).await, OpenResult::Opened);
        (w, ctrl, warned)
    }

    #[tokio::test]
    async fn full_bounded_queue_drops_excess_packets_without_blocking() {
        let (mut writer, ctrl, _) = spawn_gated(Gate::Writes).await;
        send_pkt(&mut writer, b"p0");
        wait(ctrl.entered.notified()).await;
        let _ = [b"p1", b"p2", b"p3", b"p4", b"p5", b"p6"].map(|p| send_pkt(&mut writer, p));
        ctrl.gate.send_replace(true);
        writer.finish().await;
        assert_eq!(ctrl.recorded(), vec![b"p0".as_slice(), b"p1", b"p2", b"p3", b"p4"]);
    }

    #[tokio::test]
    async fn idle_tick_clears_pending_flush_permit() {
        let (mut writer, ctrl, _) = spawn_gated(Gate::Flushes).await;
        writer.request_flush();
        tokio::task::yield_now().await;
        send_pkt(&mut writer, b"after-idle");
        assert_pending(ctrl.entered.notified()).await;
        ctrl.gate.send_replace(true);
        writer.finish().await;
        assert_eq!(ctrl.recorded(), vec![b"after-idle".as_slice()]);
    }

    #[tokio::test]
    async fn write_error_sets_warning_once_and_preserves_subsequent_stats() {
        let (mut w, ctrl, warned) = spawn_gated(Gate::None).await;
        ctrl.fail_next_write.store(true, Ordering::SeqCst);
        send_pkt(&mut w, b"bad");
        send_pkt(&mut w, b"good!");
        w.finish().await;
        assert!(warned.load(Ordering::SeqCst));
        assert_eq!(w.stats().get(), (1, 5));
        assert_eq!(ctrl.recorded(), vec![b"good!".as_slice()]);
    }

    #[tokio::test]
    async fn cancelling_finish_and_dropping_aborts_background_task() {
        let (opener, ctrl) = opener(true);
        let mut writer = spawn_writer(None, opener);
        let watch = writer.open_watch.clone();
        wait(ctrl.entered.notified()).await;
        assert_pending(writer.finish()).await;
        drop(writer);
        wait(ctrl.gate.closed()).await;
        assert_eq!(watch.state(), OpenResult::Cancelled);
    }

    #[tokio::test]
    async fn closed_empty_chained_writer_skips_opener() {
        let ((prev_tx, prev_rx), (opener, ctrl)) = (watch::channel(false), opener(false));
        let mut writer = spawn_writer(Some(prev_rx), opener);
        writer.start_close();
        prev_tx.send_replace(true);
        wait(writer.finish()).await;
        assert!(!ctrl.opened.load(Ordering::SeqCst));
        assert_eq!(writer.open_watch.state(), OpenResult::Cancelled);
        assert!(!writer.open_watch.is_pending() && *writer.close_done.borrow());
    }

    #[tokio::test]
    async fn open_watch_preserves_terminal_results_after_sender_drop() {
        let cases = [
            (Some(OpenResult::Opened), OpenResult::Opened),
            (
                Some(OpenResult::Failed(io::ErrorKind::PermissionDenied, "denied".into())),
                OpenResult::Failed(io::ErrorKind::PermissionDenied, "denied".into()),
            ),
            (None, OpenResult::Cancelled),
        ];
        for (sent, expected) in cases {
            let (tx, rx) = watch::channel(OpenResult::Pending);
            let mut watch = OpenWatch(rx);
            assert!(watch.is_pending());
            if let Some(result) = sent {
                let _ = tx.send(result);
            }
            drop(tx);
            assert!(!watch.is_pending());
            assert_eq!(watch.state(), expected);
            assert_eq!(wait(watch.wait()).await, expected);
        }
    }

    #[tokio::test]
    async fn panicking_opener_reports_failed_and_marks_writer_closed() {
        let opener: OpenerFuture = async {
            panic!("simulated opener panic");
        }
        .boxed();
        let writer = spawn_writer(None, opener);
        let result = wait(writer.open_watch.clone().wait()).await;
        assert!(matches!(result, OpenResult::Failed(io::ErrorKind::Other, _)));
        assert!(writer.is_closed());
    }
}
