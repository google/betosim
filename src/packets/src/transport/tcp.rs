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

//! Defines the TCP (Transmission Control Protocol) header using `zerocopy`.

use std::net::{Ipv4Addr, Ipv6Addr};

use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, Ref, U16, U32, Unaligned,
    byteorder::NetworkEndian,
};

use crate::utils::{
    checksum::{tcp_checksum, tcp_checksum_v6},
    general::ParseResult,
};

/// TCP data offset unit in bytes (32-bit words, RFC 9293 section 3.1).
pub const TCP_DATA_OFFSET_WORD_LEN: usize = 4;
/// Maximum TCP window scale shift count (RFC 7323 section 2.3).
pub const TCP_MAX_WINDOW_SCALE: u8 = 14;

/// Represents the TCP header.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct TcpHeader {
    /// The source port number.
    pub source_port: U16<NetworkEndian>,
    /// The destination port number.
    pub dest_port: U16<NetworkEndian>,
    /// The sequence number.
    pub sequence_num: U32<NetworkEndian>,
    /// The acknowledgment number, if the ACK flag is set.
    pub ack_num: U32<NetworkEndian>,
    /// A combined field containing the data offset, reserved bits, and TCP
    /// flags.
    pub data_offset_reserved_flags: U16<NetworkEndian>,
    /// The size of the receive window, which specifies the number of window
    /// size units.
    pub window_size: U16<NetworkEndian>,
    /// The checksum of the TCP header and data.
    pub checksum: U16<NetworkEndian>,
    /// If the URG flag is set, this field is an offset from the sequence number
    /// indicating the last urgent data byte.
    pub urgent_ptr: U16<NetworkEndian>,
}

/// TCP Option Kinds.
pub mod option_kind {
    pub const EOL: u8 = 0;
    pub const NOP: u8 = 1;
    pub const MSS: u8 = 2;
    pub const WS: u8 = 3;
    pub const SACK_PERMITTED: u8 = 4;
}

/// TCP MSS Option.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct TcpOptionMss {
    pub kind: u8,
    pub len: u8,
    pub mss: U16<NetworkEndian>,
}

impl TcpOptionMss {
    /// Wire length of a TCP MSS option in bytes (RFC 9293 section 3.1).
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 4);
        4
    };
}

/// TCP Window Scale Option.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct TcpOptionWindowScale {
    pub kind: u8,
    pub len: u8,
    pub shift: u8,
}

impl TcpOptionWindowScale {
    /// Wire length of a TCP Window Scale option in bytes (RFC 7323 section 2.2).
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 3);
        3
    };
}

/// TCP SACK Permitted Option.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct TcpOptionSackPermitted {
    pub kind: u8,
    pub len: u8,
}

/// TCP flags.
pub mod flags {
    pub const FIN: u16 = 1;
    pub const SYN: u16 = 1 << 1;
    pub const RST: u16 = 1 << 2;
    pub const PSH: u16 = 1 << 3;
    pub const ACK: u16 = 1 << 4;
    pub const URG: u16 = 1 << 5;
}

impl TcpHeader {
    /// Minimum wire length of a TCP header without options (RFC 9293 section 3.1).
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 20);
        20
    };

    /// Parses a `TcpHeader` from the beginning of the given byte slice.
    pub fn parse(bytes: &[u8]) -> Option<ParseResult<'_, TcpHeader>> {
        let (header, _) = Ref::<&[u8], TcpHeader>::from_prefix(bytes).ok()?;
        let header_len = header.header_length();
        Some((header, bytes.get(header_len..)?))
    }

    /// Returns the Data Offset, which is the size of the TCP header in 32-bit
    /// words.
    pub fn data_offset(&self) -> u8 {
        (self.data_offset_reserved_flags.get() >> 12) as u8
    }

    /// Returns the length of the TCP header in bytes.
    pub fn header_length(&self) -> usize {
        self.data_offset() as usize * 4
    }

    /// Returns the TCP flags as a u16 value.
    pub fn flags(&self) -> u16 {
        self.data_offset_reserved_flags.get() & 0x1FF
    }

    /// Returns true if the FIN flag is set.
    pub fn fin(&self) -> bool {
        (self.flags() & flags::FIN) != 0
    }

    /// Returns true if the SYN flag is set.
    pub fn syn(&self) -> bool {
        (self.flags() & flags::SYN) != 0
    }

    /// Returns true if the RST flag is set.
    pub fn rst(&self) -> bool {
        (self.flags() & flags::RST) != 0
    }

    /// Returns true if the PSH flag is set.
    pub fn psh(&self) -> bool {
        (self.flags() & flags::PSH) != 0
    }

    /// Returns true if the ACK flag is set.
    pub fn ack(&self) -> bool {
        (self.flags() & flags::ACK) != 0
    }

    /// Returns true if the URG flag is set.
    pub fn urg(&self) -> bool {
        (self.flags() & flags::URG) != 0
    }
}

/// Strictly validated TCP segment view backed by the original slice.
#[derive(Debug, Clone, Copy)]
pub struct TcpSegment<'a> {
    pub header: &'a TcpHeader,
    /// Full TCP segment slice covering header, options, and payload.
    pub raw: &'a [u8],
    pub options: &'a [u8],
    pub payload: &'a [u8],
}

impl<'a> TcpSegment<'a> {
    /// Parses a TCP segment, rejecting `data_offset < 5` and slices shorter
    /// than the declared header length.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (header, _) = TcpHeader::ref_from_prefix(bytes).ok()?;
        let header_len = header.header_length();
        if header_len < TcpHeader::LEN {
            return None;
        }
        let options = bytes.get(TcpHeader::LEN..header_len)?;
        let payload = bytes.get(header_len..)?;
        Some(Self { header, raw: bytes, options, payload })
    }

    /// Returns true when the IPv4 pseudo-header TCP checksum is valid.
    pub fn verify_checksum_v4(&self, src_addr: Ipv4Addr, dst_addr: Ipv4Addr) -> bool {
        tcp_checksum(self.raw, src_addr, dst_addr) == 0
    }

    /// Returns true when the IPv6 pseudo-header TCP checksum is valid.
    pub fn verify_checksum_v6(&self, src_addr: Ipv6Addr, dst_addr: Ipv6Addr) -> bool {
        tcp_checksum_v6(self.raw, src_addr, dst_addr) == 0
    }
}

#[cfg(test)]
#[path = "tcp_tests.rs"]
mod tests;
