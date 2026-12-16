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

use std::{io, net::SocketAddr};

use bytes::Bytes;
use common::util::bluetooth_mac::UNNAMED_HCI_SOCKET_DEVICE_PREFIX;
use device_actor::DeviceClient;
use device_api::{DeviceAddChip, DeviceConfig};
use futures::{StreamExt, sink};
use netsim_model::{Chip, ChipKind, ChipVariant, PacketSink, PacketStream};
use packet_stream::transport::H4Codec;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::codec::FramedRead;
use tracing::{info, warn};

const CHANNEL_BUFFER_CAPACITY: usize = 100;
const UNKNOWN_PORT: u16 = 0;

/// Start the async TCP transport for HCI connections.
///
/// Loops, accepting H4-framed HCI connections and registering a virtual Bluetooth chip.
pub async fn run(listener: TcpListener, device_client: DeviceClient) {
    let port = listener.local_addr().map_or(UNKNOWN_PORT, |a| a.port());
    info!(port, "Hci socket server is listening");

    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                info!(%addr, "Hci client address");
                tokio::spawn(handle_hci_client(stream, addr, device_client.clone()));
            }
            Err(error) => {
                warn!(
                    code = crate::err::Code::HciAcceptConnection as u32,
                    %error,
                    "Error accepting HCI connection"
                );
            }
        }
    }
}

fn build_chip(name: &str) -> Chip {
    Chip {
        name: name.to_string(),
        kind: ChipKind::BLUETOOTH,
        variant: ChipVariant::try_from(ChipKind::BLUETOOTH).ok(),
        ..Default::default()
    }
}

fn build_device_add_chip_request(
    name: String,
    packet_stream: PacketStream,
    packet_sink: PacketSink,
) -> DeviceAddChip {
    let chip = build_chip(&name);
    DeviceAddChip {
        device_guid: name.clone(),
        packet_stream: Some(packet_stream),
        packet_sink: Some(packet_sink),
        device_config: DeviceConfig { name, visible: true, ..Default::default() },
        chip,
        avd_mac: None,
    }
}

async fn handle_hci_client(stream: TcpStream, addr: SocketAddr, device_client: DeviceClient) {
    let (socket_rx, mut socket_tx) = stream.into_split();

    let (stream_tx, stream_rx) = mpsc::channel::<Bytes>(CHANNEL_BUFFER_CAPACITY);
    let (sink_tx, mut sink_rx) = mpsc::channel::<Bytes>(CHANNEL_BUFFER_CAPACITY);

    tokio::spawn(async move {
        let mut framed = FramedRead::new(socket_rx, H4Codec::default());
        while let Some(packet_result) = framed.next().await {
            match packet_result {
                Ok(packet) => {
                    if stream_tx.send(packet).await.is_err() {
                        break;
                    }
                }
                Err(error) => {
                    warn!(
                        code = crate::err::Code::HciSocketRead as u32,
                        %error,
                        %addr,
                        "Error reading from HCI socket"
                    );
                    break;
                }
            }
        }
        info!(%addr, "End socket reader connection");
    });

    tokio::spawn(async move {
        while let Some(bytes) = sink_rx.recv().await {
            if socket_tx.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });

    let name = format!("{UNNAMED_HCI_SOCKET_DEVICE_PREFIX}{addr}");
    let packet_stream: PacketStream = Box::new(ReceiverStream::new(stream_rx));
    let packet_sink: PacketSink =
        Box::pin(sink::unfold(sink_tx, |tx: mpsc::Sender<Bytes>, item: Bytes| async move {
            tx.send(item).await.map_err(|err| io::Error::new(io::ErrorKind::BrokenPipe, err))?;
            Ok(tx)
        }));

    let request = build_device_add_chip_request(name, packet_stream, packet_sink);

    if let Err(error) = device_client.add_chip(request).await {
        warn!(
            code = crate::err::Code::AddVirtualHciChip as u32,
            %error,
            %addr,
            "Failed to add virtual HCI chip"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use actor_framework::MockActorClient;
    use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
    use device_actor::DeviceActor;
    use device_api::{DeviceAction, DeviceActionResult, DeviceId};
    use futures::{SinkExt, sink, stream};
    use netsim_model::ChipId;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::err::Code;

    const HCI_RESET_CMD: [u8; 4] = [0x01, 0x03, 0x0c, 0x00];
    // H4 Command indicator (0x01) + opcode LSB (0x03) truncated before 3-byte header completes.
    const TRUNCATED_HCI_CMD_HEADER: [u8; 2] = [0x01, 0x03];

    async fn connected_tcp_pair() -> (TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind_addr = listener.local_addr().unwrap();
        let client_socket = TcpStream::connect(bind_addr).await.unwrap();
        let (server_socket, peer_addr) = listener.accept().await.unwrap();
        (client_socket, server_socket, peer_addr)
    }

    fn accepting_device_client() -> (DeviceClient, mpsc::Receiver<DeviceAddChip>) {
        let (req_tx, req_rx) = mpsc::channel(1);
        let mut mock = MockActorClient::<DeviceActor>::new();
        mock.expect_perform_action().once().returning(move |id, action| {
            assert!(id.is_none());
            match action {
                DeviceAction::AddChipByGuid { params } => {
                    req_tx.try_send(*params).unwrap();
                    Ok(DeviceActionResult::AddChipByGuidSuccess {
                        device_id: DeviceId(1),
                        chip_id: ChipId(1),
                    })
                }
                other => panic!("Unexpected DeviceAction: {other:?}"),
            }
        });
        (DeviceClient::new(Box::new(mock)), req_rx)
    }

    fn error_stats_subscriber()
    -> (Arc<ErrorStatsTable>, tracing::subscriber::DefaultGuard, tracing::Dispatch) {
        // b/582874820: keep >1 Dispatch alive so tracing_core never caches INTEREST_NEVER.
        let multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));
        let guard = tracing::subscriber::set_default(subscriber);
        (table, guard, multi_dispatch_guard)
    }

    #[test]
    fn test_build_chip_defaults() {
        let chip = build_chip("socket-127.0.0.1:1234");
        assert_eq!(chip.name, "socket-127.0.0.1:1234");
        assert!(chip.manufacturer.is_empty());
        assert!(chip.product_name.is_empty());
        assert_eq!(chip.kind, ChipKind::BLUETOOTH);
        assert!(matches!(chip.variant, Some(ChipVariant::Bluetooth(_))));
    }

    #[test]
    fn test_build_device_add_chip_request() {
        let stream: PacketStream = Box::new(stream::empty());
        let sink: PacketSink = Box::pin(sink::drain().sink_map_err(|e| match e {}));
        let request =
            build_device_add_chip_request("socket-127.0.0.1:1234".to_string(), stream, sink);
        assert_eq!(request.device_guid, "socket-127.0.0.1:1234");
        assert_eq!(request.device_config.name, "socket-127.0.0.1:1234");
        assert!(request.device_config.visible);
        assert!(!request.device_config.builtin);
    }

    #[tokio::test]
    async fn test_handle_hci_client_broken_pipe_after_socket_disconnect() {
        let (mut client_socket, server_socket, peer_addr) = connected_tcp_pair().await;
        let (device_client, mut req_rx) = accepting_device_client();

        handle_hci_client(server_socket, peer_addr, device_client).await;

        let mut added = req_rx.recv().await.unwrap();
        let packet_stream = added.packet_stream.take().unwrap();
        let mut packet_sink = added.packet_sink.take().unwrap();

        // Dropping `packet_stream` closes `stream_rx`, so the next H4 frame from the socket
        // causes `stream_tx.send` to fail and terminates the read task cleanly.
        drop(packet_stream);
        client_socket.write_all(&HCI_RESET_CMD).await.unwrap();

        // Dropping `client_socket` closes the peer TCP connection; subsequent writes on
        // `socket_tx` fail and terminate the write task, causing `packet_sink` to return
        // `io::ErrorKind::BrokenPipe`.
        drop(client_socket);
        let payload = Bytes::from_static(&[0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]);
        let err = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match packet_sink.send(payload.clone()).await {
                    Ok(()) => tokio::time::sleep(Duration::from_millis(1)).await,
                    Err(err) => return err,
                }
            }
        })
        .await
        .expect("timed out waiting for BrokenPipe error after socket disconnect");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_handle_hci_client_clean_eof_at_frame_boundary_ignores_error_stat() {
        let (table, _guard, _multi_dispatch_guard) = error_stats_subscriber();

        let (mut client_socket, server_socket, peer_addr) = connected_tcp_pair().await;
        let (device_client, mut req_rx) = accepting_device_client();

        handle_hci_client(server_socket, peer_addr, device_client).await;

        let mut added = req_rx.recv().await.unwrap();
        let mut packet_stream = added.packet_stream.take().unwrap();

        client_socket.write_all(&HCI_RESET_CMD).await.unwrap();
        client_socket.shutdown().await.unwrap();

        let packet = tokio::time::timeout(Duration::from_secs(2), packet_stream.next())
            .await
            .expect("timed out waiting for complete H4 packet");
        assert_eq!(packet, Some(Bytes::from_static(&HCI_RESET_CMD)));

        let next = tokio::time::timeout(Duration::from_secs(2), packet_stream.next())
            .await
            .expect("timed out waiting for HCI socket reader task to close stream");
        assert!(next.is_none());

        assert!(table.snapshot().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_handle_hci_client_truncated_packet_eof_records_error_stat() {
        let (table, _guard, _multi_dispatch_guard) = error_stats_subscriber();

        let (mut client_socket, server_socket, peer_addr) = connected_tcp_pair().await;
        let (device_client, mut req_rx) = accepting_device_client();

        handle_hci_client(server_socket, peer_addr, device_client).await;

        let mut added = req_rx.recv().await.unwrap();
        let mut packet_stream = added.packet_stream.take().unwrap();

        client_socket.write_all(&TRUNCATED_HCI_CMD_HEADER).await.unwrap();
        client_socket.shutdown().await.unwrap();

        // Wait for the spawned reader task to emit the error and drop `stream_tx`.
        let next = tokio::time::timeout(Duration::from_secs(2), packet_stream.next())
            .await
            .expect("timed out waiting for HCI socket reader task to close stream");
        assert!(next.is_none());

        assert_eq!(table.snapshot(), vec![(Code::HciSocketRead as u32, 1)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_handle_hci_client_add_virtual_hci_chip_failed_records_error_stat() {
        let (table, _guard, _multi_dispatch_guard) = error_stats_subscriber();
        let (_client_socket, server_socket, peer_addr) = connected_tcp_pair().await;

        let mut mock = MockActorClient::<DeviceActor>::new();
        mock.expect_perform_action().once().returning(|_id, _action| {
            // Returning Success instead of AddChipByGuidSuccess triggers ClientError::Recv.
            Ok(DeviceActionResult::Success)
        });

        handle_hci_client(server_socket, peer_addr, DeviceClient::new(Box::new(mock))).await;

        assert_eq!(table.snapshot(), vec![(Code::AddVirtualHciChip as u32, 1)]);
    }
}
