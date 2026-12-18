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

//! Defines structures for ICMP (Internet Control Message Protocol) headers
//! using `zerocopy`.

use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, Ref, U16, Unaligned, byteorder::NetworkEndian,
};

use crate::utils::general::ParseResult;

/// Represents the ICMP header.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug)]
#[repr(C)]
pub struct IcmpHeader {
    /// The type of the ICMP message.
    pub icmp_type: u8,
    /// The code of the ICMP message, providing more specific information about
    /// the message type.
    pub icmp_code: u8,
    /// The checksum of the ICMP header and data.
    pub icmp_checksum: U16<NetworkEndian>,
    /// The rest of the header, which varies depending on the message type.
    /// For echo request/reply, this contains the identifier and sequence
    /// number.
    pub rest: [u8; 4],
}

impl IcmpHeader {
    /// Fixed wire length of an ICMPv4 header in bytes (RFC 792).
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 8);
        8
    };

    /// Parses an `IcmpHeader` from the beginning of the given byte slice.
    ///
    /// Returns a reference to the header and a slice for the remaining bytes.
    pub fn parse(bytes: &[u8]) -> Option<ParseResult<'_, IcmpHeader>> {
        Ref::from_prefix(bytes).ok()
    }

    /// Returns the recognized [`IcmpType`] for `self.icmp_type`, if known.
    pub const fn msg_type(&self) -> Option<IcmpType> {
        IcmpType::from_u8(self.icmp_type)
    }
}

/// Represents the header for an ICMP Echo (ping) request or reply message.
/// This structure follows the main `IcmpHeader`.
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug, Clone, Copy)]
#[repr(C)]
pub struct IcmpEcho {
    /// The identifier used to match echo requests and replies.
    pub identifier: U16<NetworkEndian>,
    /// The sequence number used to match echo requests and replies.
    pub sequence_number: U16<NetworkEndian>,
}

/// Represents the type of the ICMP message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IcmpType {
    EchoReply = 0,
    DestUnreachable = 3,
    SourceQuench = 4,
    Redirect = 5,
    EchoRequest = 8,
    TimeExceeded = 11,
    ParamProblem = 12,
}

impl IcmpType {
    /// Converts a raw ICMPv4 wire type byte into a recognized [`IcmpType`].
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::EchoReply),
            3 => Some(Self::DestUnreachable),
            4 => Some(Self::SourceQuench),
            5 => Some(Self::Redirect),
            8 => Some(Self::EchoRequest),
            11 => Some(Self::TimeExceeded),
            12 => Some(Self::ParamProblem),
            _ => None,
        }
    }

    /// Returns true for ICMPv4 error and redirect types that must not trigger
    /// further ICMPv4 error replies (RFC 1812 section 4.3.2.7).
    pub const fn is_error_or_redirect(self) -> bool {
        matches!(
            self,
            Self::DestUnreachable
                | Self::SourceQuench
                | Self::Redirect
                | Self::TimeExceeded
                | Self::ParamProblem
        )
    }
}

impl TryFrom<u8> for IcmpType {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value).ok_or(value)
    }
}

/// Represents the code of the ICMP Destination Unreachable message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Icmpv4UnreachableCode {
    NetUnreachable = 0,
    HostUnreachable = 1,
    PortUnreachable = 3,
}

#[cfg(test)]
mod tests {
    use zerocopy::Ref;

    use super::*;

    #[test]
    fn test_icmp_header_parsing() {
        // Echo Request: type=8, code=0
        let bytes: [u8; 8] = [0x08, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC];
        let (header, rest) = IcmpHeader::parse(&bytes).expect("Failed to parse ICMP header");

        assert_eq!(header.icmp_type, 8);
        assert_eq!(header.icmp_code, 0);
        assert_eq!(header.icmp_checksum.get(), 0x1234);
        assert_eq!(rest.len(), 0);

        // Check the `rest` field, which contains the echo header data
        let echo_header = Ref::<&[u8], IcmpEcho>::from_bytes(&header.rest)
            .expect("Failed to parse echo header from rest");
        assert_eq!(echo_header.identifier.get(), 0x5678);
        assert_eq!(echo_header.sequence_number.get(), 0x9ABC);
    }

    #[test]
    fn test_icmp_header_parsing_with_payload() {
        let bytes: [u8; 12] =
            [0x08, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x12, 0x34];
        let (header, rest) = IcmpHeader::parse(&bytes).expect("Failed to parse ICMP header");

        assert_eq!(header.icmp_type, 8);
        assert_eq!(rest.len(), 4);
        assert_eq!(rest, &[0xDE, 0xF0, 0x12, 0x34]);
    }

    #[test]
    fn test_icmp_header_parsing_too_short() {
        let bytes: [u8; 7] = [0x08, 0x00, 0x12, 0x34, 0x56, 0x78, 0x9A];
        assert!(IcmpHeader::parse(&bytes).is_none());
    }

    #[test]
    fn test_icmp_type_try_from_and_classification() {
        for (raw, expected, suppressed) in [
            (0, IcmpType::EchoReply, false),
            (3, IcmpType::DestUnreachable, true),
            (4, IcmpType::SourceQuench, true),
            (5, IcmpType::Redirect, true),
            (8, IcmpType::EchoRequest, false),
            (11, IcmpType::TimeExceeded, true),
            (12, IcmpType::ParamProblem, true),
        ] {
            assert_eq!(IcmpType::try_from(raw), Ok(expected));
            assert_eq!(expected.is_error_or_redirect(), suppressed);
        }
        assert_eq!(IcmpType::try_from(99), Err(99));
    }

    #[test]
    fn test_icmp_header_msg_type() {
        let bytes = [IcmpType::TimeExceeded as u8, 0, 0, 0, 0, 0, 0, 0];
        let (header, _) = IcmpHeader::parse(&bytes).expect("valid icmp header");
        assert_eq!(header.msg_type(), Some(IcmpType::TimeExceeded));
    }
}
