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
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    EthernetFrame, IP_P_ICMPV6, IcmpHeader, IcmpType, Icmpv4UnreachableCode, Icmpv6Header,
    Icmpv6Type, Icmpv6UnreachableCode, Ipv4Packet, Ipv6Header, TCP_FLAG_ACK, TCP_FLAG_FIN,
    TCP_FLAG_SYN, verify_icmp_checksum, verify_icmpv6_checksum,
};

use super::{
    GuestPeer, SegmentSpec, TcpOptions, TestNet, build_tcp_frame, corrupt_frame_tcp_checksum,
    guest_mac, has_tcp_close, has_tcp_fin, has_tcp_rst, tcp_data_sent, tcp_frames, v4_pair,
    v6_pair,
};
use crate::{
    actions::{
        ConnectRoute, HostAction, SocketPair, TcpAction, TcpConnectResult, TcpEvent, TcpFlowKey,
    },
    stats::DropReason,
    transport::tcp::{MAX_PENDING_CONNECTS, MAX_TCP_SESSIONS, TCP_BUFFER_SIZE},
};

const MAX_TIME_WAIT_REAP_DELAY: Duration = Duration::from_millis(20);
const IPV4_MAX_MSS: usize = 1460;
const IPV6_MAX_MSS: usize = 1440;

fn start_connect(net: &mut TestNet, peer: &mut GuestPeer) -> TcpFlowKey {
    net.send_frame(peer.syn_frame());
    let key = net
        .drain()
        .into_iter()
        .find_map(|a| match a {
            HostAction::Tcp(TcpAction::Connect { key, .. }) => Some(key),
            _ => None,
        })
        .expect("expected TcpConnect");
    peer.key = Some(key);
    key
}

fn accept_connect(net: &mut TestNet, peer: &mut GuestPeer) -> Vec<HostAction> {
    net.tcp_event(TcpEvent::ConnectFinished {
        key: peer.key(),
        result: TcpConnectResult::Connected,
    });
    let actions = net.drain();
    let syn_ack = tcp_frames(&actions)
        .into_iter()
        .find(|t| t.syn && t.ack.is_some())
        .expect("expected SYN-ACK");
    peer.accept_syn_ack(&syn_ack);
    actions
}

fn run_until_tcp_close(net: &mut TestNet, key: TcpFlowKey, limit: Duration) -> Option<Duration> {
    for _ in 0..256 {
        let next = net.core.next_deadline(net.now);
        if next > limit {
            return None;
        }
        let actions = net.poll_at(next);
        if has_tcp_close(&actions, key) {
            return Some(net.now);
        }
    }
    None
}

fn data_seqs(actions: &[HostAction]) -> Vec<u32> {
    tcp_frames(actions).into_iter().filter(|t| !t.payload.is_empty()).map(|t| t.seq).collect()
}

fn assert_syn_rejected_with_rst(net: &mut TestNet, mac_octet: u8, guest_port: u16) {
    let mut peer =
        GuestPeer::new(guest_mac(mac_octet), net.gateway_mac(), v4_pair(guest_port, 443));
    net.send_frame(peer.syn_frame());
    let actions = net.drain();
    assert!(!actions.iter().any(|a| matches!(a, HostAction::Tcp(TcpAction::Connect { .. }))));
    assert!(has_tcp_rst(&actions));
}

#[derive(Default)]
struct UplinkTracker {
    emitted: Vec<u8>,
    in_flight: usize,
    saw_shutdown: bool,
    saw_close: bool,
    last_window: Option<u16>,
    last_ack: Option<u32>,
}

impl UplinkTracker {
    fn record(&mut self, actions: &[HostAction]) {
        for action in actions {
            match action {
                HostAction::Tcp(TcpAction::Send { data, .. }) => {
                    self.emitted.extend_from_slice(data);
                    self.in_flight += 1;
                }
                HostAction::Tcp(TcpAction::ShutdownWrite { .. }) => self.saw_shutdown = true,
                HostAction::Tcp(TcpAction::Close { .. }) => self.saw_close = true,
                _ => {}
            }
        }
        for seg in tcp_frames(actions) {
            self.last_window = Some(seg.window);
            if let Some(ack) = seg.ack {
                self.last_ack = Some(ack);
            }
        }
    }
}

/// Fills in-flight host writes and uplink buffer until the gateway advertises a
/// receive window below `threshold` bytes.
fn fill_uplink_until_window_below(
    net: &mut TestNet,
    peer: &mut GuestPeer,
    threshold: usize,
    recv_wscale: u8,
) -> UplinkTracker {
    let mut tracker = UplinkTracker::default();
    let chunk = vec![0x5a; IPV4_MAX_MSS];
    for _ in 0..512 {
        net.send_frame(peer.send_frame(&chunk));
        let actions = net.drain();
        tracker.record(&actions);
        let scaled = usize::from(tracker.last_window.unwrap_or(u16::MAX)) << recv_wscale;
        if scaled < threshold {
            return tracker;
        }
    }
    panic!("receive window never dropped below {threshold}");
}

#[test]
fn tcp_reorders_deduplicates_and_half_closes() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x55), v4_pair(40000, 443));

    net.send_frame(peer.send_at_offset(6, b"world!"));
    net.send_frame(peer.send_frame(b"hello "));
    net.send_frame(peer.send_at_offset(0, b"hello "));
    peer.next_seq = peer.next_seq.wrapping_add(6);
    net.send_frame(peer.fin_frame(&[]));

    let actions = net.drain();
    assert_eq!(tcp_data_sent(&actions), b"hello world!");
    assert!(actions.contains(&HostAction::Tcp(TcpAction::ShutdownWrite { key: peer.key() })));
}

#[test]
fn tcp_batched_out_of_order_segments_emit_per_segment_duplicate_acks() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x5a), v4_pair(40005, 443));

    // Three out-of-order segments above a missing first segment in one batch.
    for offset in [10u32, 20, 30] {
        net.send_frame(peer.send_at_offset(offset, b"0123456789"));
    }
    let acks: Vec<Option<u32>> = tcp_frames(&net.drain()).into_iter().map(|t| t.ack).collect();
    assert_eq!(acks, vec![Some(peer.next_seq); 3]);
}

fn send_one_in_order_and_three_ooo(net: &mut TestNet, peer: &mut GuestPeer) -> u32 {
    net.send_frame(peer.send_frame(b"0123456789"));
    let expected_ack = peer.next_seq;
    for offset in [20u32, 30, 40] {
        net.send_frame(peer.send_at_offset(offset, b"abcdefghij"));
    }
    expected_ack
}

#[test]
fn tcp_batched_in_order_and_ooo_segments_emit_advancing_plus_three_pure_dup_acks() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x5c), v4_pair(40007, 443));
    let expected_ack = send_one_in_order_and_three_ooo(&mut net, &mut peer);
    let pure_acks: Vec<Option<u32>> =
        tcp_frames(&net.drain()).iter().filter(|t| t.payload.is_empty()).map(|t| t.ack).collect();
    assert_eq!(pure_acks, vec![Some(expected_ack); 4]);
}

#[test]
fn tcp_batched_in_order_and_ooo_with_downlink_data_piggybacks_advancing_ack() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x5c), v4_pair(40007, 443));
    let expected_ack = send_one_in_order_and_three_ooo(&mut net, &mut peer);
    net.tcp_event(TcpEvent::Data { key: peer.key(), data: Bytes::from_static(b"reply") });
    let frames = tcp_frames(&net.drain());
    assert!(
        frames.iter().any(|t| t.payload == b"reply" && t.ack == Some(expected_ack)),
        "piggybacked downlink data must carry advancing ACK"
    );
    let pure_acks: Vec<Option<u32>> =
        frames.iter().filter(|t| t.payload.is_empty()).map(|t| t.ack).collect();
    assert_eq!(pure_acks, vec![Some(expected_ack); 3]);
}

#[test]
fn tcp_batched_gap_fill_collapses_duplicate_acks_to_cumulative_ack() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x5b), v4_pair(40006, 443));

    net.send_frame(peer.send_at_offset(6, b"world!"));
    net.send_frame(peer.send_at_offset(12, b"!!"));
    net.send_frame(peer.send_frame(b"hello "));
    let actions = net.drain();
    assert_eq!(tcp_data_sent(&actions), b"hello world!!!");
    let acks: Vec<Option<u32>> = tcp_frames(&actions).into_iter().map(|t| t.ack).collect();
    assert_eq!(acks, vec![Some(peer.next_seq.wrapping_add(8))]);
}

#[test]
fn tcp_retransmits_unacked_downlink_via_simulated_clock() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x56), v4_pair(40002, 443));

    net.tcp_event(TcpEvent::Data { key: peer.key(), data: Bytes::from_static(b"reply") });
    assert!(tcp_frames(&net.drain()).iter().any(|t| t.payload == b"reply"));

    let retransmitted = net.advance_to_deadline();
    assert!(
        tcp_frames(&retransmitted).iter().any(|t| t.payload == b"reply"),
        "simulated-time poll must retransmit unacked downlink segment"
    );
}

#[test]
fn tcp_rto_doubles_after_each_timeout() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x92), v4_pair(42010, 443));

    net.tcp_event(TcpEvent::Data { key: peer.key(), data: Bytes::from_static(b"retry") });
    let _ = net.drain();

    let mut retx_times = Vec::new();
    while net.now < Duration::from_secs(200) && retx_times.len() < 7 {
        let actions = net.advance_to_deadline();
        if tcp_frames(&actions).iter().any(|t| t.payload == b"retry") {
            retx_times.push(net.now);
        }
    }
    let expected: Vec<Duration> =
        [1, 3, 7, 15, 31, 63, 123].into_iter().map(Duration::from_secs).collect();
    assert_eq!(retx_times, expected);
}

#[test]
fn tcp_probes_zero_window_guest_until_window_reopens() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x93), v4_pair(42011, 443));
    peer.window = 0;
    net.send_frame(peer.ack_frame());
    let _ = net.drain();

    net.tcp_event(TcpEvent::Data { key: peer.key(), data: Bytes::from_static(b"blocked") });
    assert!(data_seqs(&net.drain()).is_empty());

    let probe_actions = net.advance_to_deadline();
    let probe = tcp_frames(&probe_actions)
        .into_iter()
        .find(|t| t.seq == peer.server_next_seq && t.payload == b"b");
    assert!(probe.is_some(), "expected 1-byte zero-window persist probe at SND.NXT");

    peer.window = 4096;
    net.send_frame(peer.ack_frame());
    let resumed = net.drain();
    assert!(tcp_frames(&resumed).iter().any(|t| t.payload == b"blocked"));
}

#[test]
fn tcp_accepts_ack_for_one_byte_persist_probe_without_duplication() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x9b), v4_pair(42020, 443));
    peer.window = 0;
    net.send_frame(peer.ack_frame());
    let _ = net.drain();

    net.tcp_event(TcpEvent::Data { key: peer.key(), data: Bytes::from_static(b"blocked") });
    let _ = net.drain();

    let probe_actions = net.advance_to_deadline();
    assert!(
        tcp_frames(&probe_actions)
            .iter()
            .any(|t| t.seq == peer.server_next_seq && t.payload == b"b")
    );

    // Guest accepts the 1-byte probe while keeping window 0, then reopens window.
    net.send_frame(peer.ack_server(1));
    assert!(data_seqs(&net.drain()).is_empty());

    peer.window = 4096;
    net.send_frame(peer.ack_frame());
    let resumed = tcp_frames(&net.drain());
    assert!(
        resumed.iter().any(|t| t.seq == peer.server_next_seq && t.payload == b"locked"),
        "expected remaining tail at SND.NXT + 1 without duplicating probed byte"
    );
}

#[test]
fn tcp_fin_only_zero_window_persist_uses_empty_probe() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x9c), v4_pair(42021, 443));
    peer.window = 0;
    net.send_frame(peer.ack_frame());
    let _ = net.drain();

    net.tcp_event(TcpEvent::Eof { key: peer.key() });
    assert!(!has_tcp_fin(&net.drain()));

    let probe_actions = net.advance_to_deadline();
    assert!(
        tcp_frames(&probe_actions).iter().any(|t| t.seq == peer.server_next_seq.wrapping_sub(1)
            && t.payload.is_empty()
            && !t.fin)
    );

    peer.window = 4096;
    net.send_frame(peer.ack_frame());
    assert!(has_tcp_fin(&net.drain()));
}

#[test]
fn tcp_zero_window_probes_back_off_exponentially() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x94), v4_pair(42012, 443));
    peer.window = 0;
    net.send_frame(peer.ack_frame());
    let _ = net.drain();

    net.tcp_event(TcpEvent::Data { key: peer.key(), data: Bytes::from_static(b"held") });
    let _ = net.drain();

    let mut probe_times = Vec::new();
    let mut last_reply = Duration::ZERO;
    while probe_times.len() < 7 && net.now < Duration::from_secs(200) {
        let actions = net.advance_to_deadline();
        if tcp_frames(&actions).iter().any(|t| t.seq == peer.server_next_seq && t.payload == b"h") {
            probe_times.push(net.now);
        }
        if net.now - last_reply >= Duration::from_mins(1) {
            net.send_frame(peer.ack_frame());
            let _ = net.drain();
            last_reply = net.now;
        }
    }
    let expected: Vec<Duration> =
        [1, 3, 7, 15, 31, 63, 123].into_iter().map(Duration::from_secs).collect();
    assert_eq!(probe_times, expected);
}

#[test]
fn tcp_accepts_pure_window_update_with_unchanged_seq_and_ack() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x95), v4_pair(42013, 443));

    peer.window = 0;
    net.send_frame(peer.ack_frame());
    net.tcp_event(TcpEvent::Data { key: peer.key(), data: Bytes::from_static(b"wait") });
    assert!(data_seqs(&net.drain()).is_empty());

    // Reopen window with the exact same SEQ and ACK numbers.
    peer.window = 4096;
    net.send_frame(peer.ack_frame());
    assert!(tcp_frames(&net.drain()).iter().any(|t| t.payload == b"wait"));
}

#[test]
fn tcp_guest_zero_window_probe_refreshes_liveness() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x96), v4_pair(42014, 443));
    let tracker = fill_uplink_until_window_below(&mut net, &mut peer, 1, 0);
    let rcv_nxt = tracker.last_ack.expect("gateway ACK after filling buffer");
    assert_eq!(tracker.last_window, Some(0));

    for step in 1..=5 {
        let t = Duration::from_mins(1) * step;
        net.now = t;
        net.send_frame(peer.frame(rcv_nxt, Some(peer.server_next_seq), 0, b"p"));
        let actions = net.drain();
        assert!(!has_tcp_close(&actions, peer.key()), "closed despite window probe at {t:?}");
        assert!(tcp_frames(&actions).iter().any(|seg| seg.ack == Some(rcv_nxt)));
    }
    let final_actions = net.poll_at(Duration::from_secs(301));
    assert!(!has_tcp_close(&final_actions, peer.key()));
}

#[test]
fn tcp_announces_reopened_receive_window_after_host_drains() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x97), v4_pair(42015, 443));
    let mut tracker = fill_uplink_until_window_below(&mut net, &mut peer, IPV4_MAX_MSS, 0);
    assert!(usize::from(tracker.last_window.expect("ack window")) < IPV4_MAX_MSS);

    let mut reopened = false;
    while tracker.in_flight > 0 {
        tracker.in_flight -= 1;
        net.tcp_event(TcpEvent::WriteReady { key: peer.key() });
        let actions = net.drain();
        tracker.record(&actions);
        if tcp_frames(&actions).iter().any(|t| usize::from(t.window) >= IPV4_MAX_MSS) {
            reopened = true;
        }
    }
    assert!(reopened, "expected unsolicited ACK announcing reopened receive window");
}

#[test]
fn tcp_caps_guest_mss_to_ethernet_mtu() {
    for (pair, expected_mss) in
        [(v4_pair(42016, 443), IPV4_MAX_MSS), (v6_pair(42017, 443), IPV6_MAX_MSS)]
    {
        let mut net = TestNet::new();
        let peer = net.connect_with(
            GuestPeer::new(guest_mac(0x98), net.gateway_mac(), pair)
                .with_syn_options(TcpOptions::default().mss(9000)),
        );
        net.tcp_event(TcpEvent::Data {
            key: peer.key(),
            data: Bytes::from(vec![0x77; expected_mss * 3]),
        });
        let frames = tcp_frames(&net.drain());
        let max_payload = frames.iter().map(|t| t.payload.len()).max().unwrap_or(0);
        assert_eq!(max_payload, expected_mss);
    }
}

#[test]
fn tcp_drops_out_of_order_segments_beyond_queue_limit() {
    let mut net = TestNet::new();
    let peer = net.connect_with(
        GuestPeer::new(guest_mac(0x99), net.gateway_mac(), v4_pair(42018, 443))
            .with_syn_options(TcpOptions::default().mss(IPV4_MAX_MSS as u16).window_scale(2)),
    );
    // Leave a 1-byte gap between every 1-byte OOO segment so they cannot coalesce.
    let seg_count = TCP_BUFFER_SIZE / IPV4_MAX_MSS + 20;
    for i in 0..seg_count {
        net.send_frame(peer.send_at_offset((i as u32) * 2 + 2, b"x"));
    }
    let _ = net.drain();
    assert!(net.core.stats().drop_count(DropReason::ReassemblyFailed) >= 20);
}

#[test]
fn tcp_in_window_syn_gets_challenge_ack() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x9a), v4_pair(42019, 443));

    net.send_frame(peer.frame(peer.next_seq, None, TCP_FLAG_SYN, &[]));
    let actions = net.drain();
    assert!(!has_tcp_close(&actions, peer.key()));
    assert!(tcp_frames(&actions).iter().any(|t| !t.syn && !t.rst && t.ack == Some(peer.next_seq)));
}

#[test]
fn tcp_refused_connect_returns_rst() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0x57), net.gateway_mac(), v4_pair(40001, 444));
    let key = start_connect(&mut net, &mut peer);

    net.tcp_event(TcpEvent::ConnectFinished { key, result: TcpConnectResult::Failed });
    assert!(has_tcp_rst(&net.drain()));
}

#[test]
fn tcp_host_reset_emits_guest_rst_and_tcp_close() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x58), v4_pair(40003, 445));

    net.tcp_event(TcpEvent::Reset { key: peer.key() });
    let actions = net.drain();
    assert!(has_tcp_close(&actions, peer.key()));
    assert!(has_tcp_rst(&actions));
}

#[test]
fn tcp_drains_buffered_guest_data_before_reaping_closed_session() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x59), v4_pair(40004, 446));

    // Flush 20 x 1 KiB segments separately so writes remain queued past the in-flight cap.
    let mut tracker = UplinkTracker::default();
    let mut expected = Vec::new();
    for i in 0..20u8 {
        let chunk = vec![i; 1024];
        expected.extend_from_slice(&chunk);
        net.send_frame(peer.send_frame(&chunk));
        tracker.record(&net.drain());
    }
    net.send_frame(peer.fin_frame(&[]));
    tracker.record(&net.drain());
    assert!(!tracker.saw_close);

    net.tcp_event(TcpEvent::Eof { key: peer.key() });
    let eof_actions = net.drain();
    assert!(has_tcp_fin(&eof_actions), "expected FIN from host EOF");
    tracker.record(&eof_actions);

    net.send_frame(peer.ack_server(1));
    tracker.record(&net.drain());
    assert!(!tracker.saw_close, "must not reap Closed session while guest data/writes remain");

    while tracker.in_flight > 0 {
        tracker.in_flight -= 1;
        net.tcp_event(TcpEvent::WriteReady { key: peer.key() });
        tracker.record(&net.drain());
    }

    assert_eq!(tracker.emitted, expected);
    assert!(tracker.saw_shutdown);
    assert!(tracker.saw_close);
}

#[test]
fn tcp_reaps_time_wait_after_ack_delay_for_port_reuse() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x57), v4_pair(40710, 19876));
    let key = peer.key();

    net.tcp_event(TcpEvent::Eof { key });
    assert!(has_tcp_fin(&net.drain()), "expected server FIN after host EOF");

    peer.server_next_seq = peer.server_next_seq.wrapping_add(1);
    net.send_frame(peer.fin_frame(&[]));
    let close_actions = net.drain();
    assert!(tcp_frames(&close_actions).iter().any(|t| t.ack == Some(peer.next_seq)));
    assert!(close_actions.contains(&HostAction::Tcp(TcpAction::ShutdownWrite { key })));
    assert!(!has_tcp_close(&close_actions, key));

    let reap_at = net.core.next_deadline(net.now);
    assert!(
        reap_at > net.now && reap_at <= net.now + MAX_TIME_WAIT_REAP_DELAY,
        "expected prompt TimeWait reap, got {reap_at:?}"
    );
    assert!(has_tcp_close(&net.poll_at(reap_at), key));

    net.now = Duration::from_millis(100);
    let mut reused_peer =
        GuestPeer::new(guest_mac(0x57), net.gateway_mac(), v4_pair(40710, 19876)).with_isn(9000);
    net.send_frame(reused_peer.syn_frame());
    assert!(net.drain().iter().any(|a| {
        matches!(
            a,
            HostAction::Tcp(TcpAction::Connect { key: reused, route })
                if reused.pair == key.pair
                    && reused.generation != key.generation
                    && *route == ConnectRoute::ViaProxy(key.pair.dest())
        )
    }));
}

#[test]
fn tcp_emits_final_ack_before_reaping_time_wait_on_piggybacked_fin_payload() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x58), v4_pair(40711, 19876));
    let key = peer.key();

    net.tcp_event(TcpEvent::Eof { key });
    let _ = net.drain();

    peer.server_next_seq = peer.server_next_seq.wrapping_add(1);
    net.send_frame(peer.fin_frame(b"bye"));
    let fin_actions = net.drain();
    assert_eq!(tcp_data_sent(&fin_actions), b"bye");
    assert!(tcp_frames(&fin_actions).iter().any(|t| t.ack == Some(peer.next_seq)));
    assert!(!has_tcp_close(&fin_actions, key));

    net.tcp_event(TcpEvent::WriteReady { key });
    assert!(!has_tcp_close(&net.drain(), key));

    let reap_at = net.core.next_deadline(net.now);
    assert!(
        reap_at > net.now && reap_at <= net.now + MAX_TIME_WAIT_REAP_DELAY,
        "expected prompt TimeWait reap, got {reap_at:?}"
    );
    assert!(has_tcp_close(&net.poll_at(reap_at), key));
}

#[test]
fn tcp_time_wait_overdue_deadline_wakes_only_when_drained() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x59), v4_pair(40712, 19876));
    let key = peer.key();

    net.tcp_event(TcpEvent::Eof { key });
    let _ = net.drain();
    peer.server_next_seq = peer.server_next_seq.wrapping_add(1);
    net.send_frame(peer.fin_frame(b"bye"));
    let fin_actions = net.drain();
    assert!(tcp_frames(&fin_actions).iter().any(|t| t.ack == Some(peer.next_seq)));

    let overdue = Duration::from_millis(11);
    assert!(net.core.next_deadline(overdue) > overdue, "undrained TimeWait must not busy-spin");
    assert!(!has_tcp_close(&net.poll_at(overdue), key));

    net.tcp_event(TcpEvent::WriteReady { key });
    assert!(has_tcp_close(&net.drain(), key));
}

#[test]
fn tcp_time_wait_overdue_deadline_wakes_immediately_when_drained() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x59), v4_pair(40713, 19876));
    net.tcp_event(TcpEvent::Eof { key: peer.key() });
    let _ = net.drain();
    peer.server_next_seq = peer.server_next_seq.wrapping_add(1);
    net.send_frame(peer.fin_frame(&[]));
    let _ = net.drain();

    let missed = Duration::from_millis(11);
    assert_eq!(net.core.next_deadline(missed), missed, "overdue drained TimeWait must wake now");
}

#[test]
fn tcp_rejects_syn_with_rst_at_pending_connect_cap() {
    let mut net = TestNet::new();
    let cap = u16::try_from(MAX_PENDING_CONNECTS).expect("pending connect cap fits u16");
    for offset in 0..cap {
        let mut peer =
            GuestPeer::new(guest_mac(0x61), net.gateway_mac(), v4_pair(10_000 + offset, 443));
        net.send_frame(peer.syn_frame());
    }
    let actions = net.drain();
    assert_eq!(
        actions.iter().filter(|a| matches!(a, HostAction::Tcp(TcpAction::Connect { .. }))).count(),
        usize::from(cap)
    );
    assert!(!has_tcp_rst(&actions));
    assert_syn_rejected_with_rst(&mut net, 0x61, 10_000 + cap);
}

#[test]
fn tcp_rejects_syn_with_rst_at_session_cap() {
    let mut net = TestNet::new();
    let cap = u16::try_from(MAX_TCP_SESSIONS).expect("session cap fits u16");
    for offset in 0..cap {
        let _ = net.connect(guest_mac(0x64), v4_pair(20_000 + offset, 443));
    }
    assert_syn_rejected_with_rst(&mut net, 0x64, 20_000 + cap);
}

#[test]
fn tcp_simultaneous_close_reaps_after_ack_delay() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x62), v4_pair(40714, 19876));
    let key = peer.key();

    net.tcp_event(TcpEvent::Eof { key });
    let _ = net.drain();

    // Guest FIN without ACKing server FIN enters Closing.
    net.send_frame(peer.fin_frame(&[]));
    assert!(!has_tcp_close(&net.drain(), key));

    net.send_frame(peer.ack_server(1));
    assert!(!has_tcp_close(&net.drain(), key));

    let reap_at = net.core.next_deadline(net.now);
    assert!(reap_at > net.now && reap_at <= net.now + MAX_TIME_WAIT_REAP_DELAY);
    assert!(has_tcp_close(&net.poll_at(reap_at), key));
}

#[test]
fn tcp_emits_final_ack_when_bare_fin_follows_small_data() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x63), v4_pair(40715, 19876));
    let key = peer.key();

    net.tcp_event(TcpEvent::Eof { key });
    let _ = net.drain();

    peer.server_next_seq = peer.server_next_seq.wrapping_add(1);
    net.send_frame(peer.send_frame(b"hi"));
    let _ = net.drain();
    net.tcp_event(TcpEvent::WriteReady { key });
    let _ = net.drain();

    net.now = Duration::from_millis(1);
    net.send_frame(peer.fin_frame(&[]));
    let fin_actions = net.drain();
    assert!(!has_tcp_close(&fin_actions, key));
    assert!(tcp_frames(&fin_actions).iter().any(|t| t.ack == Some(peer.next_seq)));

    let reap_at = net.core.next_deadline(net.now);
    assert!(reap_at > net.now && reap_at <= net.now + MAX_TIME_WAIT_REAP_DELAY);
    assert!(has_tcp_close(&net.poll_at(reap_at), key));
}

#[test]
fn tcp_ignores_bad_checksum_syn_without_connecting() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0x70), net.gateway_mac(), v4_pair(41000, 443));
    let mut raw = peer.syn_frame().to_vec();
    corrupt_frame_tcp_checksum(&mut raw);

    net.send_frame(Bytes::from(raw));
    assert!(net.drain().is_empty());
}

#[test]
fn tcp_ignores_syn_fin_without_connecting() {
    let mut net = TestNet::new();
    let frame = build_tcp_frame(
        guest_mac(0x71),
        net.gateway_mac(),
        v4_pair(41001, 443),
        &SegmentSpec {
            seq: 1000,
            ack: None,
            flags: TCP_FLAG_SYN | TCP_FLAG_FIN,
            window: u16::MAX,
            options: &[],
            payload: &[],
        },
    );
    net.send_frame(frame);
    assert!(net.drain().is_empty());
}

#[test]
fn tcp_closes_flow_on_handshake_rst_and_does_not_splice_next_connection() {
    let mut net = TestNet::new();
    let mut peer_a = GuestPeer::new(guest_mac(0x72), net.gateway_mac(), v4_pair(41002, 443));
    let key_a = start_connect(&mut net, &mut peer_a);
    let _ = accept_connect(&mut net, &mut peer_a);

    net.send_frame(peer_a.rst_frame());
    assert!(has_tcp_close(&net.drain(), key_a));

    let pair_b = SocketPair::v4(
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 17), 41003),
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 443),
    );
    let mut peer_b = net.connect(guest_mac(0x73), pair_b);
    net.send_frame(peer_b.send_frame(b"from-b"));
    let actions = net.drain();
    assert!(actions.contains(&HostAction::Tcp(TcpAction::Send {
        key: peer_b.key(),
        data: Bytes::from_static(b"from-b"),
    })));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, HostAction::Tcp(TcpAction::Send { key, .. }) if *key == key_a))
    );
}

#[test]
fn tcp_handshake_rst_and_failed_syn_in_same_batch_sends_rst() {
    let mut net = TestNet::new();
    let mut peer_a = GuestPeer::new(guest_mac(0x74), net.gateway_mac(), v4_pair(41004, 443));
    let pair_b = SocketPair::v4(
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 18), 41005),
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 443),
    );
    let mut peer_b = GuestPeer::new(guest_mac(0x75), net.gateway_mac(), pair_b).with_isn(2000);

    net.send_frame(peer_a.syn_frame());
    net.send_frame(peer_b.syn_frame());
    for action in net.drain() {
        if let HostAction::Tcp(TcpAction::Connect { key, .. }) = action {
            if key.pair == peer_a.pair {
                peer_a.key = Some(key);
            } else if key.pair == peer_b.pair {
                peer_b.key = Some(key);
            }
        }
    }
    let _ = accept_connect(&mut net, &mut peer_a);

    net.send_frame(peer_a.rst_frame());
    net.tcp_event(TcpEvent::ConnectFinished {
        key: peer_b.key(),
        result: TcpConnectResult::Failed,
    });
    let actions = net.drain();
    assert!(has_tcp_close(&actions, peer_a.key()));
    assert!(tcp_frames(&actions).iter().any(|t| t.dst_port == 41005 && t.rst));
}

#[test]
fn tcp_times_out_unfinished_handshake() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0x76), net.gateway_mac(), v4_pair(41006, 443));
    let key = start_connect(&mut net, &mut peer);
    let _ = accept_connect(&mut net, &mut peer);

    assert!(!tcp_frames(&net.poll_at(Duration::from_mins(1))).iter().any(|t| !t.syn));
    let close_actions = net.poll_at(Duration::from_secs(75));
    assert!(has_tcp_close(&close_actions, key));
    assert!(!has_tcp_rst(&close_actions));
}

#[test]
fn tcp_syn_received_retransmits_syn_ack_only_for_matching_isn() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0x76), net.gateway_mac(), v4_pair(41006, 443));
    let _ = start_connect(&mut net, &mut peer);
    let _ = accept_connect(&mut net, &mut peer);

    net.send_frame(peer.syn_frame());
    assert!(tcp_frames(&net.drain()).iter().any(|t| t.syn && t.ack.is_some()));
    net.send_frame(peer.frame(peer.isn.wrapping_add(50), None, TCP_FLAG_SYN, &[]));
    assert!(!tcp_frames(&net.drain()).iter().any(|t| t.syn));
}

#[test]
fn tcp_times_out_unacked_downlink_data() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x77), v4_pair(41007, 443));

    net.tcp_event(TcpEvent::Data { key: peer.key(), data: Bytes::from_static(b"hello") });
    let _ = net.drain();

    assert_eq!(
        run_until_tcp_close(&mut net, peer.key(), Duration::from_mins(4) + Duration::from_secs(1)),
        Some(Duration::from_mins(4))
    );
}

#[test]
fn tcp_times_out_unacked_host_eof() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x78), v4_pair(41008, 443));

    net.tcp_event(TcpEvent::Eof { key: peer.key() });
    let _ = net.drain();

    assert_eq!(
        run_until_tcp_close(&mut net, peer.key(), Duration::from_mins(4) + Duration::from_secs(1)),
        Some(Duration::from_mins(4))
    );
}

#[test]
fn tcp_idle_session_survives_when_guest_answers_keepalive() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x79), v4_pair(41009, 443));

    for step in 1..=5 {
        let t = Duration::from_mins(1) * step;
        let actions = net.poll_at(t);
        assert!(!has_tcp_close(&actions, peer.key()));
        assert!(!tcp_frames(&actions).is_empty(), "expected keep-alive probe at {t:?}");
        net.send_frame(peer.ack_frame());
        assert!(!has_tcp_close(&net.drain(), peer.key()));
    }
}

#[test]
fn tcp_reset_event_while_connecting_preserves_pending_flow() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0x7a), net.gateway_mac(), v4_pair(41010, 443));
    let key = start_connect(&mut net, &mut peer);

    net.tcp_event(TcpEvent::Reset { key });
    assert!(net.drain().is_empty());

    let actions = accept_connect(&mut net, &mut peer);
    assert!(!has_tcp_close(&actions, key));
    assert!(tcp_frames(&actions).iter().any(|t| t.syn));
}

#[test]
fn ipv6_tcp_handshake_and_data() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x80), v6_pair(42000, 443));
    net.send_frame(peer.send_frame(b"v6"));
    assert_eq!(tcp_data_sent(&net.drain()), b"v6");
}

#[test]
fn tcp_ignores_stale_generation_events_on_reused_four_tuple() {
    let mut net = TestNet::new();
    let pair = v4_pair(41020, 443);
    let mut peer_1 = GuestPeer::new(guest_mac(0x82), net.gateway_mac(), pair);
    let key_1 = start_connect(&mut net, &mut peer_1);

    net.send_frame(peer_1.rst_frame());
    assert!(has_tcp_close(&net.drain(), key_1));

    let mut peer_2 = GuestPeer::new(guest_mac(0x82), net.gateway_mac(), pair).with_isn(2000);
    let key_2 = start_connect(&mut net, &mut peer_2);
    assert_ne!(key_1, key_2);

    net.tcp_event(TcpEvent::ConnectFinished { key: key_1, result: TcpConnectResult::Connected });
    assert_eq!(net.drain(), vec![HostAction::Tcp(TcpAction::Close { key: key_1 })]);

    let _ = accept_connect(&mut net, &mut peer_2);
    net.send_frame(peer_2.ack_frame());
    let _ = net.drain();

    net.tcp_event(TcpEvent::Data { key: key_1, data: Bytes::from_static(b"stale") });
    net.tcp_event(TcpEvent::Eof { key: key_1 });
    net.tcp_event(TcpEvent::Reset { key: key_1 });
    assert!(net.poll_at(net.now).is_empty());

    net.send_frame(peer_2.send_frame(b"live"));
    let actions = net.drain();
    assert!(actions.contains(&HostAction::Tcp(TcpAction::Send {
        key: key_2,
        data: Bytes::from_static(b"live")
    })));
    assert!(!tcp_frames(&actions).iter().any(|t| t.payload == b"stale" || t.fin));
}

#[test]
fn tcp_unreachable_connect_emits_icmp_instead_of_rst() {
    for (result, expected_code) in [
        (TcpConnectResult::HostUnreachable, Icmpv4UnreachableCode::HostUnreachable as u8),
        (TcpConnectResult::NetworkUnreachable, 0),
    ] {
        let mut net = TestNet::new();
        let mut peer = GuestPeer::new(guest_mac(0x83), net.gateway_mac(), v4_pair(41021, 443));
        let key = start_connect(&mut net, &mut peer);

        net.tcp_event(TcpEvent::ConnectFinished { key, result });
        let actions = net.drain();
        assert!(tcp_frames(&actions).is_empty());
        let code = actions.iter().find_map(|a| {
            let HostAction::SendGuestFrame(f) = a else {
                return None;
            };
            let (_, eth_p) = EthernetFrame::parse(f)?;
            let Ipv4Packet { payload: ip_p, .. } = Ipv4Packet::parse(eth_p)?;
            let (icmp, _) = IcmpHeader::parse(ip_p)?;
            (verify_icmp_checksum(ip_p) && icmp.msg_type() == Some(IcmpType::DestUnreachable))
                .then_some(icmp.icmp_code)
        });
        assert_eq!(code, Some(expected_code));
    }
}

#[test]
fn tcp_unreachable_ipv6_connect_emits_icmpv6_instead_of_rst() {
    for (result, expected_code) in [
        (TcpConnectResult::HostUnreachable, Icmpv6UnreachableCode::AddressUnreachable as u8),
        (TcpConnectResult::NetworkUnreachable, Icmpv6UnreachableCode::NoRoute as u8),
    ] {
        let mut net = TestNet::new();
        let pair = SocketPair::v6(
            SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x11), 42001, 0, 0),
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2), 443, 0, 0),
        );
        let mut peer = GuestPeer::new(guest_mac(0x84), net.gateway_mac(), pair);
        let key = start_connect(&mut net, &mut peer);

        net.tcp_event(TcpEvent::ConnectFinished { key, result });
        let code = net.drain().into_iter().find_map(|a| {
            let HostAction::SendGuestFrame(f) = a else {
                return None;
            };
            let (_, eth_p) = EthernetFrame::parse(&f)?;
            let (ip, ip_p) = Ipv6Header::parse(eth_p)?;
            if ip.next_header != IP_P_ICMPV6 {
                return None;
            }
            let (icmp, _) = Icmpv6Header::parse(ip_p)?;
            (verify_icmpv6_checksum(
                ip_p,
                Ipv6Addr::from(ip.source_addr),
                Ipv6Addr::from(ip.dest_addr),
            ) && icmp.msg_type() == Some(Icmpv6Type::DestinationUnreachable))
            .then_some(icmp.icmpv6_code)
        });
        assert_eq!(code, Some(expected_code));
    }
}

#[test]
fn tcp_fin_wait_2_survives_when_guest_answers_keepalive() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x82), v4_pair(41020, 443));

    net.tcp_event(TcpEvent::Eof { key: peer.key() });
    assert!(has_tcp_fin(&net.drain()));
    net.send_frame(peer.ack_server(1));
    let _ = net.drain();

    for step in 1..=5 {
        let t = Duration::from_mins(1) * step;
        let actions = net.poll_at(t);
        assert!(!has_tcp_close(&actions, peer.key()));
        assert!(!tcp_frames(&actions).is_empty(), "expected FIN-WAIT-2 keep-alive probe at {t:?}");
        net.send_frame(peer.ack_frame());
        assert!(!has_tcp_close(&net.drain(), peer.key()));
    }
}

#[test]
fn tcp_rto_retransmits_via_slow_start_and_suppresses_fast_retransmit() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x83), v4_pair(41021, 443));
    let srv_seq = peer.server_next_seq;

    net.tcp_event(TcpEvent::Data {
        key: peer.key(),
        data: Bytes::from(vec![0xab; IPV4_MAX_MSS * 6]),
    });
    assert_eq!(data_seqs(&net.drain()).len(), 6);

    assert_eq!(data_seqs(&net.poll_at(Duration::from_secs(1))), vec![srv_seq]);

    let ack1 = srv_seq.wrapping_add(IPV4_MAX_MSS as u32);
    net.send_frame(peer.ack_server(IPV4_MAX_MSS as u32));
    assert_eq!(data_seqs(&net.drain()), vec![ack1, ack1.wrapping_add(IPV4_MAX_MSS as u32)]);

    for _ in 0..3 {
        net.send_frame(peer.frame(peer.next_seq, Some(ack1), TCP_FLAG_ACK, &[]));
    }
    assert!(
        data_seqs(&net.drain()).is_empty(),
        "RFC 6582 suppresses fast retransmit until pre-RTO flight is acked"
    );
}

#[test]
fn tcp_closed_with_stalled_host_write_reaps_after_timeout() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x86), v4_pair(41023, 443));

    net.send_frame(peer.send_frame(b"pending"));
    net.send_frame(peer.fin_frame(&[]));
    net.tcp_event(TcpEvent::Eof { key: peer.key() });
    let _ = net.drain();
    net.send_frame(peer.ack_server(1));
    let _ = net.drain();

    assert_eq!(
        run_until_tcp_close(&mut net, peer.key(), Duration::from_mins(4) + Duration::from_secs(1)),
        Some(Duration::from_mins(4))
    );
}

#[test]
fn tcp_pending_connect_without_host_reply_reaps_with_rst() {
    let mut net = TestNet::new();
    let mut peer =
        GuestPeer::new(guest_mac(0x87), net.gateway_mac(), v4_pair(41024, 443)).with_isn(2000);
    let key = start_connect(&mut net, &mut peer);

    assert!(net.poll_at(Duration::from_secs(74)).is_empty());

    let actions = net.poll_at(Duration::from_secs(75));
    assert!(has_tcp_close(&actions, key));
    assert!(has_tcp_rst(&actions));
}

#[test]
fn tcp_downlink_stalled_bound_matches_constant() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0x9d), net.gateway_mac(), v4_pair(43010, 443));
    let key = start_connect(&mut net, &mut peer);
    let accept_actions = accept_connect(&mut net, &mut peer);
    assert!(
        accept_actions
            .iter()
            .all(|a| !matches!(a, HostAction::Tcp(TcpAction::GrantReadCredits { .. }))),
        "SynReceived must not grant read credits before handshake ACK"
    );
    net.send_frame(peer.ack_frame());
    let mut credits: usize = net
        .drain()
        .iter()
        .filter_map(|a| match a {
            HostAction::Tcp(TcpAction::GrantReadCredits { chunks, .. }) => Some(*chunks),
            _ => None,
        })
        .sum();
    assert_eq!(credits, crate::TCP_MAX_IN_FLIGHT_BYTES / crate::TCP_CHUNK_SIZE);

    // Feed a 1 KiB chunk first so later 32 KiB chunks exercise partial split staging.
    credits -= 1;
    let mut accepted = 1024usize;
    net.tcp_event(TcpEvent::Data { key, data: Bytes::from(vec![0x11; 1024]) });
    loop {
        for a in net.drain() {
            if let HostAction::Tcp(TcpAction::GrantReadCredits { chunks, .. }) = a {
                credits += chunks;
            }
        }
        if credits == 0 {
            break;
        }
        credits -= 1;
        accepted += crate::TCP_CHUNK_SIZE;
        net.tcp_event(TcpEvent::Data { key, data: Bytes::from(vec![0x5a; crate::TCP_CHUNK_SIZE]) });
    }
    assert_eq!(accepted, crate::TCP_MAX_STALLED_BYTES + 1024 - crate::TCP_CHUNK_SIZE);
}

#[test]
fn tcp_rejects_oversized_host_data_chunk() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x9f), v4_pair(43011, 443));
    let key = peer.key();

    net.tcp_event(TcpEvent::Data { key, data: Bytes::from(vec![0xaa; crate::TCP_CHUNK_SIZE + 1]) });
    assert_eq!(net.core.stats().drop_count(DropReason::InvalidHostEvent), 1);

    // Oversized chunk must not have consumed any initial read credit.
    let initial_credits = crate::TCP_MAX_IN_FLIGHT_BYTES / crate::TCP_CHUNK_SIZE;
    for _ in 0..initial_credits {
        net.tcp_event(TcpEvent::Data { key, data: Bytes::from_static(b"ok") });
    }
    assert_eq!(net.core.stats().drop_count(DropReason::InvalidHostEvent), 1);
}

#[test]
fn tcp_rejects_over_credit_host_data() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x9f), v4_pair(43012, 443));
    let key = peer.key();

    let initial_credits = crate::TCP_MAX_IN_FLIGHT_BYTES / crate::TCP_CHUNK_SIZE;
    for _ in 0..initial_credits {
        net.tcp_event(TcpEvent::Data { key, data: Bytes::from_static(b"ok") });
    }
    assert_eq!(net.core.stats().drop_count(DropReason::InvalidHostEvent), 0);
    net.tcp_event(TcpEvent::Data { key, data: Bytes::from_static(b"excess") });
    assert_eq!(net.core.stats().drop_count(DropReason::InvalidHostEvent), 1);
}

#[test]
fn tcp_rejects_post_eof_host_data() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x9f), v4_pair(43013, 443));
    let key = peer.key();

    net.tcp_event(TcpEvent::Data { key, data: Bytes::from_static(b"before-eof") });
    let replenished = net.drain().iter().any(|a| {
        matches!(a, HostAction::Tcp(TcpAction::GrantReadCredits { key: k, chunks }) if *k == key && *chunks > 0)
    });
    assert!(replenished, "drain must replenish read credits before testing post-EOF drop");

    net.tcp_event(TcpEvent::Eof { key });
    net.tcp_event(TcpEvent::Data { key, data: Bytes::from_static(b"after-eof") });
    assert_eq!(net.core.stats().drop_count(DropReason::InvalidHostEvent), 1);
}

#[test]
fn tcp_ignores_rst_for_unknown_flow() {
    let mut net = TestNet::new();
    let unknown = GuestPeer::new(guest_mac(0x9e), net.gateway_mac(), v4_pair(43020, 443));
    net.send_frame(unknown.rst_frame());
    assert!(net.drain().is_empty());
}

#[test]
fn tcp_replies_rst_with_ack_seq_for_unknown_non_syn() {
    let mut net = TestNet::new();
    let unknown = GuestPeer::new(guest_mac(0x9e), net.gateway_mac(), v4_pair(43020, 443));
    net.send_frame(unknown.frame(100, Some(777), 0, &[]));
    assert!(tcp_frames(&net.drain()).iter().any(|t| t.rst && t.seq == 777 && t.ack.is_none()));
}

#[test]
fn tcp_expires_multiple_pending_connects_in_single_poll() {
    let mut net = TestNet::new();
    let mac = guest_mac(0x9e);
    let mut p1 = GuestPeer::new(mac, net.gateway_mac(), v4_pair(43021, 443));
    let mut p2 = GuestPeer::new(mac, net.gateway_mac(), v4_pair(43022, 443));
    let k1 = start_connect(&mut net, &mut p1);
    let k2 = start_connect(&mut net, &mut p2);
    let expired = net.poll_at(Duration::from_secs(75));
    assert!(has_tcp_close(&expired, k1) && has_tcp_close(&expired, k2));
}

#[test]
fn tcp_dirty_flow_sets_next_deadline_to_now_without_duplicate_ack() {
    let mut net = TestNet::new();
    let mut peer = net.connect(guest_mac(0x9e), v4_pair(43023, 443));
    net.send_frame(peer.send_frame(b"hi"));
    assert_eq!(net.core.next_deadline(net.now), net.now);
    assert!(!tcp_frames(&net.drain()).is_empty());
    assert!(tcp_frames(&net.poll_at(net.now)).is_empty());
}

#[test]
fn tcp_out_of_window_garbage_segment_does_not_refresh_liveness() {
    let mut net = TestNet::new();
    let peer = net.connect(guest_mac(0x9e), v4_pair(43023, 443));
    let start = net.now;
    let garbage_seq = peer.next_seq.wrapping_sub(50);
    for step in 1..=3 {
        net.now = start + Duration::from_mins(1) * step;
        net.send_frame(peer.frame(garbage_seq, Some(peer.server_next_seq), 0, b"nope"));
        let _ = net.drain();
    }
    assert!(has_tcp_close(&net.poll_at(start + Duration::from_mins(4)), peer.key()));
}

#[test]
fn tcp_drops_syn_with_zero_source_port() {
    let mut net = TestNet::new();
    let zero_port = SocketPair::v4(
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 0),
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 443),
    );
    let mut zp = GuestPeer::new(guest_mac(0x9e), net.gateway_mac(), zero_port);
    net.send_frame(zp.syn_frame());
    assert!(net.drain().is_empty());
}

#[test]
fn tcp_connecting_ignores_stale_seq_rst_and_closes_on_expected_seq() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0xa1), net.gateway_mac(), v4_pair(43030, 443));
    let key = start_connect(&mut net, &mut peer);

    net.send_frame(peer.frame(peer.isn.wrapping_add(500), None, netsim_packets::TCP_FLAG_RST, &[]));
    assert!(net.drain().is_empty());
    assert_eq!(net.core.stats().drop_count(DropReason::UnexpectedTcpSegment), 1);

    net.send_frame(peer.rst_frame());
    assert!(has_tcp_close(&net.drain(), key));
}

#[test]
fn tcp_connecting_accepts_rst_at_syn_seq() {
    let mut net = TestNet::new();
    let mut peer = GuestPeer::new(guest_mac(0xa1), net.gateway_mac(), v4_pair(43031, 443));
    let key = start_connect(&mut net, &mut peer);

    net.send_frame(peer.frame(peer.isn, None, netsim_packets::TCP_FLAG_RST, &[]));
    assert!(has_tcp_close(&net.drain(), key));
}

fn enter_time_wait(
    net: &mut TestNet,
    mac_tail: u8,
    port: u16,
    payload: &[u8],
) -> (GuestPeer, Bytes) {
    let mut peer = net.connect(guest_mac(mac_tail), v4_pair(port, 443));
    net.tcp_event(TcpEvent::Eof { key: peer.key() });
    let _ = net.drain();
    peer.server_next_seq = peer.server_next_seq.wrapping_add(1);
    let fin = peer.fin_frame(payload);
    net.send_frame(fin.clone());
    let _ = net.drain();
    (peer, fin)
}

#[test]
fn tcp_evicts_time_wait_flow_at_session_cap() {
    let mut net = TestNet::new();
    let (tw_peer, _) = enter_time_wait(&mut net, 0xa2, 25_000, &[]);
    let tw_key = tw_peer.key();

    let remaining = u16::try_from(MAX_TCP_SESSIONS - 1).expect("cap fits u16");
    for offset in 0..remaining {
        let _ = net.connect(guest_mac(0xa2), v4_pair(25_001 + offset, 443));
    }

    let mut newcomer = GuestPeer::new(guest_mac(0xa2), net.gateway_mac(), v4_pair(30_000, 443));
    net.send_frame(newcomer.syn_frame());
    let actions = net.drain();
    assert!(!has_tcp_rst(&actions));
    assert!(has_tcp_close(&actions, tw_key));
    assert!(actions.iter().any(
        |a| matches!(a, HostAction::Tcp(TcpAction::Connect { key, .. }) if key.pair == newcomer.pair)
    ));
}

#[test]
fn tcp_evicts_flooders_oldest_pending_connect_for_other_guest() {
    let mut net = TestNet::new();
    let flooder = guest_mac(0xa3);
    let victim = guest_mac(0xa4);
    let cap = u16::try_from(MAX_PENDING_CONNECTS).expect("cap fits u16");
    let mut oldest_key = None;
    for offset in 0..cap {
        net.now = Duration::from_millis(u64::from(offset));
        let mut peer = GuestPeer::new(flooder, net.gateway_mac(), v4_pair(31_000 + offset, 443));
        let key = start_connect(&mut net, &mut peer);
        if offset == 0 {
            oldest_key = Some(key);
        }
    }
    let oldest_key = oldest_key.expect("oldest key");

    // Flooder itself still hits RST; another guest reclaims flooder's oldest slot.
    assert_syn_rejected_with_rst(&mut net, 0xa3, 31_000 + cap);

    let mut other = GuestPeer::new(
        victim,
        net.gateway_mac(),
        SocketPair::v4(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 17), 32_000),
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 443),
        ),
    );
    net.send_frame(other.syn_frame());
    let actions = net.drain();
    assert!(!has_tcp_rst(&actions));
    assert!(has_tcp_close(&actions, oldest_key));
    assert!(actions.iter().any(
        |a| matches!(a, HostAction::Tcp(TcpAction::Connect { key, .. }) if key.pair == other.pair)
    ));
}

#[test]
fn tcp_eviction_prefers_older_connecting_over_newer_syn_received() {
    assert_eq!(86 + 86 + 84, MAX_PENDING_CONNECTS);
    let mut net = TestNet::new();
    let remote = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 443);
    let heavy_older = (guest_mac(0xa5), Ipv4Addr::new(10, 0, 2, 17));
    let heavy_newer = (guest_mac(0xa6), Ipv4Addr::new(10, 0, 2, 18));
    let incoming = (guest_mac(0xa7), Ipv4Addr::new(10, 0, 2, 19));

    // Place the oldest Connecting flow on the lower MAC at a middle port (between 33_000 and
    // 33_999) so neither map-order nor MAC-order selection can mask generation ordering.
    let mut oldest_peer = GuestPeer::new(
        heavy_older.0,
        net.gateway_mac(),
        SocketPair::v4(SocketAddrV4::new(heavy_older.1, 33_500), remote),
    );
    let oldest_connecting = start_connect(&mut net, &mut oldest_peer);
    for offset in 0..83u16 {
        let mut peer = GuestPeer::new(
            heavy_older.0,
            net.gateway_mac(),
            SocketPair::v4(SocketAddrV4::new(heavy_older.1, 33_000 + offset), remote),
        );
        let _ = start_connect(&mut net, &mut peer);
    }
    let mut highest_peer = GuestPeer::new(
        heavy_older.0,
        net.gateway_mac(),
        SocketPair::v4(SocketAddrV4::new(heavy_older.1, 33_999), remote),
    );
    let _ = start_connect(&mut net, &mut highest_peer);

    for offset in 0..86u16 {
        let mut peer = GuestPeer::new(
            heavy_newer.0,
            net.gateway_mac(),
            SocketPair::v4(SocketAddrV4::new(heavy_newer.1, 33_100 + offset), remote),
        );
        let _ = start_connect(&mut net, &mut peer);
    }
    // Host connect succeeds immediately on heavy_older, leaving a newer SynReceived (+1 s RTO)
    // with an earlier deadline than oldest_connecting (+75 s timeout) and counting toward its 86.
    net.now = Duration::from_millis(200);
    let mut newest_peer = GuestPeer::new(
        heavy_older.0,
        net.gateway_mac(),
        SocketPair::v4(SocketAddrV4::new(heavy_older.1, 32_999), remote),
    );
    let newest_syn_received = start_connect(&mut net, &mut newest_peer);
    let _ = accept_connect(&mut net, &mut newest_peer);

    for offset in 0..84u16 {
        let mut peer = GuestPeer::new(
            incoming.0,
            net.gateway_mac(),
            SocketPair::v4(SocketAddrV4::new(incoming.1, 33_200 + offset), remote),
        );
        let _ = start_connect(&mut net, &mut peer);
    }

    let mut other = GuestPeer::new(
        incoming.0,
        net.gateway_mac(),
        SocketPair::v4(SocketAddrV4::new(incoming.1, 34_000), remote),
    );
    net.send_frame(other.syn_frame());
    let actions = net.drain();
    assert!(!has_tcp_rst(&actions));
    assert!(has_tcp_close(&actions, oldest_connecting));
    assert!(!has_tcp_close(&actions, newest_syn_received));
    assert!(actions.iter().any(
        |a| matches!(a, HostAction::Tcp(TcpAction::Connect { key, .. }) if key.pair == other.pair)
    ));
}

#[test]
fn tcp_eviction_does_not_oscillate_when_pending_cap_splits_unevenly() {
    assert_eq!(86 + 85 + 85, MAX_PENDING_CONNECTS);
    let mut net = TestNet::new();
    let guests = [
        (guest_mac(0xb1), Ipv4Addr::new(10, 0, 2, 21), 86u16),
        (guest_mac(0xb2), Ipv4Addr::new(10, 0, 2, 22), 85u16),
        (guest_mac(0xb3), Ipv4Addr::new(10, 0, 2, 23), 85u16),
    ];
    for (mac, ip, count) in guests {
        for offset in 0..count {
            let pair = SocketPair::v4(
                SocketAddrV4::new(ip, 35_000 + offset),
                SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 443),
            );
            let mut peer = GuestPeer::new(mac, net.gateway_mac(), pair);
            let _ = start_connect(&mut net, &mut peer);
        }
    }
    let extra_pair = SocketPair::v4(
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 22), 36_000),
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 443),
    );
    let mut extra = GuestPeer::new(guest_mac(0xb2), net.gateway_mac(), extra_pair);
    net.send_frame(extra.syn_frame());
    let actions = net.drain();
    assert!(has_tcp_rst(&actions), "85-count guest must not evict an 86-count peer");
    assert!(!actions.iter().any(|a| matches!(a, HostAction::Tcp(TcpAction::Close { .. }))));
    assert_eq!(net.core.stats().drop_count(DropReason::SessionLimitReached), 1);
}

#[test]
fn tcp_does_not_evict_undrained_time_wait_flow_at_session_cap() {
    let mut net = TestNet::new();
    // Omit WriteReady so the uplink payload sent with FIN remains undrained in TimeWait.
    let (tw_peer, _) = enter_time_wait(&mut net, 0xb4, 37_000, b"buffered-uplink");
    let tw_key = tw_peer.key();

    let remaining = u16::try_from(MAX_TCP_SESSIONS - 1).expect("cap fits u16");
    for offset in 0..remaining {
        let _ = net.connect(guest_mac(0xb4), v4_pair(37_001 + offset, 443));
    }

    let mut newcomer = GuestPeer::new(guest_mac(0xb4), net.gateway_mac(), v4_pair(41_000, 443));
    net.send_frame(newcomer.syn_frame());
    let actions = net.drain();
    assert!(has_tcp_rst(&actions));
    assert!(
        !has_tcp_close(&actions, tw_key),
        "undrained TimeWait flow must not be evicted before uplink data drains"
    );
    assert_eq!(net.core.stats().drop_count(DropReason::SessionLimitReached), 1);
}

#[test]
fn tcp_does_not_evict_time_wait_flow_with_pending_ack_at_session_cap() {
    let mut net = TestNet::new();
    let (tw_peer, dup_fin) = enter_time_wait(&mut net, 0xb5, 39_000, &[]);
    let tw_key = tw_peer.key();

    let remaining = u16::try_from(MAX_TCP_SESSIONS - 1).expect("cap fits u16");
    for offset in 0..remaining {
        let _ = net.connect(guest_mac(0xb5), v4_pair(39_001 + offset, 443));
    }

    // Queue duplicate FIN and competing SYN in the same batch before draining so ack_needed is set.
    net.send_frame(dup_fin);
    let mut newcomer = GuestPeer::new(guest_mac(0xb5), net.gateway_mac(), v4_pair(42_000, 443));
    net.send_frame(newcomer.syn_frame());
    let actions = net.drain();

    let frames = tcp_frames(&actions);
    assert!(
        frames.iter().any(|t| t.dst_port == 39_000 && t.ack == Some(tw_peer.next_seq) && !t.rst),
        "TimeWait flow must emit its ACK for the duplicate FIN"
    );
    assert!(frames.iter().any(|t| t.dst_port == 42_000 && t.rst));
    assert!(!has_tcp_close(&actions, tw_key));
    assert_eq!(net.core.stats().drop_count(DropReason::SessionLimitReached), 1);
}
