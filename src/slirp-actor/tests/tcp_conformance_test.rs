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

//! Integration Tests: Backend-Agnostic TCP Wire-Level Conformance: Tier 1
//! Required 1-Hop Contract (b/565451967).

use netsim_packets::{TCP_FLAG_ACK, TCP_FLAG_FIN};
use slirp_actor::SlirpBackend;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

use super::tcp_test_helpers::{IO_TIMEOUT, IpVersion, TcpTestSession};

const BULK_TOTAL_BYTES: usize = 16 * 1024;
const UPLOAD_CHUNK_BYTES: usize = 1024;

fn patterned_bytes(len: usize, tag: u32) -> Vec<u8> {
    (0u32..).flat_map(|word| (word ^ tag).to_le_bytes()).take(len).collect()
}

// -----------------------------------------------------------------------------
// 1. Byte-Exact Bulk Bidirectional Transfer (Tier 1)
// -----------------------------------------------------------------------------

async fn run_bulk_bidirectional_transfer_test(backend: SlirpBackend) {
    let mut session = TcpTestSession::establish(backend, IpVersion::V4, 14101).await;
    let upload_data = patterned_bytes(BULK_TOTAL_BYTES, 0x1111_0000);
    let download_data = patterned_bytes(BULK_TOTAL_BYTES, 0x2222_0000);

    let (mut host_read, mut host_write) = session.take_peer_stream().into_split();
    let host_reader = tokio::spawn(async move {
        let mut received = vec![0u8; BULK_TOTAL_BYTES];
        timeout(IO_TIMEOUT, host_read.read_exact(&mut received))
            .await
            .expect("Timeout reading bulk upload on host")
            .expect("Failed reading bulk upload on host");
        received
    });

    for chunk in upload_data.chunks(UPLOAD_CHUNK_BYTES) {
        session.send_segment(TCP_FLAG_ACK, chunk).await;
    }

    let host_received = host_reader.await.expect("Host bulk reader task panicked");
    assert_eq!(host_received, upload_data, "Bulk upload byte mismatch on {backend:?}");
    let target_ack = session.guest_seq;
    session
        .recv_matching(|reply| reply.ack && reply.ack_num == target_ack, "bulk upload final ACK")
        .await;

    let download_to_write = download_data.clone();
    let host_writer = tokio::spawn(async move {
        timeout(IO_TIMEOUT, host_write.write_all(&download_to_write))
            .await
            .expect("Timeout writing bulk download on host")
            .expect("Failed writing bulk download on host");
    });

    let guest_received = session.recv_downlink_bytes(BULK_TOTAL_BYTES).await;
    host_writer.await.expect("Host bulk writer task panicked");
    assert_eq!(guest_received, download_data, "Bulk download byte mismatch on {backend:?}");
}

#[tokio::test]
async fn test_tcp_tier1_bulk_bidirectional_transfer() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_bulk_bidirectional_transfer_test(backend).await;
    }
}

// -----------------------------------------------------------------------------
// 2. Host-Initiated FIN Close (Tier 1)
// -----------------------------------------------------------------------------

async fn run_host_initiated_fin_close_test(backend: SlirpBackend) {
    let mut session = TcpTestSession::establish(backend, IpVersion::V4, 14102).await;
    let final_payload = b"closing_payload";

    session.peer_stream().write_all(final_payload).await.expect("Failed to write final payload");
    session.peer_stream().shutdown().await.expect("Failed to shut down host write half");

    let received = session.recv_until_fin().await;
    assert_eq!(received, final_payload, "Final payload before host FIN mismatch on {backend:?}");

    session.send_segment(TCP_FLAG_FIN | TCP_FLAG_ACK, &[]).await;
    let expected_ack = session.guest_seq;
    session
        .recv_matching(|reply| reply.ack && reply.ack_num == expected_ack, "ACK for guest FIN")
        .await;
}

#[tokio::test]
async fn test_tcp_tier1_host_initiated_fin_close() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_host_initiated_fin_close_test(backend).await;
    }
}

// -----------------------------------------------------------------------------
// 3. Host-Initiated RST Abort (Tier 1)
// -----------------------------------------------------------------------------

async fn run_host_initiated_rst_abort_test(backend: SlirpBackend) {
    let mut session = TcpTestSession::establish(backend, IpVersion::V4, 14103).await;

    let peer_stream = session.take_peer_stream();
    peer_stream.set_zero_linger().expect("Failed to enable zero linger on host socket");
    drop(peer_stream);

    session.recv_matching(|reply| reply.rst, "host-initiated TCP RST").await;
    // Drain any duplicate abort RST before probing the closed 4-tuple.
    session.flush_uplink().await;

    let expected_seq = session.server_seq;
    session.send_ack().await;
    session
        .recv_matching(
            |reply| reply.rst && !reply.ack && reply.seq == expected_seq,
            "follow-up stateless TCP RST",
        )
        .await;
}

#[tokio::test]
async fn test_tcp_tier1_host_initiated_rst_abort() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_host_initiated_rst_abort_test(backend).await;
    }
}

// -----------------------------------------------------------------------------
// 4. IPv6 Gateway Loopback TCP Transfer (Tier 1)
// -----------------------------------------------------------------------------

async fn run_ipv6_loopback_transfer_test(backend: SlirpBackend) {
    let mut session = TcpTestSession::establish(backend, IpVersion::V6, 14104).await;
    let upload = b"ipv6_guest_to_host_payload";
    let download = b"ipv6_host_to_guest_payload";

    session.send_segment(TCP_FLAG_ACK, upload).await;
    let mut host_buf = vec![0u8; upload.len()];
    timeout(IO_TIMEOUT, session.peer_stream().read_exact(&mut host_buf))
        .await
        .unwrap_or_else(|_| panic!("Timeout reading IPv6 TCP upload on {backend:?}"))
        .expect("Failed reading IPv6 TCP upload");
    assert_eq!(host_buf, upload, "IPv6 TCP upload payload mismatch on {backend:?}");

    session.peer_stream().write_all(download).await.expect("Failed writing IPv6 TCP download");
    let guest_received = session.recv_downlink_bytes(download.len()).await;
    assert_eq!(guest_received, download, "IPv6 TCP download payload mismatch on {backend:?}");

    session.send_segment(TCP_FLAG_FIN | TCP_FLAG_ACK, &[]).await;
    let expected_ack = session.guest_seq;
    session
        .recv_matching(|reply| reply.ack && reply.ack_num == expected_ack, "IPv6 guest FIN ACK")
        .await;

    let mut eof_buf = [0u8; 16];
    let n = timeout(IO_TIMEOUT, session.peer_stream().read(&mut eof_buf))
        .await
        .unwrap_or_else(|_| panic!("Timeout waiting for IPv6 host EOF on {backend:?}"))
        .expect("Failed reading IPv6 host EOF");
    assert_eq!(n, 0, "Expected host EOF after IPv6 guest FIN on {backend:?}");
}

#[tokio::test]
async fn test_tcp_tier1_ipv6_loopback_transfer() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_ipv6_loopback_transfer_test(backend).await;
    }
}
