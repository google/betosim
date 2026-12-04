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

/// This module parses DNS response records and extracts fully
/// qualified domain names (FQDNs) along with their corresponding
/// IP Addresses (IpAddr).
///
/// **Note:** This is not a general-purpose DNS response parser. It is
/// designed to handle specific record types and response formats.
use std::{
    io::{Cursor, Read, Seek, SeekFrom},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str,
};

// REGION CURSOR

fn read_bytes<const N: usize>(cursor: &mut Cursor<&[u8]>) -> std::io::Result<[u8; N]> {
    let mut buf = [0; N];
    cursor.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_u16(cursor: &mut Cursor<&[u8]>) -> std::io::Result<u16> {
    Ok(u16::from_be_bytes(read_bytes(cursor)?))
}

// END REGION CURSOR

// REGION MESSAGE

/// ```text
///  +---------------------+
///  |        Header       |
///  +---------------------+
///  |       Question      | the question for the name server
///  +---------------------+
///  |        Answer       | RRs answering the question
///  +---------------------+
///  |      Authority      | RRs pointing toward an authority
///  +---------------------+
///  |      Additional     | RRs holding additional information
///  +---------------------+
/// ```
#[derive(Debug, PartialEq, Eq)]
struct Message {
    answers: Vec<(IpAddr, String)>,
}

impl Message {
    fn parse(cursor: &mut Cursor<&[u8]>) -> Result<Message> {
        let header = Header::parse(cursor)?;

        // Reject DNS messages that are not responses
        if !header.response {
            return Err(DnsError::ResponseExpected);
        }
        if header.opcode != Opcode::StandardQuery {
            return Err(DnsError::StandardQueryExpected);
        }
        if header.response_code != ResponseCode::NoError {
            return Err(DnsError::ResponseCodeExpected);
        }

        if header.answer_count == 0 {
            return Err(DnsError::AnswerExpected);
        }

        for _i in 0..header.question_count {
            let _question = Question::split_once(cursor)?;
        }
        let mut answers = Vec::with_capacity(header.answer_count);
        for _i in 0..header.answer_count {
            let answer = ResourceRecord::split_once(cursor)?;
            answers.push((answer.addr, answer.name));
        }
        Ok(Message { answers })
    }
}

pub(crate) fn parse_answers(bytes: &[u8]) -> Result<Vec<(IpAddr, String)>> {
    let mut cursor = Cursor::new(bytes);
    Message::parse(&mut cursor).map(|msg| msg.answers)
}

// END REGION MESSAGE

// REGION HEADER

/// Represents parsed header of the packet.
/// The header contains the following fields:
/// ```text
///                                  1  1  1  1  1  1
///    0  1  2  3  4  5  6  7  8  9  0  1  2  3  4  5
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                      ID                       |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |QR|   Opcode  |AA|TC|RD|RA|   Z    |   RCODE   |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                    QDCOUNT                    |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                    ANCOUNT                    |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                    NSCOUNT                    |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                    ARCOUNT                    |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
/// ```
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Header {
    /// A 16 bit identifier assigned by the program that
    /// generates any kind of query.  This identifier is copied
    /// the corresponding reply and can be used by the requester
    /// to match up replies to outstanding queries.
    id: u16,
    /// A one bit field that specifies whether this message is a
    /// query (0), or a response (1).
    response: bool,
    /// A four bit field that specifies kind of query in this
    /// message.  This value is set by the originator of a query
    /// and copied into the response.
    opcode: Opcode,
    response_code: ResponseCode,
    question_count: usize,
    answer_count: usize,
    nameserver_count: usize,
    additional_count: usize,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Opcode {
    /// Normal query
    StandardQuery = 0,
    /// Inverse query (query a name by IP)
    InverseQuery = 1,
    /// Server status request
    ServerStatusRequest = 2,
}

/// The RCODE value according to RFC 1035
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ResponseCode {
    NoError,
    FormatError,
    ServerFailure,
    NameError,
    NotImplemented,
    Refused,
}

impl TryFrom<u16> for ResponseCode {
    type Error = DnsError;

    fn try_from(value: u16) -> Result<Self> {
        match value {
            0 => Ok(ResponseCode::NoError),
            1 => Ok(ResponseCode::FormatError),
            2 => Ok(ResponseCode::ServerFailure),
            3 => Ok(ResponseCode::NameError),
            4 => Ok(ResponseCode::NotImplemented),
            5 => Ok(ResponseCode::Refused),
            _ => Err(DnsError::InvalidResponseCode(value)),
        }
    }
}

impl TryFrom<u16> for Opcode {
    type Error = DnsError;

    fn try_from(value: u16) -> Result<Self> {
        match value {
            0 => Ok(Opcode::StandardQuery),
            1 => Ok(Opcode::InverseQuery),
            2 => Ok(Opcode::ServerStatusRequest),
            _ => Err(DnsError::InvalidOpcode(value)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Flag(u16);

impl Flag {
    const RESPONSE: u16 = 0x8000;
    const OPCODE_MASK: u16 = 0x7800;
    const RESERVED_MASK: u16 = 0x0004;
    const RESPONSE_CODE_MASK: u16 = 0x000F;

    fn new(value: u16) -> Self {
        Self(value)
    }

    fn is_set(&self, mask: u16) -> bool {
        (self.0 & mask) == mask
    }

    fn get(&self, mask: u16) -> u16 {
        (self.0 & mask) >> mask.trailing_zeros()
    }
}

impl Header {
    /// Parse the header into a header structure
    fn parse(cursor: &mut Cursor<&[u8]>) -> Result<Header> {
        let id = read_u16(cursor)?;
        let f = read_u16(cursor)?;
        let question_count = usize::from(read_u16(cursor)?);
        let answer_count = usize::from(read_u16(cursor)?);
        let nameserver_count = usize::from(read_u16(cursor)?);
        let additional_count = usize::from(read_u16(cursor)?);
        let flags = Flag::new(f);
        if flags.get(Flag::RESERVED_MASK) != 0 {
            return Err(DnsError::ReservedBitsAreNonZero);
        }
        let header = Header {
            id,
            response: flags.is_set(Flag::RESPONSE),
            opcode: Opcode::try_from(flags.get(Flag::OPCODE_MASK))?,
            response_code: ResponseCode::try_from(flags.get(Flag::RESPONSE_CODE_MASK))?,
            question_count,
            answer_count,
            nameserver_count,
            additional_count,
        };
        Ok(header)
    }
}

// END REGION HEADER

// REGION QUESTION

/// 4.1.2. Question section format
///
/// The question section is used to carry the "question" in most queries,
/// i.e., the parameters that define what is being asked.  The section
/// contains QDCOUNT (usually 1) entries, each of the following format:
/// ```text
///                               1  1  1  1  1  1
/// 0  1  2  3  4  5  6  7  8  9  0  1  2  3  4  5
/// +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
/// |                                               |
/// /                     QNAME                     /
/// /                                               /
/// +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
/// |                     QTYPE                     |
/// +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
/// |                     QCLASS                    |
/// +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
/// ```
#[derive(Debug)]
struct Question {}

impl Question {
    fn split_once(cursor: &mut Cursor<&[u8]>) -> Result<Question> {
        let _name = Name::to_string(cursor)?;
        let _qtype = read_u16(cursor)?;
        let _qclass = read_u16(cursor)?;
        Ok(Question {})
    }
}

// END REGION QUESTION

// REGION RESOURCE RECORD

// DNS resource record classes.
//
// The only one we care about is Internet
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u16)]
enum ResourceClass {
    Internet = 1,
}

impl TryFrom<u16> for ResourceClass {
    type Error = DnsError;

    fn try_from(value: u16) -> Result<Self> {
        match value {
            1 => Ok(ResourceClass::Internet),
            _ => Err(DnsError::InvalidResourceClass),
        }
    }
}

// Type fields in resource records.
//
// The only ones we care about are A and AAAA
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u16)]
enum ResourceType {
    // IPv4 address.
    A = 1,
    // IPv6 address, see RFC 3596.
    Aaaa = 28,
}

impl TryFrom<u16> for ResourceType {
    type Error = DnsError;

    fn try_from(value: u16) -> Result<Self> {
        match value {
            1 => Ok(ResourceType::A),
            28 => Ok(ResourceType::Aaaa),
            _ => Err(DnsError::InvalidResourceType),
        }
    }
}

/// All RRs have the same top level format shown below:
///
/// ```text
///                                1  1  1  1  1  1
///  0  1  2  3  4  5  6  7  8  9  0  1  2  3  4  5
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                                               |
///  /                                               /
///  /                      NAME                     /
///  |                                               |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                      TYPE                     |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                     CLASS                     |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                      TTL                      |
///  |                                               |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  |                   RDLENGTH                    |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--|
///  /                     RDATA                     /
///  /                                               /
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
/// ```
#[derive(Debug)]
struct ResourceRecord {
    name: String,
    addr: IpAddr,
}

impl ResourceRecord {
    fn split_once(cursor: &mut Cursor<&[u8]>) -> Result<ResourceRecord> {
        let name = Name::to_string(cursor)?;
        let rtype = read_u16(cursor)?;
        let resource_type = ResourceType::try_from(rtype)?;
        let rclass = read_u16(cursor)?;
        let _resource_class = ResourceClass::try_from(rclass)?;
        let _ttl: [u8; 4] = read_bytes(cursor)?;
        let rdlength = u64::from(read_u16(cursor)?);
        let pos_before = cursor.position();
        let addr = match resource_type {
            ResourceType::A => IpAddr::V4(Ipv4Addr::from(read_bytes(cursor)?)),
            ResourceType::Aaaa => IpAddr::V6(Ipv6Addr::from(read_bytes(cursor)?)),
        };
        let bytes_consumed = cursor.position() - pos_before;
        let remaining = rdlength.checked_sub(bytes_consumed).ok_or(DnsError::InvalidLength)?;
        if remaining > 0 {
            cursor.seek(SeekFrom::Current(i64::try_from(remaining).unwrap_or(i64::MAX)))?;
        }
        Ok(ResourceRecord { name, addr })
    }
}

// END REGION RESOURCE RECORD

// REGION LABEL

type Result<T> = core::result::Result<T, DnsError>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DnsError {
    #[error("Response expected")]
    ResponseExpected,
    #[error("Standard query expected")]
    StandardQueryExpected,
    #[error("Response code expected")]
    ResponseCodeExpected,
    #[error("Answer expected")]
    AnswerExpected,
    #[error("Pointer loop detected")]
    PointerLoop,
    #[error("Invalid length")]
    InvalidLength,
    #[error("UTF-8 error: {0}")]
    Utf8Error(#[from] std::str::Utf8Error),
    #[error("Invalid resource type")]
    InvalidResourceType,
    #[error("Invalid resource class")]
    InvalidResourceClass,
    #[error("Invalid opcode: {0}")]
    InvalidOpcode(u16),
    #[error("Invalid response code: {0}")]
    InvalidResponseCode(u16),
    #[error("Reserved bits are non-zero")]
    ReservedBitsAreNonZero,
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
}

// REGION NAME

/// RFC 1035 4.1.4. Message compression
///
/// In order to reduce the size of messages, the domain system
/// utilizes a compression scheme which eliminates the repetition of
/// domain names in a message.  In this scheme, an entire domain name
/// or a list of labels at the end of a domain name is replaced with a
/// pointer to a prior occurrence of the same name.
///
/// The pointer takes the form of a two octet sequence:
///
/// ```text
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
///  | 1  1|                OFFSET                   |
///  +--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+--+
/// ```
enum NamePart<'a> {
    Label(&'a str),
    Pointer(u64),
    Root,
}

const PTR_MASK: u8 = 0b1100_0000;
const MAX_LABEL_LENGTH: u8 = 63;
const MAX_DOMAIN_NAME_LENGTH: usize = 255;
const MAX_POINTER_JUMPS: usize = 2;

impl<'a> NamePart<'a> {
    fn split_once(cursor: &mut Cursor<&'a [u8]>) -> Result<Self> {
        let [size] = read_bytes(cursor)?;
        if size & PTR_MASK == PTR_MASK {
            let [second_byte] = read_bytes(cursor)?;
            let offset = u64::from(u16::from_be_bytes([size & !PTR_MASK, second_byte]));
            return Ok(Self::Pointer(offset));
        }
        if size == 0 {
            return Ok(Self::Root);
        }
        if size > MAX_LABEL_LENGTH {
            return Err(DnsError::InvalidLength);
        }
        let Ok(start) = usize::try_from(cursor.position()) else {
            return Err(DnsError::InvalidLength);
        };
        let end = start.checked_add(usize::from(size)).ok_or(DnsError::InvalidLength)?;
        let label_bytes = (*cursor.get_ref()).get(start..end).ok_or(DnsError::InvalidLength)?;
        let label = str::from_utf8(label_bytes)?;
        cursor.seek(SeekFrom::Current(i64::from(size)))?;
        Ok(Self::Label(label))
    }
}

fn append_name_segment(name: &mut String, segment: &str) -> Result<()> {
    if segment.is_empty() {
        return Ok(());
    }
    let needs_dot = !name.is_empty();
    let needed = segment.len() + usize::from(needs_dot);
    if name.len() + needed > MAX_DOMAIN_NAME_LENGTH {
        return Err(DnsError::InvalidLength);
    }
    if needs_dot {
        name.push('.');
    }
    name.push_str(segment);
    Ok(())
}

/// The Fully Qualified Domain Name from ANSWER and RR records
struct Name();

impl Name {
    // Convert a variable length QNAME or NAME to a String.
    //
    // The cursor is updated to the end of the first sequence of
    // labels, and not the position after a Pointer. This allows the
    // cursor to be used for reading the remainder of the Question or
    // ResourceRecord.
    //
    // Limit the number of Pointers in malificient messages to avoid
    // looping.
    //
    fn to_string(cursor: &mut Cursor<&[u8]>) -> Result<String> {
        Self::to_string_guard(cursor, 0)
    }

    fn to_string_guard(cursor: &mut Cursor<&[u8]>, jumps: usize) -> Result<String> {
        if jumps > MAX_POINTER_JUMPS {
            return Err(DnsError::PointerLoop);
        }
        let mut name = String::with_capacity(MAX_DOMAIN_NAME_LENGTH);
        loop {
            match NamePart::split_once(cursor)? {
                NamePart::Root => return Ok(name),
                NamePart::Pointer(offset) => {
                    let mut pointer_cursor = cursor.clone();
                    pointer_cursor.set_position(offset);
                    let pointer_name = Name::to_string_guard(&mut pointer_cursor, jumps + 1)?;
                    append_name_segment(&mut name, &pointer_name)?;
                    return Ok(name);
                }
                NamePart::Label(label) => append_name_segment(&mut name, label)?,
            }
        }
    }
}

// END REGION NAME

#[cfg(test)]
mod test_message {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn test_dns_responses() {
        let bytes: [u8; 81] = [
            0xc2, 0x87, 0x81, 0x80, 0x0, 0x1, 0x0, 0x2, 0x0, 0x0, 0x0, 0x0, 0x3, 0x69, 0x62, 0x6d,
            0x3, 0x63, 0x6f, 0x6d, 0x0, 0x0, 0x1c, 0x0, 0x1, 0xc0, 0xc, 0x0, 0x1c, 0x0, 0x1, 0x0,
            0x0, 0x0, 0x8, 0x0, 0x10, 0x26, 0x0, 0x14, 0x6, 0x5e, 0x0, 0x2, 0x93, 0x0, 0x0, 0x0,
            0x0, 0x0, 0x0, 0x38, 0x31, 0xc0, 0xc, 0x0, 0x1c, 0x0, 0x1, 0x0, 0x0, 0x0, 0x8, 0x0,
            0x10, 0x26, 0x0, 0x14, 0x6, 0x5e, 0x0, 0x2, 0xaa, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x38,
            0x31,
        ];
        let answers = parse_answers(&bytes).unwrap();
        assert_eq!(
            *answers.first().unwrap(),
            (Ipv6Addr::from_str("2600:1406:5e00:293::3831").unwrap().into(), "ibm.com".to_string())
        );
        assert_eq!(
            *answers.get(1).unwrap(),
            (Ipv6Addr::from_str("2600:1406:5e00:2aa::3831").unwrap().into(), "ibm.com".to_string())
        );
    }

    #[test]
    fn test_resource_type_try_from() {
        assert_eq!(ResourceType::try_from(1).unwrap(), ResourceType::A);
        assert_eq!(ResourceType::try_from(28).unwrap(), ResourceType::Aaaa);
        assert!(ResourceType::try_from(99).is_err());
    }

    #[test]
    fn test_resource_class_try_from() {
        assert_eq!(ResourceClass::try_from(1).unwrap(), ResourceClass::Internet);
        assert!(ResourceClass::try_from(99).is_err());
    }

    #[test]
    fn test_name_pointer_with_prefix_label() -> Result<()> {
        // Wire bytes containing:
        // offset 0..13: \x07example\x03com\x00 ("example.com")
        // offset 13..19: \x03sub\xc0\x00 ("sub" followed by pointer to offset 0)
        let bytes: [u8; 19] = [
            0x07, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 0x03, b'c', b'o', b'm', 0x00, 0x03,
            b's', b'u', b'b', 0xc0, 0x00,
        ];
        let mut cursor = Cursor::new(&bytes[..]);
        cursor.set_position(13);
        let name = Name::to_string(&mut cursor)?;
        assert_eq!(name, "sub.example.com");
        Ok(())
    }

    #[test]
    fn test_name_pointer_to_root() -> Result<()> {
        // Wire bytes containing:
        // offset 0: 0x00 (root)
        // offset 1..6: 0x03, "sub", 0xc0, 0x00 ("sub" followed by pointer to root at offset 0)
        let bytes = [0x00, 0x03, b's', b'u', b'b', 0xc0, 0x00];
        let mut cursor = Cursor::new(&bytes[..]);
        cursor.set_position(1);
        let name = Name::to_string(&mut cursor)?;
        assert_eq!(name, "sub");
        Ok(())
    }

    #[test]
    fn test_parse_answers_rejects_short_rdlength() {
        let bytes = [
            0x12, 0x34, 0x81, 0x80, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, // Header
            0x03, b'f', b'o', b'o', 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x0a, 0x00,
            0x02, 192, 0, 2, 1, // A record with rdlength=2 when A RDATA reads 4 bytes
        ];
        let result = parse_answers(&bytes);
        assert!(matches!(result, Err(DnsError::InvalidLength)), "{result:?}");
    }

    #[test]
    fn test_parse_answers_skips_trailing_rdata_padding() {
        let bytes = [
            0x12, 0x34, 0x81, 0x80, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, // Header
            0x03, b'f', b'o', b'o', 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x0a, 0x00,
            0x06, 198, 51, 100, 7, 0xaa, 0xbb, // Answer 1: rdlength=6 (4-byte A + 2 trailing)
            0x03, b'b', b'a', b'r', 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x0a, 0x00,
            0x04, 203, 0, 113, 9, // Answer 2: rdlength=4
        ];
        let answers = parse_answers(&bytes).unwrap();
        assert_eq!(
            answers,
            vec![
                (IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)), "foo".into()),
                (IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), "bar".into()),
            ]
        );
    }

    #[test]
    fn test_parse_name_pointer_loop() {
        let bytes = [0xc0, 0x00];
        let mut cursor = Cursor::new(&bytes[..]);
        let result = Name::to_string(&mut cursor);
        assert!(matches!(result, Err(DnsError::PointerLoop)), "{result:?}");
    }

    #[test]
    fn test_parse_name_truncated_label() {
        let bytes = [0x0a, b'a', b'b', b'c'];
        let mut cursor = Cursor::new(&bytes[..]);
        let result = Name::to_string(&mut cursor);
        assert!(matches!(result, Err(DnsError::InvalidLength)), "{result:?}");
    }

    #[test]
    fn test_parse_name_rejects_name_exceeding_max_length() {
        // 63 + 1 + 63 + 1 + 63 + 1 + 62 = 254 bytes; appending ".e" needs 256 (> 255),
        // whereas ignoring the dot separator would fit at 255.
        let bytes = [
            &[63][..],
            &[b'a'; 63],
            &[63],
            &[b'b'; 63],
            &[63],
            &[b'c'; 63],
            &[62],
            &[b'd'; 62],
            &[1, b'e', 0],
        ]
        .concat();
        let mut cursor = Cursor::new(&bytes[..]);
        let result = Name::to_string(&mut cursor);
        assert!(matches!(result, Err(DnsError::InvalidLength)), "{result:?}");
    }
}
