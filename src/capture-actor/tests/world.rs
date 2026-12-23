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
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use actor_framework::ResourceClient;
use bytes::Bytes;
use capture_actor::{CaptureActor, CaptureActorAction, CaptureClient, DataLinkType};
use capture_api::{CaptureAction, CaptureCreate, CaptureInfo, CaptureSender, Direction};
use netsim_model::{ChipError, ChipId, ChipKind, ClientError};
use netsim_packets::{PcapHeader, PcapRecordHeader};
use tokio::sync::mpsc;

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);
const STREAM_RECV_TIMEOUT: Duration = Duration::from_secs(2);
const H4_SENT_DIRECTION_HEADER: [u8; 4] = [0, 0, 0, 1];
const PCAP_MAGIC_NUMBER: u32 = 0xa1b2c3d4;

/// The BDD World for Capture Actor tests.
pub struct World {
    pub client: CaptureClient,
    raw_client: ResourceClient<CaptureActor>,
    pub temp_dir: PathBuf,
    pub keep_temp_dir: bool,
    actor_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(task) = self.actor_task.take() {
            task.abort();
        }
        if !self.keep_temp_dir && self.temp_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.temp_dir);
        }
    }
}

impl World {
    pub async fn new() -> Self {
        Self::new_with_default(false).await
    }

    pub async fn new_with_default(default_capture_enabled: bool) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let temp_dir =
            std::env::temp_dir().join(format!("netsim_capture_test_{}_{}", std::process::id(), id));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let (runner, raw_client) = actor_framework::ResourceActor::new(32);
        let client = CaptureClient::new(raw_client.clone());
        let actor = CaptureActor::new(default_capture_enabled, Some(temp_dir.clone()));
        let actor_task = Some(tokio::spawn(runner.run(actor)));

        World { client, raw_client, temp_dir, keep_temp_dir: false, actor_task }
    }

    pub async fn when_create_capture(
        &self,
        chip_id: u32,
        chip_kind: ChipKind,
        device_name: &str,
        enabled: bool,
    ) -> Result<(), ClientError> {
        self.when_create_capture_with_adb_serial(
            ChipId(chip_id),
            chip_kind,
            device_name,
            "",
            enabled,
        )
        .await
    }

    pub async fn when_create_capture_with_adb_serial(
        &self,
        chip_id: ChipId,
        chip_kind: ChipKind,
        device_name: &str,
        adb_serial: &str,
        enabled: bool,
    ) -> Result<(), ClientError> {
        let create_params = Self::build_capture_create(chip_kind, device_name, adb_serial, enabled);
        CaptureSender::create_capture(&self.client, chip_id, create_params).await
    }

    pub async fn when_update_capture(
        &self,
        chip_id: u32,
        enabled: bool,
    ) -> Result<CaptureInfo, ClientError> {
        self.client.update_capture(ChipId(chip_id), enabled).await
    }

    pub async fn when_delete_capture(&self, chip_id: u32) -> Result<(), ClientError> {
        self.client.delete_capture(ChipId(chip_id)).await
    }

    /// Enables a Bluetooth capture and uses live stream delivery to confirm
    /// `on_typed_stream` has processed each packet into the file writer.
    pub async fn when_bt_capture_with_enqueued_packets(
        &self,
        chip_id: u32,
        name: &str,
        packets: &[&[u8]],
    ) -> PathBuf {
        self.when_create_capture(chip_id, ChipKind::BLUETOOTH, name, true).await.unwrap();
        let filepath =
            self.client.get_capture(ChipId(chip_id)).await.unwrap().unwrap().filepath.unwrap();
        let mut stream_rx = self.when_stream_capture_started(chip_id).await;
        for pkt in packets {
            self.when_packet_is_sent(chip_id, pkt).await;
            let _ =
                tokio::time::timeout(STREAM_RECV_TIMEOUT, stream_rx.recv()).await.unwrap().unwrap();
        }
        filepath
    }

    /// Shuts down the actor and waits for its run loop (including `on_shutdown`) to exit.
    pub async fn when_shutdown_and_join(&mut self) {
        self.client.shutdown().await.unwrap();
        if let Some(task) = self.actor_task.take() {
            task.await.unwrap();
        }
    }

    fn parse_bt_h4_pcap_payloads(bytes: &[u8]) -> Result<Vec<&[u8]>, String> {
        use zerocopy::FromBytes;

        let (global_header, mut rest) = PcapHeader::read_from_prefix(bytes)
            .map_err(|err| format!("invalid 24-byte PCAP global header: {err:?}"))?;
        if global_header.magic_number.get() != PCAP_MAGIC_NUMBER {
            return Err(format!("unexpected PCAP magic: {:#x}", global_header.magic_number.get()));
        }
        if global_header.network.get() != DataLinkType::BluetoothH4.as_u32() {
            return Err(format!("unexpected PCAP network: {}", global_header.network.get()));
        }

        let mut payloads = Vec::new();
        while !rest.is_empty() {
            let (record_header, after_header) = PcapRecordHeader::read_from_prefix(rest)
                .map_err(|err| format!("invalid PCAP record header: {err:?}"))?;
            let incl_len = record_header.incl_len.get() as usize;
            if after_header.len() < incl_len {
                return Err(format!(
                    "truncated PCAP record: expected {incl_len} bytes, found {}",
                    after_header.len()
                ));
            }
            let (body, tail) = after_header.split_at(incl_len);
            let payload = body
                .strip_prefix(&H4_SENT_DIRECTION_HEADER)
                .ok_or_else(|| "Bluetooth H4 record missing sent direction header".to_string())?;
            payloads.push(payload);
            rest = tail;
        }
        Ok(payloads)
    }

    /// Immediately reads `path` without polling and verifies the Bluetooth H4
    /// PCAP global header and every sent record payload in order.
    pub fn then_pcap_file_immediately_contains_bt_payloads(
        &self,
        path: &Path,
        expected_payloads: &[&[u8]],
    ) {
        let bytes = std::fs::read(path).expect("capture file should be readable immediately");
        let actual_payloads = Self::parse_bt_h4_pcap_payloads(&bytes).unwrap();
        assert_eq!(actual_payloads, expected_payloads);
    }

    /// Polls `path` until the Bluetooth H4 PCAP file contains all expected
    /// sent payloads in order (used for asynchronous periodic tick flushes).
    pub async fn then_pcap_file_eventually_contains_bt_payloads(
        &self,
        path: &Path,
        expected_payloads: &[&[u8]],
    ) {
        self.poll_until(|| async {
            let bytes = std::fs::read(path).ok()?;
            let actual = Self::parse_bt_h4_pcap_payloads(&bytes).ok()?;
            (actual == expected_payloads).then_some(())
        })
        .await;
    }

    pub async fn when_detach_capture(&self, chip_id: ChipId) -> Result<(), ClientError> {
        self.client.detach_capture(chip_id).await
    }

    pub async fn when_prune_detached_captures(&self) -> Result<(), ClientError> {
        self.client.prune_detached_captures().await
    }

    pub async fn when_create_capture_with_flag(
        &self,
        chip_id: ChipId,
        chip_kind: ChipKind,
        device_name: &str,
        enabled: bool,
    ) -> Arc<AtomicBool> {
        let params = Self::build_capture_create(chip_kind, device_name, "", enabled);
        let flag = params.enabled_flag.clone();
        CaptureSender::create_capture(&self.client, chip_id, params).await.unwrap();
        flag
    }

    pub async fn then_capture_is(
        &self,
        chip_id: ChipId,
        expected_valid: bool,
        expected_enabled: bool,
    ) -> CaptureInfo {
        let info = self.client.get_capture(chip_id).await.unwrap().unwrap();
        assert_eq!(info.valid, expected_valid);
        assert_eq!(info.enabled, expected_enabled);
        info
    }

    #[cfg(target_os = "linux")]
    pub fn then_capture_fd_is_open(&self, path: &Path, expected_open: bool) {
        let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let is_open = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| std::fs::read_link(entry.path()).is_ok_and(|link| link == target));
        assert_eq!(
            is_open,
            expected_open,
            "expected {} to be {}",
            target.display(),
            if expected_open { "open" } else { "closed" }
        );
    }

    pub async fn when_set_capture_directory(&self, path: std::path::PathBuf) {
        self.client.set_capture_directory(path).await.expect("Failed to set capture directory");
    }

    pub async fn then_capture_is_none(&self, chip_id: u32) {
        self.poll_until(|| async {
            let info = self.client.get_capture(ChipId(chip_id)).await.unwrap();
            if info.is_none() { Some(()) } else { None }
        })
        .await;
    }

    pub async fn then_capture_is_enabled(&self, chip_id: u32, expected_enabled: bool) {
        self.poll_until(|| async {
            let info = self.client.get_capture(ChipId(chip_id)).await.unwrap();
            if let Some(info) = info
                && info.enabled == expected_enabled
            {
                return Some(());
            }
            None
        })
        .await;
    }

    pub async fn then_capture_stats_are(
        &self,
        chip_id: u32,
        expected_records: u64,
        expected_bytes: u64,
    ) {
        self.poll_until(|| async {
            let info = self.client.get_capture(ChipId(chip_id)).await.unwrap();
            if let Some(info) = info
                && info.records_written == expected_records
                && info.bytes_written == expected_bytes
            {
                return Some(());
            }
            None
        })
        .await;
    }

    pub async fn when_packet_is_sent(&self, chip_id: u32, packet: &[u8]) {
        self.when_timed_packet_is_sent(chip_id, SystemTime::now(), packet).await;
    }

    pub async fn when_dummy_packet_is_sent(&self, chip_id: u32) {
        self.when_packet_is_sent(chip_id, &[0, 1, 2, 3]).await;
    }

    pub async fn then_capture_file_exists(&self) {
        self.poll_until(|| async {
            let entries: Vec<_> =
                std::fs::read_dir(&self.temp_dir).unwrap().map(|r| r.unwrap().path()).collect();
            if entries.len() == 1 { Some(()) } else { None }
        })
        .await;
    }

    pub async fn then_capture_file_has_dlt(&self, expected_dlt: DataLinkType) {
        self.poll_until(|| async {
            // Safely open directory, retry if not created yet
            let dir_entries = std::fs::read_dir(&self.temp_dir).ok()?;

            let mut paths = Vec::new();
            for entry in dir_entries {
                paths.push(entry.ok()?.path());
            }

            // Expect exactly one capture file
            if paths.len() != 1 {
                return None;
            }

            // Safely read file, retry if locked/being written
            let bytes = std::fs::read(&paths[0]).ok()?;
            if bytes.len() < 24 {
                return None;
            }

            // Safely parse header
            use zerocopy::FromBytes;
            let (header, _) = PcapHeader::read_from_prefix(&bytes).ok()?;

            if header.magic_number.get() == PCAP_MAGIC_NUMBER
                && header.network.get() == expected_dlt.as_u32()
            {
                Some(())
            } else {
                None
            }
        })
        .await;
    }

    pub async fn then_capture_filepath_is(&self, chip_id: u32, expected_path: &Path) {
        let info = self.client.get_capture(netsim_model::ChipId(chip_id)).await.unwrap().unwrap();
        assert_eq!(info.filepath.as_deref(), Some(expected_path));
        assert!(expected_path.exists());
    }

    pub async fn then_capture_error_is_chip_not_found<T: std::fmt::Debug>(
        &self,
        res: Result<T, netsim_model::ClientError>,
        expected_id: u32,
    ) {
        use actor_framework::FrameworkError;
        use capture_actor::CaptureError;
        use netsim_model::{ChipError, ChipId, ClientError};

        let err = res.expect_err("Expected ClientError::Framework(ChipNotFound)");
        match err {
            ClientError::Framework(boxed) => {
                match boxed.downcast_ref::<FrameworkError<CaptureError>>() {
                    Some(FrameworkError::ServiceError(CaptureError::Chip(
                        ChipError::ChipNotFound(id),
                    ))) => {
                        assert_eq!(*id, ChipId(expected_id));
                    }
                    other => panic!("Unexpected service error: {other:?}"),
                }
            }
            other => panic!("Expected ClientError::Framework, got: {other:?}"),
        }
    }

    async fn poll_until<F, Fut, T>(&self, mut f: F) -> T
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(2);
        while start.elapsed() < timeout {
            if let Some(res) = f().await {
                return res;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("Timeout waiting for condition");
    }

    fn build_capture_create(
        chip_kind: ChipKind,
        device_name: &str,
        adb_serial: &str,
        enabled: bool,
    ) -> CaptureCreate {
        CaptureCreate {
            chip_kind,
            device_name: device_name.to_string(),
            adb_serial: adb_serial.to_string(),
            enabled_flag: Arc::new(AtomicBool::new(enabled)),
        }
    }

    /// BDD Step: Invokes `ResourceClient::create` without a `ChipId` to exercise missing-ID validation.
    pub async fn when_create_without_chip_id(
        &self,
        kind: ChipKind,
        device_name: &str,
        enabled: bool,
    ) -> Result<ChipId, ClientError> {
        let params = Self::build_capture_create(kind, device_name, "", enabled);
        self.raw_client.create(params).await.map_err(ClientError::from)
    }

    pub async fn when_detach_without_chip_id(&self) -> Result<(), ClientError> {
        let action = CaptureActorAction::Api(CaptureAction::Detach);
        self.raw_client.perform_action(None, action).await.map(|_| ()).map_err(ClientError::from)
    }

    async fn open_stream_and_read_header(&self, chip_id: u32) -> (mpsc::Receiver<Bytes>, Bytes) {
        let mut rx = self.client.stream_capture(ChipId(chip_id)).await.unwrap();
        let header_bytes =
            tokio::time::timeout(STREAM_RECV_TIMEOUT, rx.recv()).await.unwrap().unwrap();
        (rx, header_bytes)
    }

    /// BDD Step: Subscribes to the live stream and drains the initial PCAP global header.
    pub async fn when_stream_capture_started(&self, chip_id: u32) -> mpsc::Receiver<Bytes> {
        self.open_stream_and_read_header(chip_id).await.0
    }

    /// BDD Step: Subscribes to the live stream and returns the initial PCAP global header bytes.
    pub async fn when_stream_header_received(&self, chip_id: u32) -> Bytes {
        self.open_stream_and_read_header(chip_id).await.1
    }

    /// BDD Step: Sends a packet with an explicit timestamp through the chip's packet sender.
    pub async fn when_timed_packet_is_sent(
        &self,
        chip_id: u32,
        timestamp: SystemTime,
        payload: &[u8],
    ) {
        let tx =
            self.client.packet_sender(ChipId(chip_id)).await.expect("Failed to get packet sender");
        tx.send((timestamp, Direction::Sent, Bytes::copy_from_slice(payload)))
            .expect("Failed to send packet");
    }

    /// BDD Step: Asserts a client call failed with `ChipError::InvalidArguments`.
    pub fn then_error_is_invalid_arguments<T: std::fmt::Debug>(&self, res: Result<T, ClientError>) {
        let err = res.expect_err("Expected ClientError with ChipError::InvalidArguments");
        assert!(
            matches!(err.as_chip_error(), Some(ChipError::InvalidArguments(_))),
            "Expected InvalidArguments, got: {err:?}"
        );
    }

    /// BDD Step: Asserts the PCAP global header advertises the expected data link type.
    pub fn then_pcap_header_dlt_is(&self, header_bytes: &[u8], expected_dlt: DataLinkType) {
        use zerocopy::FromBytes;

        let header = PcapHeader::read_from_bytes(header_bytes).unwrap();
        assert_eq!(header.network.get(), expected_dlt.as_u32());
    }

    /// BDD Step: Asserts the next Bluetooth stream record carries the expected H4-sent payload.
    pub async fn then_next_stream_bt_payload_is(
        &self,
        rx: &mut mpsc::Receiver<Bytes>,
        expected_payload: &[u8],
    ) {
        use zerocopy::FromBytes;

        let record = tokio::time::timeout(STREAM_RECV_TIMEOUT, rx.recv()).await.unwrap().unwrap();
        let (_record_header, body) = PcapRecordHeader::read_from_prefix(&record).unwrap();
        let payload = body
            .strip_prefix(&H4_SENT_DIRECTION_HEADER)
            .expect("Bluetooth H4 stream record missing sent direction header");
        assert_eq!(payload, expected_payload);
    }
}
