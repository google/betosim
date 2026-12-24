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

//! Async TCP connection setup and credit-paced stream reader/writer tasks.

use std::{
    io::ErrorKind,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use http_proxy::{Connector, ProxyBridgeGuard};
use slirp::{
    ConnectRoute, HostEvent, TCP_CHUNK_SIZE, TCP_MAX_IN_FLIGHT_BYTES, TcpEvent, TcpFlowKey,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{Semaphore, mpsc},
    time::timeout,
};
use tracing::debug;

use super::{OwnedTask, driver::HostEventMsg};

/// Fails blackholed host TCP connects in 15 s instead of waiting for slirp's
/// 75 s handshake timeout so guest apps (e.g. Happy Eyeballs) can fall back promptly.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounded grace period for flushing remaining port-80 uplink bytes into a slow
/// proxy after both host EOF and guest write shutdown; decoupled from
/// [`CONNECT_TIMEOUT`] so connect-fallback tuning does not alter drain length
/// (allows ~8.5 KiB/s minimum drain for a 128 KiB in-flight buffer).
pub const PROXY_BRIDGE_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
// Matches one flow's in-flight read budget so sequential reads reuse one slab.
const TCP_READ_SLAB_SIZE: usize = TCP_MAX_IN_FLIGHT_BYTES;

pub enum TcpConnectOutcome {
    Connected { stream: TcpStream, bridge: Option<ProxyBridgeGuard> },
    Failed,
    HostUnreachable,
    NetworkUnreachable,
}

pub enum TcpIoState {
    Connecting {
        _task: OwnedTask<()>,
    },
    Active {
        writer_tx: Option<mpsc::UnboundedSender<Bytes>>,
        read_sem: Arc<Semaphore>,
        reader_eof: Arc<AtomicBool>,
        _reader: OwnedTask<()>,
        writer: Option<OwnedTask<()>>,
        bridge: Option<ProxyBridgeGuard>,
    },
}

pub struct TcpConnectRequest {
    pub key: TcpFlowKey,
    pub route: ConnectRoute,
    pub proxy: Option<Connector>,
    pub event_tx: mpsc::Sender<HostEventMsg>,
}

impl TcpConnectRequest {
    pub fn spawn(self) -> TcpIoState {
        let Self { key, route, proxy, event_tx } = self;
        let task = tokio::spawn(async move {
            let outcome = timeout(CONNECT_TIMEOUT, connect_tcp(route, proxy))
                .await
                .unwrap_or(TcpConnectOutcome::Failed);
            let _ = event_tx.send(HostEventMsg::TcpConnectFinished { key, outcome }).await;
        });
        TcpIoState::Connecting { _task: OwnedTask(task) }
    }
}

async fn connect_tcp(route: ConnectRoute, proxy: Option<Connector>) -> TcpConnectOutcome {
    match route {
        ConnectRoute::ViaProxy(target) => {
            if let Some(connector) = proxy {
                return match connector.connect_guarded(target).await {
                    Ok((stream, bridge)) => TcpConnectOutcome::Connected { stream, bridge },
                    Err(err) => {
                        debug!(%target, %err, "Proxy connect failed");
                        TcpConnectOutcome::Failed
                    }
                };
            }
            connect_direct(target).await
        }
        ConnectRoute::Direct(target) => connect_direct(target).await,
    }
}

async fn connect_direct(target: SocketAddr) -> TcpConnectOutcome {
    match TcpStream::connect(target).await {
        Ok(stream) => TcpConnectOutcome::Connected { stream, bridge: None },
        Err(err) => {
            debug!(%target, %err, "TCP connect failed");
            match err.kind() {
                ErrorKind::HostUnreachable => TcpConnectOutcome::HostUnreachable,
                ErrorKind::NetworkUnreachable => TcpConnectOutcome::NetworkUnreachable,
                _ => TcpConnectOutcome::Failed,
            }
        }
    }
}

impl TcpIoState {
    pub fn attach(
        key: TcpFlowKey,
        stream: TcpStream,
        bridge: Option<ProxyBridgeGuard>,
        event_tx: &mpsc::Sender<HostEventMsg>,
    ) -> Self {
        let _ = stream.set_nodelay(true);
        let (reader_half, writer_half) = stream.into_split();
        let (writer_tx, writer_rx) = mpsc::unbounded_channel::<Bytes>();
        // Per-flow downlink read credit bucket driven by `TcpAction::GrantReadCredits`
        // so a fast host peer cannot buffer unbounded data ahead of a stalled guest.
        let read_sem = Arc::new(Semaphore::new(0));
        let reader_eof = Arc::new(AtomicBool::new(false));
        let reader = OwnedTask(tokio::spawn(
            TcpReaderTask {
                key,
                reader_half,
                read_sem: Arc::clone(&read_sem),
                reader_eof: Arc::clone(&reader_eof),
                event_tx: event_tx.clone(),
            }
            .run(),
        ));
        let writer =
            OwnedTask(tokio::spawn(run_tcp_writer(key, writer_half, writer_rx, event_tx.clone())));
        Self::Active {
            writer_tx: Some(writer_tx),
            read_sem,
            reader_eof,
            _reader: reader,
            writer: Some(writer),
            bridge,
        }
    }

    /// Moves the writer task and port-80 proxy bridge out for bounded graceful
    /// drain when host EOF was observed and the guest already called write
    /// shutdown, preventing `Close` from truncating buffered uplink bytes.
    /// A guest `RST` arriving after both half-closes also takes this bounded
    /// drain path because `SlirpCore` signals teardown via `TcpAction::Close`.
    pub fn take_graceful_drain(&mut self) -> Option<(OwnedTask<()>, ProxyBridgeGuard)> {
        let Self::Active { writer_tx, reader_eof, writer, bridge, .. } = self else {
            return None;
        };
        if writer_tx.is_some() || !reader_eof.load(Ordering::Acquire) || bridge.is_none() {
            return None;
        }
        let writer = writer.take()?;
        let bridge = bridge.take()?;
        Some((writer, bridge))
    }
}

struct TcpReaderTask {
    key: TcpFlowKey,
    reader_half: OwnedReadHalf,
    read_sem: Arc<Semaphore>,
    reader_eof: Arc<AtomicBool>,
    event_tx: mpsc::Sender<HostEventMsg>,
}

impl TcpReaderTask {
    async fn run(mut self) {
        let mut slab = BytesMut::with_capacity(TCP_READ_SLAB_SIZE);
        loop {
            let Ok(permit) = self.read_sem.acquire().await else {
                break;
            };
            if slab.capacity() < TCP_CHUNK_SIZE {
                slab.reserve(TCP_READ_SLAB_SIZE);
            }
            match (&mut self.reader_half).take(TCP_CHUNK_SIZE as u64).read_buf(&mut slab).await {
                Ok(0) => {
                    self.reader_eof.store(true, Ordering::Release);
                    let _ = self
                        .event_tx
                        .send(HostEventMsg::Core(HostEvent::Tcp(TcpEvent::Eof { key: self.key })))
                        .await;
                    break;
                }
                Ok(_) => {
                    permit.forget();
                    let data = slab.split().freeze();
                    if self
                        .event_tx
                        .send(HostEventMsg::Core(HostEvent::Tcp(TcpEvent::Data {
                            key: self.key,
                            data,
                        })))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(ref err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => {
                    let _ = self
                        .event_tx
                        .send(HostEventMsg::Core(HostEvent::Tcp(TcpEvent::Reset { key: self.key })))
                        .await;
                    break;
                }
            }
        }
    }
}

async fn run_tcp_writer(
    key: TcpFlowKey,
    mut writer_half: OwnedWriteHalf,
    mut writer_rx: mpsc::UnboundedReceiver<Bytes>,
    event_tx: mpsc::Sender<HostEventMsg>,
) {
    while let Some(chunk) = writer_rx.recv().await {
        if writer_half.write_all(&chunk).await.is_err() {
            let _ =
                event_tx.send(HostEventMsg::Core(HostEvent::Tcp(TcpEvent::Reset { key }))).await;
            return;
        }
        if event_tx
            .send(HostEventMsg::Core(HostEvent::Tcp(TcpEvent::WriteReady { key })))
            .await
            .is_err()
        {
            return;
        }
    }
    let _ = writer_half.shutdown().await;
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddrV4},
        pin::pin,
    };

    use slirp::SocketPair;
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn tcp_reader_blocks_readable_socket_until_credit_granted() {
        let listener =
            TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let client = client.expect("connect");
        let (mut server, _) = accepted.expect("accept");

        server.write_all(b"from-host").await.expect("write");
        let (reader_half, _writer_half) = client.into_split();
        timeout(Duration::from_secs(2), reader_half.readable())
            .await
            .expect("readable")
            .expect("io");

        let key = TcpFlowKey {
            pair: SocketPair::v4(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 42000),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, addr.port()),
            ),
            generation: 1,
        };
        let read_sem = Arc::new(Semaphore::new(0));
        let (event_tx, mut event_rx) = mpsc::channel(4);
        let mut reader = pin!(
            TcpReaderTask {
                key,
                reader_half,
                read_sem: Arc::clone(&read_sem),
                reader_eof: Arc::new(AtomicBool::new(false)),
                event_tx,
            }
            .run()
        );

        assert!(futures::poll!(reader.as_mut()).is_pending());
        assert!(event_rx.try_recv().is_err());

        let mut received = Vec::new();
        while received.len() < b"from-host".len() {
            read_sem.add_permits(1);
            let msg = timeout(Duration::from_secs(2), async {
                tokio::select! {
                    () = reader.as_mut() => panic!("reader exited early"),
                    msg = event_rx.recv() => msg.expect("msg"),
                }
            })
            .await
            .expect("data");
            let HostEventMsg::Core(HostEvent::Tcp(TcpEvent::Data { key: k, data })) = msg else {
                panic!("expected TcpEvent::Data");
            };
            assert_eq!(k, key);
            received.extend_from_slice(&data);
        }
        assert_eq!(received, b"from-host");
    }
}
