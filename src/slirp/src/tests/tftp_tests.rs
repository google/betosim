// Copyright 2023-2025 The Android Open Source Project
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

use std::{fs::File, io::Write};

use bytes::Bytes;
use netsim_packets::{EthernetFrame, Ipv4Header, TFTP_PORT, UdpHeader};
use tempfile::TempDir;
use zerocopy::FromBytes;

use crate::{
    Slirp,
    api::{Config, SlirpRequest, SlirpResponse},
};

const CLIENT_PORT: u16 = 23456;
const OTHER_CLIENT_PORT: u16 = 23457;
const TFTP_BLOCK_SIZE: usize = 512;

const OP_WRQ: u16 = 2;
const OP_DATA: u16 = 3;
const OP_ACK: u16 = 4;
const OP_ERROR: u16 = 5;
const OP_UNKNOWN: u16 = 99;

const ERR_NOT_FOUND: u16 = 1;
const ERR_ACCESS_VIOLATION: u16 = 2;
const ERR_ILLEGAL_OP: u16 = 4;
const ERR_UNKNOWN_TID: u16 = 5;

fn build_rrq_packet(filename: &str) -> Vec<u8> {
    let mut packet = vec![0u8, 1]; // Opcode 1 (RRQ)
    packet.extend_from_slice(filename.as_bytes());
    packet.push(0);
    packet.extend_from_slice(b"octet");
    packet.push(0);
    packet
}

fn build_ack_packet(block_num: u16) -> Vec<u8> {
    let mut packet = vec![0u8, 4]; // Opcode 4 (ACK)
    packet.extend_from_slice(&block_num.to_be_bytes());
    packet
}

fn inject_udp_packet(
    slirp: &mut Slirp,
    payload: &[u8],
    src_port: u16,
    dst_port: u16,
) -> Vec<SlirpResponse> {
    use netsim_packets::{Ipv4Builder, UdpBuilder};

    let mut udp_packet = vec![0u8; 8 + payload.len()];
    let mut udp_builder = UdpBuilder::new(
        &mut udp_packet,
        slirp.config.guest_ipv4,
        slirp.config.host_ipv4,
        src_port,
        dst_port,
    )
    .unwrap();
    udp_builder.payload(payload).unwrap();
    udp_builder.build().unwrap();

    let mut ip_packet = vec![0u8; 20 + udp_packet.len()];
    let (ip_header, ip_payload) = ip_packet.split_at_mut(20);
    let mut ipv4_builder = Ipv4Builder::new(
        ip_header,
        netsim_packets::IP_P_UDP,
        slirp.config.guest_ipv4,
        slirp.config.host_ipv4, // gateway
    )
    .unwrap();
    ipv4_builder.payload_len(udp_packet.len());
    ipv4_builder.build();
    ip_payload.copy_from_slice(&udp_packet);

    let mut eth_packet = vec![0u8; 14 + ip_packet.len()];
    let (eth_header, eth_payload) = eth_packet.split_at_mut(14);
    let eth_frame = EthernetFrame::mut_from_bytes(eth_header).unwrap();
    eth_frame.dst_addr = slirp.config.gateway_mac;
    eth_frame.src_addr = slirp.config.guest_mac;
    eth_frame.ethertype = 0x0800.into();
    eth_payload.copy_from_slice(&ip_packet);

    slirp.handle_request(SlirpRequest::Packet(Bytes::copy_from_slice(&eth_packet)))
}

fn parse_tftp_packet(packet: &[u8]) -> (u16, u16, Vec<u8>) {
    let (_, eth_payload) = EthernetFrame::parse(packet).unwrap();
    let (_, ip_payload) = Ipv4Header::parse(eth_payload).unwrap();
    let (_, udp_payload) = UdpHeader::parse(ip_payload).unwrap();

    assert!(udp_payload.len() >= 4);
    let opcode = u16::from_be_bytes([udp_payload[0], udp_payload[1]]);
    let block_or_err = u16::from_be_bytes([udp_payload[2], udp_payload[3]]);
    let data = udp_payload[4..].to_vec();
    (opcode, block_or_err, data)
}

fn get_udp_dest_port(packet: &[u8]) -> u16 {
    let (_, eth_payload) = EthernetFrame::parse(packet).unwrap();
    let (_, ip_payload) = Ipv4Header::parse(eth_payload).unwrap();
    // The source port of the reply packet is our TID!
    u16::from_be_bytes([ip_payload[0], ip_payload[1]])
}

#[test]
fn test_tftp_rrq_success() {
    let tmp_dir = TempDir::new().unwrap();
    let file_path = tmp_dir.path().join("test.txt");
    let file_content = b"hello tftp world!";
    {
        let mut file = File::create(&file_path).unwrap();
        file.write_all(file_content).unwrap();
    }

    let config = Config { tftp_root: Some(tmp_dir.path().to_path_buf()), ..Config::default() };
    let mut slirp = Slirp::new(config);

    // 1. Send RRQ for test.txt
    let rrq = build_rrq_packet("test.txt");
    let responses = inject_udp_packet(&mut slirp, &rrq, 23456, 69);

    // Should return 1 packet (DATA block 1)
    assert_eq!(responses.len(), 1);
    let SlirpResponse::Packet(packet) = &responses[0] else {
        panic!("Expected Packet response");
    };

    let (opcode, block_num, data) = parse_tftp_packet(packet);
    assert_eq!(opcode, 3); // DATA
    assert_eq!(block_num, 1); // block 1
    assert_eq!(data, file_content);

    let tid = get_udp_dest_port(packet);
    assert!(tid >= 50000);

    // 2. Send ACK for block 1
    let ack = build_ack_packet(1);
    let responses2 = inject_udp_packet(&mut slirp, &ack, 23456, tid);

    // Since the file was small, transfer is complete, no more packets should be
    // sent!
    assert!(responses2.is_empty());
}

#[test]
fn test_tftp_large_file() {
    let tmp_dir = TempDir::new().unwrap();
    let file_path = tmp_dir.path().join("large.bin");
    // Create a 1000 bytes file (DATA 1: 512, DATA 2: 488)
    let file_content = vec![0x41u8; 1000];
    {
        let mut file = File::create(&file_path).unwrap();
        file.write_all(&file_content).unwrap();
    }

    let config = Config { tftp_root: Some(tmp_dir.path().to_path_buf()), ..Config::default() };
    let mut slirp = Slirp::new(config);

    // 1. Send RRQ
    let rrq = build_rrq_packet("large.bin");
    let responses = inject_udp_packet(&mut slirp, &rrq, 23456, 69);
    assert_eq!(responses.len(), 1);

    let SlirpResponse::Packet(packet1) = &responses[0] else {
        panic!("Expected Packet");
    };
    let (opcode, block_num, data) = parse_tftp_packet(packet1);
    assert_eq!(opcode, 3);
    assert_eq!(block_num, 1);
    assert_eq!(data.len(), 512);
    assert_eq!(data, file_content[..512]);

    let tid = get_udp_dest_port(packet1);

    // 2. Send ACK 1
    let ack1 = build_ack_packet(1);
    let responses2 = inject_udp_packet(&mut slirp, &ack1, 23456, tid);
    assert_eq!(responses2.len(), 1);

    let SlirpResponse::Packet(packet2) = &responses2[0] else {
        panic!("Expected Packet");
    };
    let (opcode, block_num, data) = parse_tftp_packet(packet2);
    assert_eq!(opcode, 3);
    assert_eq!(block_num, 2);
    assert_eq!(data.len(), 488);
    assert_eq!(data, file_content[512..]);

    // 3. Send ACK 2
    let ack2 = build_ack_packet(2);
    let responses3 = inject_udp_packet(&mut slirp, &ack2, 23456, tid);
    assert!(responses3.is_empty()); // Done!
}

#[test]
fn test_tftp_retransmission() {
    let tmp_dir = TempDir::new().unwrap();
    let file_path = tmp_dir.path().join("large.bin");
    let file_content = vec![0x41u8; 1000];
    {
        let mut file = File::create(&file_path).unwrap();
        file.write_all(&file_content).unwrap();
    }

    let config = Config { tftp_root: Some(tmp_dir.path().to_path_buf()), ..Config::default() };
    let mut slirp = Slirp::new(config);

    // 1. Send RRQ -> DATA 1
    let rrq = build_rrq_packet("large.bin");
    let responses = inject_udp_packet(&mut slirp, &rrq, 23456, 69);
    let SlirpResponse::Packet(packet1) = &responses[0] else {
        panic!("Expected Packet");
    };
    let tid = get_udp_dest_port(packet1);

    // 2. Send ACK 1 -> DATA 2
    let ack1 = build_ack_packet(1);
    let responses2 = inject_udp_packet(&mut slirp, &ack1, 23456, tid);
    let SlirpResponse::Packet(packet2) = &responses2[0] else {
        panic!("Expected Packet");
    };
    let (_, block_num, _) = parse_tftp_packet(packet2);
    assert_eq!(block_num, 2);

    // 3. Simulate client missing DATA 2 and sending duplicate ACK 1 again!
    let responses3 = inject_udp_packet(&mut slirp, &ack1, 23456, tid);
    assert_eq!(responses3.len(), 1);

    // Server must retransmit DATA 2!
    let SlirpResponse::Packet(packet3) = &responses3[0] else {
        panic!("Expected Packet");
    };
    let (opcode, block_num, data) = parse_tftp_packet(packet3);
    assert_eq!(opcode, 3);
    assert_eq!(block_num, 2);
    assert_eq!(data.len(), 488);
}

#[test]
fn test_tftp_security_traversal() {
    let tmp_dir = TempDir::new().unwrap();

    let config = Config { tftp_root: Some(tmp_dir.path().to_path_buf()), ..Config::default() };
    let mut slirp = Slirp::new(config);

    // Try to escape using ..
    let rrq = build_rrq_packet("../escape.txt");
    let responses = inject_udp_packet(&mut slirp, &rrq, 23456, 69);

    assert_eq!(responses.len(), 1);
    let SlirpResponse::Packet(packet) = &responses[0] else {
        panic!("Expected Packet");
    };

    let (opcode, err_code, _) = parse_tftp_packet(packet);
    assert_eq!(opcode, 5); // ERROR
    assert_eq!(err_code, 2); // Access violation
}

#[test]
fn test_tftp_malformed_rrq() {
    const CLIENT_PORT: u16 = 23456;
    const OP_RRQ: u16 = 1;
    const OP_ERROR: u16 = 5;
    const ERR_ILLEGAL_OP: u16 = 4;

    let tmp_dir = TempDir::new().unwrap();
    let config = Config { tftp_root: Some(tmp_dir.path().to_path_buf()), ..Config::default() };
    let mut slirp = Slirp::new(config);

    for malformed_payload in [
        // Missing null terminator after filename
        [&OP_RRQ.to_be_bytes()[..], b"test.txt"].concat(),
        // Null-terminated filename, but missing null terminator after mode
        [&OP_RRQ.to_be_bytes()[..], b"test.txt\0octet"].concat(),
    ] {
        let responses = inject_udp_packet(&mut slirp, &malformed_payload, CLIENT_PORT, TFTP_PORT);
        assert_eq!(responses.len(), 1);
        let SlirpResponse::Packet(packet) = &responses[0] else {
            panic!("Expected Packet response");
        };
        let (opcode, err_code, data) = parse_tftp_packet(packet);
        assert_eq!(opcode, OP_ERROR);
        assert_eq!(err_code, ERR_ILLEGAL_OP);
        assert_eq!(data, b"Malformed RRQ\0");
    }
}

fn slirp_with_tftp_root() -> (TempDir, Slirp) {
    let tmp_dir = TempDir::new().unwrap();
    let config = Config { tftp_root: Some(tmp_dir.path().to_path_buf()), ..Config::default() };
    (tmp_dir, Slirp::new(config))
}

fn slirp_with_file(filename: &str, content: &[u8]) -> (TempDir, Slirp) {
    let (tmp_dir, slirp) = slirp_with_tftp_root();
    File::create(tmp_dir.path().join(filename)).unwrap().write_all(content).unwrap();
    (tmp_dir, slirp)
}

fn start_two_block_session(content: &[u8]) -> (TempDir, Slirp, u16) {
    let (tmp_dir, mut slirp) = slirp_with_file("two_blocks.bin", content);
    let responses =
        inject_udp_packet(&mut slirp, &build_rrq_packet("two_blocks.bin"), CLIENT_PORT, TFTP_PORT);
    let [SlirpResponse::Packet(packet)] = responses.as_slice() else {
        panic!("expected DATA block 1, got {responses:?}");
    };
    let tid = get_udp_dest_port(packet);
    (tmp_dir, slirp, tid)
}

fn assert_tftp_error(responses: &[SlirpResponse], expected_err_code: u16) -> &Bytes {
    let [SlirpResponse::Packet(packet)] = responses else {
        panic!("expected single TFTP ERROR packet, got {responses:?}");
    };
    let (opcode, err_code, _) = parse_tftp_packet(packet);
    assert_eq!(opcode, OP_ERROR);
    assert_eq!(err_code, expected_err_code);
    packet
}

fn assert_tftp_data(responses: &[SlirpResponse], expected_block: u16) -> (u16, Vec<u8>) {
    let [SlirpResponse::Packet(packet)] = responses else {
        panic!("expected single TFTP DATA packet, got {responses:?}");
    };
    let (opcode, block_num, data) = parse_tftp_packet(packet);
    assert_eq!(opcode, OP_DATA);
    assert_eq!(block_num, expected_block);
    (get_udp_dest_port(packet), data)
}

fn build_error_packet(err_code: u16, msg: &str) -> Vec<u8> {
    [&OP_ERROR.to_be_bytes()[..], &err_code.to_be_bytes(), msg.as_bytes(), &[0]].concat()
}

fn parse_ipv4_udp_ports(packet: &[u8]) -> (u16, u16) {
    let (_, eth_payload) = EthernetFrame::parse(packet).unwrap();
    let (_, ip_payload) = Ipv4Header::parse(eth_payload).unwrap();
    let (udp_header, _) = UdpHeader::parse(ip_payload).unwrap();
    (udp_header.source_port.get(), udp_header.dest_port.get())
}

#[test]
fn test_tftp_short_packet_ignored() {
    let (_tmp_dir, mut slirp) = slirp_with_tftp_root();

    let responses = inject_udp_packet(&mut slirp, &[0x01], CLIENT_PORT, TFTP_PORT);

    assert!(responses.is_empty());
}

#[test]
fn test_tftp_wrq_rejected_with_access_violation() {
    let (_tmp_dir, mut slirp) = slirp_with_tftp_root();
    let wrq = [&OP_WRQ.to_be_bytes()[..], b"upload.bin\0octet\0"].concat();

    let responses = inject_udp_packet(&mut slirp, &wrq, CLIENT_PORT, TFTP_PORT);

    assert_tftp_error(&responses, ERR_ACCESS_VIOLATION);
}

#[test]
fn test_tftp_unknown_opcode_rejected_with_illegal_op() {
    let (_tmp_dir, mut slirp) = slirp_with_tftp_root();
    let unknown_opcode_pkt = [&OP_UNKNOWN.to_be_bytes()[..], &1u16.to_be_bytes()].concat();

    let responses = inject_udp_packet(&mut slirp, &unknown_opcode_pkt, CLIENT_PORT, TFTP_PORT);

    assert_tftp_error(&responses, ERR_ILLEGAL_OP);
}

#[test]
fn test_tftp_rrq_disabled_when_tftp_root_none() {
    let mut slirp = Slirp::new(Config { tftp_root: None, ..Config::default() });
    let rrq = build_rrq_packet("boot.bin");

    let responses = inject_udp_packet(&mut slirp, &rrq, CLIENT_PORT, TFTP_PORT);

    assert_tftp_error(&responses, ERR_ACCESS_VIOLATION);
}

#[test]
fn test_tftp_rrq_missing_file_returns_not_found() {
    let (_tmp_dir, mut slirp) = slirp_with_tftp_root();
    let rrq = build_rrq_packet("missing.bin");

    let responses = inject_udp_packet(&mut slirp, &rrq, CLIENT_PORT, TFTP_PORT);

    assert_tftp_error(&responses, ERR_NOT_FOUND);
}

#[test]
fn test_tftp_rrq_rejects_absolute_path() {
    let (_tmp_dir, mut slirp) = slirp_with_tftp_root();
    let rrq = build_rrq_packet("/nonexistent/boot.bin");

    let responses = inject_udp_packet(&mut slirp, &rrq, CLIENT_PORT, TFTP_PORT);

    assert_tftp_error(&responses, ERR_ACCESS_VIOLATION);
}

#[test]
fn test_tftp_rrq_rejects_backslash_traversal() {
    let (_tmp_dir, mut slirp) = slirp_with_tftp_root();
    let rrq = build_rrq_packet(r"sub\..\..\escape.txt");

    let responses = inject_udp_packet(&mut slirp, &rrq, CLIENT_PORT, TFTP_PORT);

    assert_tftp_error(&responses, ERR_ACCESS_VIOLATION);
}

// Symlink creation on Windows requires elevated privileges (SeCreateSymbolicLinkPrivilege).
#[cfg(unix)]
#[test]
fn test_tftp_rrq_rejects_symlink_escaping_root() {
    let outside_dir = TempDir::new().unwrap();
    let outside_file = outside_dir.path().join("secret.txt");
    File::create(&outside_file).unwrap().write_all(b"outside-secret").unwrap();

    let (tftp_dir, mut slirp) = slirp_with_tftp_root();
    std::os::unix::fs::symlink(&outside_file, tftp_dir.path().join("escape_link")).unwrap();

    let rrq = build_rrq_packet("escape_link");
    let responses = inject_udp_packet(&mut slirp, &rrq, CLIENT_PORT, TFTP_PORT);

    assert_tftp_error(&responses, ERR_ACCESS_VIOLATION);
}

#[test]
fn test_tftp_exact_block_size_sends_empty_final_block() {
    let file_content = vec![0x5Au8; TFTP_BLOCK_SIZE];
    let (_tmp_dir, mut slirp) = slirp_with_file("exact.bin", &file_content);

    let responses1 =
        inject_udp_packet(&mut slirp, &build_rrq_packet("exact.bin"), CLIENT_PORT, TFTP_PORT);
    let (tid, data1) = assert_tftp_data(&responses1, 1);
    assert_eq!(data1, file_content);

    let responses2 = inject_udp_packet(&mut slirp, &build_ack_packet(1), CLIENT_PORT, tid);
    let (_, data2) = assert_tftp_data(&responses2, 2);
    assert!(data2.is_empty());

    let responses3 = inject_udp_packet(&mut slirp, &build_ack_packet(2), CLIENT_PORT, tid);
    assert!(responses3.is_empty());
}

#[test]
fn test_tftp_ack_for_unknown_tid_returns_unknown_tid_error() {
    let (_tmp_dir, mut slirp) = slirp_with_tftp_root();

    let responses = inject_udp_packet(&mut slirp, &build_ack_packet(1), CLIENT_PORT, TFTP_PORT);

    assert_tftp_error(&responses, ERR_UNKNOWN_TID);
}

#[test]
fn test_tftp_ack_from_unexpected_client_rejected_without_dropping_session() {
    let file_content = vec![0x33u8; TFTP_BLOCK_SIZE + 88];
    let (_tmp_dir, mut slirp, tid) = start_two_block_session(&file_content);

    let err_responses = inject_udp_packet(&mut slirp, &build_ack_packet(1), OTHER_CLIENT_PORT, tid);
    let err_packet = assert_tftp_error(&err_responses, ERR_UNKNOWN_TID);
    assert_eq!(parse_ipv4_udp_ports(err_packet), (tid, OTHER_CLIENT_PORT));

    let responses2 = inject_udp_packet(&mut slirp, &build_ack_packet(1), CLIENT_PORT, tid);
    let (_, data2) = assert_tftp_data(&responses2, 2);
    assert_eq!(data2, file_content[TFTP_BLOCK_SIZE..]);
}

#[test]
fn test_tftp_malformed_ack_ignored_without_dropping_session() {
    let file_content = vec![0x44u8; TFTP_BLOCK_SIZE + 16];
    let (_tmp_dir, mut slirp, tid) = start_two_block_session(&file_content);

    let malformed_ack = [&OP_ACK.to_be_bytes()[..], &[0x00]].concat();
    let ignored = inject_udp_packet(&mut slirp, &malformed_ack, CLIENT_PORT, tid);
    assert!(ignored.is_empty());

    let responses2 = inject_udp_packet(&mut slirp, &build_ack_packet(1), CLIENT_PORT, tid);
    assert_tftp_data(&responses2, 2);
}

#[test]
fn test_tftp_unexpected_block_ack_ignored_without_retransmit() {
    let file_content = vec![0x55u8; TFTP_BLOCK_SIZE + 16];
    let (_tmp_dir, mut slirp, tid) = start_two_block_session(&file_content);

    let ignored = inject_udp_packet(&mut slirp, &build_ack_packet(99), CLIENT_PORT, tid);
    assert!(ignored.is_empty());

    let responses2 = inject_udp_packet(&mut slirp, &build_ack_packet(1), CLIENT_PORT, tid);
    assert_tftp_data(&responses2, 2);
}

#[test]
fn test_tftp_client_error_terminates_active_session() {
    let file_content = vec![0x66u8; TFTP_BLOCK_SIZE + 16];
    let (_tmp_dir, mut slirp, tid) = start_two_block_session(&file_content);

    let err_responses =
        inject_udp_packet(&mut slirp, &build_error_packet(0, "client abort"), CLIENT_PORT, tid);
    assert!(err_responses.is_empty());

    // After termination, the TID is no longer handled by TFTP, so ACKing block 1 emits no DATA
    // packet.
    let post_abort = inject_udp_packet(&mut slirp, &build_ack_packet(1), CLIENT_PORT, tid);
    assert!(!post_abort.iter().any(|r| matches!(r, SlirpResponse::Packet(_))));
}

#[test]
fn test_tftp_short_client_error_ignored() {
    let file_content = vec![0x77u8; TFTP_BLOCK_SIZE + 16];
    let (_tmp_dir, mut slirp, tid) = start_two_block_session(&file_content);

    let short_error = [&OP_ERROR.to_be_bytes()[..], &[0x00]].concat();
    let ignored = inject_udp_packet(&mut slirp, &short_error, CLIENT_PORT, tid);
    assert!(ignored.is_empty());

    let responses2 = inject_udp_packet(&mut slirp, &build_ack_packet(1), CLIENT_PORT, tid);
    assert_tftp_data(&responses2, 2);
}
