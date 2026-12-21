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

//! End-to-end HTTP CONNECT proxy equivalence tests across `CFfi` and `Native`.

use std::{net::Ipv4Addr, time::Duration};

use netsim_packets::{TCP_FLAG_ACK, TCP_FLAG_SYN};
use slirp_actor::{SlirpActor, SlirpBackend};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::{
    tcp_test_helpers::{TcpEndpoints, TcpFlow},
    test_driver::{SlirpTestDriver, run_backends_xfail_legacy_native},
};

const GUEST_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x00, 0x77];
const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 16);
const REMOTE_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 42);
const REMOTE_PORT: u16 = 8443;
const IO_TIMEOUT: Duration = Duration::from_secs(3);

async fn run_http_proxy_connect_tunnel_test(backend: SlirpBackend) {
    let msg = b"hello-over-http-proxy";
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo server");
    let echo_addr = echo_listener.local_addr().expect("echo addr");
    let echo_task = tokio::spawn(async move {
        let (mut sock, _) = echo_listener.accept().await.expect("accept echo");
        let mut buf = vec![0u8; msg.len()];
        sock.read_exact(&mut buf).await.expect("read echo");
        sock.write_all(&buf).await.expect("write echo");
    });

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let proxy_addr = proxy_listener.local_addr().expect("proxy addr");
    let (req_line_tx, req_line_rx) = tokio::sync::oneshot::channel();
    let proxy_task = tokio::spawn(async move {
        let (stream, _) = proxy_listener.accept().await.expect("accept proxy");
        let mut reader = BufReader::new(stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).await.expect("read CONNECT line");
        let _ = req_line_tx.send(req_line);
        loop {
            let mut hdr = String::new();
            let n = reader.read_line(&mut hdr).await.expect("read header");
            if n == 0 || hdr == "\r\n" {
                break;
            }
        }
        let mut upstream = TcpStream::connect(echo_addr).await.expect("connect echo");
        reader
            .write_all(b"HTTP/1.1 200 Connection established\r\nProxy-Agent: netsim-test\r\n\r\n")
            .await
            .expect("write 200");
        let _ = tokio::io::copy_bidirectional(&mut reader, &mut upstream).await;
    });

    let mut driver =
        SlirpTestDriver::new_with_http_proxy(backend, format!("http://{proxy_addr}")).await;
    let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IP).await;
    let flow = TcpFlow {
        guest_mac: GUEST_MAC,
        endpoints: TcpEndpoints::V4 { guest: GUEST_IP, dest: REMOTE_IP },
        ..TcpFlow::v4(gw_mac, 51000, REMOTE_PORT)
    };
    driver.send_packet(flow.frame(1000, 0, TCP_FLAG_SYN, &[])).await.expect("send SYN");

    let syn_ack_frame = timeout(
        IO_TIMEOUT,
        driver.recv_matching(|f| flow.parse_reply(f).is_some_and(|r| r.syn && r.ack)),
    )
    .await
    .unwrap_or_else(|_| panic!("timeout waiting for proxied SYN-ACK on {backend:?}"))
    .expect("downlink closed");
    let syn_ack = flow.parse_reply(&syn_ack_frame).expect("parse syn-ack");
    assert_eq!(syn_ack.ack_num, 1001, "proxied SYN-ACK ack mismatch on {backend:?}");

    let server_seq = syn_ack.seq.wrapping_add(1);
    driver.send_packet(flow.frame(1001, server_seq, TCP_FLAG_ACK, &[])).await.expect("send ACK");
    driver.send_packet(flow.frame(1001, server_seq, TCP_FLAG_ACK, msg)).await.expect("send data");

    let mut received = Vec::new();
    timeout(IO_TIMEOUT, async {
        while received.len() < msg.len() {
            let echo_frame = driver
                .recv_matching(|f| flow.parse_reply(f).is_some_and(|r| !r.payload.is_empty()))
                .await
                .expect("downlink closed");
            received.extend_from_slice(&flow.parse_reply(&echo_frame).expect("parse echo").payload);
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timeout waiting for proxied payload on {backend:?}"));
    let req_line = timeout(IO_TIMEOUT, req_line_rx)
        .await
        .unwrap_or_else(|_| panic!("timeout waiting for proxy CONNECT on {backend:?}"))
        .expect("proxy task dropped CONNECT line");
    assert!(
        req_line.starts_with(&format!("CONNECT {REMOTE_IP}:{REMOTE_PORT} HTTP/1.1")),
        "unexpected CONNECT request line on {backend:?}: {req_line:?}"
    );
    assert_eq!(received.as_slice(), msg, "proxied TCP payload mismatch on {backend:?}");

    echo_task.await.expect("echo task");
    proxy_task.abort();
}

#[tokio::test]
async fn test_http_proxy_connect_tunnel_equivalence() {
    run_backends_xfail_legacy_native(
        &["timeout waiting for proxied payload on Native"],
        run_http_proxy_connect_tunnel_test,
    )
    .await;
}

#[tokio::test]
async fn test_unreachable_ambient_loopback_http_proxy_falls_back_to_direct_egress() {
    let reserved = netsim_testing::ReservedClosedPort::try_new().expect("closed port");
    let closed_port = reserved.port();

    let validated = slirp_actor::validate_ambient_http_proxy(Some(
        format!("http://127.0.0.1:{closed_port}").into(),
    ));
    drop(reserved);
    assert!(validated.is_none());

    let actor = SlirpActor::new_with_backend(
        slirp_actor::SlirpConfig::default(),
        validated,
        None,
        SlirpBackend::Native,
    )
    .await;
    assert!(actor.http_proxy().is_none());
}
