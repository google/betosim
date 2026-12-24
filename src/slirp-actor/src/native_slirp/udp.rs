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

//! Per-guest-endpoint UDP socket tasks with OS-isolated ICMP error reporting.

#[cfg(any(target_os = "linux", windows, test))]
use std::collections::VecDeque;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as StdUdpSocket},
    sync::{Arc, atomic::Ordering},
};

use bytes::{Bytes, BytesMut};
use slirp::{HostEvent, QuotedPacket, UdpEvent, UdpFlowKey};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{net::UdpSocket, sync::mpsc};
use tracing::debug;

use super::{IoDropCounters, OwnedTask, SendOutcome, try_send_counted};

// Matches EVENT_BATCH_LIMIT so a full single-flow burst fits before the socket task runs
// (also bounds `RecentUdpTargets` error history).
const UDP_WRITE_QUEUE_CAP: usize = super::EVENT_BATCH_LIMIT;
// Maximum 16-bit UDP datagram length so `recv_from` never silently truncates a valid datagram.
const MAX_UDP_DATAGRAM_LEN: usize = u16::MAX as usize;
// Holds two max-sized datagrams so consecutive splits amortize `BytesMut` reallocation.
const UDP_RECV_SLAB_SIZE: usize = 2 * MAX_UDP_DATAGRAM_LEN;
#[cfg(any(target_os = "linux", test))]
const ERRQUEUE_PAYLOAD_PREFIX_LEN: usize = 64;

pub struct UdpOutbound {
    pub target: SocketAddr,
    pub data: Bytes,
    pub offending_l3: QuotedPacket,
}

#[must_use]
pub struct UdpIoHandle {
    pub tx: mpsc::Sender<UdpOutbound>,
    _task: OwnedTask<()>,
}

#[cfg(any(target_os = "linux", windows, test))]
struct RecentUdpEntry {
    target: SocketAddr,
    offending_l3: QuotedPacket,
    #[cfg(any(target_os = "linux", test))]
    payload_len: usize,
    #[cfg(any(target_os = "linux", test))]
    prefix_len: usize,
    #[cfg(any(target_os = "linux", test))]
    payload_prefix: [u8; ERRQUEUE_PAYLOAD_PREFIX_LEN],
}

#[cfg(any(target_os = "linux", test))]
impl RecentUdpEntry {
    fn matches_returned_payload(&self, returned: &[u8]) -> bool {
        let cmp_len = returned.len().min(self.prefix_len);
        returned.len() <= self.payload_len
            && self.payload_prefix.get(..cmp_len) == returned.get(..cmp_len)
    }
}

#[cfg(any(target_os = "linux", windows, test))]
#[derive(Default)]
struct RecentUdpTargets(VecDeque<RecentUdpEntry>);

#[cfg(any(target_os = "linux", windows, test))]
impl RecentUdpTargets {
    fn record(&mut self, target: SocketAddr, offending_l3: QuotedPacket, payload: &[u8]) {
        if self.0.len() >= UDP_WRITE_QUEUE_CAP {
            self.0.pop_front();
        }
        #[cfg(any(target_os = "linux", test))]
        let (prefix_len, payload_prefix) = {
            let len = payload.len().min(ERRQUEUE_PAYLOAD_PREFIX_LEN);
            let mut prefix = [0u8; ERRQUEUE_PAYLOAD_PREFIX_LEN];
            if let (Some(dst), Some(src)) = (prefix.get_mut(..len), payload.get(..len)) {
                dst.copy_from_slice(src);
            }
            (len, prefix)
        };
        #[cfg(not(any(target_os = "linux", test)))]
        let _ = payload;
        self.0.push_back(RecentUdpEntry {
            target,
            offending_l3,
            #[cfg(any(target_os = "linux", test))]
            payload_len: payload.len(),
            #[cfg(any(target_os = "linux", test))]
            prefix_len,
            #[cfg(any(target_os = "linux", test))]
            payload_prefix,
        });
    }

    #[cfg(any(windows, test))]
    fn only_peer(&self) -> Option<QuotedPacket> {
        let first = self.0.front()?;
        let same_quote = self.0.iter().all(|entry| {
            (entry.target.ip(), entry.target.port()) == (first.target.ip(), first.target.port())
                && entry.offending_l3 == first.offending_l3
        });
        same_quote.then(|| first.offending_l3.clone())
    }

    #[cfg(any(target_os = "linux", test))]
    fn find(&self, target: SocketAddr, returned_payload: &[u8]) -> Option<QuotedPacket> {
        let mut matched: Option<&QuotedPacket> = None;
        for entry in self
            .0
            .iter()
            .rev()
            .filter(|e| (e.target.ip(), e.target.port()) == (target.ip(), target.port()))
        {
            if !returned_payload.is_empty() && !entry.matches_returned_payload(returned_payload) {
                continue;
            }
            match matched {
                None => matched = Some(&entry.offending_l3),
                Some(prev) if *prev == entry.offending_l3 => {}
                Some(_) => return None,
            }
        }
        matched.cloned()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ErrorAction {
    Continue,
    // Linux (`MSG_ERRQUEUE`) and Windows (`WSAECONNRESET`) can fail a UDP
    // `send_to` due to a queued ICMP error from a *prior* peer without sending
    // the current datagram; macOS/BSD do not surface ICMP errors on `send_to`.
    #[cfg(any(target_os = "linux", windows))]
    RetrySend,
    Stop,
}

#[cfg(any(target_os = "linux", windows))]
fn report_port_unreachable(
    datagram_tx: &mpsc::Sender<HostEvent>,
    key: UdpFlowKey,
    counters: &IoDropCounters,
    offending_l3: QuotedPacket,
) -> bool {
    try_send_counted(
        datagram_tx,
        HostEvent::Udp(UdpEvent::PortUnreachable { key, offending_l3 }),
        "UDP port unreachable",
        &counters.datagram_queue_full,
    ) != SendOutcome::Closed
}

fn open_udp_socket(guest: SocketAddr) -> std::io::Result<UdpSocket> {
    let (domain, bind_addr) = match guest {
        SocketAddr::V4(_) => (Domain::IPV4, SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
        SocketAddr::V6(_) => (Domain::IPV6, SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)),
    };
    let raw = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if guest.is_ipv6() {
        let _ = raw.set_only_v6(true);
    }
    raw.set_nonblocking(true)?;
    platform::enable_socket_errors(&raw, guest);
    raw.bind(&bind_addr.into())?;
    UdpSocket::from_std(StdUdpSocket::from(raw))
}

impl UdpIoHandle {
    pub fn spawn(
        key: UdpFlowKey,
        datagram_tx: mpsc::Sender<HostEvent>,
        counters: Arc<IoDropCounters>,
    ) -> Option<Self> {
        let socket = match open_udp_socket(key.guest) {
            Ok(socket) => socket,
            Err(err) => {
                debug!(?key, %err, "Host UDP socket open/bind failed");
                counters.udp_io_errors.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let (tx, rx) = mpsc::channel::<UdpOutbound>(UDP_WRITE_QUEUE_CAP);
        let worker = UdpSocketTask { key, socket, rx, datagram_tx, counters };
        let task = OwnedTask(tokio::spawn(worker.run()));
        Some(Self { tx, _task: task })
    }
}

struct UdpSocketTask {
    key: UdpFlowKey,
    socket: UdpSocket,
    rx: mpsc::Receiver<UdpOutbound>,
    datagram_tx: mpsc::Sender<HostEvent>,
    counters: Arc<IoDropCounters>,
}

impl UdpSocketTask {
    async fn run(mut self) {
        let mut errors = platform::UdpErrorHandler::new(
            self.key,
            self.datagram_tx.clone(),
            Arc::clone(&self.counters),
        );
        let mut recv_buf = BytesMut::with_capacity(UDP_RECV_SLAB_SIZE);
        loop {
            if recv_buf.capacity() < MAX_UDP_DATAGRAM_LEN {
                recv_buf.reserve(UDP_RECV_SLAB_SIZE);
            }
            tokio::select! {
                outbound = self.rx.recv() => {
                    let Some(UdpOutbound { target, data, offending_l3 }) = outbound else {
                        break;
                    };
                    let sent = match self.socket.send_to(&data, target).await {
                        Ok(_) => true,
                        Err(err) => match errors.handle_send_error(&self.socket, &err) {
                            ErrorAction::Stop => break,
                            #[cfg(any(target_os = "linux", windows))]
                            ErrorAction::RetrySend => match self.socket.send_to(&data, target).await {
                                Ok(_) => true,
                                Err(retry_err) => {
                                    debug!(%target, %retry_err, "Host UDP retry send failed");
                                    false
                                }
                            },
                            ErrorAction::Continue => {
                                debug!(%target, %err, "Host UDP send failed");
                                false
                            }
                        },
                    };
                    if sent {
                        errors.record_sent(target, offending_l3, &data);
                    } else {
                        self.counters.udp_io_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
                err_ready = self.socket.ready(tokio::io::Interest::ERROR), if platform::WATCH_ERROR_INTEREST => {
                    if err_ready.is_err() || errors.handle_error_ready(&self.socket) == ErrorAction::Stop {
                        break;
                    }
                }
                inbound = self.socket.recv_buf_from(&mut recv_buf) => {
                    match inbound {
                        Ok((_, from)) => {
                            let payload = recv_buf.split().freeze();
                            let outcome = try_send_counted(
                                &self.datagram_tx,
                                HostEvent::Udp(UdpEvent::Datagram { key: self.key, from, payload }),
                                "UDP host datagram",
                                &self.counters.datagram_queue_full,
                            );
                            if outcome == SendOutcome::Closed {
                                break;
                            }
                        }
                        Err(err) => {
                            if errors.handle_recv_error(&self.socket, &err) == ErrorAction::Stop {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::{
        io::{Error, ErrorKind, IoSliceMut},
        net::SocketAddr,
        os::fd::AsRawFd,
        sync::Arc,
    };

    use nix::sys::socket::{
        ControlMessageOwned, MsgFlags, SockaddrStorage, recvmsg, setsockopt, sockopt,
    };
    use slirp::{HostEvent, QuotedPacket, UdpFlowKey};
    use socket2::Socket;
    use tokio::{net::UdpSocket, sync::mpsc};

    use super::{ErrorAction, IoDropCounters, RecentUdpTargets, report_port_unreachable};

    pub const WATCH_ERROR_INTEREST: bool = true;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ErrqueueDrain {
        Empty,
        Drained,
        BudgetReached,
        ChannelClosed,
    }

    pub fn enable_socket_errors(raw: &Socket, guest: SocketAddr) {
        match guest {
            SocketAddr::V4(_) => {
                let _ = setsockopt(raw, sockopt::Ipv4RecvErr, &true);
            }
            SocketAddr::V6(_) => {
                let _ = setsockopt(raw, sockopt::Ipv6RecvErr, &true);
            }
        }
    }

    pub struct UdpErrorHandler {
        key: UdpFlowKey,
        datagram_tx: mpsc::Sender<HostEvent>,
        counters: Arc<IoDropCounters>,
        recent: RecentUdpTargets,
    }

    impl UdpErrorHandler {
        pub fn new(
            key: UdpFlowKey,
            datagram_tx: mpsc::Sender<HostEvent>,
            counters: Arc<IoDropCounters>,
        ) -> Self {
            Self { key, datagram_tx, counters, recent: RecentUdpTargets::default() }
        }

        pub fn record_sent(&mut self, target: SocketAddr, offending_l3: QuotedPacket, data: &[u8]) {
            self.recent.record(target, offending_l3, data);
        }

        fn drain_errqueue(&self, socket: &UdpSocket) -> ErrqueueDrain {
            let mut drained = false;
            let mut returned_payload = [0u8; super::ERRQUEUE_PAYLOAD_PREFIX_LEN];
            let mut cmsg_buf = nix::cmsg_space!(
                [u8; size_of::<libc::sock_extended_err>() + size_of::<libc::sockaddr_in6>()]
            );
            for _ in 0..super::UDP_WRITE_QUEUE_CAP {
                let (is_port_unreach, target, bytes_read) = {
                    let mut iov = [IoSliceMut::new(&mut returned_payload)];
                    let Ok(msg) = recvmsg::<SockaddrStorage>(
                        socket.as_raw_fd(),
                        &mut iov,
                        Some(&mut cmsg_buf),
                        MsgFlags::MSG_ERRQUEUE | MsgFlags::MSG_DONTWAIT,
                    ) else {
                        return if drained { ErrqueueDrain::Drained } else { ErrqueueDrain::Empty };
                    };
                    let refused = u32::try_from(libc::ECONNREFUSED).ok();
                    let is_port_unreach =
                        msg.cmsgs().ok().into_iter().flatten().any(|cmsg| match cmsg {
                            ControlMessageOwned::Ipv4RecvErr(ee, _) => {
                                ee.ee_origin == libc::SO_EE_ORIGIN_ICMP
                                    && Some(ee.ee_errno) == refused
                            }
                            ControlMessageOwned::Ipv6RecvErr(ee, _) => {
                                ee.ee_origin == libc::SO_EE_ORIGIN_ICMP6
                                    && Some(ee.ee_errno) == refused
                            }
                            _ => false,
                        });
                    let target = msg.address.and_then(|addr| {
                        addr.as_sockaddr_in()
                            .copied()
                            .map(SocketAddr::from)
                            .or_else(|| addr.as_sockaddr_in6().copied().map(SocketAddr::from))
                    });
                    (is_port_unreach, target, msg.bytes)
                };
                drained = true;
                if !is_port_unreach {
                    continue;
                }
                let sample = returned_payload.get(..bytes_read).unwrap_or(&[]);
                let Some(offending_l3) = target.and_then(|t| self.recent.find(t, sample)) else {
                    continue;
                };
                if !report_port_unreachable(
                    &self.datagram_tx,
                    self.key,
                    &self.counters,
                    offending_l3,
                ) {
                    return ErrqueueDrain::ChannelClosed;
                }
            }
            ErrqueueDrain::BudgetReached
        }

        pub fn handle_send_error(&self, socket: &UdpSocket, _err: &Error) -> ErrorAction {
            match self.drain_errqueue(socket) {
                ErrqueueDrain::ChannelClosed => ErrorAction::Stop,
                // Retry once in case send_to surfaced a queued ICMP error from an earlier peer.
                ErrqueueDrain::Drained | ErrqueueDrain::BudgetReached => ErrorAction::RetrySend,
                ErrqueueDrain::Empty => ErrorAction::Continue,
            }
        }

        pub fn handle_error_ready(&self, socket: &UdpSocket) -> ErrorAction {
            let mut closed = false;
            // Return WouldBlock after draining to EAGAIN so Tokio clears Ready::ERROR;
            // return Ok(()) on BudgetReached so edge-triggered readiness yields and resumes.
            let _ =
                socket.try_io(tokio::io::Interest::ERROR, || match self.drain_errqueue(socket) {
                    ErrqueueDrain::ChannelClosed => {
                        closed = true;
                        Ok(())
                    }
                    ErrqueueDrain::BudgetReached => Ok(()),
                    ErrqueueDrain::Drained | ErrqueueDrain::Empty => {
                        Err(ErrorKind::WouldBlock.into())
                    }
                });
            if closed { ErrorAction::Stop } else { ErrorAction::Continue }
        }

        pub fn handle_recv_error(&self, socket: &UdpSocket, err: &Error) -> ErrorAction {
            match self.drain_errqueue(socket) {
                ErrqueueDrain::Drained | ErrqueueDrain::BudgetReached => ErrorAction::Continue,
                ErrqueueDrain::Empty
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::Interrupted
                    ) =>
                {
                    ErrorAction::Continue
                }
                ErrqueueDrain::ChannelClosed | ErrqueueDrain::Empty => ErrorAction::Stop,
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::{
        io::{Error, ErrorKind},
        net::SocketAddr,
        sync::Arc,
    };

    use slirp::{HostEvent, QuotedPacket, UdpFlowKey};
    use socket2::Socket;
    use tokio::{net::UdpSocket, sync::mpsc};

    use super::{ErrorAction, IoDropCounters, RecentUdpTargets, report_port_unreachable};

    pub const WATCH_ERROR_INTEREST: bool = false;

    pub fn enable_socket_errors(_raw: &Socket, _guest: SocketAddr) {}

    pub struct UdpErrorHandler {
        key: UdpFlowKey,
        datagram_tx: mpsc::Sender<HostEvent>,
        counters: Arc<IoDropCounters>,
        recent: RecentUdpTargets,
    }

    impl UdpErrorHandler {
        pub fn new(
            key: UdpFlowKey,
            datagram_tx: mpsc::Sender<HostEvent>,
            counters: Arc<IoDropCounters>,
        ) -> Self {
            Self { key, datagram_tx, counters, recent: RecentUdpTargets::default() }
        }

        pub fn record_sent(&mut self, target: SocketAddr, offending_l3: QuotedPacket, data: &[u8]) {
            self.recent.record(target, offending_l3, data);
        }

        pub fn handle_send_error(&self, _socket: &UdpSocket, err: &Error) -> ErrorAction {
            if err.kind() != ErrorKind::ConnectionReset {
                return ErrorAction::Continue;
            }
            // Winsock WSAECONNRESET reports an earlier ICMP port-unreachable without
            // sending the current datagram; emit it only when a single prior peer exists.
            if let Some(prev_l3) = self.recent.only_peer() {
                let sent =
                    report_port_unreachable(&self.datagram_tx, self.key, &self.counters, prev_l3);
                if !sent {
                    return ErrorAction::Stop;
                }
            }
            ErrorAction::RetrySend
        }

        pub fn handle_error_ready(&self, _socket: &UdpSocket) -> ErrorAction {
            ErrorAction::Continue
        }

        pub fn handle_recv_error(&self, _socket: &UdpSocket, err: &Error) -> ErrorAction {
            if matches!(err.kind(), ErrorKind::ConnectionRefused | ErrorKind::Interrupted) {
                return ErrorAction::Continue;
            }
            if err.kind() != ErrorKind::ConnectionReset {
                return ErrorAction::Stop;
            }
            if let Some(offending_l3) = self.recent.only_peer() {
                let sent = report_port_unreachable(
                    &self.datagram_tx,
                    self.key,
                    &self.counters,
                    offending_l3,
                );
                if !sent {
                    return ErrorAction::Stop;
                }
            }
            ErrorAction::Continue
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    use std::{
        io::{Error, ErrorKind},
        net::SocketAddr,
        sync::Arc,
    };

    use slirp::{HostEvent, QuotedPacket, UdpFlowKey};
    use socket2::Socket;
    use tokio::{net::UdpSocket, sync::mpsc};

    use super::{ErrorAction, IoDropCounters};

    pub const WATCH_ERROR_INTEREST: bool = false;

    pub fn enable_socket_errors(_raw: &Socket, _guest: SocketAddr) {}

    pub struct UdpErrorHandler;

    impl UdpErrorHandler {
        pub fn new(
            _key: UdpFlowKey,
            _datagram_tx: mpsc::Sender<HostEvent>,
            _counters: Arc<IoDropCounters>,
        ) -> Self {
            Self
        }

        pub fn record_sent(
            &mut self,
            _target: SocketAddr,
            _offending_l3: QuotedPacket,
            _data: &[u8],
        ) {
        }

        pub fn handle_send_error(&self, _socket: &UdpSocket, _err: &Error) -> ErrorAction {
            ErrorAction::Continue
        }

        pub fn handle_error_ready(&self, _socket: &UdpSocket) -> ErrorAction {
            ErrorAction::Continue
        }

        pub fn handle_recv_error(&self, _socket: &UdpSocket, err: &Error) -> ErrorAction {
            if matches!(err.kind(), ErrorKind::ConnectionRefused | ErrorKind::Interrupted) {
                ErrorAction::Continue
            } else {
                ErrorAction::Stop
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(tag: u8) -> QuotedPacket {
        // Minimal 20-byte IPv4 header with distinct identification byte.
        let mut raw = [0u8; 20];
        raw[0] = 0x45;
        raw[3] = 20;
        raw[5] = tag;
        QuotedPacket::from_l3(&raw).expect("valid v4")
    }

    #[test]
    fn recent_udp_targets_matches_payload_and_suppresses_ambiguous_quotes() {
        let mut recent = RecentUdpTargets::default();
        let peer_a = SocketAddr::from(([198, 51, 100, 1], 5000));
        let peer_b = SocketAddr::from(([198, 51, 100, 2], 5000));

        assert_eq!(recent.only_peer(), None);
        recent.record(peer_a, quote(1), b"first");
        assert_eq!(recent.only_peer(), Some(quote(1)));
        assert_eq!(recent.find(peer_a, &[]), Some(quote(1)));

        // Second distinct datagram to the same peer disambiguates via returned payload
        // and suppresses when the kernel returns no payload bytes.
        recent.record(peer_a, quote(2), b"second");
        assert_eq!(recent.only_peer(), None);
        assert_eq!(recent.find(peer_a, b"first"), Some(quote(1)));
        assert_eq!(recent.find(peer_a, b"second"), Some(quote(2)));
        assert_eq!(recent.find(peer_a, &[]), None);

        recent.record(peer_b, quote(3), b"other");
        assert_eq!(recent.only_peer(), None);
        assert_eq!(recent.find(peer_b, &[]), Some(quote(3)));
    }

    #[test]
    fn recent_udp_targets_evicts_oldest_at_capacity() {
        let mut recent = RecentUdpTargets::default();
        for i in 0..=UDP_WRITE_QUEUE_CAP {
            recent.record(
                SocketAddr::from(([198, 51, 100, 1], 1000 + i as u16)),
                quote(i as u8),
                &[i as u8],
            );
        }
        assert_eq!(recent.find(SocketAddr::from(([198, 51, 100, 1], 1000)), &[]), None);
        assert_eq!(
            recent.find(
                SocketAddr::from(([198, 51, 100, 1], 1000 + UDP_WRITE_QUEUE_CAP as u16)),
                &[],
            ),
            Some(quote(UDP_WRITE_QUEUE_CAP as u8))
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn udp_io_handle_reports_port_unreachable_and_continues_on_live_peer() {
        use std::time::Duration;

        // Hold an ephemeral port on 127.0.0.45 so no wildcard socket claims it, and
        // send to the unused loopback peer 127.0.0.44:<port> to elicit ECONNREFUSED.
        let _port_guard = UdpSocket::bind("127.0.0.45:0").await.expect("bind guard");
        let closed_port = _port_guard.local_addr().expect("guard addr").port();
        let closed_peer = SocketAddr::from(([127, 0, 0, 44], closed_port));

        let echo = UdpSocket::bind("127.0.0.1:0").await.expect("bind echo");
        let echo_addr = echo.local_addr().expect("echo addr");
        let echo_task = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let (n, peer) = echo.recv_from(&mut buf).await.expect("echo recv");
            let _ = echo.send_to(&buf[..n], peer).await;
        });

        let key = UdpFlowKey { guest: SocketAddr::from(([10, 0, 2, 16], 42000)), generation: 7 };
        let (datagram_tx, mut datagram_rx) = mpsc::channel(8);
        let counters = Arc::new(IoDropCounters::default());
        let handle = UdpIoHandle::spawn(key, datagram_tx, counters).expect("spawn udp");

        let offending = quote(0x77);
        handle
            .tx
            .send(UdpOutbound {
                target: closed_peer,
                data: Bytes::from_static(b"knock"),
                offending_l3: offending.clone(),
            })
            .await
            .expect("send closed");
        let unreach = tokio::time::timeout(Duration::from_secs(2), datagram_rx.recv())
            .await
            .expect("port unreachable timeout")
            .expect("datagram channel open");
        assert_eq!(
            unreach,
            HostEvent::Udp(UdpEvent::PortUnreachable { key, offending_l3: offending })
        );

        handle
            .tx
            .send(UdpOutbound {
                target: echo_addr,
                data: Bytes::from_static(b"alive"),
                offending_l3: quote(0x78),
            })
            .await
            .expect("send echo");
        let reply = tokio::time::timeout(Duration::from_secs(2), datagram_rx.recv())
            .await
            .expect("echo reply timeout")
            .expect("datagram channel open");
        assert_eq!(
            reply,
            HostEvent::Udp(UdpEvent::Datagram {
                key,
                from: echo_addr,
                payload: Bytes::from_static(b"alive"),
            })
        );
        echo_task.await.expect("echo task");
    }
}
