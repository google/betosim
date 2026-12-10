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

use netsim_model::Position;
use netsim_packets::{HwsimCmd, HwsimMsg};
use wifi_actor::pmsr_testing::{
    STATUS_SUCCESS, build_abort_pmsr_bytes, build_start_pmsr_bytes, decode_report_pmsr_single_peer,
};

use crate::world;

// Scenario: WifiActor intercepts HWSIM_CMD_START_PMSR and reports 3D distance and RTT
#[tokio::test]
async fn test_pmsr_interception() {
    let mut world = world::World::new().await;

    // Given two active chips positioned 13.0 m apart in 3D space (3, 4, 12)
    world.given_a_chip(1).await;
    world.given_a_chip(2).await;
    world.then_chip_receives_tx_nack(0).await;
    world.then_chip_receives_tx_nack(1).await;
    world.given_chip_position(0, Position { x: 0.0, y: 0.0, z: 0.0 }).await;
    world.given_chip_position(1, Position { x: 3.0, y: 4.0, z: 12.0 }).await;
    world.when_chip_rx_is_drained(0).await;
    world.when_chip_rx_is_drained(1).await;

    let initiator_mac = world.chips[0].mac;
    let responder_mac = world.chips[1].mac;
    let chip1 = &mut world.chips[0];

    // When the first chip sends a kernel-format HWSIM_CMD_START_PMSR targeting chip 2
    chip1.sink_tx.send(build_start_pmsr_bytes(initiator_mac, responder_mac)).await.unwrap();

    // Then the Wifi Actor intercepts it and immediately returns a REPORT_PMSR
    // message natively
    let mut resp_msg = None;
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(1));
    tokio::pin!(timeout);
    loop {
        tokio::select! {
            res = chip1.stream_rx.recv() => {
                let resp_bytes = res.expect("Stream closed");
                let msg = HwsimMsg::decode_full(&resp_bytes).unwrap();
                if msg.hwsim_hdr.hwsim_cmd == HwsimCmd::ReportPmsr {
                    resp_msg = Some(msg);
                    break;
                }
            }
            _ = &mut timeout => {
                panic!("Timeout waiting for PMSR response");
            }
        }
    }
    let resp_msg = resp_msg.unwrap();
    assert_eq!(resp_msg.hwsim_hdr.hwsim_cmd, HwsimCmd::ReportPmsr);

    let (tx, peer) = decode_report_pmsr_single_peer(&resp_msg);
    assert_eq!(tx, initiator_mac);
    assert_eq!(peer.addr, responder_mac);
    assert_eq!(peer.status, STATUS_SUCCESS);
    assert!(peer.is_final);
    assert_eq!(peer.dist_mm, Some(13_000));
    // 13.0 m round-trip at c = 299,792,458 m/s is 86,727 ps.
    assert_eq!(peer.rtt_ps, Some(86_727));
}

// Scenario: WifiActor ignores HWSIM_CMD_ABORT_PMSR without replying or recording client errors
#[tokio::test]
async fn test_abort_pmsr_is_silent_noop() {
    let mut world = world::World::new().await;

    // Given an active chip with baseline global stats captured
    world.given_a_chip(1).await;
    world.then_chip_receives_tx_nack(0).await;
    world.when_chip_rx_is_drained(0).await;
    world.when_global_stats_are_captured().await;

    // When the chip sends ABORT_PMSR followed by START_PMSR as an ordered FIFO barrier
    let mac = world.chips[0].mac;
    world.chips[0].sink_tx.send(build_abort_pmsr_bytes(mac)).await.unwrap();
    world.chips[0].sink_tx.send(build_start_pmsr_bytes(mac, mac)).await.unwrap();

    // Then ABORT_PMSR emits no frame before REPORT_PMSR and records zero client errors
    let raw =
        tokio::time::timeout(std::time::Duration::from_secs(1), world.chips[0].stream_rx.recv())
            .await
            .expect("Timeout waiting for PMSR barrier response")
            .expect("Stream closed");
    let msg = HwsimMsg::decode_full(&raw).unwrap();
    assert_eq!(msg.hwsim_hdr.hwsim_cmd, HwsimCmd::ReportPmsr);
    world.then_client_errors_increased_by(0).await;
}
