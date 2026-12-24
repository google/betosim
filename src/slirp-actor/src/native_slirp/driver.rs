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

//! Executes [`slirp::HostAction`]s against Tokio sockets and records I/O queue drops.

use std::{
    collections::{HashMap, VecDeque, hash_map::Entry},
    net::{IpAddr, SocketAddr},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use bytes::Bytes;
use http_proxy::Connector;
use slirp::{
    ConnectRoute, DnsAction, DnsEvent, DnsQueryId, HostAction, HostEvent, IcmpAction, IcmpFlowKey,
    MAX_PENDING_DNS, MAX_TCP_SESSIONS, SlirpCore, TcpAction, TcpConnectResult, TcpEvent,
    TcpFlowKey, UdpAction, UdpFlowKey,
};
use tokio::{
    sync::mpsc::{self, error::TrySendError},
    task::{AbortHandle, Id as TaskId, JoinError, JoinSet},
};
use tracing::warn;

use super::{
    IoDropCounters, SendOutcome,
    icmp::IcmpIoHandle,
    tcp::{PROXY_BRIDGE_DRAIN_TIMEOUT, TcpConnectOutcome, TcpConnectRequest, TcpIoState},
    try_send_counted,
    udp::{UdpIoHandle, UdpOutbound},
};
use crate::host_dns::forward_udp_dns;

pub enum HostEventMsg {
    Core(HostEvent),
    TcpConnectFinished { key: TcpFlowKey, outcome: TcpConnectOutcome },
}

// Matches slirp's pending UDP DNS query table cap (one task per pending query).
const MAX_INFLIGHT_DNS_TASKS: usize = MAX_PENDING_DNS;

/// Outcome of executing a batch of [`HostAction`]s.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DriverStatus {
    Continue,
    /// `SlirpActor` dropped the downlink receiver, so the event loop should exit.
    DownlinkClosed,
}

pub struct DriverWiring {
    pub proxy: Option<Connector>,
    pub downlink_tx: mpsc::Sender<Bytes>,
    pub event_tx: mpsc::Sender<HostEventMsg>,
    pub datagram_tx: mpsc::Sender<HostEvent>,
    pub counters: Arc<IoDropCounters>,
}

pub struct HostDriver {
    proxy: Option<Connector>,
    downlink_tx: mpsc::Sender<Bytes>,
    event_tx: mpsc::Sender<HostEventMsg>,
    datagram_tx: mpsc::Sender<HostEvent>,
    counters: Arc<IoDropCounters>,
    tcp_flows: HashMap<TcpFlowKey, TcpIoState>,
    udp_flows: HashMap<UdpFlowKey, UdpIoHandle>,
    icmp_flows: HashMap<IcmpFlowKey, IcmpIoHandle>,
    dns_tasks: JoinSet<DnsEvent>,
    dns_handles: HashMap<DnsQueryId, (TaskId, AbortHandle)>,
    pending_dns_failures: VecDeque<DnsEvent>,
    draining_bridges: JoinSet<()>,
}

impl HostDriver {
    pub fn new(wiring: DriverWiring) -> Self {
        Self {
            proxy: wiring.proxy,
            downlink_tx: wiring.downlink_tx,
            event_tx: wiring.event_tx,
            datagram_tx: wiring.datagram_tx,
            counters: wiring.counters,
            tcp_flows: HashMap::new(),
            udp_flows: HashMap::new(),
            icmp_flows: HashMap::new(),
            dns_tasks: JoinSet::new(),
            dns_handles: HashMap::new(),
            pending_dns_failures: VecDeque::new(),
            draining_bridges: JoinSet::new(),
        }
    }

    pub fn execute(&mut self, actions: impl IntoIterator<Item = HostAction>) -> DriverStatus {
        for action in actions {
            match action {
                HostAction::SendGuestFrame(frame) => {
                    if !self.send_guest_frame(frame) {
                        return DriverStatus::DownlinkClosed;
                    }
                }
                HostAction::Tcp(action) => self.execute_tcp(action),
                HostAction::Udp(action) => self.execute_udp(action),
                HostAction::Dns(action) => self.execute_dns(action),
                HostAction::Icmp(action) => self.execute_icmp(action),
            }
        }
        DriverStatus::Continue
    }

    fn execute_tcp(&mut self, action: TcpAction) {
        match action {
            TcpAction::Connect { key, route } => self.tcp_connect(key, route),
            TcpAction::Send { key, data } => self.tcp_send(key, data),
            TcpAction::ShutdownWrite { key } => self.tcp_shutdown_write(key),
            TcpAction::Close { key } => {
                if let Some(state) = self.tcp_flows.remove(&key) {
                    self.retire_tcp_state(state);
                }
            }
            TcpAction::GrantReadCredits { key, chunks } => self.tcp_grant_read_credits(key, chunks),
        }
    }

    fn execute_udp(&mut self, action: UdpAction) {
        match action {
            UdpAction::Send { key, target, payload, offending_l3 } => {
                self.udp_send(key, UdpOutbound { target, data: payload, offending_l3 });
            }
            UdpAction::Close { key } => {
                self.udp_flows.remove(&key);
            }
        }
    }

    fn execute_dns(&mut self, action: DnsAction) {
        match action {
            DnsAction::Query { id, servers, query } => self.dns_query(id, servers, query),
            DnsAction::Cancel { id } => self.dns_cancel(id),
        }
    }

    fn execute_icmp(&mut self, action: IcmpAction) {
        match action {
            IcmpAction::EchoSend { key, target_ip, payload } => {
                self.icmp_echo_send(key, target_ip, payload);
            }
            IcmpAction::Close { key } => {
                self.icmp_flows.remove(&key);
            }
        }
    }

    fn retire_tcp_state(&mut self, mut state: TcpIoState) {
        while self.draining_bridges.try_join_next().is_some() {}
        if self.draining_bridges.len() >= MAX_TCP_SESSIONS {
            return;
        }
        let drain = state.take_graceful_drain();
        if let Some((mut writer, bridge)) = drain {
            self.draining_bridges.spawn(async move {
                let deadline = tokio::time::Instant::now() + PROXY_BRIDGE_DRAIN_TIMEOUT;
                let _ = tokio::time::timeout_at(deadline, writer.handle_mut()).await;
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                bridge.finish_or_abort(remaining).await;
            });
        }
    }

    pub fn has_inflight_dns(&self) -> bool {
        !self.pending_dns_failures.is_empty() || !self.dns_tasks.is_empty()
    }

    fn take_dns_join(&mut self, res: Result<(TaskId, DnsEvent), JoinError>) -> Option<DnsEvent> {
        match res {
            Ok((task_id, event)) => {
                let id = event.id();
                let matches_live =
                    self.dns_handles.get(&id).is_some_and(|(live_id, _)| *live_id == task_id);
                if matches_live {
                    let _ = self.dns_handles.remove(&id);
                    Some(event)
                } else {
                    None
                }
            }
            Err(err) if err.is_panic() => {
                warn!(%err, "DNS forwarding task panicked");
                let panicked_id = self
                    .dns_handles
                    .iter()
                    .find_map(|(&id, (task_id, _))| (*task_id == err.id()).then_some(id));
                if let Some(id) = panicked_id {
                    let _ = self.dns_handles.remove(&id);
                    return Some(DnsEvent::Failed { id });
                }
                None
            }
            Err(_) => None,
        }
    }

    pub async fn recv_dns_event(&mut self) -> Option<DnsEvent> {
        let queued = self.pending_dns_failures.pop_front();
        if let Some(event) = queued {
            return Some(event);
        }
        while let Some(res) = self.dns_tasks.join_next_with_id().await {
            let event = self.take_dns_join(res);
            if let Some(event) = event {
                return Some(event);
            }
        }
        None
    }

    pub fn try_recv_dns_event(&mut self) -> Option<DnsEvent> {
        let queued = self.pending_dns_failures.pop_front();
        if let Some(event) = queued {
            return Some(event);
        }
        while let Some(res) = self.dns_tasks.try_join_next_with_id() {
            let event = self.take_dns_join(res);
            if let Some(event) = event {
                return Some(event);
            }
        }
        None
    }

    pub fn dispatch_msg(&mut self, core: &mut SlirpCore, now: Duration, msg: HostEventMsg) {
        match msg {
            HostEventMsg::Core(event) => core.handle_host_event(now, event),
            HostEventMsg::TcpConnectFinished { key, outcome } => {
                let event = self.on_tcp_connect_finished(key, outcome);
                if let Some(event) = event {
                    core.handle_host_event(now, event);
                }
            }
        }
    }

    fn on_tcp_connect_finished(
        &mut self,
        key: TcpFlowKey,
        outcome: TcpConnectOutcome,
    ) -> Option<HostEvent> {
        let Entry::Occupied(entry) = self.tcp_flows.entry(key) else {
            return None;
        };
        if !matches!(entry.get(), TcpIoState::Connecting { .. }) {
            return None;
        }
        entry.remove();
        let result = match outcome {
            TcpConnectOutcome::Connected { stream, bridge } => {
                let state = TcpIoState::attach(key, stream, bridge, &self.event_tx);
                self.tcp_flows.insert(key, state);
                TcpConnectResult::Connected
            }
            TcpConnectOutcome::Failed => TcpConnectResult::Failed,
            TcpConnectOutcome::HostUnreachable => TcpConnectResult::HostUnreachable,
            TcpConnectOutcome::NetworkUnreachable => TcpConnectResult::NetworkUnreachable,
        };
        Some(HostEvent::Tcp(TcpEvent::ConnectFinished { key, result }))
    }

    fn send_guest_frame(&self, frame: Bytes) -> bool {
        try_send_counted(
            &self.downlink_tx,
            frame,
            "native SLIRP downlink frame",
            &self.counters.downlink_queue_full,
        ) != SendOutcome::Closed
    }

    fn tcp_connect(&mut self, key: TcpFlowKey, route: ConnectRoute) {
        let state = TcpConnectRequest {
            key,
            route,
            proxy: self.proxy.clone(),
            event_tx: self.event_tx.clone(),
        }
        .spawn();
        self.tcp_flows.insert(key, state);
    }

    fn tcp_send(&self, key: TcpFlowKey, data: Bytes) {
        if let Some(TcpIoState::Active { writer_tx: Some(tx), .. }) = self.tcp_flows.get(&key) {
            if tx.send(data).is_err() {
                self.counters.tcp_write_unknown_flow.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            self.counters.tcp_write_unknown_flow.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn tcp_shutdown_write(&mut self, key: TcpFlowKey) {
        if let Some(TcpIoState::Active { writer_tx, .. }) = self.tcp_flows.get_mut(&key) {
            *writer_tx = None;
        }
    }

    fn tcp_grant_read_credits(&self, key: TcpFlowKey, chunks: usize) {
        if let Some(TcpIoState::Active { read_sem, .. }) = self.tcp_flows.get(&key) {
            read_sem.add_permits(chunks);
        }
    }

    fn udp_send(&mut self, key: UdpFlowKey, msg: UdpOutbound) {
        let send_result = match self.udp_flows.entry(key) {
            Entry::Occupied(entry) => entry.into_mut().tx.try_send(msg),
            Entry::Vacant(entry) => {
                let Some(handle) =
                    UdpIoHandle::spawn(key, self.datagram_tx.clone(), Arc::clone(&self.counters))
                else {
                    return;
                };
                entry.insert(handle).tx.try_send(msg)
            }
        };
        match send_result {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.counters.udp_queue_full.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Closed(msg)) => {
                self.udp_flows.remove(&key);
                // Recover from an exited socket task by spawning a fresh socket
                // (allocates a new ephemeral host port, trading EIM continuity for recovery).
                let Some(handle) =
                    UdpIoHandle::spawn(key, self.datagram_tx.clone(), Arc::clone(&self.counters))
                else {
                    return;
                };
                let retry_res = handle.tx.try_send(msg);
                if matches!(retry_res, Err(TrySendError::Full(_))) {
                    self.counters.udp_queue_full.fetch_add(1, Ordering::Relaxed);
                }
                self.udp_flows.insert(key, handle);
            }
        }
    }

    fn dns_query(&mut self, id: DnsQueryId, servers: Vec<SocketAddr>, query: Bytes) {
        // Drop excess queries under flood to bound host sockets and task memory;
        // queue Failed locally so the single-loop driver never blocks on event_tx.
        if self.dns_handles.len() >= MAX_INFLIGHT_DNS_TASKS {
            self.counters.dns_concurrency_limit.fetch_add(1, Ordering::Relaxed);
            self.pending_dns_failures.push_back(DnsEvent::Failed { id });
            return;
        }
        let handle = self.dns_tasks.spawn(async move {
            match tokio::time::timeout(slirp::DNS_QUERY_TIMEOUT, forward_udp_dns(&servers, &query))
                .await
                .ok()
                .flatten()
            {
                Some(reply) => DnsEvent::Reply { id, payload: Bytes::from(reply) },
                None => DnsEvent::Failed { id },
            }
        });
        let replaced = self.dns_handles.insert(id, (handle.id(), handle));
        if let Some((_, prev)) = replaced {
            prev.abort();
        }
    }

    fn dns_cancel(&mut self, id: DnsQueryId) {
        self.pending_dns_failures.retain(|event| event.id() != id);
        let removed = self.dns_handles.remove(&id);
        if let Some((_, handle)) = removed {
            handle.abort();
        }
    }

    fn icmp_echo_send(&mut self, key: IcmpFlowKey, target_ip: IpAddr, payload: Bytes) {
        if self.icmp_flows.get(&key).is_some_and(IcmpIoHandle::is_finished) {
            self.icmp_flows.remove(&key);
        }
        if !self.icmp_flows.contains_key(&key) {
            let opened = IcmpIoHandle::open(
                key,
                target_ip,
                self.datagram_tx.clone(),
                Arc::clone(&self.counters),
            );
            if let Some(handle) = opened {
                self.icmp_flows.insert(key, handle);
            }
        }
        if let Some(handle) = self.icmp_flows.get(&key) {
            handle.try_send(payload, &self.counters);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use slirp::{QuotedPacket, SocketPair, UdpEvent};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, UdpSocket},
        time::timeout,
    };

    use super::*;
    use crate::native_slirp::{NativeStatsHandle, StatsChannel};

    struct TestDriver {
        driver: HostDriver,
        downlink_rx: mpsc::Receiver<Bytes>,
        event_rx: mpsc::Receiver<HostEventMsg>,
        datagram_rx: mpsc::Receiver<HostEvent>,
        handle: NativeStatsHandle,
    }

    fn new_test_driver_with(
        downlink_cap: usize,
        event_cap: usize,
        proxy: Option<Connector>,
    ) -> TestDriver {
        let StatsChannel { handle, writer } = StatsChannel::new();
        let (downlink_tx, downlink_rx) = mpsc::channel(downlink_cap);
        let (event_tx, event_rx) = mpsc::channel(event_cap);
        let (datagram_tx, datagram_rx) = mpsc::channel(8);
        let driver = HostDriver::new(DriverWiring {
            proxy,
            downlink_tx,
            event_tx,
            datagram_tx,
            counters: Arc::clone(&writer.io),
        });
        TestDriver { driver, downlink_rx, event_rx, datagram_rx, handle }
    }

    fn new_test_driver(downlink_cap: usize) -> TestDriver {
        new_test_driver_with(downlink_cap, 16, None)
    }

    #[tokio::test]
    async fn driver_counts_downlink_queue_full() {
        let mut t = new_test_driver(1);
        let actions = [
            HostAction::SendGuestFrame(Bytes::from_static(b"a")),
            HostAction::SendGuestFrame(Bytes::from_static(b"b")),
        ];
        assert_eq!(t.driver.execute(actions), DriverStatus::Continue);
        assert_eq!(t.handle.snapshot().io.downlink_queue_full, 1);
    }

    #[tokio::test]
    async fn driver_counts_unknown_tcp_write() {
        let mut t = new_test_driver(1);
        let key = TcpFlowKey {
            pair: SocketPair::v4(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 40000),
                SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 443),
            ),
            generation: 1,
        };
        let actions =
            [HostAction::Tcp(TcpAction::Send { key, data: Bytes::from_static(b"orphan") })];
        assert_eq!(t.driver.execute(actions), DriverStatus::Continue);
        assert_eq!(t.handle.snapshot().io.tcp_write_unknown_flow, 1);
    }

    #[tokio::test]
    async fn driver_reports_downlink_closed_when_receiver_drops() {
        let mut t = new_test_driver(1);
        drop(t.downlink_rx);
        let actions = [HostAction::SendGuestFrame(Bytes::from_static(b"a"))];
        assert_eq!(t.driver.execute(actions), DriverStatus::DownlinkClosed);
    }

    #[tokio::test]
    async fn driver_tcp_credit_paced_read_write_and_shutdown() {
        let listener =
            TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let host_written = Arc::new(tokio::sync::Notify::new());
        let host_written_ref = Arc::clone(&host_written);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            sock.write_all(b"from-host").await.expect("write");
            host_written_ref.notify_one();
            let mut got = Vec::new();
            sock.read_to_end(&mut got).await.expect("read");
            got
        });

        let mut t = new_test_driver(4);
        let key = TcpFlowKey {
            pair: SocketPair::v4(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 41000),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, addr.port()),
            ),
            generation: 1,
        };
        assert_eq!(
            t.driver.execute([HostAction::Tcp(TcpAction::Connect {
                key,
                route: ConnectRoute::Direct(addr),
            })]),
            DriverStatus::Continue
        );
        let HostEventMsg::TcpConnectFinished { key: got_key, outcome } =
            timeout(Duration::from_secs(2), t.event_rx.recv())
                .await
                .expect("connect")
                .expect("msg")
        else {
            panic!("expected TcpConnectFinished");
        };
        assert_eq!(got_key, key);
        assert_eq!(
            t.driver.on_tcp_connect_finished(key, outcome),
            Some(HostEvent::Tcp(TcpEvent::ConnectFinished {
                key,
                result: TcpConnectResult::Connected,
            }))
        );

        timeout(Duration::from_secs(2), host_written.notified()).await.expect("server write");
        let mut received = Vec::new();
        while received.len() < b"from-host".len() {
            assert_eq!(
                t.driver.execute([HostAction::Tcp(TcpAction::GrantReadCredits { key, chunks: 1 })]),
                DriverStatus::Continue
            );
            let msg = timeout(Duration::from_secs(2), t.event_rx.recv())
                .await
                .expect("data")
                .expect("msg");
            let HostEventMsg::Core(HostEvent::Tcp(TcpEvent::Data { key: k, data })) = msg else {
                panic!("expected TcpEvent::Data");
            };
            assert_eq!(k, key);
            received.extend_from_slice(&data);
        }
        assert_eq!(received, b"from-host");

        assert_eq!(
            t.driver.execute([
                HostAction::Tcp(TcpAction::Send { key, data: Bytes::from_static(b"from-guest") }),
                HostAction::Tcp(TcpAction::ShutdownWrite { key }),
            ]),
            DriverStatus::Continue
        );
        let write_ready = timeout(Duration::from_secs(2), t.event_rx.recv())
            .await
            .expect("write ready")
            .expect("msg");
        assert!(matches!(
            write_ready,
            HostEventMsg::Core(HostEvent::Tcp(TcpEvent::WriteReady { key: k })) if k == key
        ));
        assert_eq!(server.await.expect("server"), b"from-guest");
        assert_eq!(
            t.driver.execute([HostAction::Tcp(TcpAction::Close { key })]),
            DriverStatus::Continue
        );
    }

    #[tokio::test]
    async fn driver_ignores_stale_tcp_connect_finished_after_close() {
        let listener =
            TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");

        let mut t = new_test_driver(4);
        let key = TcpFlowKey {
            pair: SocketPair::v4(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 41001),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, addr.port()),
            ),
            generation: 1,
        };
        assert_eq!(
            t.driver.execute([
                HostAction::Tcp(TcpAction::Connect { key, route: ConnectRoute::Direct(addr) }),
                HostAction::Tcp(TcpAction::Close { key }),
            ]),
            DriverStatus::Continue
        );
        assert_eq!(
            t.driver.on_tcp_connect_finished(
                key,
                TcpConnectOutcome::Connected { stream, bridge: None }
            ),
            None
        );
        assert!(t.driver.tcp_flows.is_empty());
    }

    #[tokio::test]
    async fn driver_bounded_event_queue_drops_stale_connect_on_close_and_recreate() {
        let listener =
            TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let _accept = tokio::spawn(async move {
            let _a = listener.accept().await.expect("accept 1");
            let _b = listener.accept().await.expect("accept 2");
        });

        let mut t = new_test_driver_with(4, 1, None);
        let pair = SocketPair::v4(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 41002),
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, addr.port()),
        );
        let gen1 = TcpFlowKey { pair, generation: 1 };
        let gen2 = TcpFlowKey { pair, generation: 2 };

        assert_eq!(
            t.driver.execute([HostAction::Tcp(TcpAction::Connect {
                key: gen1,
                route: ConnectRoute::Direct(addr),
            })]),
            DriverStatus::Continue
        );
        let first = timeout(Duration::from_secs(2), t.event_rx.recv())
            .await
            .expect("gen1 connect")
            .expect("msg");
        // Re-fill the 1-slot queue with gen1's completion before closing and recreating.
        t.driver.event_tx.try_send(first).expect("queue gen1");
        assert_eq!(
            t.driver.execute([
                HostAction::Tcp(TcpAction::Close { key: gen1 }),
                HostAction::Tcp(TcpAction::Connect {
                    key: gen2,
                    route: ConnectRoute::Direct(addr),
                }),
            ]),
            DriverStatus::Continue
        );

        let HostEventMsg::TcpConnectFinished { key: stale_key, outcome: stale_outcome } =
            t.event_rx.try_recv().expect("queued stale completion")
        else {
            panic!("expected stale TcpConnectFinished");
        };
        assert_eq!(stale_key, gen1);
        assert_eq!(t.driver.on_tcp_connect_finished(stale_key, stale_outcome), None);

        let HostEventMsg::TcpConnectFinished { key: fresh_key, outcome: fresh_outcome } =
            timeout(Duration::from_secs(2), t.event_rx.recv())
                .await
                .expect("gen2 connect")
                .expect("msg")
        else {
            panic!("expected fresh TcpConnectFinished");
        };
        assert_eq!(fresh_key, gen2);
        assert_eq!(
            t.driver.on_tcp_connect_finished(fresh_key, fresh_outcome),
            Some(HostEvent::Tcp(TcpEvent::ConnectFinished {
                key: gen2,
                result: TcpConnectResult::Connected,
            }))
        );
    }

    #[tokio::test]
    async fn driver_dns_query_returns_reply_via_joinset() {
        let server =
            UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let addr = server.local_addr().expect("addr");
        let mock_reply = [0x12u8, 0x34, 0x81, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
        let responder = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let (_, peer) = server.recv_from(&mut buf).await.expect("recv");
            server.send_to(&mock_reply, peer).await.expect("send");
        });

        let mut t = new_test_driver(4);
        let id = DnsQueryId(7);
        assert_eq!(
            t.driver.execute([HostAction::Dns(DnsAction::Query {
                id,
                servers: vec![addr],
                query: Bytes::from_static(&[0x12, 0x34, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]),
            })]),
            DriverStatus::Continue
        );
        assert!(t.driver.has_inflight_dns());
        let event = timeout(Duration::from_secs(2), t.driver.recv_dns_event())
            .await
            .expect("dns reply")
            .expect("event");
        assert_eq!(event, DnsEvent::Reply { id, payload: Bytes::copy_from_slice(&mock_reply) });
        assert!(!t.driver.has_inflight_dns());
        responder.await.expect("responder");
    }

    #[tokio::test]
    async fn driver_udp_send_receives_reply_and_closes_flow() {
        let echo = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let echo_addr = echo.local_addr().expect("addr");
        let peer_task = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let (n, src) = echo.recv_from(&mut buf).await.expect("recv");
            echo.send_to(&buf[..n], src).await.expect("send");
        });

        let mut t = new_test_driver(4);
        let key = UdpFlowKey { guest: SocketAddr::from(([10, 0, 2, 16], 52000)), generation: 1 };
        let mut raw_l3 = [0u8; 20];
        raw_l3[0] = 0x45;
        raw_l3[3] = 20;
        let quote = QuotedPacket::from_l3(&raw_l3).expect("valid v4");
        assert_eq!(
            t.driver.execute([HostAction::Udp(UdpAction::Send {
                key,
                target: echo_addr,
                payload: Bytes::from_static(b"ping-udp"),
                offending_l3: quote,
            })]),
            DriverStatus::Continue
        );
        let event = timeout(Duration::from_secs(2), t.datagram_rx.recv())
            .await
            .expect("udp reply")
            .expect("event");
        assert_eq!(
            event,
            HostEvent::Udp(UdpEvent::Datagram {
                key,
                from: echo_addr,
                payload: Bytes::from_static(b"ping-udp"),
            })
        );
        assert_eq!(
            t.driver.execute([HostAction::Udp(UdpAction::Close { key })]),
            DriverStatus::Continue
        );
        peer_task.await.expect("peer");
    }

    #[tokio::test]
    async fn driver_dns_query_emits_failed_when_no_upstreams() {
        let mut t = new_test_driver(4);
        let id = DnsQueryId(9);
        assert_eq!(
            t.driver.execute([HostAction::Dns(DnsAction::Query {
                id,
                servers: Vec::new(),
                query: Bytes::from_static(&[0x12, 0x34, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]),
            })]),
            DriverStatus::Continue
        );
        let event = timeout(Duration::from_secs(2), t.driver.recv_dns_event())
            .await
            .expect("dns failed")
            .expect("event");
        assert_eq!(event, DnsEvent::Failed { id });
        assert!(!t.driver.has_inflight_dns());
    }

    impl TestDriver {
        // Empty upstream lists exercise the real admission path without opening 256 UDP sockets.
        fn saturate_dns_slots(&mut self) -> Bytes {
            let query = Bytes::from_static(&[0x12, 0x34, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]);
            for i in 0..MAX_INFLIGHT_DNS_TASKS {
                assert_eq!(
                    self.driver.execute([HostAction::Dns(DnsAction::Query {
                        id: DnsQueryId(i as u64),
                        servers: Vec::new(),
                        query: query.clone(),
                    })]),
                    DriverStatus::Continue
                );
            }
            assert_eq!(self.driver.counters.dns_concurrency_limit.load(Ordering::Relaxed), 0);
            query
        }
    }

    #[tokio::test]
    async fn driver_dns_saturation_emits_failed_without_spawning_extra_task() {
        let mut t = new_test_driver(4);
        let query = t.saturate_dns_slots();
        let overflow_id = DnsQueryId(MAX_INFLIGHT_DNS_TASKS as u64);
        assert_eq!(
            t.driver.execute([HostAction::Dns(DnsAction::Query {
                id: overflow_id,
                servers: Vec::new(),
                query,
            })]),
            DriverStatus::Continue
        );
        assert_eq!(t.driver.counters.dns_concurrency_limit.load(Ordering::Relaxed), 1);
        assert_eq!(t.driver.dns_handles.len(), MAX_INFLIGHT_DNS_TASKS);
        assert_eq!(t.driver.try_recv_dns_event(), Some(DnsEvent::Failed { id: overflow_id }));
        assert!(t.event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn driver_dns_cancel_frees_slot_immediately_for_replacement_query() {
        let responder_sock =
            UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let responder_addr = responder_sock.local_addr().expect("addr");
        let mock_reply = [0x12u8, 0x34, 0x81, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
        let responder = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let (_, peer) = responder_sock.recv_from(&mut buf).await.expect("recv");
            responder_sock.send_to(&mock_reply, peer).await.expect("send");
        });

        let mut t = new_test_driver(4);
        let query = t.saturate_dns_slots();

        let replacement_id = DnsQueryId(MAX_INFLIGHT_DNS_TASKS as u64);
        assert_eq!(
            t.driver.execute([
                HostAction::Dns(DnsAction::Cancel { id: DnsQueryId(0) }),
                HostAction::Dns(DnsAction::Query {
                    id: replacement_id,
                    servers: vec![responder_addr],
                    query,
                }),
            ]),
            DriverStatus::Continue
        );
        assert_eq!(t.driver.counters.dns_concurrency_limit.load(Ordering::Relaxed), 0);
        let reply = timeout(Duration::from_secs(2), async {
            loop {
                match t.driver.recv_dns_event().await.expect("event") {
                    DnsEvent::Reply { id, payload } if id == replacement_id => break payload,
                    DnsEvent::Failed { id } if id != DnsQueryId(0) && id != replacement_id => {}
                    other => panic!("unexpected DNS event: {other:?}"),
                }
            }
        })
        .await
        .expect("replacement reply");
        assert_eq!(reply.as_ref(), &mock_reply);
        responder.await.expect("responder");
    }

    #[tokio::test]
    async fn driver_dns_cancel_aborts_live_silent_upstream_immediately() {
        let silent =
            UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let silent_addr = silent.local_addr().expect("addr");
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<()>();
        let _blackhole = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let _ = silent.recv_from(&mut buf).await;
            let _ = seen_tx.send(());
            std::future::pending::<()>().await;
        });

        let mut t = new_test_driver(4);
        let id = DnsQueryId(77);
        assert_eq!(
            t.driver.execute([HostAction::Dns(DnsAction::Query {
                id,
                servers: vec![silent_addr],
                query: Bytes::from_static(&[0x12, 0x34, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]),
            })]),
            DriverStatus::Continue
        );
        timeout(Duration::from_secs(2), seen_rx)
            .await
            .expect("query reached upstream")
            .expect("ok");

        assert_eq!(
            t.driver.execute([HostAction::Dns(DnsAction::Cancel { id })]),
            DriverStatus::Continue
        );
        // Aborted task must drain immediately without waiting for the 10 s DNS query timeout.
        assert_eq!(
            timeout(Duration::from_millis(500), t.driver.recv_dns_event()).await.expect("prompt"),
            None
        );
        assert!(!t.driver.has_inflight_dns());
    }

    #[tokio::test]
    async fn driver_dns_panic_emits_failed_only_for_live_query() {
        let mut t = new_test_driver(4);
        let live_id = DnsQueryId(10);

        let live_handle = t.driver.dns_tasks.spawn(async move { panic!("live dns panic") });
        t.driver.dns_handles.insert(live_id, (live_handle.id(), live_handle));

        let canceled_handle = t.driver.dns_tasks.spawn(async move { panic!("stale dns panic") });
        // Drop from dns_handles without aborting so the panic completes as a stale task.
        let _ = canceled_handle;

        let mut events = Vec::new();
        while let Some(ev) =
            timeout(Duration::from_secs(2), t.driver.recv_dns_event()).await.expect("drain")
        {
            events.push(ev);
        }
        assert_eq!(events, vec![DnsEvent::Failed { id: live_id }]);
        assert!(t.driver.dns_handles.is_empty());
    }

    async fn connect_via_port_80_proxy(
        t: &mut TestDriver,
        guest_port: u16,
        target_ip: [u8; 4],
    ) -> TcpFlowKey {
        let key = TcpFlowKey {
            pair: SocketPair::v4(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), guest_port),
                SocketAddrV4::new(Ipv4Addr::from(target_ip), 80),
            ),
            generation: 1,
        };
        assert_eq!(
            t.driver.execute([HostAction::Tcp(TcpAction::Connect {
                key,
                route: ConnectRoute::ViaProxy(SocketAddr::from((target_ip, 80))),
            })]),
            DriverStatus::Continue
        );
        let HostEventMsg::TcpConnectFinished { key: got_key, outcome } =
            timeout(Duration::from_secs(2), t.event_rx.recv())
                .await
                .expect("proxy connect")
                .expect("msg")
        else {
            panic!("expected TcpConnectFinished");
        };
        assert_eq!(got_key, key);
        assert_eq!(
            t.driver.on_tcp_connect_finished(key, outcome),
            Some(HostEvent::Tcp(TcpEvent::ConnectFinished {
                key,
                result: TcpConnectResult::Connected,
            }))
        );
        key
    }

    #[tokio::test]
    async fn driver_port_80_proxy_closes_upstream_on_close_without_eof() {
        let proxy =
            TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let proxy_addr = proxy.local_addr().expect("addr");
        let expected_head = b"GET http://hold.example/ HTTP/1.1\r\nHost: hold.example\r\n\r\n";
        let (head_seen_tx, head_seen_rx) = tokio::sync::oneshot::channel::<()>();
        let (closed_tx, mut closed_rx) = tokio::sync::oneshot::channel::<()>();
        let proxy_task = tokio::spawn(async move {
            let (mut sock, _) = proxy.accept().await.expect("accept");
            let mut got = vec![0u8; expected_head.len()];
            sock.read_exact(&mut got).await.expect("read head");
            assert_eq!(got.as_slice(), expected_head);
            let _ = head_seen_tx.send(());
            let mut rest = Vec::new();
            let _ = sock.read_to_end(&mut rest).await;
            let _ = closed_tx.send(());
        });

        let mut t = new_test_driver_with(4, 4, Some(Connector::new(proxy_addr, None, None)));
        let key = connect_via_port_80_proxy(&mut t, 41003, [198, 51, 100, 1]).await;
        assert_eq!(
            t.driver.execute([HostAction::Tcp(TcpAction::Send {
                key,
                data: Bytes::from_static(b"GET / HTTP/1.1\r\nHost: hold.example\r\n\r\n"),
            })]),
            DriverStatus::Continue
        );
        timeout(Duration::from_secs(2), head_seen_rx).await.expect("head seen").expect("sent");
        assert!(closed_rx.try_recv().is_err(), "upstream closed before TcpAction::Close");
        assert!(matches!(
            t.driver.tcp_flows.get(&key),
            Some(TcpIoState::Active { bridge: Some(_), .. })
        ));

        assert_eq!(
            t.driver.execute([HostAction::Tcp(TcpAction::Close { key })]),
            DriverStatus::Continue
        );
        assert!(t.driver.tcp_flows.is_empty());
        assert!(t.driver.draining_bridges.is_empty());
        timeout(Duration::from_secs(2), closed_rx).await.expect("upstream close").expect("sent");
        timeout(Duration::from_secs(2), proxy_task).await.expect("proxy").expect("join");
    }

    #[tokio::test]
    async fn driver_port_80_proxy_drains_uplink_on_host_first_eof_before_close() {
        let proxy =
            TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        // Clamp listener receive buffer before accept so the bridge cannot flush
        // the full upload into the proxy socket before TcpAction::Close runs.
        let _ = socket2::SockRef::from(&proxy).set_recv_buffer_size(4096);
        let proxy_addr = proxy.local_addr().expect("addr");
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let proxy_task = tokio::spawn(async move {
            let (sock, _) = proxy.accept().await.expect("accept");
            let (mut reader, mut writer) = sock.into_split();
            writer.shutdown().await.expect("proxy half-close");
            let _ = release_rx.await;
            let mut received = Vec::new();
            reader.read_to_end(&mut received).await.expect("proxy read");
            received
        });

        let mut t = new_test_driver_with(4, 8, Some(Connector::new(proxy_addr, None, None)));
        let key = connect_via_port_80_proxy(&mut t, 41004, [198, 51, 100, 2]).await;
        let body = vec![b'q'; 32 * 1024];
        let head = format!(
            "POST /slow HTTP/1.1\r\nHost: slow.example\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        // Send the request head first so the rewrite bridge enters copy_bidirectional
        // and forwards the proxy's half-close EOF before the guest uploads the body.
        assert_eq!(
            t.driver.execute([
                HostAction::Tcp(TcpAction::GrantReadCredits { key, chunks: 1 }),
                HostAction::Tcp(TcpAction::Send { key, data: Bytes::from(head) }),
            ]),
            DriverStatus::Continue
        );
        let mut saw_head_ready = false;
        let mut saw_eof = false;
        while !saw_head_ready || !saw_eof {
            let msg = timeout(Duration::from_secs(2), t.event_rx.recv())
                .await
                .expect("head ready or eof")
                .expect("msg");
            match msg {
                HostEventMsg::Core(HostEvent::Tcp(TcpEvent::WriteReady { key: k })) if k == key => {
                    saw_head_ready = true;
                }
                HostEventMsg::Core(HostEvent::Tcp(TcpEvent::Eof { key: k })) if k == key => {
                    saw_eof = true;
                }
                _ => panic!("unexpected TCP event before body send"),
            }
        }

        assert_eq!(
            t.driver.execute([
                HostAction::Tcp(TcpAction::Send { key, data: Bytes::from(body.clone()) }),
                HostAction::Tcp(TcpAction::ShutdownWrite { key }),
            ]),
            DriverStatus::Continue
        );
        let ready = timeout(Duration::from_secs(2), t.event_rx.recv())
            .await
            .expect("body write ready")
            .expect("msg");
        assert!(matches!(
            ready,
            HostEventMsg::Core(HostEvent::Tcp(TcpEvent::WriteReady { key: k })) if k == key
        ));

        assert_eq!(
            t.driver.execute([HostAction::Tcp(TcpAction::Close { key })]),
            DriverStatus::Continue
        );
        assert!(t.driver.tcp_flows.is_empty());
        assert_eq!(t.driver.draining_bridges.len(), 1);
        assert!(
            !proxy_task.is_finished(),
            "proxy must still be blocked awaiting release before drain"
        );
        let _ = release_tx.send(());

        let received =
            timeout(Duration::from_secs(5), proxy_task).await.expect("proxy").expect("join");
        let expected_head = format!(
            "POST http://slow.example/slow HTTP/1.1\r\nHost: slow.example\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        assert_eq!(received.len(), expected_head.len() + body.len());
        assert!(received.starts_with(expected_head.as_bytes()));
        assert_eq!(&received[expected_head.len()..], body.as_slice());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn driver_icmp_echo_send_delivers_reply_on_current_thread() {
        match socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::ICMPV4),
        ) {
            Ok(_) => {}
            Err(err) if super::super::icmp::tests::is_icmp_unavailable(&err) => {
                eprintln!("skipping ICMP driver test: unprivileged DGRAM ICMP unavailable ({err})");
                return;
            }
            Err(err) => panic!("unexpected ICMP socket probe error: {err}"),
        }
        let mut t = new_test_driver(4);
        let target = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let key = IcmpFlowKey {
            addrs: SocketPair::v4(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 0),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            )
            .ips(),
            guest_id: 42,
            generation: 1,
        };
        let mut echo = vec![0u8; 12];
        echo[0] = netsim_packets::IcmpType::EchoRequest as u8;
        echo[4..6].copy_from_slice(&42u16.to_be_bytes());
        echo[6..8].copy_from_slice(&7u16.to_be_bytes());
        echo[8..12].copy_from_slice(b"ping");
        let csum = netsim_packets::ipv4_checksum(&echo);
        echo[2..4].copy_from_slice(&csum.to_be_bytes());

        assert_eq!(
            t.driver.execute([HostAction::Icmp(IcmpAction::EchoSend {
                key,
                target_ip: target,
                payload: Bytes::from(echo),
            })]),
            DriverStatus::Continue
        );
        assert!(t.driver.icmp_flows.contains_key(&key), "ICMP flow must be opened");
        let event = timeout(Duration::from_secs(2), t.datagram_rx.recv())
            .await
            .expect("icmp reply")
            .expect("event");
        assert_eq!(
            event,
            HostEvent::Icmp(slirp::IcmpEvent::EchoReply {
                key,
                seq_no: 7,
                data: Bytes::from_static(b"ping"),
            })
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn driver_two_instances_allocate_distinct_darwin_icmp_ids() {
        match socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::ICMPV4),
        ) {
            Ok(_) => {}
            Err(err) if super::super::icmp::tests::is_icmp_unavailable(&err) => {
                eprintln!("skipping ICMP driver test: unprivileged DGRAM ICMP unavailable ({err})");
                return;
            }
            Err(err) => panic!("unexpected ICMP socket probe error: {err}"),
        }
        let target = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let key = IcmpFlowKey {
            addrs: SocketPair::v4(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 0),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            )
            .ips(),
            guest_id: 42,
            generation: 1,
        };
        let mut echo = vec![0u8; 12];
        echo[0] = netsim_packets::IcmpType::EchoRequest as u8;
        echo[4..6].copy_from_slice(&42u16.to_be_bytes());
        echo[6..8].copy_from_slice(&1u16.to_be_bytes());
        echo[8..12].copy_from_slice(b"ping");
        let csum = netsim_packets::ipv4_checksum(&echo);
        echo[2..4].copy_from_slice(&csum.to_be_bytes());

        let mut first = new_test_driver(4);
        let mut second = new_test_driver(4);
        let payload = Bytes::from(echo);
        assert_eq!(
            first.driver.execute([HostAction::Icmp(IcmpAction::EchoSend {
                key,
                target_ip: target,
                payload: payload.clone(),
            })]),
            DriverStatus::Continue
        );
        assert_eq!(
            second.driver.execute([HostAction::Icmp(IcmpAction::EchoSend {
                key,
                target_ip: target,
                payload,
            })]),
            DriverStatus::Continue
        );
        let first_id = first.driver.icmp_flows.get(&key).expect("first flow").host_id();
        let second_id = second.driver.icmp_flows.get(&key).expect("second flow").host_id();
        assert_ne!(first_id, second_id);
    }
}
