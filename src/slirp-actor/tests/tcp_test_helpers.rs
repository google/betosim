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

//! Shared wire-level loopback TCP session helper for `slirp-actor` conformance
//! tests (b/565451967).

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    EthernetFrame, IP_P_ICMPV6, IP_P_TCP, Icmpv6Header, Icmpv6Type, Ipv4Header, Ipv6Header,
    PacketBuilder, TCP_FLAG_ACK, TCP_FLAG_FIN, TCP_FLAG_SYN, TcpHeader, ether_type,
};
use slirp_actor::SlirpBackend;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::{Instant, timeout, timeout_at},
};

use super::test_driver::{SlirpTestDriver, TEST_DNS_SERVER};

pub const GUEST_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x00, 0x00];
pub const GUEST_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const GATEWAY_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const GUEST_IPV6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 1);
const GATEWAY_IPV6: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2);

const GUEST_ISN: u32 = 1000;
const DEFAULT_TCP_WINDOW: u16 = 65535;
pub const IO_TIMEOUT: Duration = Duration::from_secs(2);
const READY_BANNER: &[u8] = b"ready";

#[derive(Clone, Copy, Debug)]
pub enum IpVersion {
    V4,
    V6,
}

impl IpVersion {
    fn loopback_bind_addr(self) -> SocketAddr {
        match self {
            Self::V4 => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            Self::V6 => SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        }
    }
}

#[derive(Clone, Copy)]
pub enum TcpEndpoints {
    V4 { guest: Ipv4Addr, dest: Ipv4Addr },
    V6 { guest: Ipv6Addr, dest: Ipv6Addr },
}

#[derive(Clone, Copy)]
pub struct TcpFlow {
    pub gw_mac: [u8; 6],
    pub guest_mac: [u8; 6],
    pub endpoints: TcpEndpoints,
    pub guest_port: u16,
    pub host_port: u16,
}

impl TcpFlow {
    pub const fn v4(gw_mac: [u8; 6], guest_port: u16, host_port: u16) -> Self {
        Self::for_version(IpVersion::V4, gw_mac, guest_port, host_port)
    }

    const fn for_version(
        ip_version: IpVersion,
        gw_mac: [u8; 6],
        guest_port: u16,
        host_port: u16,
    ) -> Self {
        let endpoints = match ip_version {
            IpVersion::V4 => TcpEndpoints::V4 { guest: GUEST_IPV4, dest: GATEWAY_IPV4 },
            IpVersion::V6 => TcpEndpoints::V6 { guest: GUEST_IPV6, dest: GATEWAY_IPV6 },
        };
        Self { gw_mac, guest_mac: GUEST_MAC, endpoints, guest_port, host_port }
    }

    pub fn frame(self, seq: u32, ack: u32, flags: u16, payload: &[u8]) -> Bytes {
        Bytes::from(self.build_frame(seq, ack, flags, DEFAULT_TCP_WINDOW, payload))
    }

    pub fn build_frame(
        self,
        seq: u32,
        ack: u32,
        flags: u16,
        window: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        match self.endpoints {
            TcpEndpoints::V4 { guest, dest } => {
                PacketBuilder::new(self.gw_mac, self.guest_mac, ether_type::IPV4)
                    .ipv4(guest.octets(), dest.octets(), IP_P_TCP)
                    .tcp(self.guest_port, self.host_port, seq, ack, flags, window)
                    .payload(payload)
            }
            TcpEndpoints::V6 { guest, dest } => {
                PacketBuilder::new(self.gw_mac, self.guest_mac, ether_type::IPV6)
                    .ipv6(guest.octets(), dest.octets(), IP_P_TCP)
                    .tcp(self.guest_port, self.host_port, seq, ack, flags, window)
                    .payload(payload)
            }
        }
    }

    pub fn parse_reply(self, frame: &[u8]) -> Option<TcpReply> {
        let (eth, eth_payload) = EthernetFrame::parse(frame)?;
        let ip_payload = match self.endpoints {
            TcpEndpoints::V4 { guest, dest } => {
                if eth.ethertype.get() != ether_type::IPV4 {
                    return None;
                }
                let (ip, payload) = Ipv4Header::parse(eth_payload)?;
                if ip.protocol != IP_P_TCP
                    || ip.source_addr != dest.octets()
                    || ip.dest_addr != guest.octets()
                {
                    return None;
                }
                payload
            }
            TcpEndpoints::V6 { guest, dest } => {
                if eth.ethertype.get() != ether_type::IPV6 {
                    return None;
                }
                let (ip, payload) = Ipv6Header::parse(eth_payload)?;
                if ip.next_header != IP_P_TCP
                    || ip.source_addr != dest.octets()
                    || ip.dest_addr != guest.octets()
                {
                    return None;
                }
                payload
            }
        };
        let (tcp, tcp_payload) = TcpHeader::parse(ip_payload)?;
        if tcp.source_port.get() != self.host_port || tcp.dest_port.get() != self.guest_port {
            return None;
        }
        Some(TcpReply {
            seq: tcp.sequence_num.get(),
            ack_num: tcp.ack_num.get(),
            window: tcp.window_size.get(),
            syn: tcp.syn(),
            ack: tcp.ack(),
            fin: tcp.fin(),
            rst: tcp.rst(),
            payload: tcp_payload.to_vec(),
        })
    }
}

pub struct TcpReply {
    pub seq: u32,
    pub ack_num: u32,
    pub window: u16,
    pub syn: bool,
    pub ack: bool,
    pub fin: bool,
    pub rst: bool,
    pub payload: Vec<u8>,
}

pub struct TcpTestSession {
    driver: SlirpTestDriver,
    peer_stream: Option<TcpStream>,
    flow: TcpFlow,
    pub guest_seq: u32,
    pub server_seq: u32,
    backend: SlirpBackend,
}

impl TcpTestSession {
    pub async fn establish(backend: SlirpBackend, ip_version: IpVersion, guest_port: u16) -> Self {
        let listener = TcpListener::bind(ip_version.loopback_bind_addr())
            .await
            .expect("Failed to bind loopback TCP listener");
        let host_port = listener.local_addr().expect("Failed to read TCP listener addr").port();

        let mut driver = SlirpTestDriver::new(backend, Some(TEST_DNS_SERVER.to_string())).await;
        let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;
        let flow = TcpFlow::for_version(ip_version, gw_mac, guest_port, host_port);

        if matches!(ip_version, IpVersion::V6) {
            // Prime SLiRP's IPv6 neighbor table before SYN because C libslirp
            // records guest IPv6-to-MAC mappings only via ndp_input.
            let ndp_ns = netsim_packets::build_icmpv6_ns_frame(
                GUEST_MAC,
                gw_mac,
                GUEST_IPV6,
                GATEWAY_IPV6,
                GATEWAY_IPV6,
            );
            driver.send_packet(ndp_ns).await.expect("Failed to send NDP Neighbor Solicitation");
            let is_na = |frame: &bytes::Bytes| {
                EthernetFrame::parse(frame)
                    .filter(|(eth, _)| eth.ethertype.get() == ether_type::IPV6)
                    .and_then(|(_, payload)| Ipv6Header::parse(payload))
                    .filter(|(ip, _)| ip.next_header == IP_P_ICMPV6)
                    .and_then(|(_, payload)| Icmpv6Header::parse(payload))
                    .is_some_and(|(icmp, _)| {
                        icmp.icmpv6_type == Icmpv6Type::NeighborAdvertisement as u8
                    })
            };
            let _ = timeout(IO_TIMEOUT, driver.recv_matching(is_na))
                .await
                .unwrap_or_else(|_| panic!("Timeout waiting for NDP NA on {backend:?}"))
                .expect("Driver downlink closed");
        }

        let syn = flow.build_frame(GUEST_ISN, 0, TCP_FLAG_SYN, DEFAULT_TCP_WINDOW, &[]);
        driver.send_packet(bytes::Bytes::from(syn)).await.expect("Failed to send TCP SYN");

        let syn_ack_frame = timeout(
            IO_TIMEOUT,
            driver.recv_matching(|frame| {
                flow.parse_reply(frame).is_some_and(|reply| reply.syn && reply.ack)
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("Timeout waiting for TCP SYN-ACK on {backend:?}"))
        .expect("Driver downlink closed");
        let syn_ack =
            flow.parse_reply(&syn_ack_frame).expect("Matched SYN-ACK frame failed to parse");
        assert_eq!(
            syn_ack.ack_num,
            GUEST_ISN + 1,
            "SYN-ACK must acknowledge guest SYN sequence number on {backend:?}"
        );

        let (mut peer_stream, _) = timeout(IO_TIMEOUT, listener.accept())
            .await
            .unwrap_or_else(|_| panic!("Timeout accepting host TCP connection on {backend:?}"))
            .expect("Failed to accept host TCP connection");

        let server_after_syn = syn_ack.seq.wrapping_add(1);
        let ack = flow.build_frame(
            GUEST_ISN + 1,
            server_after_syn,
            TCP_FLAG_ACK,
            DEFAULT_TCP_WINDOW,
            &[],
        );
        driver.send_packet(bytes::Bytes::from(ack)).await.expect("Failed to send TCP ACK");

        // Flush the FIFO uplink queue with an ARP round-trip so the handshake
        // ACK reaches Established before the host writes the ready banner.
        let _ = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;

        peer_stream.write_all(READY_BANNER).await.expect("Failed to write TCP ready banner");

        let mut session = Self {
            driver,
            peer_stream: Some(peer_stream),
            flow,
            guest_seq: GUEST_ISN + 1,
            server_seq: server_after_syn,
            backend,
        };

        let banner = session
            .recv_matching(|reply| !reply.payload.is_empty(), "downlink TCP ready banner")
            .await;
        assert_eq!(banner.seq, server_after_syn, "Unexpected ready banner seq on {backend:?}");
        assert_eq!(banner.payload, READY_BANNER, "Ready banner payload mismatch on {backend:?}");
        session.server_seq = server_after_syn.wrapping_add(READY_BANNER.len() as u32);
        session.send_ack().await;
        // Flush the banner ACK through the FIFO uplink queue so a subsequent
        // host-initiated abort cannot race ahead of it and emit a stale RST.
        let _ = session.driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;
        session
    }

    pub fn peer_stream(&mut self) -> &mut TcpStream {
        self.peer_stream.as_mut().expect("Host peer stream already taken")
    }

    pub fn take_peer_stream(&mut self) -> TcpStream {
        self.peer_stream.take().expect("Host peer stream already taken")
    }

    pub async fn send_segment(&mut self, flags: u16, payload: &[u8]) {
        self.send_segment_with_window(flags, DEFAULT_TCP_WINDOW, payload).await;
    }

    pub async fn send_segment_with_window(&mut self, flags: u16, window: u16, payload: &[u8]) {
        let frame = self.flow.build_frame(self.guest_seq, self.server_seq, flags, window, payload);
        self.driver
            .send_packet(bytes::Bytes::from(frame))
            .await
            .expect("Failed to send TCP segment");
        let seq_advance = payload.len() as u32 + u32::from((flags & TCP_FLAG_FIN) != 0);
        self.guest_seq = self.guest_seq.wrapping_add(seq_advance);
    }

    pub fn advance_server_seq(&mut self, bytes: u32) {
        self.server_seq = self.server_seq.wrapping_add(bytes);
    }

    pub async fn send_ack(&mut self) {
        self.send_segment(TCP_FLAG_ACK, &[]).await;
    }

    // Round-trips an ARP request through the FIFO uplink queue so prior frames
    // are processed and any queued stale downlink frames are drained.
    pub async fn flush_uplink(&mut self) {
        let _ = self.driver.resolve_gateway_mac(GUEST_MAC, GUEST_IPV4).await;
    }

    async fn recv_matching_until(
        &mut self,
        deadline: Instant,
        predicate: impl Fn(&TcpReply) -> bool + Send + Sync,
        label: &str,
    ) -> TcpReply {
        let flow = self.flow;
        let backend = self.backend;
        let frame = timeout_at(
            deadline,
            self.driver.recv_matching(|frame| {
                flow.parse_reply(frame).is_some_and(|reply| predicate(&reply))
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("Timeout waiting for {label} on {backend:?}"))
        .expect("Driver downlink closed");
        flow.parse_reply(&frame).expect("Matched TCP frame failed to parse")
    }

    pub async fn recv_matching(
        &mut self,
        predicate: impl Fn(&TcpReply) -> bool + Send + Sync,
        label: &str,
    ) -> TcpReply {
        self.recv_matching_until(Instant::now() + IO_TIMEOUT, predicate, label).await
    }

    fn append_in_order_payload(&mut self, reply: &TcpReply, out: &mut Vec<u8>) -> bool {
        if reply.payload.is_empty() {
            return false;
        }
        let rel = reply.seq.wrapping_sub(self.server_seq).cast_signed();
        assert!(
            rel <= 0,
            "Out-of-order downlink segment on 1-hop link (expected seq {}, got {}) on {:?}",
            self.server_seq,
            reply.seq,
            self.backend
        );
        let overlap = rel.unsigned_abs() as usize;
        if let Some(new_bytes) = reply.payload.get(overlap..)
            && !new_bytes.is_empty()
        {
            out.extend_from_slice(new_bytes);
            self.server_seq = self.server_seq.wrapping_add(new_bytes.len() as u32);
            return true;
        }
        false
    }

    pub async fn recv_downlink_bytes(&mut self, expected_len: usize) -> Vec<u8> {
        let mut received = Vec::with_capacity(expected_len);
        let deadline = Instant::now() + IO_TIMEOUT;
        while received.len() < expected_len {
            let label = format!("downlink TCP bytes ({}/{expected_len} received)", received.len());
            let reply =
                self.recv_matching_until(deadline, |reply| !reply.payload.is_empty(), &label).await;
            if self.append_in_order_payload(&reply, &mut received) {
                self.send_ack().await;
            }
        }
        received
    }

    /// Receives and ACKs in-order downlink bytes until a `FIN` arrives within a
    /// single `IO_TIMEOUT` deadline, asserting the `FIN` sequence number matches
    /// the end of the received stream.
    pub async fn recv_until_fin(&mut self) -> Vec<u8> {
        let mut received = Vec::new();
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            let reply = self
                .recv_matching_until(
                    deadline,
                    |reply| !reply.payload.is_empty() || reply.fin,
                    "host final payload or FIN",
                )
                .await;
            self.append_in_order_payload(&reply, &mut received);
            let saw_fin = reply.fin;
            if saw_fin {
                assert_eq!(
                    reply.seq.wrapping_add(reply.payload.len() as u32),
                    self.server_seq,
                    "Unexpected FIN sequence number on {:?}",
                    self.backend
                );
                self.server_seq = self.server_seq.wrapping_add(1);
            }
            self.send_ack().await;
            if saw_fin {
                return received;
            }
        }
    }
}
