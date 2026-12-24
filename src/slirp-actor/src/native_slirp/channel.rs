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

//! Bounded guest-input and host-event channels for the native SLIRP wrapper.

use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use netsim_packets::MacAddress;
use tokio::sync::mpsc::{self, error::TrySendError};
use tracing::debug;

/// Guest-to-core messages carried on one FIFO channel so `RemoveGuests`
/// teardowns cannot reorder past earlier or subsequent uplink frames.
#[derive(Debug, PartialEq, Eq)]
pub enum GuestInput {
    Frame(Bytes),
    RemoveGuests(Vec<MacAddress>),
}

/// Bounded teardown headroom reserved above `frame_cap` so batched
/// `RemoveGuests` commands enqueue immediately even when the uplink frame queue
/// is full while still backpressuring storms.
const REMOVE_GUEST_HEADROOM: usize = 256;

/// Sender end of a bounded FIFO guest input channel that caps queued frames
/// while preserving lossless, backpressured `RemoveGuests` teardown commands.
pub struct GuestInputSender {
    tx: mpsc::Sender<GuestInput>,
    remove_headroom: usize,
}

impl GuestInputSender {
    pub fn try_send_frame(&self, frame: Bytes) -> SendOutcome {
        if self.tx.is_closed() {
            return SendOutcome::Closed;
        }
        if self.tx.capacity() <= self.remove_headroom {
            return SendOutcome::Full;
        }
        match self.tx.try_send(GuestInput::Frame(frame)) {
            Ok(()) => SendOutcome::Sent,
            Err(TrySendError::Full(_)) => SendOutcome::Full,
            Err(TrySendError::Closed(_)) => SendOutcome::Closed,
        }
    }

    pub async fn send_remove_guests(&self, macs: Vec<MacAddress>) {
        if !macs.is_empty() {
            let _ = self.tx.send(GuestInput::RemoveGuests(macs)).await;
        }
    }
}

/// Paired sender/receiver ends of a bounded-frame, lossless-teardown guest input channel.
pub struct GuestInputChannel {
    pub sender: GuestInputSender,
    pub receiver: mpsc::Receiver<GuestInput>,
}

impl GuestInputChannel {
    pub fn new(frame_cap: usize) -> Self {
        Self::with_remove_headroom(frame_cap, REMOVE_GUEST_HEADROOM)
    }

    fn with_remove_headroom(frame_cap: usize, remove_headroom: usize) -> Self {
        let (tx, receiver) = mpsc::channel(frame_cap.saturating_add(remove_headroom).max(1));
        Self { sender: GuestInputSender { tx, remove_headroom }, receiver }
    }
}

/// Channels connecting `SlirpActor` to [`super::run_native_slirp`].
pub struct NativeChannels {
    pub guest_rx: mpsc::Receiver<GuestInput>,
    pub downlink_tx: mpsc::Sender<Bytes>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SendOutcome {
    Sent,
    Full,
    Closed,
}

pub fn try_send_counted<T>(
    tx: &mpsc::Sender<T>,
    item: T,
    kind: &str,
    dropped: &AtomicU64,
) -> SendOutcome {
    match tx.try_send(item) {
        Ok(()) => SendOutcome::Sent,
        Err(TrySendError::Full(_)) => {
            dropped.fetch_add(1, Ordering::Relaxed);
            debug!(kind, "Dropping item: bounded queue full");
            SendOutcome::Full
        }
        Err(TrySendError::Closed(_)) => SendOutcome::Closed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_send_counted_reports_sent_full_and_closed() {
        let (tx, rx) = mpsc::channel(1);
        let dropped = AtomicU64::new(0);
        assert_eq!(try_send_counted(&tx, 1u8, "test", &dropped), SendOutcome::Sent);
        assert_eq!(try_send_counted(&tx, 2u8, "test", &dropped), SendOutcome::Full);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        drop(rx);
        assert_eq!(try_send_counted(&tx, 3u8, "test", &dropped), SendOutcome::Closed);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn guest_input_preserves_fifo_order_for_remove_guests_when_full() {
        let GuestInputChannel { sender: tx, receiver: mut rx } = GuestInputChannel::new(1);
        let mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        assert_eq!(tx.try_send_frame(Bytes::from_static(b"first")), SendOutcome::Sent);
        assert_eq!(tx.try_send_frame(Bytes::from_static(b"dropped")), SendOutcome::Full);
        tx.send_remove_guests(vec![mac]).await;

        assert_eq!(rx.try_recv().ok(), Some(GuestInput::Frame(Bytes::from_static(b"first"))));
        assert_eq!(rx.try_recv().ok(), Some(GuestInput::RemoveGuests(vec![mac])));
        assert_eq!(rx.try_recv().ok(), None);
    }

    #[tokio::test]
    async fn guest_input_applies_backpressure_when_teardown_backlog_fills() {
        let GuestInputChannel { sender: tx, receiver: mut rx } =
            GuestInputChannel::with_remove_headroom(1, 1);
        let mac_a = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x0a]);
        let mac_b = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x0b]);
        assert_eq!(tx.try_send_frame(Bytes::from_static(b"f1")), SendOutcome::Sent);
        tx.send_remove_guests(vec![mac_a]).await;

        let mut pending_remove = std::pin::pin!(tx.send_remove_guests(vec![mac_b]));
        assert!(
            futures::poll!(pending_remove.as_mut()).is_pending(),
            "teardown above cap must apply backpressure"
        );

        assert_eq!(rx.try_recv().ok(), Some(GuestInput::Frame(Bytes::from_static(b"f1"))));
        tokio::time::timeout(std::time::Duration::from_secs(1), pending_remove)
            .await
            .expect("backpressured teardown must complete once drained");
        assert_eq!(rx.try_recv().ok(), Some(GuestInput::RemoveGuests(vec![mac_a])));
        assert_eq!(rx.try_recv().ok(), Some(GuestInput::RemoveGuests(vec![mac_b])));
        assert_eq!(tx.try_send_frame(Bytes::from_static(b"f2")), SendOutcome::Sent);
        assert_eq!(rx.try_recv().ok(), Some(GuestInput::Frame(Bytes::from_static(b"f2"))));
    }

    #[test]
    fn guest_input_restores_frame_capacity_after_pop() {
        let GuestInputChannel { sender: tx, receiver: mut rx } = GuestInputChannel::new(1);
        assert_eq!(tx.try_send_frame(Bytes::from_static(b"a")), SendOutcome::Sent);
        assert_eq!(rx.try_recv().ok(), Some(GuestInput::Frame(Bytes::from_static(b"a"))));
        assert_eq!(tx.try_send_frame(Bytes::from_static(b"b")), SendOutcome::Sent);
    }

    #[test]
    fn guest_input_reports_closed_when_receiver_dropped() {
        let GuestInputChannel { sender: tx, receiver: rx } = GuestInputChannel::new(0);
        drop(rx);
        assert_eq!(tx.try_send_frame(Bytes::from_static(b"x")), SendOutcome::Closed);
    }
}
