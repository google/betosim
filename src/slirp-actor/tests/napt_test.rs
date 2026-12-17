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

//! Integration Tests: Layer 4 NAPT (TCP & UDP) Forwarding (b/560172253).

use std::{collections::HashMap, io::ErrorKind, net::Ipv4Addr};

use netsim_packets::{
    EthernetFrame, IP_P_UDP, Ipv4Header, TCP_FLAG_ACK, TCP_FLAG_FIN, TCP_FLAG_RST, UdpHeader,
    ether_type,
};
use slirp_actor::SlirpBackend;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
    time::{Instant, timeout, timeout_at},
};

use super::{
    packet_helpers::build_udp_packet_with_dst_mac,
    tcp_test_helpers::{
        GATEWAY_IPV4, GUEST_IPV4, GUEST_MAC, IO_TIMEOUT, IpVersion, TcpTestSession,
    },
    test_driver::SlirpTestDriver,
};

fn parse_gateway_udp(frame: &[u8], host_port: u16) -> Option<(u16, Vec<u8>)> {
    let (eth, eth_payload) = EthernetFrame::parse(frame)?;
    if eth.ethertype.get() != ether_type::IPV4 {
        return None;
    }
    let (ip, ip_payload) = Ipv4Header::parse(eth_payload)?;
    if ip.protocol != IP_P_UDP
        || ip.source_addr != GATEWAY_IPV4.octets()
        || ip.dest_addr != GUEST_IPV4.octets()
    {
        return None;
    }
    let (udp, udp_payload) = UdpHeader::parse(ip_payload)?;
    if udp.source_port.get() != host_port {
        return None;
    }
    Some((udp.dest_port.get(), udp_payload.to_vec()))
}

async fn spawn_udp_echo_server(expected_datagrams: usize) -> u16 {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("Failed to bind loopback UDP socket");
    let port = socket.local_addr().expect("Failed to read UDP socket addr").port();
    tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        for _ in 0..expected_datagrams {
            let Ok((len, peer)) = socket.recv_from(&mut buf).await else {
                break;
            };
            let _ = socket.send_to(&buf[..len], peer).await;
        }
    });
    port
}

// -----------------------------------------------------------------------------
// 1. TCP Outbound Handshake & Bidirectional Data Test
// -----------------------------------------------------------------------------

async fn run_tcp_handshake_test(backend: SlirpBackend) {
    // Given an established TCP NAPT session to a loopback host listener
    let mut session = TcpTestSession::establish(backend, IpVersion::V4, 12345).await;

    // When the guest sends TCP payload data and the host echoes a reply
    let uplink = b"hello_tcp_napt";
    let downlink = b"reply_tcp_napt";
    session.send_segment(TCP_FLAG_ACK, uplink).await;

    let mut host_buf = vec![0u8; uplink.len()];
    timeout(IO_TIMEOUT, session.peer_stream().read_exact(&mut host_buf))
        .await
        .unwrap_or_else(|_| panic!("Timeout reading guest TCP payload on {backend:?}"))
        .expect("Failed to read guest TCP payload");
    assert_eq!(host_buf, uplink, "Host TCP peer payload mismatch on {backend:?}");

    session.peer_stream().write_all(downlink).await.expect("Failed to write TCP echo reply");

    // Then SLiRP acknowledges the guest payload and delivers the host reply
    let reply =
        session.recv_matching(|reply| !reply.payload.is_empty(), "downlink TCP echo reply").await;
    assert_eq!(
        reply.ack_num, session.guest_seq,
        "TCP echo reply must acknowledge guest payload on {backend:?}"
    );
    assert_eq!(reply.payload, downlink, "Downlink TCP echo payload mismatch on {backend:?}");
}

// Scenario: Guest completes TCP handshake and exchanges bidirectional data via SLiRP NAPT
#[tokio::test]
async fn test_tcp_handshake() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_tcp_handshake_test(backend).await;
    }
}

// -----------------------------------------------------------------------------
// 2. TCP Graceful Teardown (FIN/ACK) Test
// -----------------------------------------------------------------------------

async fn run_tcp_fin_teardown_test(backend: SlirpBackend) {
    // Given an established TCP NAPT session to a loopback host listener
    let mut session = TcpTestSession::establish(backend, IpVersion::V4, 12346).await;

    // When the guest initiates graceful close with FIN/ACK
    session.send_segment(TCP_FLAG_FIN | TCP_FLAG_ACK, &[]).await;

    // Then SLiRP acknowledges the guest FIN and closes the host peer stream
    let expected_ack = session.guest_seq;
    session
        .recv_matching(|reply| reply.ack && reply.ack_num == expected_ack, "TCP ACK for guest FIN")
        .await;

    let mut buf = [0u8; 16];
    let n = timeout(IO_TIMEOUT, session.peer_stream().read(&mut buf))
        .await
        .unwrap_or_else(|_| panic!("Timeout waiting for host EOF after guest FIN on {backend:?}"))
        .expect("Host TCP read failed after guest FIN");
    assert_eq!(n, 0, "Expected host TCP peer EOF after guest FIN on {backend:?}");
}

// Scenario: Guest closes an established TCP NAPT connection with FIN/ACK
#[tokio::test]
async fn test_tcp_fin_teardown() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_tcp_fin_teardown_test(backend).await;
    }
}

// -----------------------------------------------------------------------------
// 3. TCP RST Abort Test
// -----------------------------------------------------------------------------

async fn run_tcp_rst_abort_test(backend: SlirpBackend) {
    // Given an established TCP NAPT session to a loopback host listener
    let mut session = TcpTestSession::establish(backend, IpVersion::V4, 12347).await;

    // When the guest aborts the connection with TCP RST
    session.send_segment(TCP_FLAG_RST, &[]).await;

    // Then SLiRP tears down the host socket and resets subsequent packets on the 4-tuple
    let mut buf = [0u8; 16];
    let read_res =
        timeout(IO_TIMEOUT, session.peer_stream().read(&mut buf)).await.unwrap_or_else(|_| {
            panic!("Timeout waiting for host TCP teardown after guest RST on {backend:?}")
        });
    assert!(
        matches!(read_res, Ok(0))
            || matches!(
                read_res,
                Err(ref err)
                    if matches!(err.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe)
            ),
        "Expected host TCP close or reset after guest RST on {backend:?}, got {read_res:?}"
    );

    session.send_segment(TCP_FLAG_ACK, &[]).await;
    session.recv_matching(|reply| reply.rst, "TCP RST after aborted 4-tuple ACK").await;
}

// Scenario: Guest aborts an established TCP NAPT connection with RST
#[tokio::test]
async fn test_tcp_rst_abort() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_tcp_rst_abort_test(backend).await;
    }
}

// -----------------------------------------------------------------------------
// 4. UDP Datagram Outbound Test
// -----------------------------------------------------------------------------

async fn run_udp_outbound_test(backend: SlirpBackend) {
    // Given a Slirp driver with resolved gateway MAC and a loopback UDP echo server
    let echo_port = spawn_udp_echo_server(1).await;
    let mut driver = SlirpTestDriver::new(backend, None).await;
    let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;

    // When the guest sends a UDP datagram via the gateway loopback alias
    let guest_port = 54321;
    let payload = b"hello_udp_napt";
    let udp_packet = build_udp_packet_with_dst_mac(
        &GUEST_MAC,
        &gw_mac,
        &GUEST_IPV4.octets(),
        &GATEWAY_IPV4.octets(),
        guest_port,
        echo_port,
        payload,
    );
    driver.send_packet(bytes::Bytes::from(udp_packet)).await.expect("Failed to send UDP datagram");

    // Then SLiRP forwards the datagram and returns the echoed reply to the guest port
    let reply_frame = timeout(
        IO_TIMEOUT,
        driver.recv_matching(|frame| parse_gateway_udp(frame, echo_port).is_some()),
    )
    .await
    .unwrap_or_else(|_| panic!("Timeout waiting for UDP echo reply on {backend:?}"))
    .expect("Driver downlink closed");
    let (dst_port, reply_payload) =
        parse_gateway_udp(&reply_frame, echo_port).expect("Matched UDP frame failed to parse");
    assert_eq!(dst_port, guest_port, "UDP echo destination port mismatch on {backend:?}");
    assert_eq!(reply_payload, payload, "UDP echo payload mismatch on {backend:?}");
}

// Scenario: Guest exchanges a UDP datagram with a loopback host server via SLiRP NAPT
#[tokio::test]
async fn test_udp_outbound() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_udp_outbound_test(backend).await;
    }
}

// -----------------------------------------------------------------------------
// 5. UDP Concurrent Ports Test
// -----------------------------------------------------------------------------

async fn run_udp_concurrent_ports_test(backend: SlirpBackend) {
    // Given a Slirp driver with resolved gateway MAC and a loopback UDP echo server
    let flows: [(u16, &[u8]); 3] =
        [(10001, b"flow_10001"), (10002, b"flow_10002"), (10003, b"flow_10003")];
    let echo_port = spawn_udp_echo_server(flows.len()).await;
    let mut driver = SlirpTestDriver::new(backend, None).await;
    let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;

    // When the guest sends distinct UDP datagrams across 3 ephemeral ports
    for &(guest_port, payload) in &flows {
        let packet = build_udp_packet_with_dst_mac(
            &GUEST_MAC,
            &gw_mac,
            &GUEST_IPV4.octets(),
            &GATEWAY_IPV4.octets(),
            guest_port,
            echo_port,
            payload,
        );
        driver.send_packet(bytes::Bytes::from(packet)).await.expect("Failed to send UDP datagram");
    }

    // Then SLiRP demultiplexes each reply back to its originating guest port
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut received = HashMap::new();
    while received.len() < flows.len() {
        let reply_frame = timeout_at(
            deadline,
            driver.recv_matching(|frame| parse_gateway_udp(frame, echo_port).is_some()),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Timeout waiting for all UDP concurrent port replies on {backend:?} (got {}/{}): {:?}",
                received.len(),
                flows.len(),
                received.keys().collect::<Vec<_>>()
            )
        })
        .expect("Driver downlink closed");
        let (dst_port, reply_payload) =
            parse_gateway_udp(&reply_frame, echo_port).expect("Matched UDP frame failed to parse");
        received.insert(dst_port, reply_payload);
    }

    for (guest_port, expected_payload) in flows {
        assert_eq!(
            received.get(&guest_port).map(Vec::as_slice),
            Some(expected_payload),
            "Missing or mismatched UDP reply for guest port {guest_port} on {backend:?}"
        );
    }
}

// Scenario: Guest multiplexes concurrent UDP NAPT flows across distinct ephemeral ports
#[tokio::test]
async fn test_udp_concurrent_ports() {
    for backend in [SlirpBackend::CFfi, SlirpBackend::Native] {
        run_udp_concurrent_ports_test(backend).await;
    }
}
