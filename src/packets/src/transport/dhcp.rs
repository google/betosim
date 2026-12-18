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

//! BOOTP/DHCPv4 (RFC 2131, RFC 2132) wire header, option codes, and TLV parser.

use std::iter::FusedIterator;

use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, U16, U32, Unaligned, byteorder::NetworkEndian,
};

use crate::{IPV4_ADDR_LEN, MacAddr};

/// Four-octet DHCPv4 magic cookie starting the options field (RFC 2131 section 3).
pub const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
/// Broadcast flag bit in [`BootpHeader::flags`] (RFC 2131 section 2).
pub const DHCP_FLAG_BROADCAST: u16 = 0x8000;
/// Wire length of the client hardware address field [`BootpHeader::chaddr`].
pub const BOOTP_CHADDR_LEN: usize = 16;

/// BOOTP message opcode (RFC 2131 section 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BootpOp {
    Request = 1,
    Reply = 2,
}

impl BootpOp {
    /// Converts a raw BOOTP `op` byte into a [`BootpOp`].
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Request),
            2 => Some(Self::Reply),
            _ => None,
        }
    }
}

impl TryFrom<u8> for BootpOp {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value).ok_or(value)
    }
}

/// DHCPv4 option codes used by Netsim (RFC 2132).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DhcpOption {
    Pad = 0,
    SubnetMask = 1,
    Router = 3,
    Dns = 6,
    RequestedIp = 50,
    LeaseTime = 51,
    MessageType = 53,
    ServerId = 54,
    ClientId = 61,
    End = 255,
}

impl DhcpOption {
    /// Converts a raw DHCPv4 option code byte into a recognized [`DhcpOption`].
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Pad),
            1 => Some(Self::SubnetMask),
            3 => Some(Self::Router),
            6 => Some(Self::Dns),
            50 => Some(Self::RequestedIp),
            51 => Some(Self::LeaseTime),
            53 => Some(Self::MessageType),
            54 => Some(Self::ServerId),
            61 => Some(Self::ClientId),
            255 => Some(Self::End),
            _ => None,
        }
    }
}

impl TryFrom<u8> for DhcpOption {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value).ok_or(value)
    }
}

/// DHCPv4 message type (Option 53, RFC 2132 section 9.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DhcpMessageType {
    Discover = 1,
    Offer = 2,
    Request = 3,
    Decline = 4,
    Ack = 5,
    Nak = 6,
    Release = 7,
    Inform = 8,
}

impl DhcpMessageType {
    /// Converts a raw Option 53 value byte into a [`DhcpMessageType`].
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Discover),
            2 => Some(Self::Offer),
            3 => Some(Self::Request),
            4 => Some(Self::Decline),
            5 => Some(Self::Ack),
            6 => Some(Self::Nak),
            7 => Some(Self::Release),
            8 => Some(Self::Inform),
            _ => None,
        }
    }
}

impl TryFrom<u8> for DhcpMessageType {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value).ok_or(value)
    }
}

/// Fixed 236-byte BOOTP/DHCPv4 header (RFC 2131 section 2).
#[derive(FromBytes, IntoBytes, Unaligned, KnownLayout, Immutable, Debug, Clone, Copy)]
#[repr(C)]
pub struct BootpHeader {
    pub op: u8,
    pub htype: u8,
    pub hlen: u8,
    pub hops: u8,
    pub xid: U32<NetworkEndian>,
    pub secs: U16<NetworkEndian>,
    pub flags: U16<NetworkEndian>,
    pub ciaddr: [u8; IPV4_ADDR_LEN],
    pub yiaddr: [u8; IPV4_ADDR_LEN],
    pub siaddr: [u8; IPV4_ADDR_LEN],
    pub giaddr: [u8; IPV4_ADDR_LEN],
    pub chaddr: [u8; BOOTP_CHADDR_LEN],
    pub sname: [u8; 64],
    pub file: [u8; 128],
}

impl BootpHeader {
    /// Fixed wire length of a BOOTP/DHCPv4 header before the magic cookie.
    pub const LEN: usize = {
        assert!(size_of::<Self>() == 236);
        236
    };

    /// Returns the recognized [`BootpOp`] for `self.op`, if known.
    pub const fn op(&self) -> Option<BootpOp> {
        BootpOp::from_u8(self.op)
    }

    /// Returns the leading 6-byte Ethernet MAC address from `chaddr`.
    pub const fn client_mac(&self) -> [u8; MacAddr::LEN] {
        let [b0, b1, b2, b3, b4, b5, ..] = self.chaddr;
        [b0, b1, b2, b3, b4, b5]
    }
}

/// Single TLV option yielded while iterating validated [`DhcpOptions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawDhcpOption<'a> {
    pub code: u8,
    pub value: &'a [u8],
}

/// Validated post-magic-cookie DHCPv4 TLV option bytes.
#[derive(Debug, Clone, Copy)]
pub struct DhcpOptions<'a>(&'a [u8]);

impl<'a> DhcpOptions<'a> {
    /// Empty option view representing no trailing DHCP options.
    pub const EMPTY: Self = Self(&[]);

    /// Validates `raw` TLV framing up to [`DhcpOption::End`] or slice end.
    pub fn parse(raw: &'a [u8]) -> Option<Self> {
        let mut iter = DhcpOptionIter { cursor: raw };
        while let Some(step) = iter.try_next() {
            step.ok()?;
        }
        Some(Self(raw))
    }

    /// Returns an iterator over non-pad options up to [`DhcpOption::End`].
    pub const fn iter(self) -> DhcpOptionIter<'a> {
        DhcpOptionIter { cursor: self.0 }
    }

    /// Returns the value slice of the first occurrence of `kind`, if present.
    pub fn find(self, kind: DhcpOption) -> Option<&'a [u8]> {
        self.iter().find_map(|opt| (opt.code == kind as u8).then_some(opt.value))
    }
}

/// Iterator over validated [`DhcpOptions`] entries (skipping pad bytes).
#[derive(Debug, Clone)]
pub struct DhcpOptionIter<'a> {
    cursor: &'a [u8],
}

struct TruncatedDhcpOption;

impl<'a> DhcpOptionIter<'a> {
    fn try_next(&mut self) -> Option<Result<RawDhcpOption<'a>, TruncatedDhcpOption>> {
        while let Some((&code, rest)) = self.cursor.split_first() {
            match DhcpOption::from_u8(code) {
                Some(DhcpOption::Pad) => self.cursor = rest,
                Some(DhcpOption::End) => {
                    self.cursor = &[];
                    return None;
                }
                _ => {
                    let Some((value, next)) = rest
                        .split_first()
                        .and_then(|(&len, after_len)| after_len.split_at_checked(usize::from(len)))
                    else {
                        self.cursor = &[];
                        return Some(Err(TruncatedDhcpOption));
                    };
                    self.cursor = next;
                    return Some(Ok(RawDhcpOption { code, value }));
                }
            }
        }
        None
    }
}

impl<'a> Iterator for DhcpOptionIter<'a> {
    type Item = RawDhcpOption<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.try_next()?.ok()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        // Every non-pad option consumes at least a code byte and a length byte.
        (0, Some(self.cursor.len() / 2))
    }
}

impl FusedIterator for DhcpOptionIter<'_> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bootp_header_op_and_client_mac() {
        let mut raw = [0u8; BootpHeader::LEN];
        raw[0] = BootpOp::Request as u8;
        raw[28..34].copy_from_slice(&[0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let hdr = BootpHeader::ref_from_bytes(&raw).expect("valid bootp header");
        assert_eq!(hdr.op(), Some(BootpOp::Request));
        assert_eq!(hdr.client_mac(), [0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    }

    #[test]
    fn test_dhcp_enum_try_from() {
        assert_eq!(BootpOp::try_from(2), Ok(BootpOp::Reply));
        assert_eq!(BootpOp::try_from(9), Err(9));
        for (raw, expected) in [
            (0, DhcpOption::Pad),
            (1, DhcpOption::SubnetMask),
            (3, DhcpOption::Router),
            (6, DhcpOption::Dns),
            (50, DhcpOption::RequestedIp),
            (51, DhcpOption::LeaseTime),
            (53, DhcpOption::MessageType),
            (54, DhcpOption::ServerId),
            (61, DhcpOption::ClientId),
            (255, DhcpOption::End),
        ] {
            assert_eq!(DhcpOption::try_from(raw), Ok(expected));
        }
        assert_eq!(DhcpOption::try_from(55), Err(55));
        for (raw, expected) in [
            (1, DhcpMessageType::Discover),
            (2, DhcpMessageType::Offer),
            (3, DhcpMessageType::Request),
            (4, DhcpMessageType::Decline),
            (5, DhcpMessageType::Ack),
            (6, DhcpMessageType::Nak),
            (7, DhcpMessageType::Release),
            (8, DhcpMessageType::Inform),
        ] {
            assert_eq!(DhcpMessageType::try_from(raw), Ok(expected));
        }
        assert_eq!(DhcpMessageType::try_from(99), Err(99));
    }

    #[test]
    fn test_dhcp_options_parse_skips_pad_unknown_and_trailing_after_end() {
        let raw = [
            DhcpOption::Pad as u8,
            55,
            2,
            1,
            3,
            DhcpOption::MessageType as u8,
            1,
            DhcpMessageType::Discover as u8,
            DhcpOption::End as u8,
            // Malformed trailing bytes past End are ignored per RFC 2131.
            50,
        ];
        let opts = DhcpOptions::parse(&raw).expect("valid options");
        assert_eq!(
            opts.find(DhcpOption::MessageType),
            Some(&[DhcpMessageType::Discover as u8][..])
        );
        assert_eq!(opts.find(DhcpOption::ServerId), None);
        let mut iter = opts.iter();
        let (lower, upper) = iter.size_hint();
        assert_eq!(lower, 0);
        assert!(upper.is_some_and(|bound| bound >= 2));
        assert_eq!(
            iter.by_ref().collect::<Vec<_>>(),
            vec![
                RawDhcpOption { code: 55, value: &[1, 3] },
                RawDhcpOption {
                    code: DhcpOption::MessageType as u8,
                    value: &[DhcpMessageType::Discover as u8],
                },
            ]
        );
        assert_eq!(iter.size_hint(), (0, Some(0)));
        assert_eq!(iter.next(), None);
    }

    #[test]
    fn test_dhcp_options_parse_rejects_truncated_tlv() {
        for (label, raw) in [
            ("missing_len", &[DhcpOption::ServerId as u8][..]),
            ("short_value", &[DhcpOption::ServerId as u8, 4, 10, 0][..]),
        ] {
            assert!(DhcpOptions::parse(raw).is_none(), "{label}");
        }
    }
}
