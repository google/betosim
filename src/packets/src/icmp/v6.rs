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

//! Defines structures for ICMPv6 (Internet Control Message Protocol for IPv6)
//! headers using `zerocopy`.

use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, Ref, U16, Unaligned, byteorder::NetworkEndian,
};

use crate::utils::general::ParseResult;

/// Lowest informational ICMPv6 message type; types below 128 are errors (RFC 4443 section 2.1).
pub const ICMPV6_INFO_TYPE_MIN: u8 = 128;

/// Represents the ICMPv6 header.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct Icmpv6Header {
    /// The type of the ICMPv6 message.
    pub icmpv6_type: u8,
    /// The code of the ICMPv6 message, providing more specific information
    /// about the message type.
    pub icmpv6_code: u8,
    /// The checksum of the ICMPv6 header and data.
    pub icmpv6_checksum: U16<NetworkEndian>,
    /// The rest of the header, which varies depending on the message type.
    pub rest: [u8; 4],
}

impl Icmpv6Header {
    /// Fixed wire length of an ICMPv6 header in bytes (RFC 4443).
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 8);
        8
    };

    /// Parses an `Icmpv6Header` from the beginning of the given byte slice.
    ///
    /// Returns a reference to the header and a slice for the remaining bytes.
    pub fn parse(bytes: &[u8]) -> Option<ParseResult<'_, Icmpv6Header>> {
        Ref::from_prefix(bytes).ok()
    }

    /// Returns the recognized [`Icmpv6Type`] for `self.icmpv6_type`, if known.
    ///
    /// Note that RFC 4443 classifies *all* types below [`ICMPV6_INFO_TYPE_MIN`]
    /// as errors, including unassigned values for which this returns `None`.
    pub const fn msg_type(&self) -> Option<Icmpv6Type> {
        Icmpv6Type::from_u8(self.icmpv6_type)
    }

    /// Returns the echo fields (identifier, sequence number) if this is an Echo
    /// Request/Reply.
    pub fn echo_fields(&self) -> Option<(u16, u16)> {
        if self.icmpv6_type == Icmpv6Type::EchoRequest as u8
            || self.icmpv6_type == Icmpv6Type::EchoReply as u8
        {
            let echo = Ref::<&[u8], Icmpv6Echo>::from_bytes(&self.rest).ok()?;
            Some((echo.identifier.get(), echo.sequence_number.get()))
        } else {
            None
        }
    }

    /// Sets the echo fields (identifier, sequence number).
    pub fn set_echo_fields(&mut self, id: u16, seq: u16) {
        if let Ok(echo) = Icmpv6Echo::mut_from_bytes(self.rest.as_mut_slice()) {
            echo.identifier.set(id);
            echo.sequence_number.set(seq);
        }
    }

    /// Returns the MTU if this is a Packet Too Big message.
    pub fn mtu(&self) -> Option<u32> {
        if self.icmpv6_type == Icmpv6Type::PacketTooBig as u8 {
            Some(u32::from_be_bytes(self.rest))
        } else {
            None
        }
    }

    /// Sets the MTU.
    pub fn set_mtu(&mut self, mtu: u32) {
        self.rest = mtu.to_be_bytes();
    }

    /// Returns the pointer if this is a Parameter Problem message.
    pub fn pointer(&self) -> Option<u32> {
        if self.icmpv6_type == Icmpv6Type::ParameterProblem as u8 {
            Some(u32::from_be_bytes(self.rest))
        } else {
            None
        }
    }

    /// Sets the pointer.
    pub fn set_pointer(&mut self, pointer: u32) {
        self.rest = pointer.to_be_bytes();
    }

    /// Returns the Neighbor Advertisement flags from `rest[0]`.
    #[must_use]
    pub fn na_flags(&self) -> u8 {
        let [flags, ..] = self.rest;
        flags
    }

    /// Sets the Neighbor Advertisement flags in `rest[0]`.
    pub fn set_na_flags(&mut self, flags: u8) {
        self.rest = [flags, 0, 0, 0];
    }

    /// Returns the Router Advertisement fields `(cur_hop_limit, flags, router_lifetime)`.
    #[must_use]
    pub fn ra_fields(&self) -> (u8, u8, u16) {
        let [cur_hop_limit, flags, hi, lo] = self.rest;
        (cur_hop_limit, flags, u16::from_be_bytes([hi, lo]))
    }

    /// Sets the Router Advertisement fields `(cur_hop_limit, flags, router_lifetime)`.
    pub fn set_ra_fields(&mut self, cur_hop_limit: u8, flags: u8, router_lifetime: u16) {
        let [hi, lo] = router_lifetime.to_be_bytes();
        self.rest = [cur_hop_limit, flags, hi, lo];
    }
}

/// Represents the header for an ICMPv6 Echo request or reply message.
/// This structure follows the main `Icmpv6Header`.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug, Clone, Copy)]
#[repr(C)]
pub struct Icmpv6Echo {
    pub identifier: U16<NetworkEndian>,
    pub sequence_number: U16<NetworkEndian>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Icmpv6Type {
    DestinationUnreachable = 1,
    PacketTooBig = 2,
    TimeExceeded = 3,
    ParameterProblem = 4,
    EchoRequest = 128,
    EchoReply = 129,
    RouterSolicitation = 133,
    RouterAdvertisement = 134,
    NeighborSolicitation = 135,
    NeighborAdvertisement = 136,
    Redirect = 137,
}

impl Icmpv6Type {
    /// Converts a raw ICMPv6 wire type byte into a recognized [`Icmpv6Type`].
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::DestinationUnreachable),
            2 => Some(Self::PacketTooBig),
            3 => Some(Self::TimeExceeded),
            4 => Some(Self::ParameterProblem),
            128 => Some(Self::EchoRequest),
            129 => Some(Self::EchoReply),
            133 => Some(Self::RouterSolicitation),
            134 => Some(Self::RouterAdvertisement),
            135 => Some(Self::NeighborSolicitation),
            136 => Some(Self::NeighborAdvertisement),
            137 => Some(Self::Redirect),
            _ => None,
        }
    }
}

impl TryFrom<u8> for Icmpv6Type {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value).ok_or(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Icmpv6UnreachableCode {
    NoRoute = 0,
    AdminProhibited = 1,
    BeyondScope = 2,
    AddressUnreachable = 3,
    PortUnreachable = 4,
    PolicyFailed = 5,
    RejectRoute = 6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Icmpv6TimeExceededCode {
    HopLimitExceeded = 0,
    ReassemblyTimeExceeded = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Icmpv6ParameterProblemCode {
    ErroneousHeader = 0,
    UnrecognizedNextHeader = 1,
    UnrecognizedOption = 2,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_icmpv6_header_parsing() {
        // Echo Request: type=128, code=0
        let bytes: [u8; 8] = [128, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC];
        let (header, rest) = Icmpv6Header::parse(&bytes).expect("Failed to parse ICMPv6 header");

        assert_eq!(header.icmpv6_type, 128);
        assert_eq!(header.icmpv6_code, 0);
        assert_eq!(header.icmpv6_checksum.get(), 0x1234);
        assert_eq!(header.rest, [0x56, 0x78, 0x9A, 0xBC]);
        assert_eq!(rest.len(), 0);
    }

    #[test]
    fn test_icmpv6_header_parsing_with_payload() {
        let bytes: [u8; 12] =
            [128, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x12, 0x34];
        let (header, rest) = Icmpv6Header::parse(&bytes).expect("Failed to parse ICMPv6 header");

        assert_eq!(header.icmpv6_type, 128);
        assert_eq!(rest.len(), 4);
        assert_eq!(rest, &[0xDE, 0xF0, 0x12, 0x34]);
    }

    #[test]
    fn test_icmpv6_header_parsing_too_short() {
        let bytes: [u8; 7] = [128, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A];
        assert!(Icmpv6Header::parse(&bytes).is_none());
    }

    #[test]
    fn test_na_flags_roundtrip() {
        let mut header = Icmpv6Header {
            icmpv6_type: Icmpv6Type::NeighborAdvertisement as u8,
            icmpv6_code: 0,
            icmpv6_checksum: 0.into(),
            rest: [0; 4],
        };
        let flags = crate::icmp::na_flags::ROUTER
            | crate::icmp::na_flags::SOLICITED
            | crate::icmp::na_flags::OVERRIDE;
        header.set_na_flags(flags);
        assert_eq!(header.na_flags(), flags);
        assert_eq!(header.rest, [0xe0, 0, 0, 0]);
    }

    #[test]
    fn test_ra_fields_roundtrip() {
        let mut header = Icmpv6Header {
            icmpv6_type: Icmpv6Type::RouterAdvertisement as u8,
            icmpv6_code: 0,
            icmpv6_checksum: 0.into(),
            rest: [0; 4],
        };
        header.set_ra_fields(64, 0x80, 1800);
        assert_eq!(header.ra_fields(), (64, 0x80, 1800));
        assert_eq!(header.rest, [64, 0x80, 0x07, 0x08]);
    }

    #[test]
    fn test_icmpv6_type_try_from() {
        for (raw, expected) in [
            (1, Icmpv6Type::DestinationUnreachable),
            (2, Icmpv6Type::PacketTooBig),
            (3, Icmpv6Type::TimeExceeded),
            (4, Icmpv6Type::ParameterProblem),
            (128, Icmpv6Type::EchoRequest),
            (129, Icmpv6Type::EchoReply),
            (133, Icmpv6Type::RouterSolicitation),
            (134, Icmpv6Type::RouterAdvertisement),
            (135, Icmpv6Type::NeighborSolicitation),
            (136, Icmpv6Type::NeighborAdvertisement),
            (137, Icmpv6Type::Redirect),
        ] {
            assert_eq!(Icmpv6Type::try_from(raw), Ok(expected));
        }
        assert_eq!(Icmpv6Type::try_from(100), Err(100));
    }

    #[test]
    fn test_icmpv6_header_msg_type() {
        let bytes = [Icmpv6Type::NeighborSolicitation as u8, 0, 0, 0, 0, 0, 0, 0];
        let (header, _) = Icmpv6Header::parse(&bytes).expect("valid icmpv6 header");
        assert_eq!(header.msg_type(), Some(Icmpv6Type::NeighborSolicitation));
    }
}
