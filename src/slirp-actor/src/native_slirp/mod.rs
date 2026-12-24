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

//! Async Tokio wrapper driving a single sans-IO [`slirp::SlirpCore`] instance.
//!
//! Each active host socket flow (TCP connect/reader/writer, UDP socket, or
//! ICMP echo socket) runs in its own `tokio::spawn` task so slow connects,
//! proxy handshakes, or writes never stall the single-loop core. Every
//! `JoinHandle` is owned by its flow handle, aborted in `Drop` on close or
//! backend shutdown, and bounded by `SlirpCore`'s flow table caps.

mod channel;
mod driver;
mod icmp;
mod stats;
mod tcp;
mod udp;

use std::{collections::hash_map::RandomState, hash::BuildHasher, net::SocketAddr, sync::Arc};

pub use channel::{
    GuestInput, GuestInputChannel, GuestInputSender, NativeChannels, SendOutcome, try_send_counted,
};
use http_proxy::Connector;
use netsim_packets::DNS_PORT;
use slirp::{
    CoreConfig as Config, HostEvent, MAX_ICMP_FLOWS, MAX_TCP_SESSIONS, MAX_UDP_FLOWS, SlirpCore,
    TCP_CHUNK_SIZE, TCP_MAX_IN_FLIGHT_BYTES,
};
pub use stats::{
    IoDropCounters, NativeStatsHandle, NativeStatsWriter, SlirpIoStats, SlirpRuntimeStats,
    StatsChannel,
};
pub use tcp::CONNECT_TIMEOUT;
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant as TokioInstant, sleep_until},
};

use self::driver::{DriverStatus, DriverWiring, HostDriver};
use crate::host_dns::{DEFAULT_DNS_SERVER, UPSTREAM_DNS_TIMEOUT, discover_host_dns_servers};

struct OwnedTask<T>(JoinHandle<T>);

impl<T> OwnedTask<T> {
    fn handle_mut(&mut self) -> &mut JoinHandle<T> {
        &mut self.0
    }

    fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}

impl<T> Drop for OwnedTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub const EVENT_BATCH_LIMIT: usize = 64;
// Sized to hold one full per-flow read-credit window across every TCP session
// while keeping stale completions from closed generations strictly bounded.
const CORE_EVENT_QUEUE_CAP: usize = MAX_TCP_SESSIONS * (TCP_MAX_IN_FLIGHT_BYTES / TCP_CHUNK_SIZE);
// Sized to hold one queued reply per active UDP and ICMP flow concurrently without drops.
const DATAGRAM_EVENT_QUEUE_CAP: usize = MAX_UDP_FLOWS + MAX_ICMP_FLOWS;

// Drains the woke item plus up to EVENT_BATCH_LIMIT - 1 already-queued items
// before returning to `select!` to amortize wakeup overhead without starving other arms.
fn drain_batch<T>(first: T, try_recv: impl FnMut() -> Option<T>, handle: impl FnMut(T)) {
    std::iter::once(first)
        .chain(std::iter::from_fn(try_recv))
        .take(EVENT_BATCH_LIMIT)
        .for_each(handle);
}

fn dispatch_guest_input(core: &mut SlirpCore, now: std::time::Duration, msg: GuestInput) {
    match msg {
        GuestInput::Frame(frame) => core.handle_guest_frame(now, frame),
        GuestInput::RemoveGuests(macs) => {
            for mac in macs {
                core.remove_guest(mac);
            }
        }
    }
}

async fn discover_startup_dns(
    channels: &mut NativeChannels,
) -> Option<(Vec<SocketAddr>, Vec<GuestInput>)> {
    let mut early_guest = Vec::new();
    let mut discover =
        std::pin::pin!(tokio::time::timeout(UPSTREAM_DNS_TIMEOUT, discover_host_dns_servers()));
    let discovered = loop {
        tokio::select! {
            () = channels.downlink_tx.closed() => return None,
            input = channels.guest_rx.recv(), if early_guest.len() < EVENT_BATCH_LIMIT => {
                early_guest.push(input?);
            }
            res = &mut discover => break res.unwrap_or_default(),
        }
    };
    let servers = if discovered.is_empty() {
        vec![SocketAddr::new(DEFAULT_DNS_SERVER, DNS_PORT)]
    } else {
        discovered.into_iter().map(|ip| SocketAddr::new(ip, DNS_PORT)).collect()
    };
    Some((servers, early_guest))
}

fn flush_core(
    core: &mut SlirpCore,
    driver: &mut HostDriver,
    stats: &mut NativeStatsWriter,
) -> DriverStatus {
    let status = driver.execute(core.drain_actions());
    stats.publish_core(core.stats());
    status
}

fn replay_early_guest(
    early_guest: Vec<GuestInput>,
    epoch: TokioInstant,
    core: &mut SlirpCore,
    driver: &mut HostDriver,
    stats: &mut NativeStatsWriter,
) -> DriverStatus {
    if early_guest.is_empty() {
        return DriverStatus::Continue;
    }
    let now = epoch.elapsed();
    for msg in early_guest {
        dispatch_guest_input(core, now, msg);
    }
    flush_core(core, driver, stats)
}

/// Drives a single sans-IO [`SlirpCore`] instance inside one Tokio event loop.
pub async fn run_native_slirp(
    mut config: Config,
    proxy: Option<Connector>,
    mut channels: NativeChannels,
    mut stats: NativeStatsWriter,
) {
    let early_guest = if config.dns_servers.is_empty() {
        let Some((servers, early)) = discover_startup_dns(&mut channels).await else {
            return;
        };
        config.dns_servers = servers;
        early
    } else {
        Vec::new()
    };

    let epoch = TokioInstant::now();
    let mut core = SlirpCore::new(config, RandomState::new().hash_one(0u8));
    let (event_tx, mut event_rx) = mpsc::channel(CORE_EVENT_QUEUE_CAP);
    let (datagram_tx, mut datagram_rx) = mpsc::channel(DATAGRAM_EVENT_QUEUE_CAP);
    let downlink_closed = channels.downlink_tx.clone();
    let mut driver = HostDriver::new(DriverWiring {
        proxy,
        downlink_tx: channels.downlink_tx,
        event_tx,
        datagram_tx,
        counters: Arc::clone(&stats.io),
    });
    if replay_early_guest(early_guest, epoch, &mut core, &mut driver, &mut stats)
        == DriverStatus::DownlinkClosed
    {
        return;
    }

    let mut armed_deadline = core.next_deadline(epoch.elapsed());
    let sleep = sleep_until(epoch + armed_deadline);
    tokio::pin!(sleep);

    loop {
        let now = epoch.elapsed();
        let next = core.next_deadline(now);
        if next <= now {
            core.poll(now);
            if flush_core(&mut core, &mut driver, &mut stats) == DriverStatus::DownlinkClosed {
                break;
            }
            continue;
        }
        if next != armed_deadline {
            armed_deadline = next;
            sleep.as_mut().reset(epoch + armed_deadline);
        }

        tokio::select! {
            () = downlink_closed.closed() => break,
            input = channels.guest_rx.recv() => {
                let Some(item) = input else {
                    break;
                };
                let now = epoch.elapsed();
                drain_batch(item, || channels.guest_rx.try_recv().ok(), |msg| {
                    dispatch_guest_input(&mut core, now, msg);
                });
            }
            Some(msg) = event_rx.recv() => {
                let now = epoch.elapsed();
                drain_batch(msg, || event_rx.try_recv().ok(), |m| {
                    driver.dispatch_msg(&mut core, now, m);
                });
            }
            Some(event) = datagram_rx.recv() => {
                let now = epoch.elapsed();
                drain_batch(event, || datagram_rx.try_recv().ok(), |e| {
                    core.handle_host_event(now, e);
                });
            }
            Some(event) = driver.recv_dns_event(), if driver.has_inflight_dns() => {
                let now = epoch.elapsed();
                drain_batch(event, || driver.try_recv_dns_event(), |e| {
                    core.handle_host_event(now, HostEvent::Dns(e));
                });
            }
            () = &mut sleep => core.poll(epoch.elapsed()),
        }

        if flush_core(&mut core, &mut driver, &mut stats) == DriverStatus::DownlinkClosed {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, time::Duration};

    use bytes::Bytes;
    use netsim_packets::{ArpPacket, EthernetFrame, build_arp_frame, ether_type};
    use tokio::{task::JoinHandle, time::timeout};

    use super::*;

    fn guest_arp_request_for_gateway() -> Bytes {
        build_arp_frame(
            [0x02, 0x00, 0x00, 0x00, 0x00, 0x16],
            Ipv4Addr::new(10, 0, 2, 16),
            Ipv4Addr::new(10, 0, 2, 2),
        )
    }

    fn spawn_test_loop_with(
        config: Config,
    ) -> (GuestInputSender, mpsc::Receiver<Bytes>, JoinHandle<()>) {
        let GuestInputChannel { sender: guest_tx, receiver: guest_rx } = GuestInputChannel::new(8);
        let (downlink_tx, downlink_rx) = mpsc::channel(8);
        let StatsChannel { writer, .. } = StatsChannel::new();
        let task = tokio::spawn(run_native_slirp(
            config,
            None,
            NativeChannels { guest_rx, downlink_tx },
            writer,
        ));
        (guest_tx, downlink_rx, task)
    }

    fn spawn_test_loop() -> (GuestInputSender, mpsc::Receiver<Bytes>, JoinHandle<()>) {
        spawn_test_loop_with(Config {
            dns_servers: vec![SocketAddr::from(([127, 0, 0, 1], 53))],
            ..Config::default()
        })
    }

    #[tokio::test]
    async fn run_native_slirp_answers_arp_and_exits_on_guest_close() {
        let (guest_tx, mut downlink_rx, task) = spawn_test_loop();

        assert_eq!(guest_tx.try_send_frame(guest_arp_request_for_gateway()), SendOutcome::Sent);
        let reply = timeout(Duration::from_secs(2), downlink_rx.recv())
            .await
            .expect("arp reply")
            .expect("frame");
        let (eth, eth_payload) = EthernetFrame::parse(&reply).expect("eth");
        assert_eq!(eth.ethertype.get(), ether_type::ARP);
        let arp = ArpPacket::parse(eth_payload).expect("arp");
        assert_eq!(arp.opcode.get(), 2);

        drop(guest_tx);
        timeout(Duration::from_secs(2), task).await.expect("loop exit").expect("join");
    }

    #[tokio::test]
    async fn run_native_slirp_exits_when_idle_downlink_closes() {
        let (guest_tx, downlink_rx, task) = spawn_test_loop_with(Config {
            ipv6: None,
            dns_servers: vec![SocketAddr::from(([127, 0, 0, 1], 53))],
            ..Config::default()
        });

        drop(downlink_rx);
        assert!(timeout(Duration::from_secs(2), task).await.expect("loop exit").is_ok());
        drop(guest_tx);
    }

    fn is_syn_ack(frame: &[u8]) -> bool {
        let Some((eth, eth_p)) = EthernetFrame::parse(frame) else {
            return false;
        };
        if eth.ethertype.get() != ether_type::IPV4 {
            return false;
        }
        let Some((_, ip_p)) = netsim_packets::Ipv4Header::parse(eth_p) else {
            return false;
        };
        netsim_packets::TcpHeader::parse(ip_p).is_some_and(|(tcp, _)| tcp.syn() && tcp.ack())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_native_slirp_services_due_timer_under_busy_guest_input() {
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let _accept = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let (guest_tx, mut downlink_rx, task) = spawn_test_loop();
        let guest_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x16];
        let gw_mac = Config::default().gateway_mac.bytes;
        let syn = Bytes::from(
            netsim_packets::PacketBuilder::new(gw_mac, guest_mac, ether_type::IPV4)
                .ipv4([10, 0, 2, 16], [10, 0, 2, 2], netsim_packets::IP_P_TCP)
                .tcp(54321, port, 1000, 0, netsim_packets::TCP_FLAG_SYN, 4096)
                .payload(&[]),
        );
        assert_eq!(guest_tx.try_send_frame(syn), SendOutcome::Sent);

        // Keep guest_rx genuinely saturated with peer-unicast frames (ignored by SlirpCore with
        // no downlink output) so downlink_tx never drops SYN-ACKs while guest_rx stays ready.
        let peer_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];
        let noise = Bytes::from(
            netsim_packets::PacketBuilder::new(peer_mac, guest_mac, ether_type::IPV4)
                .ipv4([10, 0, 2, 16], [10, 0, 2, 99], netsim_packets::IP_P_UDP)
                .udp(40000, 40001)
                .payload(&[]),
        );
        let spammer = tokio::spawn(async move {
            loop {
                while guest_tx.try_send_frame(noise.clone()) == SendOutcome::Sent {}
                tokio::task::yield_now().await;
            }
        });

        let mut syn_acks = 0usize;
        timeout(Duration::from_secs(3), async {
            while syn_acks < 2 {
                let frame = downlink_rx.recv().await.expect("downlink");
                if is_syn_ack(&frame) {
                    syn_acks += 1;
                }
            }
        })
        .await
        .expect("SYN-ACK retransmit must fire despite busy guest_rx");

        spammer.abort();
        let _ = spammer.await;
        timeout(Duration::from_secs(2), task).await.expect("loop exit").expect("join");
    }
}
