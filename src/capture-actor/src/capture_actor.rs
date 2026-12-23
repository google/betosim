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

use std::{collections::HashMap, path::PathBuf, sync::atomic::Ordering};

use futures::future::join_all;
use netsim_model::ChipId;
use tokio::sync::watch;

use crate::{file_writer::BackgroundFileWriter, writer::CaptureWriter};

/// The context for the Capture actor.
///
/// This struct holds the shared state required by the actor, including per-chip
/// file writers and live stream writers.
pub struct CaptureActor {
    /// Active file writers keyed by chip ID (at most one per chip).
    pub(crate) file_writers: HashMap<ChipId, BackgroundFileWriter>,
    closing_writers: Vec<(ChipId, BackgroundFileWriter)>,
    /// Active live stream writers keyed by chip ID.
    pub(crate) stream_writers: HashMap<ChipId, Vec<Box<dyn CaptureWriter>>>,
    /// Default capture state for new captures.
    pub(crate) default_capture_enabled: bool,
    /// Default capture directory.
    pub(crate) capture_dir: Option<PathBuf>,
    /// Map of active Capture Entities.
    pub(crate) entities: HashMap<ChipId, crate::service::InternalCaptureInfo>,
    #[cfg(test)]
    pub(crate) test_openers: crate::file_writer::test_support::TestOpeners,
}

impl CaptureActor {
    pub fn new(default_capture_enabled: bool, capture_dir: Option<PathBuf>) -> Self {
        Self {
            file_writers: HashMap::new(),
            closing_writers: Vec::new(),
            stream_writers: HashMap::new(),
            default_capture_enabled,
            capture_dir,
            entities: HashMap::new(),
            #[cfg(test)]
            test_openers: Default::default(),
        }
    }

    pub(crate) fn has_active_writers(&self, chip_id: ChipId) -> bool {
        self.file_writers.contains_key(&chip_id)
            || self.stream_writers.get(&chip_id).is_some_and(|ws| !ws.is_empty())
    }

    pub(crate) fn latest_closing_watch(&self, id: ChipId) -> Option<watch::Receiver<bool>> {
        self.closing_writers
            .iter()
            .rev()
            .find_map(|(c, w)| (*c == id && !*w.close_done.borrow()).then(|| w.close_done.clone()))
    }

    /// Detaches the active file writer for `chip_id`, returning `true` if cancelled pre-open.
    pub(crate) fn detach_file_writer(&mut self, chip_id: ChipId) -> bool {
        self.closing_writers.retain_mut(|(_, w)| !w.try_reap());
        let Some(mut writer) = self.file_writers.remove(&chip_id) else {
            return false;
        };
        if writer.try_cancel_unopened_empty() {
            return true;
        }
        writer.start_close();
        if !writer.try_reap() {
            self.closing_writers.push((chip_id, writer));
        }
        false
    }

    /// Prunes closed writers, updates fast-path flags, and requests non-blocking file flushes.
    pub(crate) fn tick_writers(&mut self) {
        self.closing_writers.retain_mut(|(_, w)| !w.try_reap());
        let closed_ids: Vec<_> =
            self.file_writers.iter().filter_map(|(id, w)| w.is_closed().then_some(*id)).collect();
        for chip_id in closed_ids {
            self.detach_file_writer(chip_id);
            let active = self.has_active_writers(chip_id);
            if let Some(entity) = self.entities.get_mut(&chip_id) {
                entity.info.enabled = false;
                entity.enabled_flag.store(active, Ordering::SeqCst);
            }
        }
        for entity in self.entities.values_mut() {
            entity.settle_timestamps();
        }
        for file_writer in self.file_writers.values() {
            file_writer.request_flush();
        }
        let entities = &self.entities;
        let file_writers = &self.file_writers;
        self.stream_writers.retain(|chip_id, chip_writers| {
            chip_writers.retain(|w| !w.is_closed());
            let has_streams = !chip_writers.is_empty();
            if !has_streams
                && !file_writers.contains_key(chip_id)
                && let Some(entity) = entities.get(chip_id)
            {
                // `enabled_flag` is the fast-path atomic gate checked by radio streams
                // (`true` whenever file capture or any stream subscriber is active),
                // whereas `entity.info.enabled` is the persistent file capture state.
                entity.enabled_flag.store(entity.info.enabled, Ordering::SeqCst);
            }
            has_streams
        });
    }

    /// Closes all stream writers and drains all active and closing background file writers.
    pub(crate) async fn shutdown_writers(&mut self) {
        self.stream_writers.clear();
        let mut writers: Vec<_> = self
            .file_writers
            .drain()
            .chain(self.closing_writers.drain(..))
            .map(|(_, w)| w)
            .collect();
        let _ = join_all(writers.iter_mut().map(BackgroundFileWriter::finish)).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use capture_api::{CaptureCreate, CaptureSender, Direction};
    use tokio::sync::Notify;

    use super::*;
    use crate::{
        CaptureClient,
        file_writer::{OpenResult, test_support::*},
        service::InternalCaptureInfo,
    };

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    fn enabled_params() -> CaptureCreate {
        let (chip_kind, device_name, adb_serial) =
            (netsim_model::ChipKind::BLUETOOTH, "bt".into(), String::new());
        CaptureCreate { chip_kind, device_name, adb_serial, enabled_flag: Arc::new(true.into()) }
    }

    async fn chip<const N: usize>(id: u32, o: [OpenerFuture; N]) -> (CaptureClient, AbortOnDrop) {
        let (runner, client) = crate::new();
        let mut actor = CaptureActor::new(false, None);
        actor.test_openers = std::sync::Mutex::new(std::collections::VecDeque::from(o));
        let guard = AbortOnDrop(tokio::spawn(runner.run(actor)));
        wait(client.create_capture(ChipId(id), enabled_params())).await.unwrap();
        (client, guard)
    }

    fn ready(r: std::io::Result<BoxWriter>) -> OpenerFuture {
        Box::pin(std::future::ready(r))
    }

    async fn routed_send(c: &CaptureClient, id: ChipId, pkts: &[&[u8]], gate: Option<&Notify>) {
        let (mut rx, tx) =
            (c.stream_capture(id).await.unwrap(), c.packet_sender(id).await.unwrap());
        let _header = wait(rx.recv()).await.unwrap();
        for (idx, pkt) in pkts.iter().enumerate() {
            let pkt = (std::time::SystemTime::now(), Direction::Sent, pkt.to_vec().into());
            tx.send(pkt).unwrap();
            let _ = wait(rx.recv()).await.unwrap();
            if let Some(notify) = gate.filter(|_| idx == 0) {
                wait(notify.notified()).await;
            }
        }
    }

    #[tokio::test]
    async fn slow_flush_on_tick_does_not_block_actor_requests() {
        let (gated, ctrl) = GatedCaptureWriter::boxed(Gate::Flushes);
        let (client, _guard) = chip(1, [ready(Ok(gated))]).await;
        routed_send(&client, ChipId(1), &[b"tick-pkt"], Some(&ctrl.entered)).await;
        assert_eq!(wait(client.list_captures()).await.unwrap().len(), 1);
        assert_eq!(wait(client.get_capture(ChipId(1))).await.unwrap().unwrap().records_written, 1);
        ctrl.gate.send_replace(true);
        client.update_capture(ChipId(1), false).await.unwrap();
    }

    #[tokio::test]
    async fn slow_write_disable_runs_off_loop_and_chains_reenable() {
        let (w1, c1) = GatedCaptureWriter::boxed(Gate::Writes);
        let (w2, w2_ctrl) = opener(true);
        let (client, _guard) = chip(2, [ready(Ok(w1)), w2]).await;
        routed_send(&client, ChipId(2), &[b"pkt-a", b"pkt-b"], Some(&c1.entered)).await;
        let (c_dis, c_get, c_en) = (client.clone(), client.clone(), client.clone());
        let mut dis = tokio::spawn(async move { c_dis.update_capture(ChipId(2), false).await });
        let mut get = tokio::spawn(async move { c_get.get_capture(ChipId(2)).await });
        assert_pending(&mut dis).await;
        assert_pending(&mut get).await;
        assert!(!wait(client.list_captures()).await.unwrap()[0].enabled);
        let mut en = tokio::spawn(async move { c_en.update_capture(ChipId(2), true).await });
        assert_pending(&mut en).await;
        assert!(wait(client.list_captures()).await.unwrap()[0].enabled);
        assert_pending(w2_ctrl.entered.notified()).await;
        assert!(!w2_ctrl.opened.load(Ordering::SeqCst));
        c1.gate.send_replace(true);
        let dis_info = wait(dis).await.unwrap().unwrap();
        assert!(!dis_info.enabled);
        wait(w2_ctrl.entered.notified()).await;
        assert_pending(&mut en).await;
        w2_ctrl.gate.send_replace(true);
        assert!(wait(en).await.unwrap().unwrap().enabled);
        assert!(w2_ctrl.opened.load(Ordering::SeqCst));
        assert!(wait(get).await.unwrap().unwrap().is_some());
        assert_eq!(c1.recorded(), vec![b"pkt-a".as_slice(), b"pkt-b"]);
        assert!(c1.flushed.load(Ordering::SeqCst));
        assert!(wait(client.get_capture(ChipId(2))).await.unwrap().unwrap().enabled);
    }

    #[tokio::test]
    async fn slow_write_detach_runs_off_loop_and_preserves_drained_stats() {
        let (gated, ctrl) = GatedCaptureWriter::boxed(Gate::Writes);
        let (client, _guard) = chip(3, [ready(Ok(gated))]).await;
        routed_send(&client, ChipId(3), &[b"pkt-a", b"pkt-b"], Some(&ctrl.entered)).await;
        let (c_det, c_dis) = (client.clone(), client.clone());
        let mut det = tokio::spawn(async move { c_det.detach_capture(ChipId(3)).await });
        assert_pending(&mut det).await;
        let captures = wait(client.list_captures()).await.unwrap();
        assert_eq!(captures.len(), 1);
        assert!(!captures[0].valid);
        let mut dis = tokio::spawn(async move { c_dis.update_capture(ChipId(3), false).await });
        assert_pending(&mut dis).await;
        ctrl.gate.send_replace(true);
        wait(det).await.unwrap().unwrap();
        let dis_info = wait(dis).await.unwrap().unwrap();
        assert!(!dis_info.valid && !dis_info.enabled);
        assert_eq!((dis_info.records_written, dis_info.bytes_written), (2, 10));
        let info = wait(client.get_capture(ChipId(3))).await.unwrap().unwrap();
        assert!(!info.valid && !info.enabled && ctrl.flushed.load(Ordering::SeqCst));
        assert_eq!((info.records_written, info.bytes_written), (2, 10));
    }

    #[tokio::test]
    async fn slow_file_open_get_waits_off_loop_without_stalling_actor() {
        let (open_slow, slow_ctrl) = opener(true);
        let (client, _guard) = chip(10, [open_slow, opener(false).0]).await;
        wait(slow_ctrl.entered.notified()).await;
        routed_send(&client, ChipId(10), &[b"early-1", b"early-2"], None).await;
        let c_get = client.clone();
        let mut get = tokio::spawn(async move { c_get.get_capture(ChipId(10)).await });
        assert_pending(&mut get).await;
        assert_eq!(wait(client.list_captures()).await.unwrap().len(), 1);
        wait(client.create_capture(ChipId(11), enabled_params())).await.unwrap();
        assert!(wait(client.get_capture(ChipId(11))).await.unwrap().unwrap().enabled);
        slow_ctrl.gate.send_replace(true);
        assert!(wait(get).await.unwrap().unwrap().unwrap().enabled);
        client.update_capture(ChipId(10), false).await.unwrap();
        assert_eq!(slow_ctrl.recorded(), vec![b"early-1".as_slice(), b"early-2"]);
    }

    #[tokio::test]
    async fn failed_file_open_reports_disabled_and_allows_immediate_retry() {
        let (client, _guard) =
            chip(13, [ready(Err(std::io::Error::other("denied"))), opener(false).0]).await;
        assert!(!client.get_capture(ChipId(13)).await.unwrap().unwrap().enabled);
        client.update_capture(ChipId(13), true).await.unwrap();
        assert!(client.get_capture(ChipId(13)).await.unwrap().unwrap().enabled);
    }

    #[tokio::test]
    async fn detach_after_failed_open_restores_timestamp_and_zero_stats() {
        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "missing dir");
        let (client, _guard) = chip(15, [opener(false).0, ready(Err(missing))]).await;
        let first = wait(client.get_capture(ChipId(15))).await.unwrap().unwrap();
        assert!(first.seconds > 0);
        wait(client.update_capture(ChipId(15), false)).await.unwrap();
        let err = wait(client.update_capture(ChipId(15), true)).await.unwrap_err();
        let netsim_model::ClientError::Framework(boxed) = err else {
            panic!("expected Framework error, got {err:?}");
        };
        let Some(actor_framework::FrameworkError::ServiceError(crate::CaptureError::Io(io_err))) =
            boxed.downcast_ref::<actor_framework::FrameworkError<crate::CaptureError>>()
        else {
            panic!("expected CaptureError::Io, got {boxed:?}");
        };
        assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
        assert!(!wait(client.get_capture(ChipId(15))).await.unwrap().unwrap().enabled);
        wait(client.detach_capture(ChipId(15))).await.unwrap();
        let info = wait(client.get_capture(ChipId(15))).await.unwrap().unwrap();
        assert!(!info.valid);
        assert!(!info.enabled);
        assert_eq!((info.seconds, info.nanos), (first.seconds, first.nanos));
        assert_eq!((info.records_written, info.bytes_written), (0, 0));
    }

    #[tokio::test]
    async fn disable_during_pending_failed_open_restores_previous_timestamp() {
        let (fail_open, ctrl) = gated_failing_opener();
        let (client, _guard) = chip(16, [opener(false).0, fail_open]).await;
        let first = wait(client.get_capture(ChipId(16))).await.unwrap().unwrap();
        assert!(first.seconds > 0);
        wait(client.update_capture(ChipId(16), false)).await.unwrap();
        let c_en = client.clone();
        let en = tokio::spawn(async move { c_en.update_capture(ChipId(16), true).await });
        wait(ctrl.entered.notified()).await;
        let c_dis = client.clone();
        let mut dis = tokio::spawn(async move { c_dis.update_capture(ChipId(16), false).await });
        assert_pending(&mut dis).await;
        assert!(!wait(client.list_captures()).await.unwrap()[0].enabled);
        ctrl.gate.send_replace(true);
        assert!(wait(en).await.unwrap().is_err());
        let dis_info = wait(dis).await.unwrap().unwrap();
        assert!(!dis_info.enabled);
        assert_eq!((dis_info.seconds, dis_info.nanos), (first.seconds, first.nanos));
        let info = wait(client.get_capture(ChipId(16))).await.unwrap().unwrap();
        assert!(!info.enabled);
        assert_eq!((info.seconds, info.nanos), (first.seconds, first.nanos));
    }

    #[tokio::test]
    async fn detach_during_pending_failed_open_restores_previous_timestamp() {
        let (fail_open, ctrl) = gated_failing_opener();
        let (client, _guard) = chip(17, [opener(false).0, fail_open]).await;
        let first = wait(client.get_capture(ChipId(17))).await.unwrap().unwrap();
        assert!(first.seconds > 0);
        wait(client.update_capture(ChipId(17), false)).await.unwrap();
        let c_en = client.clone();
        let en = tokio::spawn(async move { c_en.update_capture(ChipId(17), true).await });
        wait(ctrl.entered.notified()).await;
        let c_det = client.clone();
        let mut det = tokio::spawn(async move { c_det.detach_capture(ChipId(17)).await });
        assert_pending(&mut det).await;
        assert!(!wait(client.list_captures()).await.unwrap()[0].valid);
        ctrl.gate.send_replace(true);
        assert!(wait(en).await.unwrap().is_err());
        wait(det).await.unwrap().unwrap();
        let info = wait(client.get_capture(ChipId(17))).await.unwrap().unwrap();
        assert!(!info.valid);
        assert!(!info.enabled);
        assert_eq!((info.seconds, info.nanos), (first.seconds, first.nanos));
        assert_eq!((info.records_written, info.bytes_written), (0, 0));
    }

    #[tokio::test]
    async fn cancelled_chained_open_restores_previous_timestamp() {
        let (head_open, head_ctrl) = opener(true);
        let (next_open, next_ctrl) = opener(false);
        let (client, _guard) = chip(18, [head_open, next_open]).await;
        wait(head_ctrl.entered.notified()).await;
        let first = wait(client.list_captures()).await.unwrap().remove(0);
        assert!(first.seconds > 0);
        let c_dis = client.clone();
        let mut dis = tokio::spawn(async move { c_dis.update_capture(ChipId(18), false).await });
        assert_pending(&mut dis).await;
        assert!(!wait(client.list_captures()).await.unwrap()[0].enabled);
        let c_en = client.clone();
        let mut en = tokio::spawn(async move { c_en.update_capture(ChipId(18), true).await });
        assert_pending(&mut en).await;
        assert!(wait(client.list_captures()).await.unwrap()[0].enabled);
        let c_dis2 = client.clone();
        let mut dis2 = tokio::spawn(async move { c_dis2.update_capture(ChipId(18), false).await });
        assert_pending(&mut dis2).await;
        let during = wait(client.list_captures()).await.unwrap().remove(0);
        assert!(!during.enabled);
        assert_eq!((during.seconds, during.nanos), (first.seconds, first.nanos));
        head_ctrl.gate.send_replace(true);
        wait(dis).await.unwrap().unwrap();
        let dis2_info = wait(dis2).await.unwrap().unwrap();
        assert_eq!((dis2_info.seconds, dis2_info.nanos), (first.seconds, first.nanos));
        let en_info = wait(en).await.unwrap().unwrap();
        assert!(!en_info.enabled);
        assert_eq!((en_info.seconds, en_info.nanos), (first.seconds, first.nanos));
        assert!(!next_ctrl.opened.load(Ordering::SeqCst));
        let info = wait(client.get_capture(ChipId(18))).await.unwrap().unwrap();
        assert_eq!((info.seconds, info.nanos), (first.seconds, first.nanos));
    }

    #[tokio::test]
    async fn cancelled_chained_open_waits_for_failing_prior_open() {
        let (fail_open, ctrl) = gated_failing_opener();
        let (next_open, next_ctrl) = opener(false);
        let (client, _guard) = chip(23, [opener(false).0, fail_open, next_open]).await;
        let first = wait(client.get_capture(ChipId(23))).await.unwrap().unwrap();
        assert!(first.seconds > 0);
        wait(client.update_capture(ChipId(23), false)).await.unwrap();
        let (c_en1, c_dis1, c_en2, c_dis2) =
            (client.clone(), client.clone(), client.clone(), client.clone());
        let en1 = tokio::spawn(async move { c_en1.update_capture(ChipId(23), true).await });
        wait(ctrl.entered.notified()).await;
        let mut dis1 = tokio::spawn(async move { c_dis1.update_capture(ChipId(23), false).await });
        assert_pending(&mut dis1).await;
        let mut en2 = tokio::spawn(async move { c_en2.update_capture(ChipId(23), true).await });
        assert_pending(&mut en2).await;
        let mut dis2 = tokio::spawn(async move { c_dis2.update_capture(ChipId(23), false).await });
        assert_pending(&mut dis2).await;
        assert_pending(&mut en2).await;
        ctrl.gate.send_replace(true);
        assert!(wait(en1).await.unwrap().is_err());
        wait(dis1).await.unwrap().unwrap();
        wait(dis2).await.unwrap().unwrap();
        let en2_info = wait(en2).await.unwrap().unwrap();
        assert!(!en2_info.enabled);
        assert_eq!((en2_info.seconds, en2_info.nanos), (first.seconds, first.nanos));
        assert!(!next_ctrl.opened.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn deleted_chained_open_returns_chip_not_found() {
        let (head_open, head_ctrl) = opener(true);
        let (next_open, next_ctrl) = opener(false);
        let (client, _guard) = chip(19, [head_open, next_open]).await;
        wait(head_ctrl.entered.notified()).await;
        let (c_dis, c_en, c_del) = (client.clone(), client.clone(), client.clone());
        let mut dis = tokio::spawn(async move { c_dis.update_capture(ChipId(19), false).await });
        assert_pending(&mut dis).await;
        let mut en = tokio::spawn(async move { c_en.update_capture(ChipId(19), true).await });
        assert_pending(&mut en).await;
        let mut del = tokio::spawn(async move { c_del.delete_capture(ChipId(19)).await });
        assert_pending(&mut del).await;
        head_ctrl.gate.send_replace(true);
        wait(dis).await.unwrap().unwrap();
        wait(del).await.unwrap().unwrap();
        let err = wait(en).await.unwrap().unwrap_err();
        let netsim_model::ClientError::Framework(boxed) = err else {
            panic!("expected Framework error, got {err:?}");
        };
        assert!(matches!(
            boxed.downcast_ref::<actor_framework::FrameworkError<crate::CaptureError>>(),
            Some(actor_framework::FrameworkError::ServiceError(crate::CaptureError::Chip(
                netsim_model::ChipError::ChipNotFound(ChipId(19))
            )))
        ));
        assert!(!next_ctrl.opened.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn tick_writers_prunes_failed_file_writer_and_clears_enabled_flag() {
        let mut actor = CaptureActor::new(false, None);
        let mut entity =
            InternalCaptureInfo::from_create_params(ChipId(14), enabled_params()).unwrap();
        let w = spawn_writer(None, ready(Err(std::io::Error::other("denied"))));
        assert!(matches!(wait(w.open_watch.clone().wait()).await, OpenResult::Failed(_, _)));
        entity.info.seconds = 42;
        entity.pending_opens.push_back(((42, 0), w.open_watch.clone()));
        actor.file_writers.insert(ChipId(14), w);
        actor.entities.insert(ChipId(14), entity);
        actor.tick_writers();
        let e = &actor.entities[&ChipId(14)];
        assert!(actor.file_writers.is_empty() && !e.enabled_flag.load(Ordering::SeqCst));
        assert!(!e.info.enabled && e.info.seconds == 0);
    }

    #[tokio::test]
    async fn detach_file_writer_reaps_finished_writers() {
        let mut actor = CaptureActor::new(false, None);
        let mut done = spawn_writer(None, opener(false).0);
        done.start_close();
        wait(done.close_done.wait_for(|&d| d)).await.unwrap();
        actor.closing_writers.push((ChipId(20), done));
        assert!(actor.latest_closing_watch(ChipId(20)).is_none());
        actor.detach_file_writer(ChipId(20));
        assert!(actor.closing_writers.is_empty());
    }

    #[tokio::test]
    async fn unchained_immediate_disable_still_opens() {
        let (open, ctrl) = opener(false);
        let mut w = spawn_writer(None, open);
        assert!(!w.try_cancel_unopened_empty());
        wait(w.finish()).await;
        assert!(ctrl.opened.load(Ordering::SeqCst));
    }

    async fn detach_chained(next: OpenerFuture, pkt: Option<&'static [u8]>) -> (usize, bool, bool) {
        let mut actor = CaptureActor::new(false, None);
        let (head_open, head_ctrl) = opener(true);
        actor.file_writers.insert(ChipId(20), spawn_writer(None, head_open));
        wait(head_ctrl.entered.notified()).await;
        actor.detach_file_writer(ChipId(20));
        let mut w = spawn_writer(actor.latest_closing_watch(ChipId(20)), next);
        if let Some(d) = pkt {
            send_pkt(&mut w, d);
        }
        actor.file_writers.insert(ChipId(20), w);
        actor.detach_file_writer(ChipId(20));
        let mut w_close = actor.latest_closing_watch(ChipId(20)).unwrap();
        let (len, pending) = (actor.closing_writers.len(), !*w_close.borrow());
        head_ctrl.gate.send_replace(true);
        (len, pending, *wait(w_close.wait_for(|&done| done)).await.unwrap())
    }

    #[tokio::test]
    async fn detach_cancels_unopened_empty_writer_without_preempting_head() {
        let (empty_open, empty_ctrl) = opener(false);
        assert_eq!(detach_chained(empty_open, None).await, (1, true, true));
        assert!(!empty_ctrl.opened.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn detach_retains_queued_unopened_writer_until_head_closes() {
        let (q_w, q_ctrl) = GatedCaptureWriter::boxed(Gate::None);
        assert_eq!(detach_chained(ready(Ok(q_w)), Some(b"q1")).await, (2, true, true));
        assert_eq!(q_ctrl.recorded(), vec![b"q1".as_slice()]);
    }

    #[tokio::test]
    async fn shutdown_waits_for_queued_packets_to_drain_and_flush() {
        let (gated, ctrl) = GatedCaptureWriter::boxed(Gate::Writes);
        let (client, mut guard) = chip(21, [ready(Ok(gated))]).await;
        routed_send(&client, ChipId(21), &[b"pkt-a", b"pkt-b"], Some(&ctrl.entered)).await;
        client.shutdown().await.unwrap();
        assert_pending(&mut guard.0).await;
        ctrl.gate.send_replace(true);
        wait(&mut guard.0).await.unwrap();
        assert_eq!(ctrl.recorded(), vec![b"pkt-a".as_slice(), b"pkt-b"]);
        assert!(ctrl.flushed.load(Ordering::SeqCst));
    }
}
