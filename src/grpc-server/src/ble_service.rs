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

use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use device_actor::{DeviceClient, DeviceError};
use futures::SinkExt;
use grpcio::{RpcContext, RpcStatus, RpcStatusCode, ServerStreamingSink, WriteFlags};
use netsim_model::{
    BluetoothMode, ClientError, DeviceAddChip, DeviceConfig, Pose, Position, ScannerParams,
    SnifferParams,
};
use netsim_proto::{
    ble_service::{ScanRequest, ScanResponse, SniffRequest, SniffResponse},
    ble_service_grpc::BleService,
};
use tokio::sync::mpsc;

use crate::err::{Code, log_actor_error, warn_unless_client_disconnect};

static SCANNER_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn build_ble_chip(
    name: &'static str,
    product_name: &'static str,
    mode: BluetoothMode,
    proto_position: Option<&netsim_proto::model::Position>,
) -> (DeviceAddChip, mpsc::Receiver<Bytes>) {
    let (packet_tx, packet_rx) = mpsc::channel::<Bytes>(100);

    let app_sink: netsim_model::PacketSink =
        Box::pin(futures::sink::unfold(packet_tx, |tx, item: Bytes| async move {
            tx.send(item)
                .await
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e.to_string()))?;
            Ok(tx)
        }));

    let position = proto_position.map(|p| Position { x: p.x, y: p.y, z: p.z }).unwrap_or_default();

    let id = SCANNER_ID_COUNTER.fetch_add(1, Ordering::SeqCst);
    let guid = format!("{name}-{id}");

    let device_config = DeviceConfig {
        name: guid.clone(),
        visible: true,
        pose: Pose { position, orientation: Default::default() },
        builtin: true,
        device_info: None,
    };

    let chip = netsim_model::Chip {
        name: name.to_string(),
        manufacturer: "Netsim".to_string(),
        product_name: product_name.to_string(),
        kind: netsim_model::ChipKind::BLUETOOTH,
        variant: Some(netsim_model::ChipVariant::Bluetooth(Box::new(netsim_model::Bluetooth {
            address: String::new(),
            mode,
            bt_properties: Default::default(),
            ..Default::default()
        }))),
        ..Default::default()
    };

    let add_chip = DeviceAddChip {
        device_guid: guid,
        packet_stream: None,
        packet_sink: Some(app_sink),
        device_config,
        chip,
        avd_mac: None,
    };

    (add_chip, packet_rx)
}

/// Rejected caller input (such as a non-finite position) is a client error, so
/// it maps to `INVALID_ARGUMENT` instead of being logged as an internal error.
/// Returns `None` after logging any other error.
fn add_chip_error_status(
    device_client: &DeviceClient,
    error: &ClientError,
    code: Code,
    context: &str,
) -> Option<RpcStatus> {
    if matches!(DeviceError::downcast_from(error), Some(DeviceError::InvalidInput(_))) {
        tracing::debug!(%error, "{context}");
        return Some(RpcStatus::with_message(RpcStatusCode::INVALID_ARGUMENT, error.to_string()));
    }
    log_actor_error(error, device_client.is_shutting_down(), code, context);
    None
}

#[derive(Clone)]
pub(crate) struct BleServiceImpl {
    device_client: DeviceClient,
}

impl BleServiceImpl {
    pub(crate) fn new(device_client: DeviceClient) -> Self {
        Self { device_client }
    }
}

impl BleService for BleServiceImpl {
    fn scan(
        &mut self,
        ctx: RpcContext<'_>,
        req: ScanRequest,
        mut stream_sink: ServerStreamingSink<ScanResponse>,
    ) {
        let device_client = self.device_client.clone();

        ctx.spawn(async move {
            let (add_chip, mut packet_rx) = build_ble_chip(
                "BleScanner",
                "Scanner",
                BluetoothMode::Scanner(ScannerParams { active: req.active }),
                req.position.as_ref(),
            );

            if let Err(error) = device_client.add_chip(add_chip).await {
                let (code, context) = (Code::BleCreateScanner, "BLE scan create");
                if let Some(status) = add_chip_error_status(&device_client, &error, code, context) {
                    let _ = stream_sink.fail(status).await;
                }
                return;
            }

            // Forward packets from mpsc rx -> grpc stream.
            //
            // Note: When the gRPC stream disconnects, the receiver array loop stops
            // and `packet_rx` is dropped. The corresponding `packet_tx` is held by
            // the `packet_sink` inside the `BluetoothActor`. When the actor tries
            // to write to it and fails (broken pipe), the sink task naturally exits,
            // which automatically triggers `BluetoothActor::on_task_closed()`. This
            // lifecycle hook safely removes the corresponding sniffer/scanner
            // chip, and the overarching Device Actor auto-deletes the parent
            // device once empty.
            while let Some(packet) = packet_rx.recv().await {
                let mut resp = ScanResponse::new();
                resp.packet = packet.to_vec();
                if let Err(error) = stream_sink.send((resp, WriteFlags::default())).await {
                    warn_unless_client_disconnect(&error, Code::BleScanStream, "BLE scan");
                    break;
                }
            }
            let _ = stream_sink.close().await;
        });
    }

    fn sniff(
        &mut self,
        ctx: RpcContext<'_>,
        req: SniffRequest,
        mut stream_sink: ServerStreamingSink<SniffResponse>,
    ) {
        let device_client = self.device_client.clone();

        ctx.spawn(async move {
            let (add_chip, mut packet_rx) = build_ble_chip(
                "BleSniffer",
                "Sniffer",
                BluetoothMode::Sniffer(SnifferParams::default()),
                req.position.as_ref(),
            );

            if let Err(error) = device_client.add_chip(add_chip).await {
                let (code, context) = (Code::BleCreateSniffer, "BLE sniff create");
                if let Some(status) = add_chip_error_status(&device_client, &error, code, context) {
                    let _ = stream_sink.fail(status).await;
                }
                return;
            }

            // Forward packets from mpsc rx -> grpc stream
            while let Some(packet) = packet_rx.recv().await {
                let mut resp = SniffResponse::new();
                resp.packet = packet.to_vec();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                resp.timestamp = now.as_micros() as i64;
                if let Err(error) = stream_sink.send((resp, WriteFlags::default())).await {
                    warn_unless_client_disconnect(&error, Code::BleSniffStream, "BLE sniff");
                    break;
                }
            }
            let _ = stream_sink.close().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use actor_framework::ResourceRequest;
    use device_actor::DeviceActor;
    use device_api::DeviceAction;
    use futures::StreamExt;
    use netsim_proto::ble_service_grpc::{BleServiceClient, create_ble_service};

    use super::*;
    use crate::err::*;

    async fn check_ble(
        expected: Option<Code>,
        device: DeviceClient,
        scan: bool,
    ) -> Option<RpcStatus> {
        let mut failure = None;
        assert_locked_error_stats(expected, async {
            let (_s, ch) = start_grpc_service(create_ble_service(BleServiceImpl::new(device)));
            let c = BleServiceClient::new(ch);
            let first = if scan {
                c.scan(&ScanRequest::new()).unwrap().next().await.map(|r| r.map(drop))
            } else {
                c.sniff(&SniffRequest::new()).unwrap().next().await.map(|r| r.map(drop))
            };
            if let Some(Err(grpcio::Error::RpcFailure(status))) = first {
                failure = Some(status);
            }
        })
        .await;
        failure
    }

    fn rejecting_device_client(message: &'static str) -> DeviceClient {
        DeviceClient::new(Box::new(one_shot_client::<DeviceActor>(move |req| {
            let ResourceRequest::Action {
                action: DeviceAction::AddChipByGuid { .. },
                respond_to,
                ..
            } = req
            else {
                panic!("Expected AddChipByGuid action");
            };
            let _ = respond_to.send(Err(DeviceError::InvalidInput(message.into())));
        })))
    }

    #[tokio::test]
    async fn test_build_ble_chip_scanner_with_position() {
        let proto_pos =
            netsim_proto::model::Position { x: 1.5, y: -2.0, z: 3.25, ..Default::default() };
        let (add_chip, mut packet_rx) = build_ble_chip(
            "BleScanner",
            "Scanner",
            BluetoothMode::Scanner(ScannerParams { active: true }),
            Some(&proto_pos),
        );

        assert!(add_chip.device_guid.starts_with("BleScanner-"));
        assert_eq!(add_chip.device_config.name, add_chip.device_guid);
        assert_eq!(add_chip.device_config.pose.position, Position { x: 1.5, y: -2.0, z: 3.25 });
        assert_eq!(add_chip.chip.name, "BleScanner");
        assert_eq!(add_chip.chip.product_name, "Scanner");

        let is_scanner_mode = match add_chip.chip.variant {
            Some(netsim_model::ChipVariant::Bluetooth(ref bt)) => {
                matches!(bt.mode, BluetoothMode::Scanner(ScannerParams { active: true }))
            }
            _ => false,
        };
        assert!(is_scanner_mode);

        let mut sink = add_chip.packet_sink.expect("packet_sink should be Some");
        sink.send(Bytes::from_static(b"test-packet")).await.expect("send should succeed");
        let packet = packet_rx.recv().await.expect("receive should succeed");
        assert_eq!(packet, Bytes::from_static(b"test-packet"));
    }

    #[tokio::test]
    async fn test_build_ble_chip_sniffer_default_position_and_closed_rx() {
        let (add_chip, packet_rx) = build_ble_chip(
            "BleSniffer",
            "Sniffer",
            BluetoothMode::Sniffer(SnifferParams::default()),
            None,
        );

        assert!(add_chip.device_guid.starts_with("BleSniffer-"));
        assert_eq!(add_chip.device_config.pose.position, Position::default());
        assert_eq!(add_chip.chip.name, "BleSniffer");
        assert_eq!(add_chip.chip.product_name, "Sniffer");

        let is_sniffer_mode = match add_chip.chip.variant {
            Some(netsim_model::ChipVariant::Bluetooth(ref bt)) => {
                matches!(bt.mode, BluetoothMode::Sniffer(_))
            }
            _ => false,
        };
        assert!(is_sniffer_mode);

        drop(packet_rx);
        let mut sink = add_chip.packet_sink.expect("packet_sink should be Some");
        let err = sink
            .send(Bytes::from_static(b"after-drop"))
            .await
            .expect_err("send on closed rx should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ble_create_failure_records_error_stats() {
        for (s, c) in [(true, Code::BleCreateScanner), (false, Code::BleCreateSniffer)] {
            check_ble(Some(c), dummy_device_client(), s).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ble_shutdown_records_no_error_stats() {
        for scan in [true, false] {
            check_ble(None, shutting_down_device_client().await, scan).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ble_create_invalid_input_fails_stream_without_error_stats() {
        let message = "Device position must be finite";
        for scan in [true, false] {
            let status = check_ble(None, rejecting_device_client(message), scan)
                .await
                .unwrap_or_else(|| panic!("scan={scan}: stream should fail"));

            assert_eq!(status.code(), RpcStatusCode::INVALID_ARGUMENT, "scan={scan}");
            assert!(status.message().contains(message), "scan={scan}: {}", status.message());
        }
    }
}
