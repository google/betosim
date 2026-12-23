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

//! Dual-backend equivalence tests comparing C `libslirp` (`CFfi`) and the
//! pure-Rust `Native` backend on real round-trip packet exchanges.

use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};

use bytes::Bytes;
use netsim_packets::{
    ArpPacket, BOOTP_CHADDR_LEN, BootpHeader, BootpOp, DHCP_CLIENT_PORT, DHCP_MAGIC_COOKIE,
    DHCP_SERVER_PORT, DhcpMessageType, DhcpOption, DhcpOptions, EthernetFrame, IP_P_ICMP, IP_P_TCP,
    IP_P_UDP, IcmpHeader, IcmpType, Ipv4Builder, Ipv4Header, MacAddr, TCP_DATA_OFFSET_WORD_LEN,
    TCP_FLAG_ACK, TCP_FLAG_FIN, TCP_FLAG_SYN, TcpBuilder, TcpHeader, TcpOptionMss, UdpHeader,
    arp_hardware, arp_op, build_arp_frame, ether_type, option_kind,
};
use slirp_actor::{SlirpActor, SlirpBackend, SlirpConfig};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    sync::mpsc,
    time::timeout,
};
use zerocopy::{FromBytes, IntoBytes};

use super::{
    packet_helpers::build_udp_packet_with_dst_mac,
    tcp_test_helpers::{TcpEndpoints, TcpFlow},
    test_driver::{
        GATEWAY_IPV4 as GATEWAY_IP, IO_TIMEOUT, SlirpTestDriver, TEST_DNS_SERVER,
        available_backends, run_backends_xfail_legacy_native,
    },
};

const GUEST_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x00, 0x10];
const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 16);
const DNS_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
// RFC 1542 minimum BOOTP/DHCPv4 UDP payload length.
const BOOTP_MIN_LEN: usize = 300;
const BULK_BYTES: usize = 1024 * 1024;
const BULK_GUEST_PORT: u16 = 49152;
const DHCP_DISCOVER: u8 = DhcpMessageType::Discover as u8;
const DHCP_OFFER: u8 = DhcpMessageType::Offer as u8;
const DHCP_REQUEST: u8 = DhcpMessageType::Request as u8;
const DHCP_ACK: u8 = DhcpMessageType::Ack as u8;

const fn guest_tcp_flow(gw_mac: [u8; 6], guest_port: u16, host_port: u16) -> TcpFlow {
    TcpFlow {
        guest_mac: GUEST_MAC,
        endpoints: TcpEndpoints::V4 { guest: GUEST_IP, dest: GATEWAY_IP },
        ..TcpFlow::v4(gw_mac, guest_port, host_port)
    }
}

#[tokio::test]
async fn test_arp_virtual_gateway_and_dns_equivalence() {
    for &backend in available_backends() {
        let mut driver = SlirpTestDriver::new(backend, Some(TEST_DNS_SERVER.to_string())).await;
        for target in [GATEWAY_IP, DNS_IP] {
            let req = build_arp_frame(GUEST_MAC, GUEST_IP, target);
            driver.send_packet(req).await.expect("send ARP");
            let reply = timeout(
                IO_TIMEOUT,
                driver.recv_matching(|f| {
                    EthernetFrame::parse(f)
                        .filter(|(e, _)| e.ethertype.get() == ether_type::ARP)
                        .and_then(|(_, p)| ArpPacket::parse(p))
                        .is_some_and(|a| {
                            a.opcode.get() == arp_op::REPLY
                                && a.sender_protocol_addr == target.octets()
                        })
                }),
            )
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for ARP reply for {target} on {backend:?}"))
            .expect("downlink closed");

            let (eth, payload) = EthernetFrame::parse(&reply).expect("eth");
            let arp = ArpPacket::parse(payload).expect("arp");
            assert_eq!(eth.dst_addr.bytes, GUEST_MAC, "ARP dst MAC mismatch on {backend:?}");
            assert_eq!(
                arp.target_hardware_addr.bytes, GUEST_MAC,
                "ARP target MAC mismatch on {backend:?}"
            );
            assert_eq!(
                arp.target_protocol_addr,
                GUEST_IP.octets(),
                "ARP target IP mismatch on {backend:?}"
            );
        }
    }
}

#[tokio::test]
async fn test_dhcp_discover_request_and_ciaddr_renewal_equivalence() {
    run_backends_xfail_legacy_native(&["renewal failed on Native"], |backend| async move {
        let mut driver = SlirpTestDriver::new(backend, Some(TEST_DNS_SERVER.to_string())).await;

        let build_dhcp_frame = |dst_mac: [u8; 6],
                                ciaddr: Ipv4Addr,
                                msg_type: u8,
                                req_ip: Option<Ipv4Addr>,
                                server_id: Option<Ipv4Addr>| {
            let mut chaddr = [0u8; BOOTP_CHADDR_LEN];
            chaddr[..GUEST_MAC.len()].copy_from_slice(&GUEST_MAC);
            let hdr = BootpHeader {
                op: BootpOp::Request as u8,
                htype: arp_hardware::ETHERNET as u8,
                hlen: GUEST_MAC.len() as u8,
                hops: 0,
                xid: 0xdead_beefu32.into(),
                secs: 0.into(),
                flags: 0.into(),
                ciaddr: ciaddr.octets(),
                yiaddr: [0; 4],
                siaddr: [0; 4],
                giaddr: [0; 4],
                chaddr,
                sname: [0; 64],
                file: [0; 128],
            };
            let mut payload = hdr.as_bytes().to_vec();
            payload.extend_from_slice(&DHCP_MAGIC_COOKIE);
            payload.extend_from_slice(&[DhcpOption::MessageType as u8, 1, msg_type]);
            if let Some(ip) = req_ip {
                payload.extend_from_slice(&[DhcpOption::RequestedIp as u8, 4]);
                payload.extend_from_slice(&ip.octets());
            }
            if let Some(sid) = server_id {
                payload.extend_from_slice(&[DhcpOption::ServerId as u8, 4]);
                payload.extend_from_slice(&sid.octets());
            }
            payload.push(DhcpOption::End as u8);
            payload.resize(BOOTP_MIN_LEN, 0);
            let src = if ciaddr.is_unspecified() { Ipv4Addr::UNSPECIFIED } else { ciaddr };
            let dst = if ciaddr.is_unspecified() { Ipv4Addr::BROADCAST } else { GATEWAY_IP };
            Bytes::from(build_udp_packet_with_dst_mac(
                &GUEST_MAC,
                &dst_mac,
                &src.octets(),
                &dst.octets(),
                DHCP_CLIENT_PORT,
                DHCP_SERVER_PORT,
                &payload,
            ))
        };

        let recv_dhcp = |frame: &Bytes| -> Option<([u8; 6], Ipv4Addr, Option<u8>)> {
            let (eth, eth_p) = EthernetFrame::parse(frame)?;
            if eth.ethertype.get() != ether_type::IPV4 {
                return None;
            }
            let (ip, ip_p) = Ipv4Header::parse(eth_p)?;
            if ip.protocol != IP_P_UDP {
                return None;
            }
            let (udp, udp_p) = UdpHeader::parse(ip_p)?;
            if udp.source_port.get() != DHCP_SERVER_PORT || udp.dest_port.get() != DHCP_CLIENT_PORT
            {
                return None;
            }
            let (hdr, trailing) = BootpHeader::ref_from_prefix(udp_p).ok()?;
            let opts = trailing.strip_prefix(&DHCP_MAGIC_COOKIE)?;
            let kind = DhcpOptions::parse(opts)?
                .find(DhcpOption::MessageType)
                .and_then(|v| v.first().copied());
            Some((eth.src_addr.bytes, Ipv4Addr::from(hdr.yiaddr), kind))
        };

        driver
            .send_packet(build_dhcp_frame(
                [0xff; 6],
                Ipv4Addr::UNSPECIFIED,
                DHCP_DISCOVER,
                None,
                None,
            ))
            .await
            .expect("send discover");
        let offer_frame = timeout(IO_TIMEOUT, driver.recv_matching(|f| recv_dhcp(f).is_some()))
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for DHCP Offer on {backend:?}"))
            .expect("downlink closed");
        let (server_mac, offered_ip, offer_kind) = recv_dhcp(&offer_frame).expect("parse offer");
        assert_eq!(offer_kind, Some(DHCP_OFFER));
        assert_eq!(offered_ip.octets().get(..3), Some(&[10, 0, 2][..]));

        driver
            .send_packet(build_dhcp_frame(
                [0xff; 6],
                Ipv4Addr::UNSPECIFIED,
                DHCP_REQUEST,
                Some(offered_ip),
                Some(GATEWAY_IP),
            ))
            .await
            .expect("send request");
        let ack_frame = timeout(IO_TIMEOUT, driver.recv_matching(|f| recv_dhcp(f).is_some()))
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for DHCP Ack on {backend:?}"))
            .expect("downlink closed");
        let (_, acked_ip, ack_kind) = recv_dhcp(&ack_frame).expect("parse ack");
        assert_eq!(ack_kind, Some(DHCP_ACK));
        assert_eq!(acked_ip, offered_ip);

        driver
            .send_packet(build_dhcp_frame(server_mac, offered_ip, DHCP_REQUEST, None, None))
            .await
            .expect("send renew");
        let renew_frame = timeout(IO_TIMEOUT, driver.recv_matching(|f| recv_dhcp(f).is_some()))
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for DHCP Renew Ack on {backend:?}"))
            .expect("downlink closed");
        let (_, renewed_ip, renew_kind) = recv_dhcp(&renew_frame).expect("parse renew");
        assert_eq!(renew_kind, Some(DHCP_ACK), "renewal failed on {backend:?}");
        assert_eq!(renewed_ip, offered_ip);
    })
    .await;
}

#[tokio::test]
async fn test_multi_peer_udp_from_single_guest_port_equivalence() {
    run_backends_xfail_legacy_native(
        &["timeout waiting for multi-peer UDP on Native"],
        |backend| async move {
            let peer_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind a");
            let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind b");
            let port_a = peer_a.local_addr().expect("addr a").port();
            let port_b = peer_b.local_addr().expect("addr b").port();

            let (src_tx, mut src_rx) = mpsc::channel::<std::net::SocketAddr>(2);
            for (sock, reply) in [(peer_a, b"peer-a".as_slice()), (peer_b, b"peer-b".as_slice())] {
                let src_tx = src_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    if let Ok((_, src)) = sock.recv_from(&mut buf).await {
                        let _ = src_tx.send(src).await;
                        let _ = sock.send_to(reply, src).await;
                    }
                });
            }

            let mut driver = SlirpTestDriver::new(backend, Some(TEST_DNS_SERVER.to_string())).await;
            let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IP).await;
            let shared_guest_port = 52000;

            for (host_port, body) in [(port_a, b"to-a".as_slice()), (port_b, b"to-b".as_slice())] {
                let pkt = build_udp_packet_with_dst_mac(
                    &GUEST_MAC,
                    &gw_mac,
                    &GUEST_IP.octets(),
                    &GATEWAY_IP.octets(),
                    shared_guest_port,
                    host_port,
                    body,
                );
                driver.send_packet(Bytes::from(pkt)).await.expect("send udp");
            }

            let parse_udp = |frame: &Bytes| -> Option<(Ipv4Addr, u16, Vec<u8>)> {
                let (eth, eth_p) = EthernetFrame::parse(frame)?;
                if eth.ethertype.get() != ether_type::IPV4 {
                    return None;
                }
                let (ip, ip_p) = Ipv4Header::parse(eth_p)?;
                if ip.protocol != IP_P_UDP || ip.dest_addr != GUEST_IP.octets() {
                    return None;
                }
                let (udp, payload) = UdpHeader::parse(ip_p)?;
                if udp.dest_port.get() != shared_guest_port {
                    return None;
                }
                Some((Ipv4Addr::from(ip.source_addr), udp.source_port.get(), payload.to_vec()))
            };

            let mut replies = HashMap::new();
            for _ in 0..2 {
                let frame = timeout(IO_TIMEOUT, driver.recv_matching(|f| parse_udp(f).is_some()))
                    .await
                    .unwrap_or_else(|_| panic!("timeout waiting for multi-peer UDP on {backend:?}"))
                    .expect("downlink closed");
                let (src_ip, src_port, body) = parse_udp(&frame).expect("parse udp");
                assert_eq!(src_ip, GATEWAY_IP, "expected reverse-NAT to GATEWAY_IP on {backend:?}");
                replies.insert(src_port, body);
            }

            assert_eq!(
                replies.get(&port_a),
                Some(&b"peer-a".to_vec()),
                "peer A mismatch on {backend:?}"
            );
            assert_eq!(
                replies.get(&port_b),
                Some(&b"peer-b".to_vec()),
                "peer B mismatch on {backend:?}"
            );
            let src_1 = src_rx.recv().await.expect("first peer src");
            let src_2 = src_rx.recv().await.expect("second peer src");
            assert_eq!(
                src_1, src_2,
                "RFC 4787 REQ-1: expected endpoint-independent UDP mapping on {backend:?}"
            );

            let peer_c = UdpSocket::bind("127.0.0.1:0").await.expect("bind c");
            let port_c = peer_c.local_addr().expect("addr c").port();
            peer_c.send_to(b"from-c", src_1).await.expect("send c");
            let frame_c = timeout(IO_TIMEOUT, driver.recv_matching(|f| parse_udp(f).is_some()))
                .await
                .unwrap_or_else(|_| {
                    panic!("timeout waiting for unsolicited peer C UDP on {backend:?}")
                })
                .expect("downlink closed");
            assert_eq!(parse_udp(&frame_c), Some((GATEWAY_IP, port_c, b"from-c".to_vec())));
        },
    )
    .await;
}

#[tokio::test]
async fn test_tcp_out_of_order_and_retransmit_equivalence() {
    run_backends_xfail_legacy_native(
        &["TCP reorder mismatch on Native", "server read timeout on Native", "ConnectionReset"],
        |backend| async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let host_port = listener.local_addr().expect("addr").port();
            let server_task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = Vec::new();
                stream.read_to_end(&mut buf).await.expect("read");
                buf
            });

            let mut driver = SlirpTestDriver::new(backend, Some(TEST_DNS_SERVER.to_string())).await;
            let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IP).await;
            let flow = guest_tcp_flow(gw_mac, 53000, host_port);

            driver.send_packet(flow.frame(1000, 0, TCP_FLAG_SYN, &[])).await.expect("syn");

            let syn_ack = timeout(
                IO_TIMEOUT,
                driver.recv_matching(|f| flow.parse_reply(f).is_some_and(|r| r.syn && r.ack)),
            )
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for SYN-ACK on {backend:?}"))
            .expect("closed");
            let server_seq = flow.parse_reply(&syn_ack).expect("tcp").seq.wrapping_add(1);

            let ack = flow.frame(1001, server_seq, TCP_FLAG_ACK, &[]);
            let seg2 = flow.frame(1007, server_seq, TCP_FLAG_ACK, b"world!");
            let seg1 = flow.frame(1001, server_seq, TCP_FLAG_ACK, b"hello ");
            let fin = flow.frame(1013, server_seq, TCP_FLAG_ACK | TCP_FLAG_FIN, &[]);

            for pkt in [ack, seg2, seg1.clone(), seg1, fin] {
                driver.send_packet(pkt).await.expect("send");
            }

            let received = timeout(IO_TIMEOUT, server_task)
                .await
                .unwrap_or_else(|_| panic!("server read timeout on {backend:?}"))
                .expect("join");
            assert_eq!(received, b"hello world!", "TCP reorder mismatch on {backend:?}");
        },
    )
    .await;
}

#[tokio::test]
async fn test_icmp_time_exceeded_equivalence() {
    run_backends_xfail_legacy_native(
        &["reply dst MAC [de, ad, be, ef, 12, 34]"],
        |backend| async move {
            let mut driver = SlirpTestDriver::new(backend, Some(TEST_DNS_SERVER.to_string())).await;
            let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IP).await;

            let remote_dst = [198, 51, 100, 1];
            let mut pkt = build_udp_packet_with_dst_mac(
                &GUEST_MAC,
                &gw_mac,
                &GUEST_IP.octets(),
                &remote_dst,
                55000,
                9999,
                b"ttl1",
            );
            let ip_hdr = pkt
                .get_mut(EthernetFrame::LEN..EthernetFrame::LEN + Ipv4Header::LEN)
                .expect("IPv4 header slice");
            assert!(Ipv4Header::update_with_checksum(ip_hdr, |hdr| hdr.ttl = 1), "update IPv4 TTL");
            driver.send_packet(Bytes::from(pkt)).await.expect("send ttl=1");

            let reply = timeout(
                IO_TIMEOUT,
                driver.recv_matching(|f| {
                    EthernetFrame::parse(f)
                        .filter(|(e, _)| e.ethertype.get() == ether_type::IPV4)
                        .and_then(|(_, p)| Ipv4Header::parse(p))
                        .filter(|(ip, _)| ip.protocol == IP_P_ICMP)
                        .and_then(|(_, p)| IcmpHeader::parse(p))
                        .is_some_and(|(icmp, _)| icmp.msg_type() == Some(IcmpType::TimeExceeded))
                }),
            )
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for ICMP Time Exceeded on {backend:?}"))
            .expect("closed");

            let (eth, eth_p) = EthernetFrame::parse(&reply).expect("eth");
            let (ip, icmp_raw) = Ipv4Header::parse(eth_p).expect("ip");
            assert_eq!(
                eth.dst_addr.bytes, GUEST_MAC,
                "reply dst MAC {:02x?} on {backend:?}",
                eth.dst_addr.bytes
            );
            assert_eq!(IpAddr::V4(Ipv4Addr::from(ip.dest_addr)), IpAddr::V4(GUEST_IP));
            let (icmp, icmp_body) = IcmpHeader::parse(icmp_raw).expect("icmp");
            assert_eq!(icmp.icmp_code, 0, "expected TTL exceeded in transit on {backend:?}");
            let (quoted_ip, _) = Ipv4Header::parse(icmp_body).expect("quoted ipv4");
            assert_eq!(quoted_ip.dest_addr, remote_dst, "quoted dest IP mismatch on {backend:?}");
        },
    )
    .await;
}

fn build_guest_tcp_syn_with_mss(gw_mac: [u8; 6], host_port: u16, seq: u32, mss: u16) -> Bytes {
    let mss_opt =
        TcpOptionMss { kind: option_kind::MSS, len: TcpOptionMss::LEN as u8, mss: mss.into() };
    let tcp_len = TcpHeader::LEN + TcpOptionMss::LEN;
    let mut tcp_buf = vec![0u8; tcp_len];
    let mut tcp = TcpBuilder::new(&mut tcp_buf, GUEST_IP, GATEWAY_IP).expect("tcp builder");
    tcp.source_port(BULK_GUEST_PORT)
        .dest_port(host_port)
        .sequence_num(seq)
        .flags(TCP_FLAG_SYN)
        .window_size(65_535)
        .data_offset((tcp_len / TCP_DATA_OFFSET_WORD_LEN) as u8);
    tcp.options_mut().expect("tcp options").copy_from_slice(mss_opt.as_bytes());
    tcp.payload(&[]).expect("tcp payload");
    tcp.build().expect("tcp build");

    let mut raw = vec![0u8; EthernetFrame::LEN + Ipv4Header::LEN + tcp_len];
    let (eth_buf, ip_buf) = raw.split_at_mut(EthernetFrame::LEN);
    let eth = EthernetFrame::mut_from_bytes(eth_buf).expect("eth header");
    eth.dst_addr = MacAddr { bytes: gw_mac };
    eth.src_addr = MacAddr { bytes: GUEST_MAC };
    eth.ethertype = ether_type::IPV4.into();
    let mut ip = Ipv4Builder::new(ip_buf, IP_P_TCP, GUEST_IP, GATEWAY_IP).expect("ipv4 builder");
    ip.payload(&tcp_buf).expect("ipv4 payload");
    ip.build().expect("ipv4 build");
    Bytes::from(raw)
}

const PATTERN_PERIOD: usize = 251;
const PATTERN_CHUNK_LEN: usize = PATTERN_PERIOD * 256;

fn build_position_pattern(seed: u8) -> Vec<u8> {
    (0..PATTERN_CHUNK_LEN).map(|i| ((i % PATTERN_PERIOD) as u8).wrapping_add(seed)).collect()
}

fn verify_position_pattern(chunk: &[u8], start_offset: usize, seed: u8, label: &str) {
    for (i, &actual) in chunk.iter().enumerate() {
        let offset = start_offset + i;
        let expected = ((offset % PATTERN_PERIOD) as u8).wrapping_add(seed);
        assert_eq!(actual, expected, "{label} byte mismatch at offset {offset}");
    }
}

async fn run_bulk_tcp_transfer(backend: SlirpBackend, total_bytes: usize) {
    const UPLOAD_SEED: u8 = 0x11;
    const DOWNLOAD_SEED: u8 = 0x73;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let host_port = listener.local_addr().expect("addr").port();

    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let _ = stream.set_nodelay(true);
        let mut buf = vec![0u8; 64 * 1024];
        let mut received = 0usize;
        while received < total_bytes {
            let n = stream.read(&mut buf).await.expect("server read");
            assert!(n > 0, "server EOF after {received}/{total_bytes} bytes");
            verify_position_pattern(&buf[..n], received, UPLOAD_SEED, "upload");
            received += n;
        }

        let pattern = build_position_pattern(DOWNLOAD_SEED);
        let mut sent = 0usize;
        while sent < total_bytes {
            let phase = sent % PATTERN_PERIOD;
            let n = (total_bytes - sent).min(pattern.len() - phase);
            stream.write_all(&pattern[phase..phase + n]).await.expect("server write");
            sent += n;
        }
        stream.shutdown().await.expect("server shutdown");
    });

    let (runner, client) = slirp_actor::new();
    let actor = SlirpActor::new_with_backend(
        SlirpConfig::default(),
        None,
        Some(TEST_DNS_SERVER.to_string()),
        backend,
    )
    .await;
    let actor_task = tokio::spawn(runner.run(actor));

    let (uplink_tx, uplink_rx) = mpsc::unbounded_channel::<Bytes>();
    let (downlink_tx, mut downlink_rx) = mpsc::unbounded_channel::<Bytes>();
    let stream = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(uplink_rx));
    let sink: netsim_model::PacketSink =
        Box::pin(futures::sink::unfold(downlink_tx, |tx, bytes| async move {
            let _ = tx.send(bytes);
            Ok(tx)
        }));
    client.register(1, stream, sink, None, false).await.expect("register");

    uplink_tx.send(build_arp_frame(GUEST_MAC, GUEST_IP, GATEWAY_IP)).expect("send arp");
    let gw_mac = loop {
        let frame = timeout(IO_TIMEOUT, downlink_rx.recv())
            .await
            .expect("arp timeout")
            .expect("downlink closed");
        if let Some((eth, eth_p)) = EthernetFrame::parse(&frame)
            && eth.ethertype.get() == ether_type::ARP
            && let Some(arp) = ArpPacket::parse(eth_p)
            && arp.opcode.get() == arp_op::REPLY
            && arp.sender_protocol_addr == GATEWAY_IP.octets()
        {
            break arp.sender_hardware_addr.bytes;
        }
    };

    const MSS: usize = 1460;
    const GUEST_ISN: u32 = 1000;
    let flow = guest_tcp_flow(gw_mac, BULK_GUEST_PORT, host_port);
    let mut snd_una = GUEST_ISN;
    let mut snd_nxt = GUEST_ISN.wrapping_add(1);
    let mut peer_wnd: usize = 65_535;
    uplink_tx
        .send(build_guest_tcp_syn_with_mss(gw_mac, host_port, GUEST_ISN, MSS as u16))
        .expect("send syn");

    let mut rcv_nxt = 0u32;
    let mut established = false;
    let mut ooo: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    let tx_pattern = build_position_pattern(UPLOAD_SEED);
    let mut uploaded_acked = 0usize;
    let mut uploaded_sent = 0usize;
    let mut downloaded = 0usize;
    let mut last_tx = Instant::now();
    let mut pending_rx: Option<Bytes> = None;

    let deadline = Instant::now() + Duration::from_secs(30);
    while downloaded < total_bytes {
        assert!(
            Instant::now() < deadline,
            "bulk TCP timeout on {backend:?} (acked={uploaded_acked}, sent={uploaded_sent}, down={downloaded})"
        );

        let mut need_ack = false;
        let frames =
            pending_rx.take().into_iter().chain(std::iter::from_fn(|| downlink_rx.try_recv().ok()));
        for frame in frames {
            let Some(reply) = flow.parse_reply(&frame) else {
                continue;
            };
            if !established {
                if reply.syn && reply.ack && reply.ack_num == snd_nxt {
                    established = true;
                    snd_una = snd_nxt;
                    rcv_nxt = reply.seq.wrapping_add(1);
                    peer_wnd = usize::from(reply.window);
                    need_ack = true;
                }
                continue;
            }
            if reply.ack {
                let diff = reply.ack_num.wrapping_sub(snd_una) as usize;
                let in_flight = snd_nxt.wrapping_sub(snd_una) as usize;
                if diff <= in_flight {
                    if diff > 0 {
                        snd_una = reply.ack_num;
                        uploaded_acked += diff;
                    }
                    peer_wnd = usize::from(reply.window);
                }
            }
            if !reply.payload.is_empty() {
                let rel = reply.seq.wrapping_sub(rcv_nxt).cast_signed();
                let skip = if rel < 0 { rel.unsigned_abs() as usize } else { 0 };
                if skip < reply.payload.len() {
                    let fresh = &reply.payload[skip..];
                    if rel <= 0 {
                        verify_position_pattern(fresh, downloaded, DOWNLOAD_SEED, "download");
                        downloaded += fresh.len();
                        rcv_nxt = rcv_nxt.wrapping_add(fresh.len() as u32);
                        while let Some(entry) = ooo.first_entry()
                            && *entry.key() <= downloaded
                        {
                            let (off, chunk) = entry.remove_entry();
                            let overlap = downloaded - off;
                            if overlap < chunk.len() {
                                let tail = &chunk[overlap..];
                                verify_position_pattern(
                                    tail,
                                    downloaded,
                                    DOWNLOAD_SEED,
                                    "download",
                                );
                                downloaded += tail.len();
                                rcv_nxt = rcv_nxt.wrapping_add(tail.len() as u32);
                            }
                        }
                    } else {
                        let start = downloaded + rel as usize;
                        ooo.entry(start)
                            .and_modify(|prev| {
                                if fresh.len() > prev.len() {
                                    *prev = fresh.to_vec();
                                }
                            })
                            .or_insert_with(|| fresh.to_vec());
                    }
                }
                need_ack = true;
            }
            if reply.fin && reply.seq.wrapping_add(reply.payload.len() as u32) == rcv_nxt {
                rcv_nxt = rcv_nxt.wrapping_add(1);
                need_ack = true;
            }
        }

        if established {
            let mut sent_any = false;
            while uploaded_sent < total_bytes {
                let in_flight = uploaded_sent - uploaded_acked;
                let avail = peer_wnd.saturating_sub(in_flight);
                if avail == 0 {
                    break;
                }
                let phase = uploaded_sent % PATTERN_PERIOD;
                let n =
                    (total_bytes - uploaded_sent).min(avail).min(MSS).min(tx_pattern.len() - phase);
                let frame =
                    flow.frame(snd_nxt, rcv_nxt, TCP_FLAG_ACK, &tx_pattern[phase..phase + n]);
                uplink_tx.send(frame).expect("send data");
                snd_nxt = snd_nxt.wrapping_add(n as u32);
                uploaded_sent += n;
                sent_any = true;
                need_ack = false;
                last_tx = Instant::now();
            }
            if !sent_any
                && uploaded_sent > uploaded_acked
                && last_tx.elapsed() >= Duration::from_millis(200)
            {
                let phase = uploaded_acked % PATTERN_PERIOD;
                let n = (uploaded_sent - uploaded_acked).min(MSS).min(tx_pattern.len() - phase);
                let frame =
                    flow.frame(snd_una, rcv_nxt, TCP_FLAG_ACK, &tx_pattern[phase..phase + n]);
                uplink_tx.send(frame).expect("retx data");
                last_tx = Instant::now();
                need_ack = false;
            } else if !sent_any
                && uploaded_sent < total_bytes
                && peer_wnd == 0
                && last_tx.elapsed() >= Duration::from_millis(200)
            {
                // Send a 1-byte zero-window probe so a lost window update cannot stall upload.
                let phase = uploaded_sent % PATTERN_PERIOD;
                let frame = flow.frame(snd_nxt, rcv_nxt, TCP_FLAG_ACK, &tx_pattern[phase..=phase]);
                uplink_tx.send(frame).expect("zwp data");
                snd_nxt = snd_nxt.wrapping_add(1);
                uploaded_sent += 1;
                last_tx = Instant::now();
                need_ack = false;
            }
            if need_ack {
                uplink_tx.send(flow.frame(snd_nxt, rcv_nxt, TCP_FLAG_ACK, &[])).expect("send ack");
            }
        } else if last_tx.elapsed() >= Duration::from_millis(200) {
            uplink_tx
                .send(build_guest_tcp_syn_with_mss(gw_mac, host_port, GUEST_ISN, MSS as u16))
                .expect("retx syn");
            last_tx = Instant::now();
        }

        if downloaded >= total_bytes {
            break;
        }
        tokio::select! {
            frame = downlink_rx.recv() => {
                pending_rx = Some(frame.expect("downlink closed unexpectedly during bulk transfer"));
            }
            () = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
    }

    timeout(IO_TIMEOUT, server_task).await.expect("server task timeout").expect("server");

    drop(client);
    actor_task.abort();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_udp_closed_port_returns_icmp_port_unreachable() {
    super::test_driver::xfail_legacy_native(&["reply dst MAC [de, ad, be, ef, 12, 34]"], async {
        // Hold the ephemeral port on 127.0.0.43 so no wildcard 0.0.0.0 socket can
        // claim it, and target the test-exclusive loopback IP 127.0.0.42:<port> so
        // parallel 127.0.0.1 tests cannot collide with it.
        let guard_sock = UdpSocket::bind("127.0.0.43:0").await.expect("bind guard");
        let closed_port = guard_sock.local_addr().expect("addr").port();
        let closed_loopback = Ipv4Addr::new(127, 0, 0, 42);

        let mut driver =
            SlirpTestDriver::new(SlirpBackend::Native, Some(TEST_DNS_SERVER.to_string())).await;
        let gw_mac = driver.resolve_gateway_mac(GUEST_MAC, GUEST_IP).await;
        let pkt = build_udp_packet_with_dst_mac(
            &GUEST_MAC,
            &gw_mac,
            &GUEST_IP.octets(),
            &closed_loopback.octets(),
            53001,
            closed_port,
            b"knock",
        );
        driver.send_packet(Bytes::from(pkt)).await.expect("send udp");

        let is_port_unreach = |frame: &Bytes| -> bool {
            EthernetFrame::parse(frame)
                .filter(|(e, _)| e.ethertype.get() == ether_type::IPV4)
                .and_then(|(_, p)| Ipv4Header::parse(p))
                .filter(|(ip, _)| ip.protocol == IP_P_ICMP)
                .and_then(|(_, p)| IcmpHeader::parse(p))
                .is_some_and(|(icmp, _)| {
                    icmp.msg_type() == Some(IcmpType::DestUnreachable)
                        && icmp.icmp_code
                            == netsim_packets::Icmpv4UnreachableCode::PortUnreachable as u8
                })
        };
        let reply = timeout(IO_TIMEOUT, driver.recv_matching(is_port_unreach))
            .await
            .expect("timeout waiting for ICMP port unreachable")
            .expect("downlink closed");
        let (eth, eth_p) = EthernetFrame::parse(&reply).expect("eth");
        let (ip, icmp_raw) = Ipv4Header::parse(eth_p).expect("ip");
        assert_eq!(eth.dst_addr.bytes, GUEST_MAC, "reply dst MAC {:02x?}", eth.dst_addr.bytes);
        assert_eq!(ip.dest_addr, GUEST_IP.octets());
        let (_, icmp_body) = IcmpHeader::parse(icmp_raw).expect("icmp");
        let (quoted_ip, quoted_ip_p) = Ipv4Header::parse(icmp_body).expect("quoted ipv4");
        assert_eq!(quoted_ip.dest_addr, closed_loopback.octets());
        let (quoted_udp, _) = UdpHeader::parse(quoted_ip_p).expect("quoted udp");
        assert_eq!(quoted_udp.dest_port.get(), closed_port);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_tcp_bulk_transfer_equivalence() {
    for &backend in available_backends() {
        // Legacy native SLIRP drops/reorders bulk TCP segments on Windows;
        // native coverage is enabled at the sans-IO cutover.
        if backend == SlirpBackend::Native {
            continue;
        }
        run_bulk_tcp_transfer(backend, BULK_BYTES).await;
    }
}
