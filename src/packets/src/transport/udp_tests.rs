// Copyright 2025 The Android Open Source Project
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

use super::*;

#[test]
fn test_udp_header_parsing() {
    // Sample UDP header: source port 12345, dest port 80, length 28, checksum
    // 0xABCD
    let bytes: [u8; 8] = [0x30, 0x39, 0x00, 0x50, 0x00, 0x1C, 0xAB, 0xCD];
    let (header, rest) = UdpHeader::parse(&bytes).expect("Failed to parse UDP header");

    assert_eq!(header.source_port.get(), 12345);
    assert_eq!(header.dest_port.get(), 80);
    assert_eq!(header.length.get(), 28);
    assert_eq!(header.checksum.get(), 0xABCD);
    assert!(rest.is_empty());
}

#[test]
fn test_udp_header_with_payload() {
    let bytes: [u8; 12] = [0x30, 0x39, 0x00, 0x50, 0x00, 0x1C, 0xAB, 0xCD, 0xDE, 0xAD, 0xBE, 0xEF];
    let (header, rest) = UdpHeader::parse(&bytes).expect("Failed to parse UDP header");

    assert_eq!(header.source_port.get(), 12345);
    assert_eq!(rest.len(), 4);
    assert_eq!(rest, &[0xDE, 0xAD, 0xBE, 0xEF]);
}

#[test]
fn test_udp_header_too_short() {
    let bytes: [u8; 7] = [0x30, 0x39, 0x00, 0x50, 0x00, 0x1C, 0xAB];
    assert!(UdpHeader::parse(&bytes).is_none());
}

#[test]
fn test_udp_header_clips_trailing_padding() {
    let mut bytes = Vec::new();
    // 8-byte UDP header: source port 12345, dest port 80, length 12, checksum 0
    bytes.extend_from_slice(&[0x30, 0x39, 0x00, 0x50, 0x00, 0x0C, 0x00, 0x00]);
    // 4 bytes payload
    bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    // 14 bytes trailing padding
    bytes.extend_from_slice(&[0x00; 14]);

    let (header, payload) =
        UdpHeader::parse(&bytes).expect("Failed to parse UDP header with padding");

    assert_eq!(header.length.get(), 12);
    assert_eq!(payload, &[0xDE, 0xAD, 0xBE, 0xEF]);
}

#[test]
fn test_udp_header_invalid_length() {
    // 8-byte UDP header + 4 bytes data, but length field is 6 (< 8)
    let bytes: [u8; 12] = [0x30, 0x39, 0x00, 0x50, 0x00, 0x06, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04];
    assert!(UdpHeader::parse(&bytes).is_none());
}

#[test]
fn test_udp_header_zero_length_pass_through() {
    // 8-byte UDP header with length == 0 followed by 4 bytes payload
    let bytes: [u8; 12] = [0x30, 0x39, 0x00, 0x50, 0x00, 0x00, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF];
    let (header, payload) =
        UdpHeader::parse(&bytes).expect("Failed to parse UDP header with zero length");

    assert_eq!(header.length.get(), 0);
    assert_eq!(payload, &[0xDE, 0xAD, 0xBE, 0xEF]);
}

#[test]
fn test_udp_datagram_parse_valid() {
    let bytes = [0x30, 0x39, 0x00, 0x50, 0x00, 0x0C, 0x11, 0x22, 0xDE, 0xAD, 0xBE, 0xEF, 0x00];
    let dgram = UdpDatagram::parse(&bytes).expect("valid udp");
    assert_eq!(dgram.header.dest_port.get(), 80);
    assert_eq!(dgram.raw, &bytes[..12]);
    assert_eq!(dgram.payload, &[0xDE, 0xAD, 0xBE, 0xEF]);
}

#[test]
fn test_udp_datagram_parse_rejects_short_and_zero_len() {
    let truncated = [0x30, 0x39, 0x00, 0x50, 0x00, 0x0C, 0x11, 0x22, 0xDE, 0xAD, 0xBE];
    let zero_len = [0x30, 0x39, 0x00, 0x50, 0x00, 0x00, 0x00, 0x00];
    let below_hdr = [0x30, 0x39, 0x00, 0x50, 0x00, 0x06, 0x00, 0x00];
    for (label, raw) in [
        ("truncated", truncated.as_slice()),
        ("zero_len", zero_len.as_slice()),
        ("below_hdr", below_hdr.as_slice()),
    ] {
        assert!(UdpDatagram::parse(raw).is_none(), "{label}");
    }
}

#[test]
fn test_udp_datagram_verify_checksum_v4() {
    let src = Ipv4Addr::new(10, 0, 2, 16);
    let dst = Ipv4Addr::new(198, 51, 100, 1);
    let mut raw = [0x30, 0x39, 0x00, 0x50, 0x00, 0x0C, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF];
    let csum = udp_checksum(&raw, src, dst);
    raw[6..8].copy_from_slice(&csum.to_be_bytes());
    assert!(UdpDatagram::parse(&raw).expect("valid").verify_checksum_v4(src, dst));
    raw[11] ^= 0x01;
    assert!(!UdpDatagram::parse(&raw).expect("valid").verify_checksum_v4(src, dst));
}

#[test]
fn test_udp_datagram_verify_checksum_v6() {
    let src = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x16);
    let dst = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
    let mut raw = [0x30, 0x39, 0x00, 0x50, 0x00, 0x0C, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF];
    let csum = udp_checksum_v6(&raw, src, dst);
    raw[6..8].copy_from_slice(&csum.to_be_bytes());
    assert!(UdpDatagram::parse(&raw).expect("valid").verify_checksum_v6(src, dst));
    raw[11] ^= 0x01;
    assert!(!UdpDatagram::parse(&raw).expect("valid").verify_checksum_v6(src, dst));
}

#[test]
fn test_udp_datagram_verify_checksum_v4_accepts_zero() {
    let src = Ipv4Addr::new(10, 0, 2, 16);
    let dst = Ipv4Addr::new(198, 51, 100, 1);
    let raw = [0x30, 0x39, 0x00, 0x50, 0x00, 0x0C, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF];
    assert!(UdpDatagram::parse(&raw).expect("valid").verify_checksum_v4(src, dst));
}

#[test]
fn test_udp_datagram_verify_checksum_v6_rejects_zero() {
    // 0xFFFF-sum witness where `udp_checksum_v6` normalizes 0 to `u16::MAX`.
    let witness = [0xff, 0xde, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00];
    assert!(
        !UdpDatagram::parse(&witness)
            .expect("valid")
            .verify_checksum_v6(Ipv6Addr::UNSPECIFIED, Ipv6Addr::UNSPECIFIED)
    );
}
