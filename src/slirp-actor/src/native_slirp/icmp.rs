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

//! Unprivileged host DGRAM ICMP/ICMPv6 echo socket tasks.

#[cfg(target_os = "macos")]
use std::{
    collections::{HashSet, hash_map::RandomState},
    hash::BuildHasher,
    sync::LazyLock,
};
use std::{
    io::ErrorKind,
    net::{IpAddr, SocketAddr, UdpSocket as StdUdpSocket},
    sync::Arc,
};

use bytes::Bytes;
#[cfg(target_os = "macos")]
use parking_lot::Mutex;
use slirp::{HostEvent, HostIcmpReply, IcmpEvent, IcmpFlowKey, IpFamily};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{net::UdpSocket, sync::mpsc};
use tracing::debug;

use super::{IoDropCounters, OwnedTask, SendOutcome, try_send_counted};

// Sized to hold a maximum 16-bit IPv4/IPv6 datagram (including any leading IPv4 header on macOS).
const ICMP_RECV_BUF_LEN: usize = u16::MAX as usize;
// Matches EVENT_BATCH_LIMIT (and UDP_WRITE_QUEUE_CAP) so a full single-flow
// event batch can enqueue before the per-flow task runs on a current-thread runtime.
const ICMP_SEND_QUEUE_CAP: usize = super::EVENT_BATCH_LIMIT;

#[cfg(target_os = "macos")]
struct DarwinIcmpIdPool {
    next: u16,
    in_use: HashSet<u16>,
}

#[cfg(target_os = "macos")]
impl DarwinIcmpIdPool {
    fn new(seed: u16) -> Self {
        Self { next: seed, in_use: HashSet::new() }
    }

    // Allocates a non-zero 16-bit host ICMP identifier unused by any live flow so
    // concurrent pings to the same destination on Darwin sockets can be
    // demultiplexed across 16-bit counter wraparound.
    fn acquire(&mut self) -> Option<u16> {
        for _ in 0..=u16::MAX {
            let candidate = self.next;
            self.next = self.next.wrapping_add(1);
            if candidate != 0 && self.in_use.insert(candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn release(&mut self, id: u16) {
        self.in_use.remove(&id);
    }
}

#[cfg(target_os = "macos")]
static DARWIN_ICMP_IDS: LazyLock<Mutex<DarwinIcmpIdPool>> =
    LazyLock::new(|| Mutex::new(DarwinIcmpIdPool::new(RandomState::new().hash_one(0u8) as u16)));

/// Process-global RAII lease for a Darwin ICMP echo identifier so concurrent
/// `HostDriver` instances cannot share an identifier against the same target.
#[cfg(target_os = "macos")]
#[must_use]
#[derive(Debug)]
struct DarwinIcmpId(u16);

#[cfg(target_os = "macos")]
impl DarwinIcmpId {
    fn acquire() -> Option<Self> {
        DARWIN_ICMP_IDS.lock().acquire().map(Self)
    }

    #[cfg(test)]
    const fn get(&self) -> u16 {
        self.0
    }

    fn stamp_echo_id(&self, payload: &[u8], family: IpFamily) -> Bytes {
        let mut out = payload.to_vec();
        let Some(id_slot) = out.get_mut(4..6) else {
            return Bytes::from(out);
        };
        id_slot.copy_from_slice(&self.0.to_be_bytes());
        if family == IpFamily::V4 {
            if let Some(csum_slot) = out.get_mut(2..4) {
                csum_slot.copy_from_slice(&[0, 0]);
            }
            let csum = netsim_packets::ipv4_checksum(&out);
            if let Some(csum_slot) = out.get_mut(2..4) {
                csum_slot.copy_from_slice(&csum.to_be_bytes());
            }
        }
        Bytes::from(out)
    }

    const fn matches_reply(&self, reply: &HostIcmpReply<'_>) -> bool {
        reply.ident == self.0
    }
}

#[cfg(target_os = "macos")]
impl Drop for DarwinIcmpId {
    fn drop(&mut self) {
        DARWIN_ICMP_IDS.lock().release(self.0);
    }
}

#[must_use]
pub struct IcmpIoHandle {
    tx: mpsc::Sender<Bytes>,
    task: OwnedTask<()>,
    #[cfg(all(test, target_os = "macos"))]
    host_id: u16,
}

impl IcmpIoHandle {
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    #[cfg(all(test, target_os = "macos"))]
    pub const fn host_id(&self) -> u16 {
        self.host_id
    }

    pub fn try_send(&self, payload: Bytes, counters: &IoDropCounters) {
        let _ =
            try_send_counted(&self.tx, payload, "ICMP echo send", &counters.datagram_queue_full);
    }

    pub fn open(
        key: IcmpFlowKey,
        target_ip: IpAddr,
        datagram_tx: mpsc::Sender<HostEvent>,
        counters: Arc<IoDropCounters>,
    ) -> Option<Self> {
        let (domain, proto) = match target_ip {
            IpAddr::V4(_) => (Domain::IPV4, Protocol::ICMPV4),
            IpAddr::V6(_) => (Domain::IPV6, Protocol::ICMPV6),
        };
        let raw = match Socket::new(domain, Type::DGRAM, Some(proto)) {
            Ok(s) => s,
            Err(error) => {
                debug!(%error, "Host DGRAM ICMP socket unavailable; skipping external ping");
                return None;
            }
        };
        raw.set_nonblocking(true).ok()?;
        let socket = UdpSocket::from_std(StdUdpSocket::from(raw)).ok()?;
        #[cfg(target_os = "macos")]
        let host_id = DarwinIcmpId::acquire()?;
        #[cfg(all(test, target_os = "macos"))]
        let raw_host_id = host_id.get();
        let (tx, rx) = mpsc::channel(ICMP_SEND_QUEUE_CAP);
        // Move the lease into the worker task alongside `socket` so an aborted
        // task cannot reuse its identifier before the socket actually drops.
        let worker = IcmpSocketTask {
            key,
            target_ip,
            socket,
            rx,
            datagram_tx,
            counters,
            #[cfg(target_os = "macos")]
            host_id,
        };
        let task = OwnedTask(tokio::spawn(worker.run()));
        Some(Self {
            tx,
            task,
            #[cfg(all(test, target_os = "macos"))]
            host_id: raw_host_id,
        })
    }
}

struct IcmpSocketTask {
    key: IcmpFlowKey,
    target_ip: IpAddr,
    socket: UdpSocket,
    rx: mpsc::Receiver<Bytes>,
    datagram_tx: mpsc::Sender<HostEvent>,
    counters: Arc<IoDropCounters>,
    // Must stay declared after `socket` so abort-path drop closes the socket
    // before returning the identifier to the global pool.
    #[cfg(target_os = "macos")]
    host_id: DarwinIcmpId,
}

impl IcmpSocketTask {
    async fn run(mut self) {
        let family = IpFamily::of(self.target_ip);
        let target_addr = SocketAddr::new(self.target_ip, 0);
        let mut buf = vec![0u8; ICMP_RECV_BUF_LEN];
        loop {
            tokio::select! {
                maybe_payload = self.rx.recv() => {
                    let Some(payload) = maybe_payload else {
                        break;
                    };
                    #[cfg(target_os = "macos")]
                    let payload = self.host_id.stamp_echo_id(&payload, family);
                    if let Err(err) = self.socket.send_to(&payload, target_addr).await {
                        debug!(target_ip = %self.target_ip, %err, "ICMP echo send failed");
                    }
                }
                recv = self.socket.recv_from(&mut buf) => {
                    let (n, peer) = match recv {
                        Ok(received) => received,
                        Err(err)
                            if matches!(
                                err.kind(),
                                ErrorKind::Interrupted
                                    | ErrorKind::WouldBlock
                                    | ErrorKind::ConnectionRefused
                                    | ErrorKind::ConnectionReset
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    };
                    if peer.ip().to_canonical() != self.target_ip.to_canonical() {
                        continue;
                    }
                    let Some(reply) =
                        buf.get(..n).and_then(|raw| HostIcmpReply::parse(raw, family))
                    else {
                        continue;
                    };
                    #[cfg(target_os = "macos")]
                    if !self.host_id.matches_reply(&reply) {
                        continue;
                    }
                    let outcome = try_send_counted(
                        &self.datagram_tx,
                        HostEvent::Icmp(IcmpEvent::EchoReply {
                            key: self.key,
                            seq_no: reply.seq_no,
                            data: Bytes::copy_from_slice(reply.data),
                        }),
                        "ICMP echo reply",
                        &self.counters.datagram_queue_full,
                    );
                    if outcome == SendOutcome::Closed {
                        break;
                    }
                }
            }
        }
        drop(self.socket);
        #[cfg(target_os = "macos")]
        drop(self.host_id);
    }
}

#[cfg(test)]
pub mod tests {
    #[cfg(unix)]
    use std::{
        io::{Error, ErrorKind},
        net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as StdUdpSocket},
        time::{Duration, Instant},
    };

    #[cfg(unix)]
    use netsim_packets::{IcmpType, Icmpv6Type, ipv4_checksum};
    #[cfg(unix)]
    use slirp::{HostIcmpReply, IpFamily};
    #[cfg(unix)]
    use socket2::{Domain, Protocol, Socket, Type};

    #[cfg(unix)]
    pub fn is_icmp_unavailable(err: &Error) -> bool {
        if matches!(
            err.kind(),
            ErrorKind::PermissionDenied
                | ErrorKind::Unsupported
                | ErrorKind::AddrNotAvailable
                | ErrorKind::NetworkUnreachable
        ) {
            return true;
        }
        #[cfg(target_os = "linux")]
        if matches!(err.raw_os_error(), Some(libc::EPROTONOSUPPORT | libc::EAFNOSUPPORT)) {
            return true;
        }
        false
    }

    #[cfg(unix)]
    fn assert_round_trip_loopback(family: IpFamily, seq_no: u16, payload: &[u8]) {
        let (domain, proto, target, req_type) = match family {
            IpFamily::V4 => (
                Domain::IPV4,
                Protocol::ICMPV4,
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                IcmpType::EchoRequest as u8,
            ),
            IpFamily::V6 => (
                Domain::IPV6,
                Protocol::ICMPV6,
                SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                Icmpv6Type::EchoRequest as u8,
            ),
        };
        let raw_sock = match Socket::new(domain, Type::DGRAM, Some(proto)) {
            Ok(sock) => sock,
            Err(err) if is_icmp_unavailable(&err) => {
                // Restricted hosts (e.g. default net.ipv4.ping_group_range "1 0") disallow
                // unprivileged DGRAM ICMP sockets; production treats this as skipping external ping.
                eprintln!("skipping {family:?} DGRAM ICMP loopback test: {err}");
                return;
            }
            Err(err) => panic!("open {family:?} DGRAM ICMP socket: {err}"),
        };
        let sock = StdUdpSocket::from(raw_sock);

        let mut req = [&[req_type, 0, 0, 0, 0, 0][..], &seq_no.to_be_bytes(), payload].concat();
        if family == IpFamily::V4 {
            let csum = ipv4_checksum(&req);
            req[2..4].copy_from_slice(&csum.to_be_bytes());
        }
        match sock.send_to(&req, target) {
            Ok(_) => {}
            Err(err) if is_icmp_unavailable(&err) => {
                eprintln!("skipping {family:?} DGRAM ICMP loopback send: {err}");
                return;
            }
            Err(err) => panic!("send {family:?} loopback echo request: {err}"),
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut buf = [0u8; 256];
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .unwrap_or_else(|| panic!("timed out waiting for {family:?} loopback echo reply"));
            sock.set_read_timeout(Some(remaining)).expect("set read timeout");
            let (len, _) = match sock.recv_from(&mut buf) {
                Ok(received) => received,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => panic!("recv {family:?} loopback echo reply: {err}"),
            };
            let raw = &buf[..len];
            // Discard unrelated datagrams and echoed requests delivered on Darwin ICMP sockets.
            if HostIcmpReply::parse(raw, family)
                .is_none_or(|r| r.seq_no != seq_no || r.data != payload)
            {
                continue;
            }
            let first = raw.first().copied();
            match family {
                IpFamily::V4 if cfg!(target_os = "macos") => {
                    assert_eq!(first.map(|b| b & 0xf0), Some(0x40));
                }
                IpFamily::V4 => assert_eq!(first, Some(IcmpType::EchoReply as u8)),
                IpFamily::V6 => assert_eq!(first, Some(Icmpv6Type::EchoReply as u8)),
            }
            return;
        }
    }

    #[cfg(unix)]
    #[test]
    fn host_dgram_icmpv4_loopback_reply_matches_parser() {
        assert_round_trip_loopback(IpFamily::V4, 0x002a, b"slirp-icmp-v4");
    }

    #[cfg(unix)]
    #[test]
    fn host_dgram_icmpv6_loopback_reply_matches_parser() {
        assert_round_trip_loopback(IpFamily::V6, 0x002b, b"slirp-icmp-v6");
    }

    #[tokio::test]
    async fn try_send_counts_drop_when_queue_is_saturated() {
        use std::sync::atomic::Ordering;

        let (tx, _rx) = tokio::sync::mpsc::channel(super::ICMP_SEND_QUEUE_CAP);
        let handle = super::IcmpIoHandle {
            tx,
            task: super::OwnedTask(tokio::spawn(std::future::pending())),
            #[cfg(target_os = "macos")]
            host_id: 1,
        };
        let counters = super::IoDropCounters::default();
        for _ in 0..super::ICMP_SEND_QUEUE_CAP {
            handle.try_send(bytes::Bytes::from_static(b"echo"), &counters);
        }
        assert_eq!(counters.datagram_queue_full.load(Ordering::Relaxed), 0);
        handle.try_send(bytes::Bytes::from_static(b"overflow"), &counters);
        assert_eq!(counters.datagram_queue_full.load(Ordering::Relaxed), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_icmp_id_pool_wraps_without_zero_or_live_collision() {
        let mut pool = super::DarwinIcmpIdPool::new(1);
        assert_eq!(pool.acquire(), Some(1));
        pool.next = u16::MAX;

        assert_eq!(pool.acquire(), Some(u16::MAX));
        assert_eq!(pool.acquire(), Some(2));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_icmp_id_global_pool_issues_distinct_nonzero_leases() {
        let first = super::DarwinIcmpId::acquire().expect("first");
        let second = super::DarwinIcmpId::acquire().expect("second");
        assert_ne!(first.get(), 0);
        assert_ne!(second.get(), 0);
        assert_ne!(first.get(), second.get());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_icmp_id_pool_releases_ids_for_reuse() {
        let mut pool = super::DarwinIcmpIdPool::new(1);
        for _ in 0..u16::MAX {
            assert!(pool.acquire().is_some());
        }
        assert_eq!(pool.acquire(), None);
        pool.release(42);
        assert_eq!(pool.acquire(), Some(42));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_icmp_id_stamping_demultiplexes_concurrent_same_target_flows() {
        let id_a = super::DarwinIcmpId::acquire().expect("id a");
        let id_b = super::DarwinIcmpId::acquire().expect("id b");
        assert_ne!(id_a.get(), id_b.get());

        let req = [IcmpType::EchoRequest as u8, 0, 0, 0, 0, 7, 0, 1, b'a', b'b'];
        let stamped_a = id_a.stamp_echo_id(&req, IpFamily::V4);
        let stamped_b = id_b.stamp_echo_id(&req, IpFamily::V4);
        assert!(netsim_packets::verify_icmp_checksum(&stamped_a));
        assert!(netsim_packets::verify_icmp_checksum(&stamped_b));

        let mut reply_a = stamped_a.to_vec();
        reply_a[0] = IcmpType::EchoReply as u8;
        let mut reply_b = stamped_b.to_vec();
        reply_b[0] = IcmpType::EchoReply as u8;

        let parsed_a = HostIcmpReply::parse(&reply_a, IpFamily::V4).expect("reply a");
        let parsed_b = HostIcmpReply::parse(&reply_b, IpFamily::V4).expect("reply b");
        assert!(id_a.matches_reply(&parsed_a));
        assert!(!id_a.matches_reply(&parsed_b));
        assert!(id_b.matches_reply(&parsed_b));
        assert!(!id_b.matches_reply(&parsed_a));
    }
}
