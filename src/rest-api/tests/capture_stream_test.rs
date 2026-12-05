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

//! End-to-end tests for the `/v1/capture` WebSocket and `/v1/keepalive` HTTP
//! upgrade over a real socket.

use std::{net::SocketAddr, sync::Arc, time::SystemTime};

use ap_actor::ApClient;
use bytes::Bytes;
use capture_actor::{CaptureActor, CaptureClient};
use capture_api::{CaptureCreate, CaptureSender, Direction};
use device_actor::DeviceClient;
use device_api::{DeviceAction, DeviceActionResult};
use futures::SinkExt;
use netsim_model::{
    BluetoothMode, ChipId, ChipKind, ChipVariant, DeviceId, Position, ScannerParams,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::{Duration, timeout},
};

use crate::server_test::MockLinkClient;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Example key and accept value from RFC 6455, section 1.3.
const CLIENT_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const EXPECTED_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
const PCAP_HEADER_LEN: usize = 24;
const PCAP_RECORD_HEADER_LEN: usize = 16;
const DLT_BLUETOOTH_H4: u32 = 201;

struct World {
    addr: SocketAddr,
    capture_client: CaptureClient,
    device_rx: mpsc::Receiver<actor_framework::ResourceRequest<device_actor::DeviceActor>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl World {
    /// Starts a capture actor and the REST server with one disabled Bluetooth
    /// capture on chip 1.
    async fn new() -> Self {
        let (runner, capture_client) = capture_actor::new();
        let capture_task = tokio::spawn(runner.run(CaptureActor::new(false, None)));
        CaptureSender::create_capture(
            &capture_client,
            ChipId(1),
            CaptureCreate {
                chip_kind: ChipKind::BLUETOOTH,
                device_name: "ws-test".to_string(),
                adb_serial: String::new(),
                enabled_flag: Default::default(),
            },
        )
        .await
        .unwrap();

        let (device_tx, device_rx) = tokio::sync::mpsc::channel(8);
        let device_client =
            DeviceClient::new(Box::new(actor_framework::ResourceClient::new(device_tx)));
        let (ap_tx, _) = tokio::sync::mpsc::channel(1);
        let ap_client = ApClient::new(actor_framework::ResourceClient::new(ap_tx));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(netsim_rest_api::server::run(
            listener,
            device_client,
            Arc::new(MockLinkClient),
            ap_client,
            capture_client.clone(),
            "test".to_string(),
        ));
        World { addr, capture_client, device_rx, tasks: vec![capture_task, server_task] }
    }

    /// Sends a raw HTTP request string and returns the socket and response head.
    async fn send_raw_request(&self, request: &str) -> (TcpStream, String) {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();

        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(timeout(IO_TIMEOUT, stream.read_u8()).await.unwrap().unwrap());
        }
        (stream, String::from_utf8(head).unwrap())
    }

    /// Sends a request for `target` and returns the socket and response head.
    async fn request(&self, target: &str, upgrade: bool) -> (TcpStream, String) {
        let upgrade_headers = if upgrade {
            format!(
                "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
                 Sec-WebSocket-Key: {CLIENT_KEY}\r\n"
            )
        } else {
            String::new()
        };
        let request = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n{upgrade_headers}\r\n");
        self.send_raw_request(&request).await
    }

    async fn send_packet(&self, packet: &'static [u8]) {
        let tx = self.capture_client.packet_sender(ChipId(1)).await.unwrap();
        tx.send((SystemTime::now(), Direction::Sent, Bytes::from_static(packet))).unwrap();
    }

    /// Answers one `AddChipByGuid` request on `device_rx`, pushes `packet` to its
    /// sink, and awaits the `Delete` call triggered when the WebSocket closes.
    fn expect_ble_stream(
        &mut self,
        packet: &'static [u8],
    ) -> tokio::task::JoinHandle<netsim_model::DeviceAddChip> {
        let mut rx = std::mem::replace(&mut self.device_rx, mpsc::channel(1).1);
        tokio::spawn(async move {
            // Keep `sink` alive until `Delete` arrives so the client drives WebSocket closure
            // (dropping `sink` immediately closes `packet_rx` and aborts client writes on Windows).
            let (_sink, params) = match timeout(IO_TIMEOUT, rx.recv()).await.unwrap().unwrap() {
                actor_framework::ResourceRequest::Action {
                    id: None,
                    action: DeviceAction::AddChipByGuid { mut params },
                    respond_to,
                } => {
                    let mut sink = params.packet_sink.take().unwrap();
                    let _ = respond_to.send(Ok(DeviceActionResult::AddChipByGuidSuccess {
                        device_id: DeviceId(7),
                        chip_id: ChipId(11),
                    }));
                    sink.send(Bytes::from_static(packet)).await.unwrap();
                    (sink, *params)
                }
                other => panic!("Expected AddChipByGuid, got {other:?}"),
            };
            match timeout(IO_TIMEOUT, rx.recv()).await.unwrap().unwrap() {
                actor_framework::ResourceRequest::Delete { id, respond_to } => {
                    assert_eq!(id, DeviceId(7));
                    let _ = respond_to.send(Ok(()));
                }
                other => panic!("Expected Delete(DeviceId(7)), got {other:?}"),
            }
            params
        })
    }

    /// Answers one `AcquireKeepalive` request on `device_rx` with `lease_id` and
    /// awaits the `ReleaseKeepalive(lease_id)` call triggered on socket EOF.
    fn given_keepalive_lease(&mut self, lease_id: u64) -> tokio::task::JoinHandle<()> {
        let mut rx = std::mem::replace(&mut self.device_rx, mpsc::channel(1).1);
        tokio::spawn(async move {
            match timeout(IO_TIMEOUT, rx.recv()).await.unwrap().unwrap() {
                actor_framework::ResourceRequest::Action {
                    action: DeviceAction::AcquireKeepalive,
                    respond_to,
                    ..
                } => {
                    let _ = respond_to.send(Ok(DeviceActionResult::KeepaliveId(lease_id)));
                }
                other => panic!("Expected AcquireKeepalive, got {other:?}"),
            }
            match timeout(IO_TIMEOUT, rx.recv()).await.unwrap().unwrap() {
                actor_framework::ResourceRequest::Action {
                    action: DeviceAction::ReleaseKeepalive(id),
                    respond_to,
                    ..
                } => {
                    assert_eq!(id, lease_id);
                    let _ = respond_to.send(Ok(DeviceActionResult::Success));
                }
                other => panic!("Expected ReleaseKeepalive({lease_id}), got {other:?}"),
            }
        })
    }

    async fn when_request_keepalive(&self) -> (TcpStream, String) {
        let request = concat!(
            "GET /v1/keepalive HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Connection: Upgrade\r\n",
            "Upgrade: netsim-keepalive\r\n\r\n",
        );
        self.send_raw_request(request).await
    }

    fn then_switched_to_keepalive(&self, head: &str) {
        assert_eq!(status_line(head), "HTTP/1.1 101 Switching Protocols");
        assert!(head.to_ascii_lowercase().contains("upgrade: netsim-keepalive"));
    }

    async fn then_keepalive_released(&self, keepalive_task: tokio::task::JoinHandle<()>) {
        timeout(IO_TIMEOUT, keepalive_task).await.unwrap().unwrap();
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn status_line(head: &str) -> &str {
    head.lines().next().unwrap_or_default()
}

/// Reads one server frame and returns (opcode, payload).
async fn read_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    timeout(IO_TIMEOUT, async {
        let b0 = stream.read_u8().await.unwrap();
        let b1 = stream.read_u8().await.unwrap();
        assert_eq!(b0 & 0x80, 0x80, "expected a final frame");
        assert_eq!(b1 & 0x80, 0, "server frames must not be masked");
        let len = match b1 & 0x7f {
            126 => u64::from(stream.read_u16().await.unwrap()),
            127 => stream.read_u64().await.unwrap(),
            len => u64::from(len),
        };
        let mut payload = vec![0; len as usize];
        stream.read_exact(&mut payload).await.unwrap();
        (b0 & 0x0f, payload)
    })
    .await
    .unwrap()
}

/// Writes one masked client frame with a short payload.
async fn write_client_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) {
    assert!(payload.len() < 126);
    let mask = [0x12, 0x34, 0x56, 0x78];
    let mut frame = vec![0x80 | opcode, 0x80 | payload.len() as u8];
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    stream.write_all(&frame).await.unwrap();
}

// Scenario: A client streams a chip's packets as PCAP while file capture is off
#[tokio::test]
async fn test_capture_stream_sends_pcap() {
    let world = World::new().await;

    // When: a client upgrades on /v1/capture
    let (mut stream, head) = world.request("/v1/capture?chip_id=1", true).await;

    // Then: the server switches protocols with the RFC 6455 accept key
    assert_eq!(status_line(&head), "HTTP/1.1 101 Switching Protocols");
    assert!(
        head.to_ascii_lowercase()
            .contains(&format!("sec-websocket-accept: {}", EXPECTED_ACCEPT.to_ascii_lowercase()))
    );

    // And: the first message is the PCAP global header with the H4 link type
    let (opcode, header) = read_frame(&mut stream).await;
    assert_eq!(opcode, 0x2);
    assert_eq!(header.len(), PCAP_HEADER_LEN);
    assert_eq!(&header[0..4], &0xa1b2c3d4u32.to_le_bytes());
    assert_eq!(&header[20..24], &DLT_BLUETOOTH_H4.to_le_bytes());

    // When: the chip sends a packet
    world.send_packet(&[0x01, 0x03, 0x0c, 0x00]).await;

    // Then: the next message is one PCAP record holding that packet
    let (opcode, record) = read_frame(&mut stream).await;
    assert_eq!(opcode, 0x2);
    let incl_len = u32::from_le_bytes(record[8..12].try_into().unwrap()) as usize;
    assert_eq!(record.len(), PCAP_RECORD_HEADER_LEN + incl_len);
    assert!(record.ends_with(&[0x01, 0x03, 0x0c, 0x00]));

    // And: file capture is untouched
    let info = world.capture_client.get_capture(ChipId(1)).await.unwrap().unwrap();
    assert!(!info.enabled);
    assert_eq!(info.records_written, 0);

    // When: the client pings
    write_client_frame(&mut stream, 0x9, b"hi").await;
    // Then: the server answers with a pong carrying the same payload
    assert_eq!(read_frame(&mut stream).await, (0xA, b"hi".to_vec()));

    // When: the client closes
    write_client_frame(&mut stream, 0x8, &1000u16.to_be_bytes()).await;
    // Then: the server echoes a close frame
    assert_eq!(read_frame(&mut stream).await.0, 0x8);
}

// Scenario: Deleting the capture closes the stream
#[tokio::test]
async fn test_capture_stream_closes_on_delete() {
    let world = World::new().await;
    let (mut stream, head) = world.request("/v1/capture?chip_id=1", true).await;
    assert_eq!(status_line(&head), "HTTP/1.1 101 Switching Protocols");
    let _header = read_frame(&mut stream).await;

    world.capture_client.delete_capture(ChipId(1)).await.unwrap();

    assert_eq!(read_frame(&mut stream).await, (0x8, 1000u16.to_be_bytes().to_vec()));
}

// Scenario: Bad requests get an HTTP error instead of an upgrade
#[tokio::test]
async fn test_capture_stream_errors() {
    let world = World::new().await;

    let (_, head) = world.request("/v1/capture?chip_id=99", true).await;
    assert_eq!(status_line(&head), "HTTP/1.1 404 Not Found");

    let (_, head) = world.request("/v1/capture", true).await;
    assert_eq!(status_line(&head), "HTTP/1.1 400 Bad Request");

    let (_, head) = world.request("/v1/capture?chip_id=1", false).await;
    assert_eq!(status_line(&head), "HTTP/1.1 400 Bad Request");
}

// Scenario: BLE scan and sniff WebSockets register chips, stream packets, and delete on close
#[tokio::test]
async fn test_ble_scan_and_sniff_streams() {
    let mut world = World::new().await;
    let actor = world.expect_ble_stream(&[0x04, 0x3e, 0x02, 0x02, 0x00]);
    let (mut stream, head) = world.request("/v1/ble/scan?x=1.5&y=-2&z=3&active=true", true).await;
    assert_eq!(status_line(&head), "HTTP/1.1 101 Switching Protocols");
    assert_eq!(read_frame(&mut stream).await, (0x2, vec![0x04, 0x3e, 0x02, 0x02, 0x00]));
    write_client_frame(&mut stream, 0x8, &1000u16.to_be_bytes()).await;
    assert_eq!(read_frame(&mut stream).await.0, 0x8);
    let scan_add = actor.await.unwrap();
    assert_eq!(scan_add.device_config.pose.position, Position { x: 1.5, y: -2.0, z: 3.0 });
    assert!(matches!(
        scan_add.chip.variant.as_ref(),
        Some(ChipVariant::Bluetooth(bt))
            if matches!(bt.mode, BluetoothMode::Scanner(ScannerParams { active: true }))
    ));

    let mut world = World::new().await;
    let actor = world.expect_ble_stream(&[0x0b, 0xaa, 0xbb]);
    let (mut stream, head) = world.request("/v1/ble/sniff", true).await;
    assert_eq!(status_line(&head), "HTTP/1.1 101 Switching Protocols");
    assert_eq!(read_frame(&mut stream).await, (0x2, vec![0x0b, 0xaa, 0xbb]));
    write_client_frame(&mut stream, 0x8, &1000u16.to_be_bytes()).await;
    assert_eq!(read_frame(&mut stream).await.0, 0x8);
    let sniff_add = actor.await.unwrap();
    assert_eq!(sniff_add.device_config.pose.position, Position::default());
    assert!(matches!(
        sniff_add.chip.variant.as_ref(),
        Some(ChipVariant::Bluetooth(bt)) if matches!(bt.mode, BluetoothMode::Sniffer(_))
    ));
}

// Scenario: Invalid BLE scan/sniff query parameters or missing upgrade headers return 400
#[tokio::test]
async fn test_ble_stream_errors() {
    let world = World::new().await;
    for target in [
        "/v1/ble/scan?x=abc",
        "/v1/ble/scan?active=maybe",
        "/v1/ble/scan?unknown=1",
        "/v1/ble/sniff?active=true",
        "/v1/ble/sniff?z=NaN",
    ] {
        let (_, head) = world.request(target, true).await;
        assert_eq!(status_line(&head), "HTTP/1.1 400 Bad Request", "target: {target}");
    }
    let (_, head) = world.request("/v1/ble/scan", false).await;
    assert_eq!(status_line(&head), "HTTP/1.1 400 Bad Request");
    let (_, head) = world.request("/v1/ble/sniff", false).await;
    assert_eq!(status_line(&head), "HTTP/1.1 400 Bad Request");
}

// Scenario: A client connects to /v1/keepalive, acquires a lease, and EOF releases it
#[tokio::test]
async fn test_keepalive_upgrade_acquires_and_eof_releases() {
    // Given a running REST server expecting a keepalive lease
    let mut world = World::new().await;
    let keepalive_task = world.given_keepalive_lease(42);

    // When the client requests a keepalive upgrade
    let (stream, head) = world.when_request_keepalive().await;

    // Then the server switches protocols to netsim-keepalive
    world.then_switched_to_keepalive(&head);

    // When the client closes the connection (EOF)
    drop(stream);

    // Then the keepalive lease is released
    world.then_keepalive_released(keepalive_task).await;
}
