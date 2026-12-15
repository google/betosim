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

//! Opt-in Wi-Fi RX packet-path microbenchmarks for `Medium::resolve_tx_packet`
//! and `SharedKeyStore` (b/593582405, b/585367564).
//!
//! Skipped during default test runs; execute explicitly via
//! `scripts/wifi_rx_bench.py` or with `--ignored --nocapture --test-threads=1`.

use std::{
    hint::black_box,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ap_actor::{ApActor, ApConfig, DownlinkPortAction, SharedKeyStore};
use bytes::Bytes;
use netsim_packets::{FrameDirection, Ieee80211, MacAddress};
use wifi::{DebugArgs, Medium, WifiStats, create_hwsim_msg_from_frame};
use wifi_actor::{SharedKeyStoreAdapter, WifiMedium};

const BSSID: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x01, 0x00];
const STA_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x01, 0x01];
const HWSIM_ADDR: [u8; 6] = [0x42, 0x00, 0x00, 0x00, 0x01, 0x01];
const PEER_DST: [u8; 6] = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
const TEMPORAL_KEY: [u8; 16] = [0x11; 16];
const CHANNEL_1_FREQ_MHZ: u32 = 2412;
const ETH_HEADER_LEN: usize = 14;
const ETHERTYPE_IPV4: [u8; 2] = [0x08, 0x00];
const PAYLOAD_FILL_BYTE: u8 = 0x5a;
const RING_LEN: usize = 64;
const WARMUP_ITERS: usize = 2_000;
const DEFAULT_BENCH_ITERS: usize = 15_000;
const SMALL_PAYLOAD_BYTES: usize = 64;
const MTU_PAYLOAD_BYTES: usize = 1_460;
const CHIP_ID: u32 = 1;
const DOWNLINK_SEQ: u16 = 1;
const AP_PASSPHRASE: &str = "password123";

#[derive(Clone, Copy, PartialEq, Eq)]
enum SecurityMode {
    Open,
    Wpa2,
}

fn build_eth_ipv4(dst: [u8; 6], src: [u8; 6], payload_len: usize, seq: u16) -> Vec<u8> {
    let mut eth = Vec::with_capacity(ETH_HEADER_LEN + payload_len);
    eth.extend_from_slice(&dst);
    eth.extend_from_slice(&src);
    eth.extend_from_slice(&ETHERTYPE_IPV4);
    eth.resize(ETH_HEADER_LEN + payload_len, PAYLOAD_FILL_BYTE);
    if let Some(seq_slot) = eth.get_mut(ETH_HEADER_LEN..ETH_HEADER_LEN + 2) {
        seq_slot.copy_from_slice(&seq.to_be_bytes());
    }
    eth
}

fn build_uplink_ring(mode: SecurityMode, payload_len: usize) -> (Vec<Bytes>, Ieee80211) {
    let bssid = MacAddress::new(BSSID);
    let hwsim = MacAddress::new(HWSIM_ADDR);
    let enc_store = (mode == SecurityMode::Wpa2).then(|| {
        let peer = MacAddress::new(PEER_DST);
        let store = SharedKeyStore::new();
        store.add_bssid(bssid);
        store.set_station_bssid(peer, bssid);
        store.add_session(peer, TEMPORAL_KEY.to_vec());
        store
    });

    let mut sample = None;
    let ring = (0..RING_LEN)
        .map(|i| {
            let seq = u16::try_from(i).expect("ring index fits in u16");
            let eth = build_eth_ipv4(PEER_DST, STA_MAC, payload_len, seq);
            let mut frame =
                Ieee80211::from_ieee8023(&Bytes::from(eth), bssid, FrameDirection::ToAp, seq)
                    .expect("build ToAp Ieee80211");
            if let Some(store) = &enc_store {
                let encrypted = store.try_encrypt(&frame).expect("CCMP encrypt ToAp frame");
                frame = Ieee80211::decode(&encrypted).expect("decode protected ToAp frame");
                assert!(frame.needs_decryption());
            }
            let msg = create_hwsim_msg_from_frame(&frame, &bssid, CHANNEL_1_FREQ_MHZ, Some(&hwsim))
                .expect("wrap HwsimMsg");
            sample.get_or_insert(frame);
            Bytes::from(msg.encode_to_vec().expect("encode HwsimMsg"))
        })
        .collect();
    (ring, sample.expect("ring has at least one frame"))
}

fn build_downlink_ieee(payload_len: usize) -> Ieee80211 {
    let eth = build_eth_ipv4(STA_MAC, PEER_DST, payload_len, DOWNLINK_SEQ);
    Ieee80211::from_ieee8023(
        &Bytes::from(eth),
        MacAddress::new(BSSID),
        FrameDirection::FromAp,
        DOWNLINK_SEQ,
    )
    .expect("build FromAp Ieee80211")
}

fn setup_medium(mode: SecurityMode) -> (Arc<SharedKeyStore>, WifiMedium) {
    let bssid = MacAddress::new(BSSID);
    let sta = MacAddress::new(STA_MAC);
    let hwsim = MacAddress::new(HWSIM_ADDR);
    let key_store = Arc::new(SharedKeyStore::new());
    key_store.add_bssid(bssid);

    match mode {
        SecurityMode::Wpa2 => {
            key_store.set_station_bssid(sta, bssid);
            key_store.add_session(sta, TEMPORAL_KEY.to_vec());
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            rt.block_on(async {
                let (ap_runner, ap_client) = ap_actor::new();
                let handle = tokio::spawn(ap_runner.run(ApActor::new(key_store.clone())));
                ap_client
                    .create_ap(
                        Some(CHIP_ID),
                        ApConfig {
                            bssid,
                            wpa_passphrase: Some(AP_PASSPHRASE.to_string()),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("create WPA2 AP");
                drop(ap_client);
                handle.abort();
                let _ = handle.await;
            });
            assert!(key_store.requires_controlled_port(&bssid));
            assert!(!key_store.is_uplink_port_blocked(&sta, &bssid));
        }
        SecurityMode::Open => assert!(!key_store.requires_controlled_port(&bssid)),
    }
    assert_eq!(key_store.get_station_bssid(&hwsim), None);

    let stats = WifiStats::new();
    let mut medium = Medium::new(
        SharedKeyStoreAdapter(key_store.clone()),
        stats,
        Arc::new(DebugArgs::default()),
    );
    medium.add(CHIP_ID);
    (key_store, medium)
}

fn warmup_uplink_ring(
    mode: SecurityMode,
    payload_len: usize,
) -> (Arc<SharedKeyStore>, WifiMedium, Vec<Bytes>) {
    let (key_store, mut medium) = setup_medium(mode);
    let (ring, sample) = build_uplink_ring(mode, payload_len);
    if mode == SecurityMode::Wpa2 {
        assert!(key_store.try_decrypt(&sample).is_some(), "medium failed to decrypt WPA2 sample");
    }

    for i in 0..WARMUP_ITERS {
        let pkt = &ring[i % RING_LEN];
        black_box(
            medium
                .resolve_tx_packet(CHIP_ID, black_box(pkt), Duration::ZERO)
                .expect("warmup resolve"),
        );
    }

    let bssid = MacAddress::new(BSSID);
    assert_eq!(key_store.get_station_bssid(&MacAddress::new(STA_MAC)), Some(bssid));
    assert_eq!(key_store.get_station_bssid(&MacAddress::new(HWSIM_ADDR)), Some(bssid));
    (key_store, medium, ring)
}

fn time_uplink_loop(medium: &mut WifiMedium, ring: &[Bytes], iters: usize) -> f64 {
    let start = Instant::now();
    for i in 0..iters {
        let pkt = &ring[i % RING_LEN];
        black_box(
            medium
                .resolve_tx_packet(CHIP_ID, black_box(pkt), Duration::ZERO)
                .expect("timed resolve"),
        );
    }
    start.elapsed().as_secs_f64() * 1e9 / (iters as f64)
}

fn bench_single_thread(name: &str, mode: SecurityMode, payload_len: usize, iters: usize) {
    let (_key_store, mut medium, ring) = warmup_uplink_ring(mode, payload_len);
    let ns_per_pkt = time_uplink_loop(&mut medium, &ring, iters);
    println!("METRIC\t{name}\tns_per_pkt\t{ns_per_pkt:.2}");
}

fn bench_duplex(name: &str, mode: SecurityMode, payload_len: usize, iters: usize) {
    let (key_store, mut medium, ring) = warmup_uplink_ring(mode, payload_len);
    let dl_ieee = build_downlink_ieee(payload_len);
    let (bssid, sta, hwsim) =
        (MacAddress::new(BSSID), MacAddress::new(STA_MAC), MacAddress::new(HWSIM_ADDR));
    assert!(matches!(
        key_store.gate_downlink_frame(sta, &bssid, &dl_ieee),
        DownlinkPortAction::Deliver(_)
    ));
    if mode == SecurityMode::Wpa2 {
        assert!(key_store.try_encrypt(&dl_ieee).is_some());
    }

    let barrier = Arc::new(Barrier::new(2));
    let running = Arc::new(AtomicBool::new(true));
    let (ks_dl, barrier_dl, running_dl) = (key_store.clone(), barrier.clone(), running.clone());
    let reader = thread::spawn(move || {
        barrier_dl.wait();
        let dl_start = Instant::now();
        let mut ops: u64 = 0;
        while running_dl.load(Ordering::Relaxed) {
            assert_eq!(ks_dl.get_station_bssid(black_box(&hwsim)), Some(bssid));
            assert!(matches!(
                ks_dl.gate_downlink_frame(sta, &bssid, black_box(&dl_ieee)),
                DownlinkPortAction::Deliver(_)
            ));
            if mode == SecurityMode::Wpa2 {
                black_box(ks_dl.try_encrypt(black_box(&dl_ieee)).expect("dl try_encrypt"));
            }
            ops += 1;
        }
        (ops, dl_start.elapsed())
    });

    barrier.wait();
    let ns_per_pkt = time_uplink_loop(&mut medium, &ring, iters);
    running.store(false, Ordering::Relaxed);
    let (dl_ops, dl_elapsed) = reader.join().expect("join downlink reader");

    let dl_kops = (dl_ops as f64) / dl_elapsed.as_secs_f64().max(f64::MIN_POSITIVE) / 1e3;
    println!("METRIC\t{name}\tns_per_pkt\t{ns_per_pkt:.2}");
    println!("METRIC\t{name}_dl_kops\tkops\t{dl_kops:.2}");
}

fn bench_iters_from_env() -> usize {
    let Ok(raw) = std::env::var("BENCH_ITERS") else {
        return DEFAULT_BENCH_ITERS;
    };
    raw.parse().ok().filter(|&n| n > 0).expect("BENCH_ITERS must be a positive integer")
}

// Opt-in performance microbenchmark (b/593582405, b/585367564), not a disabled
// regression test. Skipped in default test runs; run explicitly via
// `scripts/wifi_rx_bench.py` or with `--ignored --nocapture --test-threads=1`.
#[test]
#[ignore = "opt-in Wi-Fi RX performance benchmark (b/593582405); run via scripts/wifi_rx_bench.py"]
fn run_rx_packet_path_benchmarks() {
    let iters = bench_iters_from_env();
    bench_single_thread("open_64b", SecurityMode::Open, SMALL_PAYLOAD_BYTES, iters);
    bench_single_thread("open_1460b", SecurityMode::Open, MTU_PAYLOAD_BYTES, iters);
    bench_single_thread("wpa2_64b", SecurityMode::Wpa2, SMALL_PAYLOAD_BYTES, iters);
    bench_single_thread("wpa2_1460b", SecurityMode::Wpa2, MTU_PAYLOAD_BYTES, iters);
    bench_duplex("duplex_open_64b", SecurityMode::Open, SMALL_PAYLOAD_BYTES, iters);
    bench_duplex("duplex_wpa2_64b", SecurityMode::Wpa2, SMALL_PAYLOAD_BYTES, iters);
}
