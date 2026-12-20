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

//! Extracts `(IpAddr, FQDN)` mappings from DNS response packets using `simple-dns`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use simple_dns::{CLASS, OPCODE, Packet, PacketFlag, RCODE, rdata::RData};

#[derive(Debug, thiserror::Error)]
pub enum DnsError {
    #[error("DNS parse error: {0}")]
    Parse(#[from] simple_dns::SimpleDnsError),
    #[error("DNS packet is not a successful standard query response")]
    NotValidResponse,
    #[error("DNS response contained no A/AAAA answers")]
    NoAddressAnswers,
}

pub fn parse_answers(bytes: &[u8]) -> Result<Vec<(IpAddr, String)>, DnsError> {
    let packet = Packet::parse(bytes)?;
    if !packet.has_flags(PacketFlag::RESPONSE)
        || packet.opcode() != OPCODE::StandardQuery
        || packet.rcode() != RCODE::NoError
    {
        return Err(DnsError::NotValidResponse);
    }

    let answers: Vec<(IpAddr, String)> = packet
        .answers
        .iter()
        .filter_map(|rr| {
            let is_cacheable_in_answer = rr.class == CLASS::IN
                && !rr.cache_flush
                && rr.name.as_bytes().all(|label| std::str::from_utf8(label).is_ok());
            if !is_cacheable_in_answer {
                return None;
            }
            let ip = match &rr.rdata {
                RData::A(a) => IpAddr::V4(Ipv4Addr::from(a.address)),
                RData::AAAA(aaaa) => IpAddr::V6(Ipv6Addr::from(aaaa.address)),
                _ => return None,
            };
            Some((ip, rr.name.to_string()))
        })
        .collect();

    if answers.is_empty() {
        return Err(DnsError::NoAddressAnswers);
    }
    Ok(answers)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use simple_dns::{
        Label, Name, Question, ResourceRecord, TYPE,
        rdata::{A, CNAME},
    };

    use super::*;

    #[test]
    fn parses_compressed_ipv6_dns_answers() {
        let bytes: [u8; 81] = [
            0xc2, 0x87, 0x81, 0x80, 0x0, 0x1, 0x0, 0x2, 0x0, 0x0, 0x0, 0x0, 0x3, 0x69, 0x62, 0x6d,
            0x3, 0x63, 0x6f, 0x6d, 0x0, 0x0, 0x1c, 0x0, 0x1, 0xc0, 0xc, 0x0, 0x1c, 0x0, 0x1, 0x0,
            0x0, 0x0, 0x8, 0x0, 0x10, 0x26, 0x0, 0x14, 0x6, 0x5e, 0x0, 0x2, 0x93, 0x0, 0x0, 0x0,
            0x0, 0x0, 0x0, 0x38, 0x31, 0xc0, 0xc, 0x0, 0x1c, 0x0, 0x1, 0x0, 0x0, 0x0, 0x8, 0x0,
            0x10, 0x26, 0x0, 0x14, 0x6, 0x5e, 0x0, 0x2, 0xaa, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x38,
            0x31,
        ];
        let answers = parse_answers(&bytes).expect("valid DNS response");
        assert_eq!(
            answers,
            vec![
                (
                    Ipv6Addr::from_str("2600:1406:5e00:293::3831").expect("v6").into(),
                    "ibm.com".to_string()
                ),
                (
                    Ipv6Addr::from_str("2600:1406:5e00:2aa::3831").expect("v6").into(),
                    "ibm.com".to_string()
                ),
            ]
        );
    }

    #[test]
    fn rejects_dns_query() {
        let mut query = Packet::new_query(0x1234);
        query.questions.push(Question::new(
            Name::new_unchecked("example.com"),
            TYPE::A.into(),
            CLASS::IN.into(),
            false,
        ));
        let query_bytes = query.build_bytes_vec_compressed().expect("query");
        assert!(matches!(parse_answers(&query_bytes), Err(DnsError::NotValidResponse)));
    }

    fn build_filtered_answers_reply(id: u16, addr: u32) -> Packet<'static> {
        let mut reply = Packet::new_reply(id);
        reply.answers.push(ResourceRecord::new(
            Name::new_unchecked("alias.example"),
            CLASS::IN,
            60,
            RData::CNAME(CNAME(Name::new_unchecked("target.example"))),
        ));
        reply.answers.push(ResourceRecord::new(
            Name::new_unchecked("chaos.example"),
            CLASS::CH,
            60,
            RData::A(A { address: addr }),
        ));
        let mut flushed = ResourceRecord::new(
            Name::new_unchecked("mdns.local"),
            CLASS::IN,
            60,
            RData::A(A { address: addr }),
        );
        flushed.cache_flush = true;
        reply.answers.push(flushed);
        reply.answers.push(ResourceRecord::new(
            Name::from([Label::new_unchecked(&[0xff, 0xfe])]),
            CLASS::IN,
            60,
            RData::A(A { address: addr }),
        ));
        reply
    }

    #[test]
    fn rejects_non_standard_opcode_and_error_rcode() {
        let mut reply = Packet::new_reply(0x1234);
        reply.answers.push(ResourceRecord::new(
            Name::new_unchecked("example.com"),
            CLASS::IN,
            60,
            RData::A(A { address: u32::from(Ipv4Addr::new(192, 0, 2, 1)) }),
        ));
        let base = reply.build_bytes_vec().expect("reply");
        for (label, flags) in [("status opcode", 0x9080u16), ("nxdomain rcode", 0x8183u16)] {
            let mut wire = base.clone();
            wire[2..4].copy_from_slice(&flags.to_be_bytes());
            assert!(matches!(parse_answers(&wire), Err(DnsError::NotValidResponse)), "{label}");
        }
    }

    #[test]
    fn rejects_empty_dns_reply() {
        let empty = Packet::new_reply(1).build_bytes_vec().expect("empty");
        assert!(matches!(parse_answers(&empty), Err(DnsError::NoAddressAnswers)));
    }

    #[test]
    fn rejects_reply_with_only_filtered_answers() {
        let wire = build_filtered_answers_reply(2, u32::from(Ipv4Addr::new(192, 0, 2, 9)))
            .build_bytes_vec()
            .expect("filtered");
        assert!(matches!(parse_answers(&wire), Err(DnsError::NoAddressAnswers)));
    }

    #[test]
    fn keeps_only_in_non_flush_utf8_address_answers() {
        let ip = Ipv4Addr::new(192, 0, 2, 9);
        let mut reply = build_filtered_answers_reply(3, u32::from(ip));
        reply.answers.push(ResourceRecord::new(
            Name::new_unchecked("target.example"),
            CLASS::IN,
            60,
            RData::A(A { address: u32::from(ip) }),
        ));
        let wire = reply.build_bytes_vec().expect("mixed");
        assert_eq!(
            parse_answers(&wire).expect("mixed"),
            vec![(IpAddr::V4(ip), "target.example".to_string())]
        );
    }

    #[test]
    fn rejects_pointer_loop() {
        let bad =
            [0x12, 0x34, 0x81, 0x80, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x0c];
        assert!(parse_answers(&bad).is_err());
    }
}
