// Copyright 2024 The Android Open Source Project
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

//! Defines structures for IPv4 and IPv6 headers using `zerocopy`.

use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, Ref, U16, U32, Unaligned,
    byteorder::NetworkEndian,
};

use crate::utils::general::ParseResult;

// Protocol numbers
pub const IP_P_HOPOPTS: u8 = 0;
pub const IP_P_ICMP: u8 = 1;
pub const IP_P_TCP: u8 = 6;
pub const IP_P_UDP: u8 = 17;
pub const IP_P_IPV6_FRAG: u8 = 44;
pub const IP_P_ICMPV6: u8 = 58;

/// Wire length of an IPv4 address in bytes.
pub const IPV4_ADDR_LEN: usize = 4;
/// Wire length of an IPv6 address in bytes.
pub const IPV6_ADDR_LEN: usize = 16;
/// IPv4 and IPv6 fragment offset granularity in bytes (RFC 791, RFC 8200).
pub const IP_FRAG_OFFSET_UNIT: usize = 8;
/// Default unicast IPv4 TTL and IPv6 hop limit (IANA / RFC 1700).
pub const DEFAULT_IP_HOP_LIMIT: u8 = 64;
/// IPv4 "More Fragments" flag bit in `flags_fragment_offset` (RFC 791).
pub const IPV4_FLAG_MORE_FRAGS: u16 = 0x2000;
const IP_FRAG_OFFSET_MASK: u16 = 0x1fff;
/// Minimum IPv6 link MTU in bytes (RFC 8200 section 5).
pub const IPV6_MIN_MTU: usize = 1280;

/// Represents the IPv4 header.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct Ipv4Header {
    pub version_ihl: u8,
    pub dscp_ecn: u8,
    pub total_length: U16<NetworkEndian>,
    pub identification: U16<NetworkEndian>,
    pub flags_fragment_offset: U16<NetworkEndian>,
    pub ttl: u8,
    pub protocol: u8,
    pub header_checksum: U16<NetworkEndian>,
    pub source_addr: [u8; 4],
    pub dest_addr: [u8; 4],
}

impl Ipv4Header {
    /// Minimum wire length of an IPv4 header without options (RFC 791).
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 20);
        20
    };

    /// Parses an `Ipv4Header` from the beginning of the given byte slice.
    ///
    /// Advances past any IPv4 header options (`header_length() > 20`) and clips
    /// the returned payload slice to `total_length` so trailing link-layer
    /// padding (e.g. 60-byte minimum Ethernet frame padding) is excluded.
    pub fn parse(bytes: &[u8]) -> Option<ParseResult<'_, Ipv4Header>> {
        let (header, _) = Ref::<_, Ipv4Header>::from_prefix(bytes).ok()?;
        let hdr_len = header.header_length();
        let total_len = usize::from(header.total_length.get());
        if hdr_len < std::mem::size_of::<Ipv4Header>() || total_len < hdr_len {
            return None;
        }
        let end = bytes.len().min(total_len);
        let payload = bytes.get(hdr_len..end)?;
        Some((header, payload))
    }

    /// Returns the version of the IP protocol (should be 4).
    pub fn version(&self) -> u8 {
        self.version_ihl >> 4
    }

    /// Returns the Internet Header Length (IHL), which is the number of 32-bit
    /// words in the header.
    pub fn ihl(&self) -> u8 {
        self.version_ihl & 0x0f
    }

    pub fn header_length(&self) -> usize {
        (self.ihl() * 4) as usize
    }

    /// Returns true if the IPv4 More Fragments (MF) flag is set.
    pub const fn more_frags(&self) -> bool {
        (self.flags_fragment_offset.get() & IPV4_FLAG_MORE_FRAGS) != 0
    }

    /// Returns the IPv4 fragment offset in bytes.
    pub const fn frag_offset_bytes(&self) -> u16 {
        (self.flags_fragment_offset.get() & IP_FRAG_OFFSET_MASK) * IP_FRAG_OFFSET_UNIT as u16
    }

    /// Calculates and updates the header checksum.
    pub fn update_checksum(&mut self) {
        self.header_checksum = U16::new(0);
        let bytes = self.as_bytes();
        let mut sum: u32 = 0;
        let (chunks, remainder) = bytes.as_chunks::<2>();
        for &chunk in chunks {
            sum += u32::from(u16::from_be_bytes(chunk));
        }
        if let &[last] = remainder {
            sum += u32::from(last) << 8;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        self.header_checksum = U16::new(!sum as u16);
    }

    /// Applies `update` to the IPv4 header at the start of `header_bytes` and
    /// recomputes its checksum over all `header_length()` bytes (including IPv4
    /// options).
    ///
    /// Unlike [`Self::update_checksum`], which hashes only the fixed 20-byte
    /// header, this covers any trailing IPv4 options declared by IHL. Returns
    /// `false` without invoking `update` if `header_bytes` is shorter than its
    /// declared header length, version is not 4, or IHL is smaller than 5; also
    /// returns `false` without modifying `header_bytes` if `update` sets a non-4
    /// version or out-of-range IHL.
    #[must_use]
    pub fn update_with_checksum(header_bytes: &mut [u8], update: impl FnOnce(&mut Self)) -> bool {
        let total_len = header_bytes.len();
        let Ok((mut hdr, _)) = Self::read_from_prefix(header_bytes) else {
            return false;
        };
        let initial_len = hdr.header_length();
        if hdr.version() != 4 || initial_len < Self::LEN || total_len < initial_len {
            return false;
        }
        update(&mut hdr);
        let hdr_len = hdr.header_length();
        if hdr.version() != 4 || hdr_len < Self::LEN || total_len < hdr_len {
            return false;
        }
        hdr.header_checksum.set(0);
        let Ok((dst, _)) = Self::mut_from_prefix(header_bytes) else {
            return false;
        };
        *dst = hdr;
        let Some(full_header) = header_bytes.get(..hdr_len) else {
            return false;
        };
        let csum = crate::utils::checksum::ipv4_checksum(full_header);
        let Ok((dst, _)) = Self::mut_from_prefix(header_bytes) else {
            return false;
        };
        dst.header_checksum.set(csum);
        true
    }
}

/// Strictly validated IPv4 packet view backed by the original slice.
#[derive(Debug, Clone, Copy)]
pub struct Ipv4Packet<'a> {
    pub header: &'a Ipv4Header,
    /// Full IPv4 header slice including any options (length `header.header_length()`).
    pub header_bytes: &'a [u8],
    pub payload: &'a [u8],
}

impl<'a> Ipv4Packet<'a> {
    /// Parses a complete IPv4 packet, rejecting wrong versions, short headers,
    /// and slices shorter than `total_length` (while trimming trailing link
    /// padding).
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (header, _) = Ipv4Header::ref_from_prefix(bytes).ok()?;
        let header_len = header.header_length();
        let total_len = usize::from(header.total_length.get());
        if header.version() != 4 || header_len < Ipv4Header::LEN || total_len < header_len {
            return None;
        }
        let header_bytes = bytes.get(..header_len)?;
        let payload = bytes.get(header_len..total_len)?;
        Some(Self { header, header_bytes, payload })
    }

    /// Returns true when the IPv4 header checksum (including any options) is valid.
    pub fn verify_checksum(&self) -> bool {
        crate::utils::checksum::ipv4_checksum(self.header_bytes) == 0
    }
}

/// Represents the IPv6 header.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct Ipv6Header {
    pub version_tc_fl: U32<NetworkEndian>,
    pub payload_length: U16<NetworkEndian>,
    pub next_header: u8,
    pub hop_limit: u8,
    pub source_addr: [u8; 16],
    pub dest_addr: [u8; 16],
}

impl Ipv6Header {
    /// Fixed wire length of an IPv6 header in bytes (RFC 8200).
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 40);
        40
    };

    /// Parses an `Ipv6Header` from the beginning of the given byte slice.
    ///
    /// Clips the returned payload slice to `payload_length` so trailing
    /// link-layer padding is excluded.
    pub fn parse(bytes: &[u8]) -> Option<ParseResult<'_, Ipv6Header>> {
        let (header, rest) = Ref::<_, Ipv6Header>::from_prefix(bytes).ok()?;
        let payload_len = usize::from(header.payload_length.get());
        let end = rest.len().min(payload_len);
        let payload = rest.get(..end)?;
        Some((header, payload))
    }

    /// Returns the version of the IP protocol (should be 6).
    pub fn version(&self) -> u8 {
        (self.version_tc_fl.get() >> 28) as u8
    }

    /// Returns the fixed length of the IPv6 header (40 bytes).
    pub fn header_length(&self) -> usize {
        40
    }

    /// Creates a new Ipv6Header with default values for version, tc, fl, and hop_limit.
    pub fn new(source_addr: [u8; 16], dest_addr: [u8; 16], next_header: u8) -> Self {
        Self {
            version_tc_fl: U32::new(0x6000_0000), // Version 6
            payload_length: U16::new(0),
            next_header,
            hop_limit: DEFAULT_IP_HOP_LIMIT,
            source_addr,
            dest_addr,
        }
    }
}

/// Strictly validated IPv6 packet view backed by the original slice.
#[derive(Debug, Clone, Copy)]
pub struct Ipv6Packet<'a> {
    pub header: &'a Ipv6Header,
    pub payload: &'a [u8],
}

impl<'a> Ipv6Packet<'a> {
    /// Parses a complete IPv6 packet, rejecting wrong versions and slices
    /// shorter than `Ipv6Header::LEN + payload_length` (while trimming
    /// trailing link padding).
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (header, rest) = Ipv6Header::ref_from_prefix(bytes).ok()?;
        if header.version() != 6 {
            return None;
        }
        let payload = rest.get(..usize::from(header.payload_length.get()))?;
        Some(Self { header, payload })
    }
}

/// Leading IPv4 or IPv6 header decoded from a raw network-layer prefix.
#[derive(Debug, Clone, Copy)]
pub enum IpHeaderRef<'a> {
    V4(&'a Ipv4Header),
    V6(&'a Ipv6Header),
}

impl<'a> IpHeaderRef<'a> {
    /// Parses a leading IPv4 or IPv6 header with a matching IP version nibble,
    /// without requiring the full declared payload to be present. For IPv4,
    /// rejects `ihl < 5`, slices shorter than `header_length()`, and
    /// `total_length < header_length()`.
    pub fn parse_prefix(bytes: &'a [u8]) -> Option<Self> {
        if let Ok((hdr, _)) = Ipv4Header::ref_from_prefix(bytes)
            && hdr.version() == 4
        {
            let header_len = hdr.header_length();
            let total_len = usize::from(hdr.total_length.get());
            return (header_len >= Ipv4Header::LEN
                && bytes.len() >= header_len
                && total_len >= header_len)
                .then_some(Self::V4(hdr));
        }
        if let Ok((hdr, _)) = Ipv6Header::ref_from_prefix(bytes)
            && hdr.version() == 6
        {
            return Some(Self::V6(hdr));
        }
        None
    }
}

/// Represents the IPv6 Fragment extension header (RFC 8200 section 4.5).
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug, Clone, Copy)]
#[repr(C)]
pub struct Ipv6FragmentHeader {
    pub next_header: u8,
    pub reserved: u8,
    pub offset_and_flags: U16<NetworkEndian>,
    pub identification: U32<NetworkEndian>,
}

impl Ipv6FragmentHeader {
    /// Fixed wire length of an IPv6 Fragment extension header in bytes.
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 8);
        8
    };

    /// Encodes a fragment header from an offset in 8-octet units, returning
    /// `None` if `offset_units` exceeds the 13-bit wire field (`0x1fff`).
    pub const fn try_new(
        next_header: u8,
        offset_units: u16,
        more_frags: bool,
        identification: u32,
    ) -> Option<Self> {
        if offset_units > IP_FRAG_OFFSET_MASK {
            return None;
        }
        Some(Self {
            next_header,
            reserved: 0,
            offset_and_flags: U16::new((offset_units << 3) | more_frags as u16),
            identification: U32::new(identification),
        })
    }
}

/// Represents the IPv6 Hop-by-Hop Options extension header.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable)]
#[repr(C)]
pub struct Ipv6HopByHopHeader {
    pub next_header: u8,
    pub hdr_ext_len: u8,
}

impl Ipv6HopByHopHeader {
    /// Parses an `Ipv6HopByHopHeader` from the beginning of the given byte
    /// slice.
    pub fn parse(bytes: &[u8]) -> Option<ParseResult<'_, Ipv6HopByHopHeader>> {
        let (header, _) = Ref::<&[u8], Ipv6HopByHopHeader>::from_prefix(bytes).ok()?;
        let header_len = header.header_length();
        Some((header, bytes.get(header_len..)?))
    }

    /// Returns the length of the Hop-by-Hop header in bytes.
    pub fn header_length(&self) -> usize {
        (self.hdr_ext_len as usize + 1) * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ipv4_header_parsing() {
        let bytes: [u8; 20] = [
            0x45, 0x00, 0x00, 0x14, 0x12, 0x34, 0x40, 0x00, 0x40, 0x06, 0x12, 0x34, 0xC0, 0xA8,
            0x00, 0x01, 0xC0, 0xA8, 0x00, 0x02,
        ];
        let (header, rest) = Ipv4Header::parse(&bytes).expect("Failed to parse IPv4 header");

        assert_eq!(header.version(), 4);
        assert_eq!(header.ihl(), 5);
        assert_eq!(header.header_length(), 20);
        assert_eq!(header.total_length.get(), 20);
        assert_eq!(header.protocol, 6); // TCP
        assert_eq!(header.source_addr, [192, 168, 0, 1]);
        assert_eq!(header.dest_addr, [192, 168, 0, 2]);
        assert_eq!(rest.len(), 0);
    }

    #[test]
    fn test_ipv6_header_parsing() {
        let bytes: [u8; 40] = [
            0x60, 0x00, 0x00, 0x00, 0x00, 0x14, 0x06, 0x40, 0x20, 0x01, 0x0D, 0xB8, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x20, 0x01, 0x0D, 0xB8,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
        ];
        let (header, rest) = Ipv6Header::parse(&bytes).expect("Failed to parse IPv6 header");

        assert_eq!(header.version(), 6);
        assert_eq!(header.payload_length.get(), 20);
        assert_eq!(header.next_header, 6); // TCP
        assert_eq!(header.hop_limit, 64);
        assert_eq!(rest.len(), 0);
    }

    #[test]
    fn test_ipv6_hop_by_hop_header_parsing() {
        let bytes: [u8; 8] = [0x11, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
        let (header, rest) =
            Ipv6HopByHopHeader::parse(&bytes).expect("Failed to parse Hop-by-Hop header");

        assert_eq!(header.next_header, 17); // UDP
        assert_eq!(header.hdr_ext_len, 0);
        assert_eq!(header.header_length(), 8);
        assert_eq!(rest.len(), 0);
    }

    #[test]
    fn test_ipv4_header_with_options_and_padding() {
        let mut bytes = Vec::new();
        // 20-byte fixed header with IHL = 6 (24 bytes) and total_length = 28
        bytes.extend_from_slice(&[
            0x46, 0x00, 0x00, 0x1C, 0x12, 0x34, 0x40, 0x00, 0x40, 0x06, 0x00, 0x00, 192, 168, 0, 1,
            192, 168, 0, 2,
        ]);
        // 4 bytes of options
        bytes.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        // 4 bytes of payload
        bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        // 18 bytes of trailing Ethernet padding (total length = 46 bytes)
        bytes.extend_from_slice(&[0x00; 18]);

        let (header, payload) =
            Ipv4Header::parse(&bytes).expect("Failed to parse IPv4 header with options");

        assert_eq!(header.version(), 4);
        assert_eq!(header.ihl(), 6);
        assert_eq!(header.header_length(), 24);
        assert_eq!(header.total_length.get(), 28);
        assert_eq!(payload, &[0xDE, 0xAD, 0xBE, 0xEF]);

        // Truncated IPv4 slice where total_length (28) > available bytes (26)
        let (header, truncated_payload) =
            Ipv4Header::parse(&bytes[..26]).expect("Failed to parse truncated IPv4 slice");
        assert_eq!(header.total_length.get(), 28);
        assert_eq!(truncated_payload, &[0xDE, 0xAD]);
    }

    #[test]
    fn test_ipv4_header_invalid_lengths() {
        let valid_bytes: [u8; 20] = [
            0x45, 0x00, 0x00, 0x14, 0x12, 0x34, 0x40, 0x00, 0x40, 0x06, 0x12, 0x34, 192, 168, 0, 1,
            192, 168, 0, 2,
        ];

        // 1. IHL < 5 (version_ihl = 0x44 -> IHL = 4 -> 16 bytes < 20)
        let mut ihl_too_small = valid_bytes;
        ihl_too_small[0] = 0x44;
        assert!(Ipv4Header::parse(&ihl_too_small).is_none());

        // 2. bytes.len() < header_length() (IHL = 6 -> 24 bytes in 20-byte slice)
        let mut truncated_header = valid_bytes;
        truncated_header[0] = 0x46;
        truncated_header[2] = 0x00;
        truncated_header[3] = 0x1C; // total_length = 28
        assert!(Ipv4Header::parse(&truncated_header).is_none());

        // 3. total_length < header_length() (total_length = 16 < 20)
        let mut total_len_too_small = valid_bytes;
        total_len_too_small[2] = 0x00;
        total_len_too_small[3] = 0x10;
        assert!(Ipv4Header::parse(&total_len_too_small).is_none());
    }

    #[test]
    fn test_ipv6_header_clips_trailing_padding() {
        let mut bytes = Vec::new();
        // 40-byte IPv6 header with payload_length = 4
        bytes.extend_from_slice(&[
            0x60, 0x00, 0x00, 0x00, 0x00, 0x04, 0x06, 0x40, 0x20, 0x01, 0x0D, 0xB8, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x20, 0x01, 0x0D, 0xB8,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
        ]);
        // 4 bytes payload
        bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);
        // 10 bytes trailing padding
        bytes.extend_from_slice(&[0x00; 10]);

        let (header, payload) =
            Ipv6Header::parse(&bytes).expect("Failed to parse IPv6 header with padding");

        assert_eq!(header.payload_length.get(), 4);
        assert_eq!(payload, &[0x01, 0x02, 0x03, 0x04]);
    }

    fn sample_ipv4_packet() -> [u8; 26] {
        [
            0x45, 0x00, 0x00, 0x18, 0x12, 0x34, 0x20, 0x03, 0x40, 0x11, 0x00, 0x00, 10, 0, 2, 16,
            198, 51, 100, 1, 0xde, 0xad, 0xbe, 0xef, 0x99, 0x99,
        ]
    }

    fn sample_ipv6_packet() -> [u8; 46] {
        let mut v6 = [0u8; 46];
        v6[0] = 0x60;
        v6[5] = 4;
        v6[6] = IP_P_UDP;
        v6[40..44].copy_from_slice(&[1, 2, 3, 4]);
        v6
    }

    #[test]
    fn test_ipv4_packet_parse_trims_padding_and_reads_fragments() {
        let v4 = sample_ipv4_packet();
        let pkt = Ipv4Packet::parse(&v4).expect("valid v4");
        assert_eq!(pkt.payload, &[0xde, 0xad, 0xbe, 0xef]);
        assert!(pkt.header.more_frags());
        assert_eq!(pkt.header.frag_offset_bytes(), 24);
    }

    #[test]
    fn test_ipv4_packet_parse_rejects_truncated_and_wrong_version() {
        let v4 = sample_ipv4_packet();
        let mut wrong_ver = v4;
        wrong_ver[0] = 0x65;
        let mut short_ihl = v4;
        short_ihl[0] = 0x44;
        let mut total_below_ihl = v4;
        total_below_ihl[2..4].copy_from_slice(&19u16.to_be_bytes());
        let mut truncated_opts = v4;
        truncated_opts[0] = 0x47; // IHL=7 (28-byte header) in a 26-byte buffer
        truncated_opts[2..4].copy_from_slice(&28u16.to_be_bytes());
        for (label, raw) in [
            ("truncated", &v4[..23]),
            ("wrong_version", wrong_ver.as_slice()),
            ("short_ihl", short_ihl.as_slice()),
            ("total_below_ihl", total_below_ihl.as_slice()),
            ("truncated_opts", truncated_opts.as_slice()),
        ] {
            assert!(Ipv4Packet::parse(raw).is_none(), "{label}");
        }
    }

    #[test]
    fn test_ipv6_packet_parse_trims_padding() {
        let v6 = sample_ipv6_packet();
        let pkt = Ipv6Packet::parse(&v6).expect("valid v6");
        assert_eq!(pkt.payload, &[1, 2, 3, 4]);
    }

    #[test]
    fn test_ipv6_packet_parse_rejects_truncated_and_wrong_version() {
        let v6 = sample_ipv6_packet();
        let mut wrong_ver = v6;
        wrong_ver[0] = 0x40;
        for (label, raw) in [("truncated", &v6[..43]), ("wrong_version", wrong_ver.as_slice())] {
            assert!(Ipv6Packet::parse(raw).is_none(), "{label}");
        }
    }

    #[test]
    fn test_ip_header_ref_parse_prefix_accepts_valid_headers() {
        let v4 = sample_ipv4_packet();
        let v6 = sample_ipv6_packet();
        assert!(matches!(IpHeaderRef::parse_prefix(&v4[..20]), Some(IpHeaderRef::V4(_))));
        assert!(matches!(IpHeaderRef::parse_prefix(&v6[..40]), Some(IpHeaderRef::V6(_))));
    }

    #[test]
    fn test_ip_header_ref_parse_prefix_rejects_invalid_headers() {
        let mut short_v6 = sample_ipv4_packet();
        short_v6[0] = 0x65;
        let mut short_ihl = sample_ipv4_packet();
        short_ihl[0] = 0x44;
        let mut truncated_opts = [0u8; 22];
        truncated_opts[..20].copy_from_slice(&sample_ipv4_packet()[..20]);
        truncated_opts[0] = 0x46;
        truncated_opts[3] = 28;
        let mut short_total = sample_ipv4_packet();
        short_total[3] = 16;
        for (label, raw) in [
            ("short_v6", &short_v6[..20]),
            ("short_ihl", &short_ihl[..20]),
            ("truncated_opts", truncated_opts.as_slice()),
            ("short_total", &short_total[..20]),
        ] {
            assert!(IpHeaderRef::parse_prefix(raw).is_none(), "{label}");
        }
    }

    #[test]
    fn test_ipv4_packet_verify_checksum_includes_options() {
        let mut raw = [0u8; 28];
        raw[..20].copy_from_slice(&sample_ipv4_packet()[..20]);
        raw[0] = 0x46;
        raw[3] = 28;
        raw[20..24].copy_from_slice(&[0x01, 0x01, 0x01, 0x00]);
        let csum = crate::utils::checksum::ipv4_checksum(&raw[..24]);
        raw[10..12].copy_from_slice(&csum.to_be_bytes());
        assert!(Ipv4Packet::parse(&raw).expect("valid v4").verify_checksum());
        raw[21] ^= 0xff;
        assert!(!Ipv4Packet::parse(&raw).expect("valid v4").verify_checksum());
    }

    #[test]
    fn test_ipv6_fragment_header_try_new_encodes_and_checks_bounds() {
        let frag = Ipv6FragmentHeader::try_new(IP_P_UDP, 5, true, 0x0102_0304).expect("valid frag");
        assert_eq!(frag.as_bytes(), &[IP_P_UDP, 0, 0x00, 0x29, 0x01, 0x02, 0x03, 0x04]);
        assert!(Ipv6FragmentHeader::try_new(IP_P_UDP, 8192, false, 1).is_none());
    }
}
