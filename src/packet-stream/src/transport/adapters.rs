// Copyright 2025 The Android Open Source Project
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
//=============================================================================
// src/transport/adapters.rs - Adapters for existing PacketStream
// implementations
//=============================================================================

use std::net::SocketAddr;

use async_trait::async_trait;
use futures::stream::StreamExt;
use tokio::net::TcpListener;

use crate::{
    error::{PacketStreamError, Result},
    streams::InitInfo,
    transport::traits::{PacketSink, PacketStream, TransportListener, into_packet_stream_sink},
    types::{ChipInfo, StreamAddress},
};

async fn accept_framed_stream<S>(stream: S) -> Result<(PacketStream, PacketSink, ChipInfo)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    let (mut stream, sink) = into_packet_stream_sink(stream);

    // Perform the init_info handshake
    let first_message = match stream.next().await {
        Some(Ok(msg)) => msg,
        Some(Err(PacketStreamError::Io(e))) if e.kind() == std::io::ErrorKind::InvalidData => {
            return Err(PacketStreamError::Protocol(crate::error::ProtocolError::InvalidFormat(
                format!("Invalid init_info frame: {e}"),
            )));
        }
        Some(Err(error)) => {
            tracing::debug!(%error, "Failed to read init_info handshake frame");
            return Err(PacketStreamError::ConnectionClosed);
        }
        None => return Err(PacketStreamError::ConnectionClosed),
    };
    let init_info: InitInfo = serde_json::from_slice(&first_message).map_err(|e| {
        PacketStreamError::Protocol(crate::error::ProtocolError::InvalidFormat(format!(
            "Failed to parse init_info: {e}"
        )))
    })?;

    Ok((stream, sink, init_info.chip_info))
}

pub(super) fn is_transient_accept_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

async fn accept_next_handshaked_stream<S, A, F, Fut>(
    mut accept_raw: F,
) -> Result<(PacketStream, PacketSink, ChipInfo, A)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
    A: Send,
    F: FnMut() -> Fut + Send,
    Fut: std::future::Future<Output = std::io::Result<(S, A)>> + Send,
{
    loop {
        let (stream, addr) = match accept_raw().await {
            Ok(accepted) => accepted,
            Err(error) if is_transient_accept_error(&error) => {
                tracing::debug!(%error, "Transient listener accept error, retrying");
                continue;
            }
            Err(error) => return Err(PacketStreamError::Io(error)),
        };

        match accept_framed_stream(stream).await {
            Ok((stream, sink, chip_info)) => return Ok((stream, sink, chip_info, addr)),
            Err(PacketStreamError::ConnectionClosed) => {
                tracing::debug!("Peer disconnected before completing init_info handshake");
            }
            Err(error) => return Err(error),
        }
    }
}

/// TCP listener adapter
pub struct TcpTransportListener {
    inner: TcpListener,
    local_addr: SocketAddr,
}

impl TcpTransportListener {
    pub async fn bind(addr: &str, port: u16) -> Result<Self> {
        let bind_addr = format!("{addr}:{port}");
        let listener = TcpListener::bind(&bind_addr).await?;
        let local_addr = listener.local_addr()?;

        Ok(Self { inner: listener, local_addr })
    }
}

#[async_trait]
impl TransportListener for TcpTransportListener {
    async fn accept(&mut self) -> Result<(PacketStream, PacketSink, ChipInfo, String)> {
        let (stream, sink, chip_info, peer_addr) =
            accept_next_handshaked_stream(|| self.inner.accept()).await?;

        Ok((stream, sink, chip_info, peer_addr.to_string()))
    }

    fn local_addr(&self) -> Result<StreamAddress> {
        Ok(StreamAddress::Tcp(self.local_addr))
    }

    async fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Unix Domain Socket listener adapter
#[cfg(unix)]
pub struct UdsTransportListener {
    inner: tokio::net::UnixListener,
    path: std::path::PathBuf,
    conn_counter: std::sync::Arc<std::sync::Mutex<u64>>,
}

#[cfg(unix)]
impl UdsTransportListener {
    pub fn bind(path: &str) -> Result<Self> {
        let path_buf = std::path::PathBuf::from(path);
        if path_buf.exists() {
            std::fs::remove_file(&path_buf)?;
        }
        let listener = tokio::net::UnixListener::bind(&path_buf)?;
        Ok(Self {
            inner: listener,
            path: path_buf,
            conn_counter: std::sync::Arc::new(std::sync::Mutex::new(0)),
        })
    }
}

#[cfg(unix)]
#[async_trait]
impl TransportListener for UdsTransportListener {
    async fn accept(&mut self) -> Result<(PacketStream, PacketSink, ChipInfo, String)> {
        let (stream, sink, chip_info, _) =
            accept_next_handshaked_stream(|| self.inner.accept()).await?;

        let mut count = self.conn_counter.lock().unwrap();
        let guid = format!("uds-{}", *count);
        *count += 1;

        Ok((stream, sink, chip_info, guid))
    }

    fn local_addr(&self) -> Result<StreamAddress> {
        Ok(StreamAddress::Uds(self.path.clone()))
    }

    async fn shutdown(&mut self) -> Result<()> {
        if self.path.exists() {
            let _ = std::fs::remove_file(&self.path);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use bytes::Bytes;
    use futures::SinkExt;

    use super::*;
    use crate::types::DeviceInfo;

    #[tokio::test(flavor = "current_thread")]
    async fn test_accept_next_handshaked_stream_retries_transient_accept_errors() {
        let (client_stream, server_stream) = tokio::io::duplex(1024);
        let (_, mut client_sink) = into_packet_stream_sink(client_stream);
        let init_info = InitInfo {
            chip_info: ChipInfo {
                device_info: Some(DeviceInfo {
                    name: "cvd-transient".to_string(),
                    kind: "CUTTLEFISH".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            transport_type: "TCP".to_string(),
        };
        client_sink.send(Bytes::from(serde_json::to_vec(&init_info).unwrap())).await.unwrap();

        let mut attempts: VecDeque<std::io::Result<(tokio::io::DuplexStream, u16)>> =
            VecDeque::from([
                Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted)),
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
                Ok((server_stream, 4242)),
            ]);

        let (_stream, _sink, chip_info, peer_port) = accept_next_handshaked_stream(|| {
            let res = attempts.pop_front().unwrap();
            std::future::ready(res)
        })
        .await
        .unwrap();

        assert_eq!(chip_info.device_info.unwrap().name, "cvd-transient");
        assert_eq!(peer_port, 4242);
        assert!(attempts.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_accept_next_handshaked_stream_propagates_fatal_accept_error() {
        let result = accept_next_handshaked_stream(|| {
            std::future::ready(Err::<(tokio::io::DuplexStream, ()), _>(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "bind lost",
            )))
        })
        .await;

        assert!(
            matches!(result, Err(PacketStreamError::Io(err)) if err.kind() == std::io::ErrorKind::PermissionDenied)
        );
    }
}
