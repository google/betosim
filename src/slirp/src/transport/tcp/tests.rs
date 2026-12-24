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

//! Unit tests for TCP sequence math, congestion/RTT, queues, and [`TcpProxy`].

use std::{collections::BTreeMap, time::Duration};

use bytes::Bytes;
use netsim_packets::{
    IP_P_TCP, Ipv4Builder, Ipv4Header, Ipv6Builder, Ipv6Header, MacAddr, TCP_FLAG_ACK,
    TCP_FLAG_FIN, TCP_FLAG_RST, TCP_FLAG_SYN,
};

use super::{
    DEFAULT_MSS_V4, InboundTcpPacket, MAX_MSS_V4, MAX_PENDING_CONNECTS, TCP_BUFFER_SIZE,
    TCP_CHUNK_SIZE, TCP_HANDSHAKE_TIMEOUT, TCP_INITIAL_READ_CREDITS, TCP_MAX_STALLED_BYTES,
    TCP_MAX_WRITES_IN_FLIGHT, TcpProxy,
    congestion_control::{
        CongestionControl, MAX_SEGMENTS_IN_FLIGHT, RetransmitWindow, RttEstimator, SendTimer,
    },
    frame::{InboundKind, InboundSegment, ParsedSynOptions},
    queue::{ReassemblyQueue, SendQueue, TCP_MAX_OOO_SEGMENTS, UplinkQueue},
    recv::{RecvState, UplinkDrainPolicy},
    send::SendState,
    seq::{Mss, Seq, StreamPos, WindowScale},
    session::{DEFAULT_MSS_V6, MAX_MSS_V6, PendingSyn},
};
use crate::{
    actions::{
        HostAction, QuotedPacket, SocketPair, TcpAction, TcpConnectResult, TcpEvent, TcpFlowKey,
    },
    config::Config,
    core::CoreCtx,
    stats::SlirpStats,
    tests::{
        ParsedTcp, SegmentSpec, TEST_RANDOM_SEED, TcpOptions, build_tcp_segment,
        corrupt_tcp_checksum, has_tcp_rst, tcp_data_sent, tcp_frames, v4_pair,
    },
};

const TEST_MAC: MacAddr = MacAddr { bytes: [0x02, 0x00, 0x00, 0x00, 0x00, 0x16] };

struct ProxyHarness {
    config: Config,
    proxy: TcpProxy,
    actions: Vec<HostAction>,
    stats: SlirpStats,
    now: Duration,
}

impl ProxyHarness {
    fn new() -> Self {
        let config = Config::default();
        let proxy = TcpProxy::new(TEST_RANDOM_SEED);
        Self {
            config,
            proxy,
            actions: Vec::new(),
            stats: SlirpStats::default(),
            now: Duration::ZERO,
        }
    }

    fn feed(&mut self, pair: SocketPair, seg: &Bytes) {
        let (raw_l3, hdr_len) = match pair {
            SocketPair::V4 { guest, dest } => {
                let mut buf = vec![0u8; Ipv4Header::LEN + seg.len()];
                let mut ip =
                    Ipv4Builder::new(&mut buf, IP_P_TCP, *guest.ip(), *dest.ip()).expect("ipv4");
                ip.payload(seg).expect("payload");
                ip.build().expect("build");
                (Bytes::from(buf), Ipv4Header::LEN)
            }
            SocketPair::V6 { guest, dest } => {
                let mut buf = vec![0u8; Ipv6Header::LEN + seg.len()];
                let mut ip =
                    Ipv6Builder::new(&mut buf, IP_P_TCP, *guest.ip(), *dest.ip()).expect("ipv6");
                ip.payload(seg).expect("payload");
                ip.build().expect("build");
                (Bytes::from(buf), Ipv6Header::LEN)
            }
        };
        let mut ctx = CoreCtx {
            config: &self.config,
            now: self.now,
            actions: &mut self.actions,
            stats: &mut self.stats,
        };
        let _ = self.proxy.handle_guest_segment(
            &mut ctx,
            InboundTcpPacket {
                guest_mac: TEST_MAC,
                addrs: pair.ips(),
                raw_l3: &raw_l3,
                tcp_range: hdr_len..hdr_len + seg.len(),
            },
        );
    }

    fn event(&mut self, event: TcpEvent) {
        let mut ctx = CoreCtx {
            config: &self.config,
            now: self.now,
            actions: &mut self.actions,
            stats: &mut self.stats,
        };
        let _ = self.proxy.handle_event(&mut ctx, event);
    }

    fn poll(&mut self) {
        let mut ctx = CoreCtx {
            config: &self.config,
            now: self.now,
            actions: &mut self.actions,
            stats: &mut self.stats,
        };
        self.proxy.poll(&mut ctx);
    }

    fn drain(&mut self) -> Vec<HostAction> {
        std::mem::take(&mut self.actions)
    }

    fn next_delay(&self) -> Option<Duration> {
        self.proxy.next_deadline().map(|at| at.saturating_sub(self.now))
    }

    fn open_syn_received(
        &mut self,
        pair: SocketPair,
        guest_isn: u32,
        window: u16,
        syn_opts: &TcpOptions,
    ) -> (TcpFlowKey, ParsedTcp) {
        let syn = build_tcp_segment(
            pair,
            &SegmentSpec {
                seq: guest_isn,
                ack: None,
                flags: TCP_FLAG_SYN,
                window,
                options: syn_opts.as_bytes(),
                payload: &[],
            },
        );
        self.feed(pair, &syn);
        let key = self
            .drain()
            .into_iter()
            .find_map(|a| match a {
                HostAction::Tcp(TcpAction::Connect { key, .. }) => Some(key),
                _ => None,
            })
            .expect("expected TcpConnect");
        self.event(TcpEvent::ConnectFinished { key, result: TcpConnectResult::Connected });
        let actions = self.drain();
        let syn_ack = tcp_frames(&actions)
            .into_iter()
            .find(|t| t.syn && t.ack.is_some())
            .expect("expected SYN-ACK");
        (key, syn_ack)
    }

    fn open_flow(
        &mut self,
        pair: SocketPair,
        guest_isn: u32,
        window: u16,
        syn_opts: &TcpOptions,
    ) -> (TcpFlowKey, ParsedTcp) {
        let (key, syn_ack) = self.open_syn_received(pair, guest_isn, window, syn_opts);
        let ack =
            seg_ack(pair, guest_isn.wrapping_add(1), syn_ack.seq.wrapping_add(1), window, &[]);
        self.feed(pair, &ack);
        self.poll();
        let _ = self.drain();
        (key, syn_ack)
    }

    fn feed_tfo_syn(&mut self, port: u16) -> TcpFlowKey {
        let pair = test_pair(port);
        let tfo_syn = build_tcp_segment(
            pair,
            &SegmentSpec {
                seq: 1000,
                ack: None,
                flags: TCP_FLAG_SYN,
                window: 4096,
                options: &[],
                payload: b"fast",
            },
        );
        self.feed(pair, &tfo_syn);
        self.drain()
            .into_iter()
            .find_map(|a| match a {
                HostAction::Tcp(TcpAction::Connect { key, .. }) => Some(key),
                _ => None,
            })
            .expect("connect")
    }
}

fn seg_syn(pair: SocketPair, seq: u32, window: u16) -> Bytes {
    build_tcp_segment(
        pair,
        &SegmentSpec { seq, ack: None, flags: TCP_FLAG_SYN, window, options: &[], payload: &[] },
    )
}

fn seg_ack(pair: SocketPair, seq: u32, ack: u32, window: u16, payload: &[u8]) -> Bytes {
    build_tcp_segment(
        pair,
        &SegmentSpec { seq, ack: Some(ack), flags: 0, window, options: &[], payload },
    )
}

fn seg_fin(pair: SocketPair, seq: u32, ack: u32, window: u16, payload: &[u8]) -> Bytes {
    build_tcp_segment(
        pair,
        &SegmentSpec { seq, ack: Some(ack), flags: TCP_FLAG_FIN, window, options: &[], payload },
    )
}

fn seg_rst(pair: SocketPair, seq: u32, payload: &[u8]) -> Bytes {
    build_tcp_segment(
        pair,
        &SegmentSpec { seq, ack: None, flags: TCP_FLAG_RST, window: 0, options: &[], payload },
    )
}

fn test_pair(guest_port: u16) -> SocketPair {
    v4_pair(guest_port, 443)
}

#[test]
fn sequence_comparison_handles_wraparound() {
    assert!(Seq(u32::MAX).is_before(Seq(0)));
    assert!(Seq(u32::MAX - 10).is_before(Seq(5)));
    assert!(!Seq(5).is_before(Seq(u32::MAX - 10)));
    assert!(Seq(42).is_at_or_before(Seq(42)));
    assert!(!Seq(43).is_at_or_before(Seq(42)));
    assert!(Seq(0).is_at_or_after(Seq(u32::MAX)));
    assert!(!Seq(u32::MAX).is_at_or_after(Seq(0)));
}

#[test]
fn window_scale_step_and_unscaled_initial_window() {
    assert_eq!(WindowScale::step_opt(Some(WindowScale::RECV)), 4);
    assert_eq!(WindowScale::unscaled_initial_window(Some(WindowScale::RECV)), 65_532);
    assert_eq!(WindowScale::unscaled_initial_window(None), 65_535);
}

#[test]
fn accepts_segment_enforces_window_boundaries() {
    assert!(!Seq(10).accepts_segment(0, Seq(11), 0));
    assert!(Seq(10).accepts_segment(0, Seq(10), 0));
    assert!(!Seq(10).accepts_segment(5, Seq(15), 0));
    assert!(Seq(10).accepts_segment(5, Seq(14), 1));
    assert!(!Seq(10).accepts_segment(5, Seq(15), 1));
}

#[test]
fn mss_negotiation_handles_absent_zero_small_and_jumbo() {
    assert_eq!(Mss::negotiate(None, DEFAULT_MSS_V4, MAX_MSS_V4).as_usize(), 536);
    assert_eq!(Mss::negotiate(Some(0), DEFAULT_MSS_V4, MAX_MSS_V4).as_usize(), 536);
    assert_eq!(Mss::negotiate(None, DEFAULT_MSS_V6, MAX_MSS_V6).as_usize(), 1220);
    assert_eq!(Mss::negotiate(Some(48), DEFAULT_MSS_V4, MAX_MSS_V4).as_usize(), 48);
    assert_eq!(Mss::negotiate(Some(1), DEFAULT_MSS_V4, MAX_MSS_V4).as_usize(), 1);
    assert_eq!(Mss::negotiate(Some(9000), DEFAULT_MSS_V4, MAX_MSS_V4).as_usize(), 1460);
    assert_eq!(Mss::negotiate(Some(9000), DEFAULT_MSS_V6, MAX_MSS_V6).as_usize(), 1440);
}

#[test]
fn stalled_byte_caps_match_256_kib_budget() {
    assert_eq!(TCP_MAX_WRITES_IN_FLIGHT, 4);
    assert_eq!(TCP_INITIAL_READ_CREDITS, 4);
    assert_eq!(TCP_MAX_STALLED_BYTES, 256 * 1024);
}

fn sampled_rtt() -> RttEstimator {
    let mut rtt = RttEstimator::new(Seq(100), Duration::ZERO);
    rtt.record(Seq(100), Duration::from_secs(2));
    rtt.arm_sample(Seq(200), Duration::from_secs(2));
    rtt.record(Seq(200), Duration::from_secs(8));
    rtt
}

#[test]
fn rtt_estimator_ignores_ack_before_sampled_end() {
    let mut rtt = RttEstimator::new(Seq(100), Duration::ZERO);
    rtt.record(Seq(99), Duration::from_secs(10));
    assert_eq!(rtt.base_rto(), Duration::from_secs(1));
}

#[test]
fn rtt_estimator_computes_first_sample_rto() {
    let mut rtt = RttEstimator::new(Seq(100), Duration::ZERO);
    rtt.record(Seq(100), Duration::from_secs(2));
    assert_eq!(rtt.base_rto(), Duration::from_secs(6));
}

#[test]
fn rtt_estimator_updates_rto_from_srtt_plus_four_rttvar() {
    let rtt = sampled_rtt();
    assert_eq!(rtt.base_rto(), Duration::from_millis(9_500));
}

#[test]
fn rtt_estimator_backs_off_up_to_60s_cap() {
    let mut rtt = sampled_rtt();
    assert_eq!(rtt.on_timeout(), Duration::from_secs(19));
    assert_eq!(rtt.on_timeout(), Duration::from_secs(38));
    assert_eq!(rtt.on_timeout(), Duration::from_secs(60));
}

#[test]
fn rtt_estimator_reset_backoff_restores_base_rto() {
    let mut rtt = sampled_rtt();
    let _ = rtt.on_timeout();
    rtt.reset_backoff();
    assert_eq!(rtt.current_rto(), Duration::from_millis(9_500));
}

fn test_cc_100() -> CongestionControl {
    CongestionControl::new(Mss::negotiate(Some(100), DEFAULT_MSS_V4, MAX_MSS_V4))
}

fn cc_in_fast_recovery() -> CongestionControl {
    let mut cc = test_cc_100();
    for _ in 0..3 {
        let _ = cc.on_dup_ack(Seq(1000), 600);
    }
    let _ = cc.take_fast_retransmit();
    cc
}

fn cc_after_timeout_exit() -> CongestionControl {
    let mut cc = cc_in_fast_recovery();
    let _ = cc.on_ack(Seq(500), 100, 500);
    let _ = cc.on_ack(Seq(1000), 500, 0);
    cc.on_timeout(600, Seq(1000), Some(Seq(1600)));
    let _ = cc.on_ack(Seq(1100), 100, 500);
    let _ = cc.on_ack(Seq(1600), 500, 0);
    cc
}

#[test]
fn congestion_control_triggers_fast_retransmit_on_third_dup_ack() {
    let mut cc = test_cc_100();
    assert_eq!(cc.effective_window(u32::MAX), 1000);
    assert!(!cc.on_dup_ack(Seq(1000), 600));
    assert!(!cc.on_dup_ack(Seq(1000), 600));
    assert!(cc.on_dup_ack(Seq(1000), 600));
    assert!(cc.take_fast_retransmit());
    assert!(!cc.take_fast_retransmit());
}

#[test]
fn congestion_control_partial_ack_requests_fast_retransmit() {
    let mut cc = cc_in_fast_recovery();
    assert!(cc.on_ack(Seq(500), 100, 500));
    assert!(cc.take_fast_retransmit());
}

#[test]
fn congestion_control_full_ack_deflates_cwnd_on_exit() {
    let mut cc = cc_in_fast_recovery();
    let _ = cc.on_ack(Seq(500), 100, 500);
    assert!(!cc.on_ack(Seq(1000), 500, 0));
    assert_eq!(cc.effective_window(u32::MAX), 200);
}

#[test]
fn congestion_control_timeout_slow_starts_until_recover() {
    let mut cc = test_cc_100();
    cc.on_timeout(600, Seq(1000), Some(Seq(1600)));
    assert_eq!(cc.effective_window(u32::MAX), 100);
    assert_eq!(
        cc.next_timeout_retransmit(),
        Some(RetransmitWindow { next: Seq(1000), recover: Seq(1600) })
    );
    assert!(cc.on_ack(Seq(1100), 100, 500));
    assert_eq!(cc.effective_window(u32::MAX), 200);
    assert!(!cc.on_dup_ack(Seq(1600), 500));
    assert!(!cc.on_ack(Seq(1600), 500, 0));
    assert_eq!(cc.next_timeout_retransmit(), None);
}

#[test]
fn send_state_fresh_flight_timeout_updates_ssthresh_while_karn_backoff_active() {
    let key = TcpFlowKey { pair: test_pair(50111), generation: 1 };
    let dummy_l3 = QuotedPacket::from_l3(&[0x45; Ipv4Header::LEN + 8]).expect("quoted");
    let pending = PendingSyn {
        key,
        guest_mac: TEST_MAC,
        syn_seq: Seq(1),
        syn_rst_ack: Seq(2),
        syn_options: ParsedSynOptions::default(),
        peer_wnd: u16::MAX,
        offending_l3: dummy_l3,
        expires_at: TCP_HANDSHAKE_TIMEOUT,
    };
    let mut send = SendState::new(
        &pending,
        Seq(1000),
        Mss::negotiate(Some(100), DEFAULT_MSS_V4, MAX_MSS_V4),
        Duration::ZERO,
    );
    let make_ack = |ack: Seq| InboundSegment {
        seq: Seq(2),
        ack: Some(ack),
        window: u16::MAX,
        kind: InboundKind::Data,
        payload_range: 0..0,
    };
    let mut actions = Vec::new();
    send.on_handshake_ack(
        key,
        &make_ack(Seq(1001)),
        Seq(1001),
        Duration::from_millis(100),
        &mut actions,
    );

    send.push_host_data(Bytes::from(vec![0x11; 1000])).expect("push 10 mss");
    send.stage_downlink(key, &mut actions);
    let mut sent_first = 0;
    while let Some(seg) = send.next_new_segment(false, false) {
        send.on_new_sent(seg.len, Duration::from_millis(100));
        sent_first += seg.len;
    }
    assert_eq!(sent_first, 1000);
    send.on_rto_timeout(Duration::from_secs(2), false, false);
    assert!(
        matches!(send.timer(), SendTimer::Retransmit { at } if at == Duration::from_secs(4)),
        "first RTO must double base 1 s RTO to 2 s"
    );

    // Full ACK exits AfterTimeout without an RTT sample (Karn keeps backoff = 1 -> 2 s RTO).
    let _ = send.on_new_ack(Duration::from_secs(3), &make_ack(Seq(2001)), Seq(2001), false);

    send.push_host_data(Bytes::from(vec![0x22; 200])).expect("push 2 mss");
    send.stage_downlink(key, &mut actions);
    while let Some(seg) = send.next_new_segment(false, false) {
        send.on_new_sent(seg.len, Duration::from_secs(3));
    }
    assert!(
        matches!(send.timer(), SendTimer::Retransmit { at } if at == Duration::from_secs(5)),
        "Karn backoff must persist across full recovery ACK without a fresh RTT sample"
    );

    // Second flight times out before any RTT sample: ssthresh must drop from 500 to 200 (2 MSS).
    send.on_rto_timeout(Duration::from_secs(5), false, false);
    // First 100 B ACK grows cwnd 100 -> 200; second stays at 200 under RFC 3465 ABC instead of 300.
    let _ = send.on_new_ack(Duration::from_secs(6), &make_ack(Seq(2101)), Seq(2101), false);
    assert_eq!(send.effective_window(), 200);
    let _ = send.on_new_ack(Duration::from_secs(6), &make_ack(Seq(2201)), Seq(2201), false);
    assert_eq!(send.effective_window(), 200, "ssthresh must have dropped to 2 MSS");
}

#[test]
fn congestion_control_repeated_rto_in_after_timeout_holds_ssthresh() {
    let mut cc = test_cc_100();
    cc.on_timeout(600, Seq(1000), Some(Seq(1600)));
    assert!(cc.on_ack(Seq(1300), 300, 300));
    // Repeated timeout inside AfterTimeout must hold ssthresh at 300 instead of halving to 200.
    cc.on_timeout(300, Seq(1300), Some(Seq(1600)));
    assert!(cc.on_ack(Seq(1400), 100, 200));
    assert_eq!(cc.effective_window(u32::MAX), 200);
    assert!(cc.on_ack(Seq(1500), 100, 100));
    assert_eq!(cc.effective_window(u32::MAX), 300);
}

#[test]
fn congestion_control_grows_linearly_at_or_above_ssthresh() {
    let mut cc = cc_after_timeout_exit();
    // cwnd starts at 300 (== ssthresh) with mss 100: RFC 3465 ABC grows by 1 MSS once 300 B acked.
    for _ in 0..2 {
        let _ = cc.on_ack(Seq(2000), 100, 0);
        assert_eq!(cc.effective_window(u32::MAX), 300);
    }
    let _ = cc.on_ack(Seq(2300), 100, 0);
    assert_eq!(cc.effective_window(u32::MAX), 400);
}

#[test]
fn congestion_avoidance_abc_matches_split_and_cumulative_acks() {
    let mut split = cc_after_timeout_exit();
    let mut cumulative = cc_after_timeout_exit();
    for i in 0..300u32 {
        let _ = split.on_ack(Seq(2000 + i), 1, 0);
    }
    let _ = cumulative.on_ack(Seq(2300), 300, 0);
    assert_eq!(split.effective_window(u32::MAX), 400);
    assert_eq!(cumulative.effective_window(u32::MAX), 400);
}

#[test]
fn congestion_control_inflates_cwnd_on_recovery_dup_acks() {
    let mut cc = cc_after_timeout_exit();
    let _ = cc.on_ack(Seq(2000), 100, 0);
    let before_dup = cc.effective_window(u32::MAX);
    assert!(!cc.on_dup_ack(Seq(2500), 600));
    assert!(!cc.on_dup_ack(Seq(2500), 600));
    assert!(cc.on_dup_ack(Seq(2500), 600));
    let inflated = cc.effective_window(u32::MAX);
    assert_eq!(inflated, 600);
    assert_ne!(inflated, before_dup);
    assert!(!cc.on_dup_ack(Seq(2500), 600));
    assert_eq!(cc.effective_window(u32::MAX), 700);
}

#[test]
fn reassembly_queue_enforces_segment_cap() {
    let mut queue = ReassemblyQueue::default();
    for i in 0..TCP_MAX_OOO_SEGMENTS {
        assert!(queue.insert(StreamPos::default().add_usize(i * 2 + 2), Bytes::from_static(b"a")));
    }
    assert!(!queue.insert(
        StreamPos::default().add_usize(TCP_MAX_OOO_SEGMENTS * 2 + 2),
        Bytes::from_static(b"a"),
    ));
}

#[test]
fn reassembly_queue_enforces_byte_cap() {
    let mut queue = ReassemblyQueue::default();
    let half = TCP_BUFFER_SIZE / 2;
    assert!(queue.insert(StreamPos::default().add_usize(10), Bytes::from(vec![1u8; half])));
    assert!(
        queue.insert(StreamPos::default().add_usize(10 + half + 10), Bytes::from(vec![2u8; half]))
    );
    assert!(!queue.insert(
        StreamPos::default().add_usize(10 + TCP_BUFFER_SIZE + 30),
        Bytes::from_static(b"z"),
    ));
    assert_eq!(queue.bytes(), TCP_BUFFER_SIZE);
}

#[test]
fn reassembly_queue_record_fin_trims_straddling_segment() {
    let mut queue = ReassemblyQueue::default();
    assert!(queue.insert(StreamPos::default().add_usize(4), Bytes::from_static(b"efgh")));
    assert_eq!(queue.bytes(), 4);
    assert!(queue.record_fin(StreamPos::default().add_usize(6)));
    assert_eq!(queue.bytes(), 2);
    assert_eq!(
        queue.pop_next_contiguous(StreamPos::default().add_usize(4)),
        Some(Bytes::from_static(b"ef"))
    );
    assert_eq!(queue.bytes(), 0);
}

#[test]
fn parse_tcp_options_clamps_window_scale_and_rejects_malformed() {
    let valid = TcpOptions::default().mss(1460).window_scale(20);
    assert_eq!(
        ParsedSynOptions::parse(valid.as_bytes()),
        ParsedSynOptions { mss: Some(1460), wscale: Some(WindowScale::clamped(14)) }
    );
    assert_eq!(ParsedSynOptions::parse(&[99, 0, 2, 4, 0x05, 0xb4]), ParsedSynOptions::default());
    assert_eq!(ParsedSynOptions::parse(&[0, 2, 4, 0x05, 0xb4]), ParsedSynOptions::default());
}

#[test]
fn syn_without_window_scale_omits_ws_option_and_ignores_stale_acks() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50001);
    let isn = u32::MAX - 2;
    let (key, syn_ack) = h.open_flow(pair, isn, 4096, &TcpOptions::default().mss(0));
    assert_eq!(
        ParsedSynOptions::parse(&syn_ack.options),
        ParsedSynOptions { mss: Some(MAX_MSS_V4), wscale: None }
    );
    let srv_seq = syn_ack.seq.wrapping_add(1);
    let guest_seq = isn.wrapping_add(1);

    h.event(TcpEvent::Data { key, data: Bytes::from_static(b"abcdef") });
    h.poll();
    let _ = h.drain();

    for ack in [srv_seq.wrapping_add(100), srv_seq.wrapping_sub(50), srv_seq.wrapping_add(2)] {
        let seg = seg_ack(pair, guest_seq, ack, 8192, &[]);
        h.feed(pair, &seg);
    }
    h.poll();
    let _ = h.drain();

    h.now += h.next_delay().expect("rto");
    h.poll();
    let actions = h.drain();
    let retrans = tcp_frames(&actions)
        .into_iter()
        .find(|t| !t.payload.is_empty())
        .expect("retransmitted tail");
    assert_eq!((retrans.seq, retrans.payload), (srv_seq.wrapping_add(2), b"cdef".to_vec()));
}

#[test]
fn reassembles_out_of_order_segments_and_fin_across_wraparound() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50002);
    let guest_isn = u32::MAX - 3;
    let (key, syn_ack) = h.open_flow(pair, guest_isn, 4096, &TcpOptions::default().window_scale(2));
    let base = guest_isn.wrapping_add(1);
    let srv_seq = syn_ack.seq.wrapping_add(1);

    for seg in [
        seg_fin(pair, base.wrapping_add(6), srv_seq, 4096, b"!"),
        seg_ack(pair, base.wrapping_add(3), srv_seq, 4096, b"DEF"),
        seg_ack(pair, base.wrapping_add(2), srv_seq, 4096, b"cD"),
    ] {
        h.feed(pair, &seg);
    }
    h.poll();
    let actions = h.drain();
    assert!(!actions.iter().any(|a| matches!(
        a,
        HostAction::Tcp(TcpAction::Send { .. } | TcpAction::ShutdownWrite { .. })
    )));

    let lo = seg_ack(pair, base, srv_seq, 4096, b"ABC");
    h.feed(pair, &lo);
    h.poll();
    let actions = h.drain();
    assert_eq!(tcp_data_sent(&actions), b"ABCDEF!");
    assert!(actions.contains(&HostAction::Tcp(TcpAction::ShutdownWrite { key })));
}

#[test]
fn enforces_send_window_and_fast_retransmits_on_three_dup_acks() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50003);
    let (key, syn_ack) = h.open_flow(pair, 1000, 200, &TcpOptions::default().mss(100));
    let srv_seq = syn_ack.seq.wrapping_add(1);

    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0x5a; 500]) });
    h.poll();
    let sent: usize = tcp_frames(&h.drain()).into_iter().map(|t| t.payload.len()).sum();
    assert_eq!(sent, 200);

    let dup = seg_ack(pair, 1001, srv_seq, 200, &[]);
    for _ in 0..3 {
        h.feed(pair, &dup);
    }
    h.poll();
    assert!(
        tcp_frames(&h.drain()).iter().any(|t| t.seq == srv_seq && t.payload.len() == 100),
        "expected fast retransmit after 3 duplicate ACKs"
    );
}

#[test]
fn same_batch_rst_and_syn_reuses_four_tuple() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50004);
    let syn1 = seg_syn(pair, 1000, 4096);
    h.feed(pair, &syn1);
    let key1 = h
        .drain()
        .into_iter()
        .find_map(|a| match a {
            HostAction::Tcp(TcpAction::Connect { key, .. }) => Some(key),
            _ => None,
        })
        .expect("connect1");
    h.event(TcpEvent::ConnectFinished { key: key1, result: TcpConnectResult::Connected });
    let rst = seg_rst(pair, 1001, &[]);
    let syn2 = seg_syn(pair, 5000, 4096);
    h.feed(pair, &rst);
    h.feed(pair, &syn2);
    let actions = h.drain();
    assert!(actions.contains(&HostAction::Tcp(TcpAction::Close { key: key1 })));
    let key2 = actions
        .iter()
        .find_map(|a| match a {
            HostAction::Tcp(TcpAction::Connect { key, .. }) => Some(*key),
            _ => None,
        })
        .expect("connect2");
    assert_ne!(key1.generation, key2.generation);
}

#[test]
fn ooo_fin_trims_buffered_post_fin_ooo() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50010);
    let (key, syn_ack) = h.open_flow(pair, 5000, 4096, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);
    for seg in [
        seg_ack(pair, 5003, srv_seq, 4096, b"CDEF"),
        seg_fin(pair, 5004, srv_seq, 4096, &[]),
        seg_ack(pair, 5001, srv_seq, 4096, b"AB"),
    ] {
        h.feed(pair, &seg);
    }
    h.poll();
    let actions = h.drain();
    assert_eq!(tcp_data_sent(&actions), b"ABC");
    assert!(actions.contains(&HostAction::Tcp(TcpAction::ShutdownWrite { key })));
}

#[test]
fn is_segment_acceptable_rejects_half_space_wrap() {
    assert!(!Seq(0).accepts_segment(65_536, Seq(0x8000_0000), 1));
    assert!(Seq(0).accepts_segment(10, Seq(u32::MAX - 1), 20));
    assert!(!Seq(0).accepts_segment(10, Seq(u32::MAX - 1), 2));
}

#[test]
fn ignores_rst_in_opposite_half_space() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50005);
    let _ = h.open_flow(pair, 1000, 4096, &TcpOptions::default());
    let far_rst = seg_rst(pair, 1001u32.wrapping_add(0x8000_0000), b"x");
    h.feed(pair, &far_rst);
    h.poll();
    assert!(!h.drain().iter().any(|a| matches!(a, HostAction::Tcp(TcpAction::Close { .. }))));
}

#[test]
fn scaled_window_truncation_keeps_right_edge() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50011);
    let (_, syn_ack) = h.open_flow(pair, 1000, 4096, &TcpOptions::default().window_scale(2));
    let srv_seq = syn_ack.seq.wrapping_add(1);
    let mut seq = 1001u32;

    // Fill all in-flight host write slots with flushed 1-byte segments.
    for _ in 0..TCP_MAX_WRITES_IN_FLIGHT {
        let seg = seg_ack(pair, seq, srv_seq, 4096, b"a");
        h.feed(pair, &seg);
        h.poll();
        let _ = h.drain();
        seq = seq.wrapping_add(1);
    }

    // Fill TCP_BUFFER_SIZE - 3 bytes so the remaining 3 bytes round down to 0
    // under recv window scale 2 (step 4) while the right edge stays 3 bytes ahead.
    let mut remaining = TCP_BUFFER_SIZE - 3;
    while remaining > 0 {
        let take = remaining.min(1024);
        let seg = seg_ack(pair, seq, srv_seq, 4096, &vec![0x5a; take]);
        h.feed(pair, &seg);
        h.poll();
        seq = seq.wrapping_add(take as u32);
        remaining -= take;
    }
    let last_ack = tcp_frames(&h.drain()).into_iter().last().expect("ack");
    assert_eq!(last_ack.window, 0);
    assert_eq!(last_ack.ack, Some(seq));

    let tail = seg_ack(pair, seq, srv_seq, 4096, b"xyz");
    h.feed(pair, &tail);
    h.poll();
    let ack_after = tcp_frames(&h.drain()).into_iter().last().expect("tail ack");
    assert_eq!(ack_after.ack, Some(seq.wrapping_add(3)));
}

#[test]
fn in_order_fin_trims_buffered_post_fin_ooo() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50006);
    let (key, syn_ack) = h.open_flow(pair, 999, 4096, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);
    let ooo = seg_ack(pair, 1004, srv_seq, 4096, b"EFGH");
    let head_fin = seg_fin(pair, 1000, srv_seq, 4096, b"ABCD");
    h.feed(pair, &ooo);
    h.feed(pair, &head_fin);
    h.poll();
    let actions = h.drain();
    assert_eq!(tcp_data_sent(&actions), b"ABCD");
    assert!(actions.contains(&HostAction::Tcp(TcpAction::ShutdownWrite { key })));
}

#[test]
fn bare_ooo_fin_emits_duplicate_ack() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50007);
    let (_, syn_ack) = h.open_flow(pair, 1999, 4096, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);
    let bare_ooo_fin = seg_fin(pair, 2005, srv_seq, 4096, &[]);
    h.feed(pair, &bare_ooo_fin);
    h.poll();
    assert!(
        tcp_frames(&h.drain()).iter().any(|t| !t.syn && !t.rst && !t.fin && t.ack == Some(2000)),
        "expected plain duplicate ACK with ack=2000"
    );
}

#[test]
fn newreno_retransmits_second_lost_segment_on_partial_ack_before_rto() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50008);
    let (key, syn_ack) = h.open_flow(pair, 1000, 1000, &TcpOptions::default().mss(100));
    let srv_seq = syn_ack.seq.wrapping_add(1);
    let has_seq = |actions: &[HostAction], seq: u32| {
        tcp_frames(actions).iter().any(|t| t.seq == seq && t.payload.len() == 100)
    };

    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xab; 500]) });
    h.poll();
    let _ = h.drain();

    let dup = seg_ack(pair, 1001, srv_seq, 1000, &[]);
    for _ in 0..3 {
        h.feed(pair, &dup);
    }
    h.poll();
    assert!(has_seq(&h.drain(), srv_seq));

    let partial = seg_ack(pair, 1001, srv_seq.wrapping_add(100), 1000, &[]);
    h.feed(pair, &partial);
    h.poll();
    assert!(has_seq(&h.drain(), srv_seq.wrapping_add(100)));

    // Full ACK exits recovery; subsequent 2 dup ACKs on a new flight must not retransmit.
    let full_seq = srv_seq.wrapping_add(500);
    let full = seg_ack(pair, 1001, full_seq, 1000, &[]);
    h.feed(pair, &full);
    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xcd; 200]) });
    h.poll();
    let _ = h.drain();

    let new_dup = seg_ack(pair, 1001, full_seq, 1000, &[]);
    for _ in 0..2 {
        h.feed(pair, &new_dup);
    }
    h.poll();
    assert!(tcp_frames(&h.drain()).iter().all(|t| t.payload.is_empty()));

    h.feed(pair, &new_dup);
    h.poll();
    assert!(has_seq(&h.drain(), full_seq));
}

#[test]
fn coalesces_tiny_uplink_segments_without_queue_amplification() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50009);
    let (key, syn_ack) = h.open_flow(pair, 1000, 4096, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);
    let mut seq = 1001u32;

    for _ in 0..TCP_MAX_WRITES_IN_FLIGHT {
        let seg = seg_ack(pair, seq, srv_seq, 4096, b"x");
        h.feed(pair, &seg);
        h.poll();
        let _ = h.drain();
        seq = seq.wrapping_add(1);
    }

    let expected: Vec<u8> = (0..20_000usize).map(|i| (i & 0xff) as u8).collect();
    for &b in &expected {
        let seg = seg_ack(pair, seq, srv_seq, 4096, &[b]);
        h.feed(pair, &seg);
        seq = seq.wrapping_add(1);
    }

    for _ in 0..TCP_MAX_WRITES_IN_FLIGHT {
        h.event(TcpEvent::WriteReady { key });
    }
    h.poll();
    let chunks: Vec<Bytes> = h
        .drain()
        .into_iter()
        .filter_map(|a| match a {
            HostAction::Tcp(TcpAction::Send { data, .. }) => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(chunks.len(), 1, "expected 20,000 tiny writes coalesced into one chunk");
    assert_eq!(chunks.first().map(Bytes::as_ref), Some(expected.as_slice()));
}

struct SplitMixRng(u64);

impl SplitMixRng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }

    fn chance(&mut self, pct: usize) -> bool {
        self.range(100) < pct
    }
}

#[derive(Default)]
struct CoverageHits {
    wrap: usize,
    ooo: usize,
    zero_wnd: usize,
    simul_close: usize,
    guest_close: usize,
    host_close: usize,
    rst: usize,
    retx: usize,
}

struct SeededRun {
    seed: u64,
    rng: SplitMixRng,
    h: ProxyHarness,
    pair: SocketPair,
    key: TcpFlowKey,
    do_rst: bool,
    close_mode: u64,
    guest_ws: u8,
    peer_rcv_ws: u8,
    guest_base: u32,
    srv_base: u32,
    guest_data: Vec<u8>,
    host_data: Vec<u8>,
    guest_acked: usize,
    guest_fin_sent: bool,
    guest_fin_acked: bool,
    guest_rx: BTreeMap<usize, u8>,
    guest_rcv_nxt: usize,
    srv_fin_seen: bool,
    host_fin_sent_before_guest_fin_acked: bool,
    peer_wnd: usize,
    host_fed: usize,
    host_eof_sent: bool,
    host_rx: Vec<u8>,
    host_shutdown: bool,
    host_closed: bool,
    in_flight_writes: usize,
    delayed_up: Vec<Bytes>,
    zero_wnd_ticks: usize,
    max_srv_off: usize,
}

impl SeededRun {
    fn new(seed: u64, hits: &mut CoverageHits) -> Self {
        let mut rng = SplitMixRng(seed.wrapping_mul(0x517c_c1b7_2722_0a95) ^ 1);
        let mut h = ProxyHarness::new();
        let pair = test_pair(40_000 + seed as u16);
        let guest_isn = if seed.is_multiple_of(2) {
            hits.wrap += 1;
            u32::MAX.wrapping_sub(64)
        } else {
            rng.next() as u32
        };
        let use_ws = rng.chance(60);
        let mss_val = [68u16, 120, 536, 1460][rng.range(4)];
        let mut syn_opts = TcpOptions::default().mss(mss_val);
        if use_ws {
            syn_opts = syn_opts.window_scale(2);
        }
        let (key, syn_ack) = h.open_flow(pair, guest_isn, 512, &syn_opts);
        let peer_rcv_ws =
            ParsedSynOptions::parse(&syn_ack.options).wscale.map_or(0, WindowScale::shift);
        assert_eq!(peer_rcv_ws > 0, use_ws);

        let guest_total = 400 + rng.range(800);
        let host_total = 400 + rng.range(800);
        Self {
            seed,
            rng,
            h,
            pair,
            key,
            do_rst: seed % 12 == 11,
            close_mode: seed % 3,
            guest_ws: if use_ws { 2 } else { 0 },
            peer_rcv_ws,
            guest_base: guest_isn.wrapping_add(1),
            srv_base: syn_ack.seq.wrapping_add(1),
            guest_data: (0..guest_total)
                .map(|i| ((i.wrapping_mul(31) ^ seed as usize) & 0xff) as u8)
                .collect(),
            host_data: (0..host_total)
                .map(|i| ((i.wrapping_mul(17) ^ seed as usize) & 0xff) as u8)
                .collect(),
            guest_acked: 0,
            guest_fin_sent: false,
            guest_fin_acked: false,
            guest_rx: BTreeMap::new(),
            guest_rcv_nxt: 0,
            srv_fin_seen: false,
            host_fin_sent_before_guest_fin_acked: false,
            peer_wnd: 65_535,
            host_fed: 0,
            host_eof_sent: false,
            host_rx: Vec::new(),
            host_shutdown: false,
            host_closed: false,
            in_flight_writes: 0,
            delayed_up: Vec::new(),
            zero_wnd_ticks: 0,
            max_srv_off: 0,
        }
    }

    fn ack_num(&self) -> u32 {
        let fin_acked = self.srv_fin_seen && self.guest_rcv_nxt == self.host_data.len();
        self.srv_base.wrapping_add(self.guest_rcv_nxt as u32).wrapping_add(u32::from(fin_acked))
    }

    fn pick_guest_window(&mut self, step: usize, hits: &mut CoverageHits) -> u16 {
        if self.zero_wnd_ticks > 0 {
            self.zero_wnd_ticks -= 1;
            hits.zero_wnd += 1;
            0
        } else if step < 80 && self.rng.chance(10) {
            self.zero_wnd_ticks = 2;
            0
        } else {
            (512u16 + (self.rng.range(4) as u16) * 256) >> self.guest_ws
        }
    }

    fn queue_random_uplink(&mut self, ack_num: u32, raw_wnd: u16, hits: &mut CoverageHits) {
        let guest_total = self.guest_data.len();
        if !self.rng.chance(60) || self.guest_acked >= guest_total {
            return;
        }
        let start = if self.rng.chance(30) && self.guest_acked + 20 < guest_total {
            hits.ooo += 1;
            self.guest_acked + 1 + self.rng.range((guest_total - self.guest_acked).min(120))
        } else {
            self.guest_acked
        };
        let avail = self.peer_wnd.saturating_sub(start.saturating_sub(self.guest_acked));
        let len = (guest_total - start).min(avail).min(1 + self.rng.range(180));
        if len == 0 {
            return;
        }
        let seg = seg_ack(
            self.pair,
            self.guest_base.wrapping_add(start as u32),
            ack_num,
            raw_wnd,
            &self.guest_data[start..start + len],
        );
        if self.rng.chance(25) {
            self.delayed_up.push(seg.clone());
        }
        if !self.rng.chance(15) {
            self.delayed_up.push(seg);
        }
    }

    fn queue_close_uplink(&mut self, ack_num: u32, raw_wnd: u16) {
        let wnd = raw_wnd.max(64);
        let guest_total = self.guest_data.len();
        let want_close = self.close_mode != 2 || self.srv_fin_seen;
        if self.guest_acked < guest_total {
            let len = (guest_total - self.guest_acked).min(self.peer_wnd.max(1)).min(512);
            self.delayed_up.push(seg_ack(
                self.pair,
                self.guest_base.wrapping_add(self.guest_acked as u32),
                ack_num,
                wnd,
                &self.guest_data[self.guest_acked..self.guest_acked + len],
            ));
        } else if want_close {
            self.guest_fin_sent = true;
            self.delayed_up.push(seg_fin(
                self.pair,
                self.guest_base.wrapping_add(guest_total as u32),
                ack_num,
                wnd,
                &[],
            ));
        } else {
            self.delayed_up.push(seg_ack(
                self.pair,
                self.guest_base.wrapping_add(self.guest_acked as u32),
                ack_num,
                wnd,
                &[],
            ));
        }
    }

    fn queue_guest_traffic(&mut self, step: usize, raw_wnd: u16, hits: &mut CoverageHits) {
        let ack_num = self.ack_num();
        if step < 120 && !self.guest_fin_sent {
            self.queue_random_uplink(ack_num, raw_wnd, hits);
            if self.rng.chance(8) {
                self.delayed_up.push(seg_ack(
                    self.pair,
                    self.guest_base.wrapping_add(self.guest_acked as u32),
                    ack_num.wrapping_add(9999),
                    raw_wnd,
                    &[],
                ));
            }
            if self.do_rst && step == 40 {
                hits.rst += 1;
                self.delayed_up.push(seg_rst(
                    self.pair,
                    self.guest_base.wrapping_add(self.guest_acked as u32),
                    &[],
                ));
            }
        } else if !self.do_rst && !self.guest_fin_acked {
            self.queue_close_uplink(ack_num, raw_wnd);
        } else if self.do_rst {
            self.delayed_up.push(seg_rst(
                self.pair,
                self.guest_base.wrapping_add(self.guest_acked as u32),
                &[],
            ));
        }
    }

    fn maybe_send_host_eof(&mut self, step: usize) {
        if self.host_eof_sent || self.host_fed != self.host_data.len() || step < 120 {
            return;
        }
        let want_close = match self.close_mode {
            0 => self.guest_fin_sent,
            1 => self.host_shutdown,
            _ => true,
        };
        if !want_close {
            return;
        }
        self.host_eof_sent = true;
        self.h.event(TcpEvent::Eof { key: self.key });
        if self.close_mode == 0 {
            // Emit server FIN before delivering the queued guest FIN so both FINs cross.
            self.h.poll();
        }
    }

    fn drive_host_events(&mut self, step: usize) {
        let host_total = self.host_data.len();
        if self.host_fed < host_total && (step >= 120 || self.rng.chance(40)) {
            let len = (host_total - self.host_fed).min(1 + self.rng.range(300));
            let data = Bytes::copy_from_slice(&self.host_data[self.host_fed..self.host_fed + len]);
            self.h.event(TcpEvent::Data { key: self.key, data });
            self.host_fed += len;
        }
        self.maybe_send_host_eof(step);
        while self.in_flight_writes > 0 && (step >= 120 || self.rng.chance(70)) {
            self.in_flight_writes -= 1;
            self.h.event(TcpEvent::WriteReady { key: self.key });
        }
    }

    fn drive_host_and_deliver(&mut self, step: usize) {
        self.drive_host_events(step);
        if step < 120 && self.delayed_up.len() > 1 && self.rng.chance(50) {
            let i = self.rng.range(self.delayed_up.len());
            self.delayed_up.swap(0, i);
        }
        for seg in self.delayed_up.drain(..) {
            if step < 120 && self.rng.chance(5) {
                let mut bad = seg.to_vec();
                corrupt_tcp_checksum(&mut bad);
                self.h.feed(self.pair, &Bytes::from(bad));
            } else {
                self.h.feed(self.pair, &seg);
            }
        }
        self.h.poll();
    }

    fn record_server_ack(&mut self, seg: &ParsedTcp) {
        let Some(ack) = seg.ack else {
            return;
        };
        if seg.syn || seg.rst {
            return;
        }
        let rel = ack.wrapping_sub(self.guest_base).cast_signed();
        if rel >= 0 {
            let r = rel as usize;
            let guest_total = self.guest_data.len();
            self.guest_acked = self.guest_acked.max(r.min(guest_total));
            if self.guest_fin_sent && r > guest_total {
                self.guest_fin_acked = true;
            }
        }
        self.peer_wnd = usize::from(seg.window) << self.peer_rcv_ws;
    }

    fn record_server_payload(&mut self, seg: &ParsedTcp, hits: &mut CoverageHits) {
        if seg.payload.is_empty() {
            return;
        }
        let base_off = seg.seq.wrapping_sub(self.srv_base).cast_signed();
        if base_off >= 0 && (base_off as usize) < self.max_srv_off {
            hits.retx += 1;
        }
        for (i, &b) in seg.payload.iter().enumerate() {
            let off = base_off + i as i32;
            if off >= 0 {
                let idx = off as usize;
                self.max_srv_off = self.max_srv_off.max(idx + 1);
                assert_eq!(b, self.host_data[idx], "seed {}: byte {idx}", self.seed);
                self.guest_rx.insert(idx, b);
            }
        }
        while self.guest_rx.contains_key(&self.guest_rcv_nxt) {
            self.guest_rcv_nxt += 1;
        }
    }

    fn record_server_fin(&mut self, seg: &ParsedTcp) {
        if !seg.fin {
            return;
        }
        let fin_off =
            seg.seq.wrapping_add(seg.payload.len() as u32).wrapping_sub(self.srv_base) as usize;
        if fin_off == self.host_data.len() {
            if self.guest_fin_sent && !self.guest_fin_acked {
                self.host_fin_sent_before_guest_fin_acked = true;
            }
            self.srv_fin_seen = true;
        }
    }

    fn consume_actions(&mut self, step: usize, hits: &mut CoverageHits) {
        for act in self.h.drain() {
            match act {
                HostAction::Tcp(TcpAction::Send { data, .. }) => {
                    self.host_rx.extend_from_slice(&data);
                    self.in_flight_writes += 1;
                }
                HostAction::Tcp(TcpAction::ShutdownWrite { .. }) => self.host_shutdown = true,
                HostAction::Tcp(TcpAction::Close { .. }) => self.host_closed = true,
                HostAction::SendGuestFrame(f) => {
                    if step < 120 && self.rng.chance(15) {
                        continue;
                    }
                    let seg = crate::tests::ParsedTcp::parse(&f).expect("valid tcp frame");
                    self.record_server_ack(&seg);
                    self.record_server_payload(&seg, hits);
                    self.record_server_fin(&seg);
                }
                _ => {}
            }
        }
    }

    fn next_step_advance(&mut self, step: usize) -> Duration {
        let Some(delay) = self.h.next_delay() else {
            return Duration::from_millis(10);
        };
        if step >= 120 {
            delay.clamp(Duration::from_millis(1), Duration::from_secs(2))
        } else {
            delay.min(Duration::from_millis(1 + self.rng.range(500) as u64))
        }
    }

    fn verify_closed(&self, hits: &mut CoverageHits) {
        assert!(
            self.host_closed,
            "seed {}: flow leaked (mode={}, rst={})",
            self.seed, self.close_mode, self.do_rst
        );
        assert_eq!(self.h.next_delay(), None, "seed {}: open flow remained", self.seed);
        if self.do_rst {
            return;
        }
        assert_eq!(self.host_rx, self.guest_data, "seed {}: uplink mismatch", self.seed);
        assert_eq!(
            self.guest_rcv_nxt,
            self.host_data.len(),
            "seed {}: downlink truncated",
            self.seed
        );
        assert!(self.host_shutdown, "seed {}: missing TcpAction::ShutdownWrite", self.seed);
        assert!(self.srv_fin_seen, "seed {}: missing server FIN", self.seed);
        match self.close_mode {
            0 if self.host_fin_sent_before_guest_fin_acked => hits.simul_close += 1,
            1 => hits.guest_close += 1,
            2 => hits.host_close += 1,
            _ => {}
        }
    }

    fn run(mut self, hits: &mut CoverageHits) {
        for step in 0..400 {
            if self.host_closed {
                break;
            }
            let raw_wnd = self.pick_guest_window(step, hits);
            self.queue_guest_traffic(step, raw_wnd, hits);
            self.drive_host_and_deliver(step);
            self.consume_actions(step, hits);

            if step >= 120 && !self.host_closed {
                let seq = self
                    .guest_base
                    .wrapping_add(self.guest_acked as u32)
                    .wrapping_add(u32::from(self.guest_fin_sent));
                self.delayed_up.push(seg_ack(self.pair, seq, self.ack_num(), 1024, &[]));
            }
            let advance = self.next_step_advance(step);
            self.h.now = self.h.now.saturating_add(advance);
        }
        self.verify_closed(hits);
    }
}

#[test]
fn seeded_tcp_state_machine_preserves_streams_and_closes_cleanly() {
    let mut hits = CoverageHits::default();
    for seed in 0u64..48 {
        SeededRun::new(seed, &mut hits).run(&mut hits);
    }
    assert!(hits.wrap > 0);
    assert!(hits.ooo > 0);
    assert!(hits.zero_wnd > 0);
    assert!(hits.simul_close > 0);
    assert!(hits.guest_close > 0);
    assert!(hits.host_close > 0);
    assert!(hits.rst > 0);
    assert!(hits.retx > 0);
}

#[test]
fn send_queue_copies_and_drains_across_chunk_boundaries() {
    let mut queue = SendQueue::default();
    for chunk in [&b"abcd"[..], b"ef", b"ghij"] {
        queue.push(Bytes::from_static(chunk));
    }
    assert_eq!(queue.len(), 10);

    let mut out = [0u8; 5];
    assert!(queue.copy_range(3, &mut out));
    assert_eq!(&out, b"defgh");
    assert!(!queue.copy_range(8, &mut out));
    assert!(queue.copy_range(10, &mut []));
    assert!(!queue.copy_range(11, &mut []));

    queue.drain_front(5);
    assert_eq!(queue.len(), 5);
    let mut rest = [0u8; 5];
    assert!(queue.copy_range(0, &mut rest));
    assert_eq!(&rest, b"fghij");

    queue.drain_front(10);
    assert!(queue.is_empty());
}

#[test]
fn send_queue_preserves_order_across_detached_chunk_and_tail() {
    let mut queue = SendQueue::default();
    let head = b"head";
    let middle = vec![0x55u8; usize::from(MAX_MSS_V4) + 16];
    let tail = b"tail";
    queue.push(Bytes::from_static(head));
    queue.push(Bytes::from(middle.clone()));
    queue.push(Bytes::from_static(tail));

    let expected: Vec<u8> = [head.as_slice(), middle.as_slice(), tail.as_slice()].concat();
    assert_eq!(queue.len(), expected.len());
    assert!(queue.chunk_count() >= 2, "large push must flush prior tail into detached chunks");

    let mut whole = vec![0u8; expected.len()];
    assert!(queue.copy_range(0, &mut whole));
    assert_eq!(whole, expected);

    let split = head.len() + 100;
    queue.drain_front(split);
    let mut rest = vec![0u8; expected.len() - split];
    assert!(queue.copy_range(0, &mut rest));
    assert_eq!(rest, expected[split..]);
}

#[test]
fn uplink_queue_coalesces_full_mss_segments_into_chunks() {
    let mut queue = UplinkQueue::default();
    let key = TcpFlowKey { pair: test_pair(50099), generation: 1 };
    let seg = vec![0x5a; 1460];
    for _ in 0..30 {
        queue.push(&seg);
    }
    let mut actions = Vec::new();
    queue.drain_to_host(key, &mut actions);
    let sizes: Vec<usize> = actions
        .into_iter()
        .filter_map(|a| match a {
            HostAction::Tcp(TcpAction::Send { data, .. }) => Some(data.len()),
            _ => None,
        })
        .collect();
    assert_eq!(sizes, vec![TCP_CHUNK_SIZE, 30 * 1460 - TCP_CHUNK_SIZE]);
}

#[test]
fn uplink_queue_preserves_order_across_drained_small_writes() {
    let mut queue = UplinkQueue::default();
    let key = TcpFlowKey { pair: test_pair(50100), generation: 1 };
    let mut actions = Vec::new();
    queue.push(&[0x11; 100]);
    queue.drain_to_host(key, &mut actions);
    queue.push(&[0x22; 100]);
    queue.drain_to_host(key, &mut actions);
    let chunks: Vec<Bytes> = actions
        .into_iter()
        .filter_map(|a| match a {
            HostAction::Tcp(TcpAction::Send { data, .. }) => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(chunks, vec![Bytes::from(vec![0x11; 100]), Bytes::from(vec![0x22; 100])]);
}

#[test]
fn send_queue_coalesces_small_trickle_writes() {
    let mut queue = SendQueue::default();
    let expected: Vec<u8> = (0..4096usize).map(|i| (i & 0xff) as u8).collect();
    for &b in &expected {
        queue.push(Bytes::copy_from_slice(&[b]));
    }
    assert_eq!(queue.len(), expected.len());
    assert!(
        queue.chunk_count() <= 2,
        "expected coalesced tail, got {} chunks",
        queue.chunk_count()
    );

    let mut out = vec![0u8; 1024];
    assert!(queue.copy_range(2048, &mut out));
    assert_eq!(out, expected[2048..3072]);
    queue.drain_front(3000);
    assert_eq!(queue.len(), 1096);
    let mut tail = vec![0u8; 1096];
    assert!(queue.copy_range(0, &mut tail));
    assert_eq!(tail, expected[3000..]);
}

#[test]
fn seq_accepts_segment_covers_window_edges() {
    assert!(Seq(100).accepts_segment(10, Seq(95), 8));
    assert!(!Seq(100).accepts_segment(10, Seq(95), 5));
    assert!(Seq(100).accepts_segment(10, Seq(95), 25));
    assert!(!Seq(100).accepts_segment(10, Seq(110), 1));
}

#[test]
fn recv_state_detects_keepalive_and_zero_window_probes() {
    let recv = RecvState::new(Seq(999), None);
    for (wnd, seq, len, expected) in [
        (4096, Seq(999), 0, true),
        (4096, Seq(999), 1, true),
        (4096, Seq(999), 2, false),
        (4096, Seq(1000), 1, false),
        (0, Seq(1000), 1, true),
        (1, Seq(1000), 1, false),
        (0, Seq(1000), 2, false),
    ] {
        assert_eq!(recv.is_probe(wnd, seq, len), expected, "wnd={wnd} seq={seq:?} len={len}");
    }
}

#[test]
fn recv_state_flags_ack_when_drain_reopens_window_above_mss() {
    let mut recv = RecvState::new(Seq(999), Some(WindowScale::RECV));
    let key = TcpFlowKey { pair: test_pair(50101), generation: 1 };
    let mss = Mss::negotiate(Some(1000), 1000, 1460);
    let mut actions = Vec::new();
    let mut stats = SlirpStats::default();
    let quiet_policy = UplinkDrainPolicy { announce_window: false, guest_fin_received: false, mss };

    for _ in 0..TCP_MAX_WRITES_IN_FLIGHT {
        let seg = build_tcp_segment(
            key.pair,
            &SegmentSpec {
                seq: recv.nxt().0,
                ack: Some(1),
                flags: 0,
                window: 4096,
                options: &[],
                payload: b"a",
            },
        );
        let parsed = InboundSegment::parse(key.pair.ips(), &seg, 0..seg.len()).expect("seg");
        recv.ingest(&parsed.segment, &seg, recv.advertised_window(), &mut stats);
        recv.drain_uplink(key, quiet_policy, &mut actions);
    }

    // Fill uplink to 100 bytes below the 128 KiB buffer; with WindowScale::RECV
    // half_wnd is 64 KiB, so draining one 32 KiB chunk reopens strictly via MSS.
    let mut remaining = TCP_BUFFER_SIZE - 100;
    while remaining > 0 {
        let take = remaining.min(16_384);
        let chunk = build_tcp_segment(
            key.pair,
            &SegmentSpec {
                seq: recv.nxt().0,
                ack: Some(1),
                flags: 0,
                window: 4096,
                options: &[],
                payload: &vec![0x5a; take],
            },
        );
        let parsed = InboundSegment::parse(key.pair.ips(), &chunk, 0..chunk.len()).expect("chunk");
        recv.ingest(&parsed.segment, &chunk, recv.advertised_window(), &mut stats);
        remaining -= take;
    }
    let prev_wnd = recv.advertised_window();
    assert!(prev_wnd < mss.as_u32());
    recv.on_pure_ack_emitted();
    assert!(!recv.ack_needed());

    recv.on_write_ready();
    recv.drain_uplink(
        key,
        UplinkDrainPolicy { announce_window: true, guest_fin_received: false, mss },
        &mut actions,
    );
    let next_wnd = recv.advertised_window();
    assert!(next_wnd >= mss.as_u32());
    assert!(next_wnd - prev_wnd < (TCP_BUFFER_SIZE as u32) / 2);
    assert!(recv.ack_needed());
}

#[test]
fn reassembly_queue_trims_overlapping_prefix_on_insert() {
    let mut queue = ReassemblyQueue::default();
    assert!(queue.insert(StreamPos::default(), Bytes::from_static(b"0123456789")));
    assert!(queue.insert(StreamPos::default().add_usize(5), Bytes::from_static(b"XXXXXabcde")));
    assert_eq!(
        queue.pop_next_contiguous(StreamPos::default()),
        Some(Bytes::from_static(b"0123456789"))
    );
    assert_eq!(
        queue.pop_next_contiguous(StreamPos::default().add_usize(10)),
        Some(Bytes::from_static(b"abcde"))
    );
}

#[test]
fn congestion_control_enforces_ssthresh_floor_and_partial_ack_bonus() {
    let mss = Mss::negotiate(Some(100), 100, 1460);
    let mut cc = CongestionControl::new(mss);
    assert!(!cc.on_dup_ack(Seq(200), 100));
    assert!(!cc.on_dup_ack(Seq(200), 100));
    assert!(cc.on_dup_ack(Seq(200), 100));
    assert_eq!(cc.effective_window(4096), 500);
    assert!(cc.on_ack(Seq(150), 50, 50));
    assert_eq!(cc.effective_window(4096), 450);
    assert!(cc.on_ack(Seq(180), 100, 20));
    assert_eq!(cc.effective_window(4096), 450);
}

#[test]
fn congestion_control_timeout_enforces_two_mss_ssthresh_floor() {
    let mss = Mss::negotiate(Some(100), 100, 1460);
    let mut cc = CongestionControl::new(mss);
    cc.on_timeout(100, Seq(100), Some(Seq(200)));
    assert_eq!(cc.effective_window(4096), 100);
    // Two 50-byte ACKs distinguish slow start (100 -> 150 -> 200) from RFC 3465 ABC congestion avoidance (100 -> 100 -> 200).
    assert!(cc.on_ack(Seq(150), 50, 50));
    assert_eq!(cc.effective_window(4096), 150);
    assert!(!cc.on_ack(Seq(200), 50, 0));
    assert_eq!(cc.effective_window(4096), 200);
}

#[test]
fn handshake_ack_updates_window_and_clears_syn_ack_retransmit() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50102);
    let syn = seg_syn(pair, 1000, 0);
    h.feed(pair, &syn);
    let key = match h.drain().as_slice() {
        [HostAction::Tcp(TcpAction::Connect { key, .. })] => *key,
        other => panic!("expected Connect, got {other:?}"),
    };
    h.event(TcpEvent::ConnectFinished { key, result: TcpConnectResult::Connected });
    let syn_ack = tcp_frames(&h.drain()).into_iter().next().expect("syn-ack");
    let srv_seq = syn_ack.seq.wrapping_add(1);

    let ack = seg_ack(pair, 1001, srv_seq, 4096, &[]);
    h.feed(pair, &ack);
    h.now = Duration::from_secs(2);
    h.poll();
    assert!(tcp_frames(&h.drain()).is_empty(), "SYN-ACK timer must be cleared by handshake ACK");

    h.event(TcpEvent::Data { key, data: Bytes::from_static(b"hello") });
    h.poll();
    let frames = tcp_frames(&h.drain());
    assert!(frames.iter().any(|t| t.payload == b"hello" && t.seq == srv_seq));
}

#[test]
fn fin_only_retransmit_and_fin_wait2_ignore_further_downlink() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50103);
    let (key, syn_ack) = h.open_flow(pair, 1000, 4096, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);

    h.event(TcpEvent::Eof { key });
    h.poll();
    let fin_frames = tcp_frames(&h.drain());
    assert!(fin_frames.iter().any(|t| t.fin && t.seq == srv_seq && t.payload.is_empty()));

    h.now = Duration::from_secs(2);
    h.poll();
    let retx = tcp_frames(&h.drain());
    assert!(retx.iter().any(|t| t.fin && t.seq == srv_seq && t.payload.is_empty()));

    let fin_ack = seg_ack(pair, 1001, srv_seq.wrapping_add(1), 4096, &[]);
    h.feed(pair, &fin_ack);
    h.event(TcpEvent::Data { key, data: Bytes::from_static(b"late") });
    h.now = Duration::from_secs(4);
    h.poll();
    assert!(tcp_frames(&h.drain()).is_empty());
}

#[test]
fn defers_standalone_fin_at_zero_window_and_probes_until_open() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50104);
    let (key, syn_ack) = h.open_flow(pair, 1000, 0, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);

    h.event(TcpEvent::Eof { key });
    h.poll();
    assert!(tcp_frames(&h.drain()).is_empty(), "FIN must not be sent at zero window");

    h.now = Duration::from_secs(2);
    h.poll();
    let probes = tcp_frames(&h.drain());
    assert!(
        probes.iter().any(|t| !t.fin && t.payload.is_empty() && t.seq == srv_seq.wrapping_sub(1)),
        "expected zero-window persist probe for pending FIN"
    );

    let open_wnd = seg_ack(pair, 1001, srv_seq, 1, &[]);
    h.feed(pair, &open_wnd);
    h.poll();
    let fins = tcp_frames(&h.drain());
    assert!(fins.iter().any(|t| t.fin && t.seq == srv_seq && t.payload.is_empty()));
}

#[test]
fn defers_piggybacked_fin_when_data_fills_exact_window() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50105);
    let (key, syn_ack) = h.open_flow(pair, 1000, 10, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);

    h.event(TcpEvent::Data { key, data: Bytes::from_static(b"0123456789") });
    h.event(TcpEvent::Eof { key });
    h.poll();
    let frames = tcp_frames(&h.drain());
    assert!(
        frames.iter().any(|t| t.payload == b"0123456789" && !t.fin && t.seq == srv_seq),
        "FIN must not piggyback when data fills the entire window"
    );

    let ack_data = seg_ack(pair, 1001, srv_seq.wrapping_add(10), 1, &[]);
    h.feed(pair, &ack_data);
    h.poll();
    let fins = tcp_frames(&h.drain());
    assert!(
        fins.iter().any(|t| t.fin && t.seq == srv_seq.wrapping_add(10) && t.payload.is_empty())
    );
}

#[test]
fn syn_ack_timeout_reinitializes_first_data_rto_to_three_seconds() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50106);
    let syn = seg_syn(pair, 1000, 4096);
    h.feed(pair, &syn);
    let key = match h.drain().as_slice() {
        [HostAction::Tcp(TcpAction::Connect { key, .. })] => *key,
        other => panic!("expected Connect, got {other:?}"),
    };
    h.event(TcpEvent::ConnectFinished { key, result: TcpConnectResult::Connected });
    let syn_ack = tcp_frames(&h.drain()).into_iter().next().expect("syn-ack");
    let srv_seq = syn_ack.seq.wrapping_add(1);

    h.now = Duration::from_secs(1);
    h.poll();
    assert!(tcp_frames(&h.drain()).iter().any(|t| t.syn && t.ack.is_some()));

    let ack = seg_ack(pair, 1001, srv_seq, 4096, &[]);
    h.feed(pair, &ack);
    h.event(TcpEvent::Data { key, data: Bytes::from_static(b"data") });
    h.poll();
    assert!(tcp_frames(&h.drain()).iter().any(|t| t.payload == b"data"));

    // RFC 6298 section 5.7: data RTO must not fire at +2 s, and must fire at +3 s.
    h.now = Duration::from_secs(3);
    h.poll();
    assert!(tcp_frames(&h.drain()).is_empty());

    h.now = Duration::from_secs(4);
    h.poll();
    assert!(tcp_frames(&h.drain()).iter().any(|t| t.payload == b"data" && t.seq == srv_seq));
}

#[test]
fn honors_tiny_advertised_mss_on_wire_frames() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50107);
    let (key, _) = h.open_flow(pair, 1000, 4096, &TcpOptions::default().mss(48));

    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xab; 120]) });
    h.poll();
    let frames = tcp_frames(&h.drain());
    let data_frames: Vec<_> = frames.iter().filter(|t| !t.payload.is_empty()).collect();
    assert_eq!(data_frames.len(), 3);
    assert!(data_frames.iter().all(|t| t.payload.len() <= 48));
    let total: usize = data_frames.iter().map(|t| t.payload.len()).sum();
    assert_eq!(total, 120);
}

#[test]
fn timeout_recovery_partial_ack_honors_zero_and_exact_window_for_unacked_fin() {
    for (label, partial_ack_len, peer_wnd, expected_data_lens) in [
        ("zero_window_standalone_fin", 60u32, 0u16, &[][..]),
        ("exact_window_no_piggy_fin", 48, 12, &[12][..]),
    ] {
        let mut h = ProxyHarness::new();
        let pair = test_pair(50108);
        let (key, syn_ack) = h.open_flow(pair, 1000, 4096, &TcpOptions::default().mss(48));
        let srv_seq = syn_ack.seq.wrapping_add(1);

        // Send > 1 MSS (60 B = 48 B + 12 B) + FIN so the first RTO retransmits only
        // the first 48 B, leaving [48..60 + FIN) queued in AfterTimeout recovery.
        h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xab; 60]) });
        h.event(TcpEvent::Eof { key });
        h.poll();
        assert!(tcp_frames(&h.drain()).iter().any(|t| t.fin), "{label}: initial FIN");

        h.now = Duration::from_secs(2);
        h.poll();
        let rto_frames = tcp_frames(&h.drain());
        assert!(rto_frames.iter().any(|t| t.payload.len() == 48 && !t.fin), "{label}: RTO 1 MSS");

        // Partial ACK during AfterTimeout recovery must respect peer_wnd for FIN.
        let partial_ack = seg_ack(pair, 1001, srv_seq.wrapping_add(partial_ack_len), peer_wnd, &[]);
        h.feed(pair, &partial_ack);
        h.poll();
        let frames = tcp_frames(&h.drain());
        assert!(
            frames.iter().all(|t| !t.fin),
            "{label}: FIN must not be retransmitted past peer_wnd={peer_wnd}: {frames:?}"
        );
        let data_lens: Vec<usize> =
            frames.iter().filter(|t| !t.payload.is_empty()).map(|t| t.payload.len()).collect();
        assert_eq!(data_lens, expected_data_lens, "{label}: data lens mismatch");
    }
}

#[test]
fn reassembly_queue_preserves_subsumed_segments_when_cap_rejects_insert() {
    let mut q = ReassemblyQueue::default();
    let keep_len = 16usize;
    let pos = |n| StreamPos::default().add_usize(n);
    assert!(q.insert(pos(10), Bytes::from(vec![0x11; keep_len])));
    let fill = TCP_BUFFER_SIZE - keep_len - 8;
    assert!(q.insert(pos(1000), Bytes::from(vec![0x22; fill])));
    assert_eq!(q.bytes(), TCP_BUFFER_SIZE - 8);

    // Subsumes [10..26) (16 B) while attempting to insert 64 B -> net +48 B > 8 B free.
    assert!(!q.insert(pos(0), Bytes::from(vec![0x33; 64])));
    assert_eq!(q.bytes(), TCP_BUFFER_SIZE - 8);
    assert_eq!(q.pop_next_contiguous(pos(10)), Some(Bytes::from(vec![0x11; keep_len])));
}

#[test]
fn keepalive_probe_with_stale_ack_does_not_refresh_liveness() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50109);
    let (key, syn_ack) = h.open_flow(pair, 1000, 4096, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);

    h.event(TcpEvent::Data { key, data: Bytes::from_static(b"0123456789") });
    h.poll();
    let _ = h.drain();
    let ack_data = seg_ack(pair, 1001, srv_seq.wrapping_add(10), 4096, &[]);
    h.feed(pair, &ack_data);
    let _ = h.drain();

    // Probe at seq = rcv_nxt - 1 carrying stale ack < SND.UNA still triggers an
    // ACK, but must not extend the idle deadline beyond t = 240 s.
    h.now = Duration::from_secs(200);
    let stale_probe = seg_ack(pair, 1000, srv_seq, 4096, &[]);
    h.feed(pair, &stale_probe);
    h.poll();
    let frames = tcp_frames(&h.drain());
    assert!(
        frames.iter().any(|t| !t.syn
            && !t.fin
            && !t.rst
            && t.payload.is_empty()
            && t.seq == srv_seq.wrapping_add(10)
            && t.ack == Some(1001)),
        "expected in-window challenge ACK not swallowed by keepalive probe: {frames:?}"
    );

    h.now = Duration::from_secs(240);
    h.poll();
    let actions = h.drain();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, HostAction::Tcp(TcpAction::Close { key: k }) if *k == key)),
        "stale-ACK probe must not prevent idle timeout: {actions:?}"
    );
}

#[test]
fn tiny_mss_downlink_burst_is_capped_by_max_segments_in_flight() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(50110);
    let (key, _syn_ack) = h.open_flow(pair, 1000, u16::MAX, &TcpOptions::default().mss(1));

    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xab; TCP_CHUNK_SIZE]) });
    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xcd; TCP_CHUNK_SIZE]) });
    h.poll();
    let mut max_burst = 0usize;
    for _ in 0..300 {
        let frames = tcp_frames(&h.drain());
        let data_frames: Vec<_> = frames.iter().filter(|t| !t.payload.is_empty()).collect();
        max_burst = max_burst.max(data_frames.len());
        let Some(last) = data_frames.last() else {
            break;
        };
        let ack_pos = last.seq.wrapping_add(last.payload.len() as u32);
        let ack = seg_ack(pair, 1001, ack_pos, u16::MAX, &[]);
        h.feed(pair, &ack);
        h.poll();
    }
    assert_eq!(max_burst, MAX_SEGMENTS_IN_FLIGHT);
}

#[test]
fn syn_received_sessions_count_against_pending_connect_cap() {
    let mut h = ProxyHarness::new();
    for i in 0..MAX_PENDING_CONNECTS {
        let pair = test_pair(51000 + i as u16);
        let syn = seg_syn(pair, 1000, 4096);
        h.feed(pair, &syn);
        let key = h
            .drain()
            .into_iter()
            .find_map(|a| match a {
                HostAction::Tcp(TcpAction::Connect { key, .. }) => Some(key),
                _ => None,
            })
            .expect("connect");
        h.event(TcpEvent::ConnectFinished { key, result: TcpConnectResult::Connected });
        let actions = h.drain();
        assert!(
            actions
                .iter()
                .all(|a| !matches!(a, HostAction::Tcp(TcpAction::GrantReadCredits { .. }))),
            "SynReceived must not grant read credits"
        );
    }
    let extra = test_pair(52000);
    let syn = seg_syn(extra, 1000, 4096);
    h.feed(extra, &syn);
    let actions = h.drain();
    assert!(has_tcp_rst(&actions), "SYN beyond pending-handshake cap must RST");
    assert!(
        actions.iter().all(|a| !matches!(a, HostAction::Tcp(TcpAction::Connect { .. }))),
        "SYN beyond pending-handshake cap must not emit Connect"
    );
}

#[test]
fn host_reset_in_time_wait_closes_without_emitting_wire_rst() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(52001);
    let (key, syn_ack) = h.open_flow(pair, 1000, 4096, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);

    // Complete 4-way FIN/ACK close into TimeWait.
    h.event(TcpEvent::Eof { key });
    h.poll();
    let _ = h.drain();
    let guest_fin = build_tcp_segment(
        pair,
        &SegmentSpec {
            seq: 1001,
            ack: Some(srv_seq.wrapping_add(1)),
            flags: TCP_FLAG_FIN | TCP_FLAG_ACK,
            window: 4096,
            options: &[],
            payload: &[],
        },
    );
    h.feed(pair, &guest_fin);
    h.poll();
    let _ = h.drain();

    h.event(TcpEvent::Reset { key });
    let actions = h.drain();
    assert!(!has_tcp_rst(&actions), "terminal TimeWait must not emit spurious RST");
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, HostAction::Tcp(TcpAction::Close { key: k }) if *k == key)),
        "Reset in TimeWait must still emit Close"
    );
}

#[test]
fn deferred_syn_refusal_acks_syn_payload_length() {
    let mut h = ProxyHarness::new();
    let key = h.feed_tfo_syn(52002);
    h.event(TcpEvent::ConnectFinished { key, result: TcpConnectResult::Failed });
    let rsts: Vec<_> = tcp_frames(&h.drain()).into_iter().filter(|t| t.rst).collect();
    assert_eq!(rsts.len(), 1);
    // SYN (1) + "fast" (4) = 5 -> RST ACK must be 1005.
    assert_eq!(rsts[0].ack, Some(1005));
}

#[test]
fn pending_syn_timeout_acks_syn_payload_length() {
    let mut h = ProxyHarness::new();
    let _ = h.feed_tfo_syn(52003);
    h.now += TCP_HANDSHAKE_TIMEOUT;
    h.poll();
    let rsts: Vec<_> = tcp_frames(&h.drain()).into_iter().filter(|t| t.rst).collect();
    assert_eq!(rsts.len(), 1);
    // SYN (1) + "fast" (4) = 5 -> RST ACK must be 1005.
    assert_eq!(rsts[0].ack, Some(1005));
}

#[test]
fn partial_ack_during_rto_recovery_preserves_backoff() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(52004);
    let (key, syn_ack) = h.open_flow(pair, 1000, 16_384, &TcpOptions::default().mss(536));
    let srv_seq = syn_ack.seq.wrapping_add(1);

    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xab; 536 * 3]) });
    h.poll();
    let _ = h.drain();

    // First RTO at t=1 s doubles RTO to 2 s and enters AfterTimeout recovery.
    h.now = Duration::from_secs(1);
    h.poll();
    assert!(!tcp_frames(&h.drain()).is_empty(), "expected first RTO retransmit");

    // Partial ACK covering only segment 1 (not recover = 3*536) must keep 2 s backoff.
    h.now = Duration::from_millis(1200);
    let partial_ack = seg_ack(pair, 1001, srv_seq.wrapping_add(536), 16_384, &[]);
    h.feed(pair, &partial_ack);
    h.poll();
    let _ = h.drain();

    // At +1 s (2200 ms), unbacked 1 s RTO would fire prematurely; backed-off 2 s RTO must not.
    h.now = Duration::from_millis(2200);
    h.poll();
    assert!(
        tcp_frames(&h.drain()).is_empty(),
        "partial ACK during RTO recovery must not reset RTO backoff back to 1 s"
    );

    // At +2 s (3200 ms), the backed-off 2 s RTO fires.
    h.now = Duration::from_millis(3200);
    h.poll();
    assert!(!tcp_frames(&h.drain()).is_empty(), "expected backed-off 2 s RTO retransmit");
}

#[test]
fn host_reset_in_syn_received_acknowledges_guest_syn() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(52005);
    let (key, syn_ack) = h.open_syn_received(pair, 1000, 4096, &TcpOptions::default());

    h.event(TcpEvent::Reset { key });
    let actions = h.drain();
    let rsts = tcp_frames(&actions);
    assert_eq!(rsts.len(), 1);
    assert!(rsts[0].rst);
    assert_eq!(rsts[0].seq, syn_ack.seq.wrapping_add(1));
    assert_eq!(rsts[0].ack, Some(1001));
    assert!(actions.contains(&HostAction::Tcp(TcpAction::Close { key })));
}

#[test]
fn unexpected_syn_ack_in_syn_received_emits_challenge_ack_without_reset() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(52006);
    let (_key, syn_ack) = h.open_syn_received(pair, 1000, 4096, &TcpOptions::default());
    let srv_nxt = syn_ack.seq.wrapping_add(1);
    let oow_seq = 1001u32.wrapping_add(0x4000_0000);

    for (label, seq, ack) in [
        ("oow_bad_ack", oow_seq, srv_nxt.wrapping_add(7)),
        ("oow_matching_ack", oow_seq, srv_nxt),
        ("in_window_matching_ack", 1001, srv_nxt),
        ("in_window_bad_ack", 1001, srv_nxt.wrapping_add(7)),
    ] {
        let seg = build_tcp_segment(
            pair,
            &SegmentSpec {
                seq,
                ack: Some(ack),
                flags: TCP_FLAG_SYN | TCP_FLAG_ACK,
                window: 4096,
                options: &[],
                payload: &[],
            },
        );
        h.feed(pair, &seg);
        h.poll();
        let actions = h.drain();
        assert!(
            !actions.iter().any(|a| matches!(a, HostAction::Tcp(TcpAction::Close { .. }))),
            "{label}: unexpected Close"
        );
        let frames = tcp_frames(&actions);
        assert_eq!(frames.len(), 1, "{label}: expected single challenge ACK, got {frames:?}");
        assert!(!frames[0].rst && !frames[0].syn, "{label}: expected ACK, got {:?}", frames[0]);
        assert_eq!(frames[0].seq, srv_nxt, "{label}");
        assert_eq!(frames[0].ack, Some(1001), "{label}");
    }
}

#[test]
fn full_recovery_ack_after_rto_retains_backoff_until_rtt_sample() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(52007);
    let (key, syn_ack) = h.open_flow(pair, 1000, 16_384, &TcpOptions::default().mss(536));
    let srv_seq = syn_ack.seq.wrapping_add(1);

    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xab; 536]) });
    h.poll();
    let _ = h.drain();

    // RTO at t = 1 s doubles backoff to 2 s and clears the RTT sample.
    h.now = Duration::from_secs(1);
    h.poll();
    assert!(!tcp_frames(&h.drain()).is_empty());

    // Full ACK of the retransmitted segment has no unambiguous RTT sample: keep 2 s RTO.
    h.now = Duration::from_millis(1200);
    let full_ack = seg_ack(pair, 1001, srv_seq.wrapping_add(536), 16_384, &[]);
    h.feed(pair, &full_ack);
    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xcd; 536]) });
    h.poll();
    assert!(!tcp_frames(&h.drain()).is_empty());

    h.now = Duration::from_millis(2200);
    h.poll();
    assert!(
        tcp_frames(&h.drain()).is_empty(),
        "full ACK of retransmitted segment must keep 2 s backed-off RTO"
    );

    // Clean RTT sample (1000 ms) on fresh data resets backoff (base RTO 1125 ms vs 2250 ms backed off).
    let fresh_ack = seg_ack(pair, 1001, srv_seq.wrapping_add(1072), 16_384, &[]);
    h.feed(pair, &fresh_ack);
    h.event(TcpEvent::Data { key, data: Bytes::from(vec![0xef; 536]) });
    h.poll();
    assert!(!tcp_frames(&h.drain()).is_empty());

    h.now = Duration::from_millis(3400);
    h.poll();
    assert!(!tcp_frames(&h.drain()).is_empty(), "measured RTT sample must reset backoff");
}

#[test]
fn duplicate_syn_in_syn_received_rearms_rto_without_extending_handshake_timeout() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(52008);
    let (key, _syn_ack) = h.open_syn_received(pair, 1000, 4096, &TcpOptions::default());

    h.now = Duration::from_millis(800);
    let dup_syn = seg_syn(pair, 1000, 4096);
    h.feed(pair, &dup_syn);
    h.poll();
    assert!(tcp_frames(&h.drain()).iter().any(|t| t.syn && t.ack.is_some()));

    // Rearmed RTO from t=800 ms must not double-retransmit at t=1000 ms, and must fire at t=1800 ms.
    h.now = Duration::from_secs(1);
    h.poll();
    assert!(tcp_frames(&h.drain()).is_empty());
    h.now = Duration::from_millis(1800);
    h.poll();
    assert!(tcp_frames(&h.drain()).iter().any(|t| t.syn && t.ack.is_some()));

    // Absolute 75 s handshake timeout must still fire at t=75 s.
    h.now = TCP_HANDSHAKE_TIMEOUT;
    h.poll();
    assert!(h.drain().contains(&HostAction::Tcp(TcpAction::Close { key })));
}

#[test]
fn hole_before_fin_does_not_advance_ack_until_filled() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(52009);
    let (key, syn_ack) = h.open_flow(pair, 1000, 4096, &TcpOptions::default());
    let srv_seq = syn_ack.seq.wrapping_add(1);

    let ooo_fin = seg_fin(pair, 1006, srv_seq, 4096, b"tail");
    h.feed(pair, &ooo_fin);
    h.poll();
    let frames = tcp_frames(&h.drain());
    assert!(frames.iter().all(|t| t.ack == Some(1001)), "FIN behind hole must not advance ACK");

    let fill = seg_ack(pair, 1001, srv_seq, 4096, b"head!");
    h.feed(pair, &fill);
    h.poll();
    let actions = h.drain();
    assert_eq!(tcp_data_sent(&actions), b"head!tail");
    assert!(actions.contains(&HostAction::Tcp(TcpAction::ShutdownWrite { key })));
    assert!(tcp_frames(&actions).iter().any(|t| t.ack == Some(1011)));
}

#[test]
fn outbound_ipv4_tcp_frames_stamp_nonzero_distinct_ids_from_tx_slab() {
    let mut h = ProxyHarness::new();
    let pair = test_pair(52010);
    let syn = seg_syn(pair, 1000, 0);
    h.feed(pair, &syn);
    let key = match h.drain().as_slice() {
        [HostAction::Tcp(TcpAction::Connect { key, .. })] => *key,
        other => panic!("expected Connect, got {other:?}"),
    };
    h.event(TcpEvent::ConnectFinished { key, result: TcpConnectResult::Connected });
    let syn_ack_actions = h.drain();
    let syn_ack_frame = match syn_ack_actions.as_slice() {
        [HostAction::SendGuestFrame(frame)] => frame,
        other => panic!("expected single SYN-ACK frame, got {other:?}"),
    };
    let srv_seq = ParsedTcp::parse(syn_ack_frame).expect("syn-ack").seq.wrapping_add(1);
    h.feed(pair, &seg_ack(pair, 1001, srv_seq, 4096, &[]));
    let _ = h.drain();
    h.event(TcpEvent::Data { key, data: Bytes::from_static(b"hello") });
    h.poll();
    let data_actions = h.drain();
    let data_frame = data_actions
        .iter()
        .find_map(|a| match a {
            HostAction::SendGuestFrame(frame) => Some(frame),
            _ => None,
        })
        .expect("data frame");

    let parse_v4_id = |frame: &[u8]| {
        let (_, ep) = netsim_packets::EthernetFrame::parse(frame).expect("eth");
        let ip = netsim_packets::Ipv4Packet::parse(ep).expect("ipv4");
        assert!(ip.verify_checksum(), "pre-stamped IPv4 checksum must be valid");
        ip.header.identification.get()
    };
    let id1 = parse_v4_id(syn_ack_frame);
    let id2 = parse_v4_id(data_frame);
    assert_ne!(id1, 0);
    assert_ne!(id2, 0);
    assert_ne!(id1, id2);
}
