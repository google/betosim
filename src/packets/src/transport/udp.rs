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

//! Defines the UDP (User Datagram Protocol) header using `zerocopy`.

use std::net::{Ipv4Addr, Ipv6Addr};

use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, Ref, U16, Unaligned, byteorder::NetworkEndian,
};

use crate::utils::{
    checksum::{udp_checksum, udp_checksum_v6},
    general::ParseResult,
};

pub const DHCP_SERVER_PORT: u16 = 67;
pub const DHCP_CLIENT_PORT: u16 = 68;
pub const TFTP_PORT: u16 = 69;

/// Represents the UDP header.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct UdpHeader {
    /// The source port number.
    pub source_port: U16<NetworkEndian>,
    /// The destination port number.
    pub dest_port: U16<NetworkEndian>,
    /// The length of the UDP header and data in bytes.
    pub length: U16<NetworkEndian>,
    /// The UDP checksum.
    pub checksum: U16<NetworkEndian>,
}

impl UdpHeader {
    /// Fixed wire length of a UDP header in bytes (RFC 768).
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 8);
        8
    };

    /// Parses a `UdpHeader` from the beginning of the given byte slice.
    ///
    /// Returns a reference to the header and a slice for the UDP payload,
    /// clipped to `length - 8` when `length` is non-zero and smaller than the
    /// remaining slice (when `length == 0`, defers to the enclosing slice).
    pub fn parse(bytes: &[u8]) -> Option<ParseResult<'_, UdpHeader>> {
        let (header, rest) = Ref::<_, UdpHeader>::from_prefix(bytes).ok()?;
        let len = usize::from(header.length.get());
        if len == 0 {
            return Some((header, rest));
        }
        let payload_len = len.checked_sub(std::mem::size_of::<UdpHeader>())?;
        let end = rest.len().min(payload_len);
        let payload = rest.get(..end)?;
        Some((header, payload))
    }
}

/// Strictly validated UDP datagram view backed by the original slice.
#[derive(Debug, Clone, Copy)]
pub struct UdpDatagram<'a> {
    pub header: &'a UdpHeader,
    /// Full UDP datagram slice covering both header and payload (for checksum verification).
    pub raw: &'a [u8],
    pub payload: &'a [u8],
}

impl<'a> UdpDatagram<'a> {
    /// Parses a complete UDP datagram, rejecting lengths below `UdpHeader::LEN`
    /// and slices shorter than the declared `length`.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (header, _) = UdpHeader::ref_from_prefix(bytes).ok()?;
        let len = usize::from(header.length.get());
        if len < UdpHeader::LEN {
            return None;
        }
        let raw = bytes.get(..len)?;
        let payload = raw.get(UdpHeader::LEN..)?;
        Some(Self { header, raw, payload })
    }

    /// Returns true when the IPv4 pseudo-header UDP checksum is valid or
    /// omitted (`0`, which is optional per RFC 768).
    pub fn verify_checksum_v4(&self, src_addr: Ipv4Addr, dst_addr: Ipv4Addr) -> bool {
        // `udp_checksum` normalizes a valid 0 sum to `u16::MAX` per RFC 768.
        self.header.checksum.get() == 0 || udp_checksum(self.raw, src_addr, dst_addr) == u16::MAX
    }

    /// Returns true when the IPv6 pseudo-header UDP checksum is present
    /// (non-zero, mandatory per RFC 8200 section 8.1) and valid.
    pub fn verify_checksum_v6(&self, src_addr: Ipv6Addr, dst_addr: Ipv6Addr) -> bool {
        // Check non-zero before calling `udp_checksum_v6`, which normalizes a
        // folded `0xFFFF` sum (0) to `u16::MAX` even when the wire checksum is 0.
        self.header.checksum.get() != 0 && udp_checksum_v6(self.raw, src_addr, dst_addr) == u16::MAX
    }
}

#[cfg(test)]
#[path = "udp_tests.rs"]
mod tests;
