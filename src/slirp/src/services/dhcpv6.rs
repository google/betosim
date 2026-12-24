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

//! Stateless DHCPv6 (`Information-Request` / `Reply`, RFC 8415) responder.

use std::net::{Ipv6Addr, SocketAddrV6};

use bytes::Bytes;
use netsim_packets::{
    DHCPV6_CLIENT_PORT, DHCPV6_SERVER_PORT, DUID_TYPE_LL, Dhcpv6Header, Dhcpv6OptionHeader,
    Dhcpv6OptionIterator, MSG_INFORMATION_REQUEST, MSG_REPLY, MacAddr, OPTION_CLIENTID,
    OPTION_DNS_SERVERS, OPTION_IA_NA, OPTION_IA_PD, OPTION_IA_TA, OPTION_SERVERID, arp_hardware,
};

use crate::{config::GATEWAY_LINK_LOCAL_IPV6, link::frame::FrameBuilder, stats::DropReason};

// RFC 8415 section 11.1: DUID is a 2-octet type code plus 1..=128 octets of variable data.
const MIN_DUID_LEN: usize = 3;
const MAX_DUID_LEN: usize = 130;
const SERVER_DUID_LEN: usize = 2 + 2 + MacAddr::LEN;
const REPLY_INITIAL_CAPACITY: usize = 64;

enum ParsedDhcpv6Options<'a> {
    Respond { client_id: Option<&'a [u8]> },
    Ignore,
}

enum OptionEffect<'a> {
    Continue,
    ClientId(&'a [u8]),
    Ignore,
}

impl<'a> ParsedDhcpv6Options<'a> {
    fn inspect_option(
        code: u16,
        value: &'a [u8],
        expected_server_duid: &[u8],
    ) -> Result<OptionEffect<'a>, DropReason> {
        match code {
            OPTION_CLIENTID if !(MIN_DUID_LEN..=MAX_DUID_LEN).contains(&value.len()) => {
                Err(DropReason::MalformedFrame)
            }
            OPTION_CLIENTID => Ok(OptionEffect::ClientId(value)),
            OPTION_SERVERID if value != expected_server_duid => Ok(OptionEffect::Ignore),
            // RFC 8415 section 16: discard Information-request carrying any IA option.
            OPTION_IA_NA | OPTION_IA_TA | OPTION_IA_PD => Ok(OptionEffect::Ignore),
            _ => Ok(OptionEffect::Continue),
        }
    }

    fn parse(options: &'a [u8], expected_server_duid: &[u8]) -> Result<Self, DropReason> {
        let mut client_id = None;
        let mut ignore = false;
        let mut consumed = 0usize;
        for (code, value) in Dhcpv6OptionIterator::new(options) {
            consumed += Dhcpv6OptionHeader::LEN + value.len();
            match Self::inspect_option(code, value, expected_server_duid)? {
                OptionEffect::ClientId(cid) => {
                    client_id.get_or_insert(cid);
                }
                OptionEffect::Ignore => ignore = true,
                OptionEffect::Continue => {}
            }
        }
        if consumed != options.len() {
            return Err(DropReason::MalformedFrame);
        }
        if ignore { Ok(Self::Ignore) } else { Ok(Self::Respond { client_id }) }
    }
}

pub struct Dhcpv6Request<'a> {
    pub gateway_mac: MacAddr,
    pub advertised_dns: Option<Ipv6Addr>,
    pub guest_mac: MacAddr,
    pub guest_ip: Ipv6Addr,
    pub payload: &'a [u8],
}

impl Dhcpv6Request<'_> {
    const fn server_duid(gateway_mac: MacAddr) -> [u8; SERVER_DUID_LEN] {
        let [dt0, dt1] = DUID_TYPE_LL.to_be_bytes();
        let [ht0, ht1] = arp_hardware::ETHERNET.to_be_bytes();
        let [m0, m1, m2, m3, m4, m5] = gateway_mac.bytes;
        [dt0, dt1, ht0, ht1, m0, m1, m2, m3, m4, m5]
    }

    pub fn handle(&self) -> Result<Option<Bytes>, DropReason> {
        if self.guest_ip.is_unspecified()
            || self.guest_ip.is_multicast()
            || self.guest_ip.is_loopback()
            || self.guest_ip == GATEWAY_LINK_LOCAL_IPV6
            || self.guest_ip.to_ipv4_mapped().is_some()
        {
            return Err(DropReason::NonUnicastSource);
        }
        let Some((hdr, options)) = Dhcpv6Header::parse(self.payload) else {
            return Err(DropReason::MalformedFrame);
        };
        if hdr.msg_type != MSG_INFORMATION_REQUEST {
            return Ok(None);
        }
        let server_duid = Self::server_duid(self.gateway_mac);
        let ParsedDhcpv6Options::Respond { client_id } =
            ParsedDhcpv6Options::parse(options, &server_duid)?
        else {
            return Ok(None);
        };

        // RFC 8415 section 18.2.6: Client Identifier is optional in Information-request;
        // echo it only when present.
        let mut reply = Dhcpv6ReplyBuilder::new(hdr.transaction_id);
        let ok = reply.push_option(OPTION_SERVERID, &server_duid)
            && client_id.is_none_or(|cid| reply.push_option(OPTION_CLIENTID, cid))
            && self
                .advertised_dns
                .is_none_or(|dns| reply.push_option(OPTION_DNS_SERVERS, &dns.octets()));
        if !ok {
            return Err(DropReason::MalformedFrame);
        }

        let frame = FrameBuilder { src_mac: self.gateway_mac, dst_mac: self.guest_mac }
            .udp_v6(
                SocketAddrV6::new(GATEWAY_LINK_LOCAL_IPV6, DHCPV6_SERVER_PORT, 0, 0),
                SocketAddrV6::new(self.guest_ip, DHCPV6_CLIENT_PORT, 0, 0),
                reply.as_bytes(),
            )
            .ok_or(DropReason::MalformedFrame)?;
        Ok(Some(frame))
    }
}

/// Encodes a DHCPv6 message header followed by length-checked 16-bit TLV options.
#[must_use]
struct Dhcpv6ReplyBuilder(Vec<u8>);

impl Dhcpv6ReplyBuilder {
    fn new(transaction_id: [u8; 3]) -> Self {
        let mut buf = Vec::with_capacity(REPLY_INITIAL_CAPACITY);
        let [b0, b1, b2] = transaction_id;
        buf.extend_from_slice(&[MSG_REPLY, b0, b1, b2]);
        Self(buf)
    }

    #[must_use]
    fn push_option(&mut self, code: u16, value: &[u8]) -> bool {
        let Ok(len) = u16::try_from(value.len()) else {
            return false;
        };
        self.0.extend_from_slice(&code.to_be_bytes());
        self.0.extend_from_slice(&len.to_be_bytes());
        self.0.extend_from_slice(value);
        true
    }

    fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use netsim_packets::{EthernetFrame, Ipv6Header, UdpHeader, udp_checksum_v6};

    use super::*;
    use crate::config::{DEFAULT_GATEWAY_MAC, Ipv6Config};

    const GUEST_MAC: MacAddr = MacAddr { bytes: [0x02, 0x15, 0xb2, 0x00, 0x00, 0x01] };
    const GUEST_IP: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);

    fn push_opt(buf: &mut Vec<u8>, code: u16, value: &[u8]) {
        buf.extend_from_slice(&code.to_be_bytes());
        buf.extend_from_slice(&u16::try_from(value.len()).expect("opt fits in u16").to_be_bytes());
        buf.extend_from_slice(value);
    }

    fn send_req(guest_ip: Ipv6Addr, payload: &[u8]) -> Result<Option<Bytes>, DropReason> {
        let v6 = Ipv6Config::default();
        Dhcpv6Request {
            gateway_mac: DEFAULT_GATEWAY_MAC,
            advertised_dns: Some(v6.dns),
            guest_mac: GUEST_MAC,
            guest_ip,
            payload,
        }
        .handle()
    }

    fn parse_reply(frame: &[u8]) -> (Dhcpv6Header, Vec<(u16, Vec<u8>)>) {
        let (_, ep) = EthernetFrame::parse(frame).expect("eth");
        let (_, ip_p) = Ipv6Header::parse(ep).expect("ip6");
        let (_, udp_p) = UdpHeader::parse(ip_p).expect("udp");
        let (hdr, opts) = Dhcpv6Header::parse(udp_p).expect("dhcpv6");
        let parsed = Dhcpv6OptionIterator::new(opts).map(|(c, v)| (c, v.to_vec())).collect();
        (*hdr, parsed)
    }

    #[test]
    fn information_request_replies_with_valid_checksum_and_dns() {
        let v6 = Ipv6Config::default();
        let xid = [0xaa, 0xbb, 0xcc];
        let duid = [0x00, 0x03, 0x00, 0x01, 0x02, 0x15, 0xb2, 0x00, 0x00, 0x01];
        let mut payload = vec![MSG_INFORMATION_REQUEST, xid[0], xid[1], xid[2]];
        push_opt(&mut payload, OPTION_CLIENTID, &duid);

        let frame = send_req(GUEST_IP, &payload).expect("ok").expect("reply");
        let (_, ep) = EthernetFrame::parse(&frame).expect("eth");
        let (ip, ip_p) = Ipv6Header::parse(ep).expect("ip6");
        let (udp, _) = UdpHeader::parse(ip_p).expect("udp");
        assert_eq!(Ipv6Addr::from(ip.source_addr), GATEWAY_LINK_LOCAL_IPV6);
        assert_ne!(udp.checksum.get(), 0);
        assert_eq!(
            udp_checksum_v6(ip_p, Ipv6Addr::from(ip.source_addr), Ipv6Addr::from(ip.dest_addr)),
            u16::MAX
        );
        let (hdr, parsed) = parse_reply(&frame);
        assert_eq!(hdr.msg_type, MSG_REPLY);
        assert_eq!(hdr.transaction_id, xid);
        let expected_server_duid = vec![0x00, 0x03, 0x00, 0x01, 0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
        assert!(parsed.contains(&(OPTION_SERVERID, expected_server_duid)));
        assert!(parsed.contains(&(OPTION_CLIENTID, duid.to_vec())));
        assert!(parsed.contains(&(OPTION_DNS_SERVERS, v6.dns.octets().to_vec())));
    }

    #[test]
    fn ignores_or_rejects_invalid_information_requests() {
        let mut wrong_sid = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
        push_opt(&mut wrong_sid, OPTION_CLIENTID, &[1, 2, 3, 4]);
        push_opt(&mut wrong_sid, OPTION_SERVERID, &[0xde, 0xad]);
        let mut truncated = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
        push_opt(&mut truncated, OPTION_CLIENTID, &[1, 2, 3, 4]);
        truncated.extend_from_slice(&[0x00, 0x06, 0x00, 0x10, 0x01]);
        let mut wrong_sid_then_truncated = wrong_sid.clone();
        wrong_sid_then_truncated.extend_from_slice(&[0x00, 0x06, 0x00, 0x10, 0x01]);
        let mut empty_duid = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
        push_opt(&mut empty_duid, OPTION_CLIENTID, &[]);
        let mut short_duid = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
        push_opt(&mut short_duid, OPTION_CLIENTID, &[0x00, 0x03]);
        let mut oversized_duid = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
        push_opt(&mut oversized_duid, OPTION_CLIENTID, &[0xab; 131]);
        for (label, payload, expected) in [
            ("short", &[MSG_INFORMATION_REQUEST][..], Err(DropReason::MalformedFrame)),
            ("msg_reply_ignored", &[MSG_REPLY, 1, 2, 3][..], Ok(None)),
            ("msg_solicit_ignored", &[1, 1, 2, 3][..], Ok(None)),
            ("wrong_sid", wrong_sid.as_slice(), Ok(None)),
            ("truncated", truncated.as_slice(), Err(DropReason::MalformedFrame)),
            (
                "wrong_sid_then_truncated",
                wrong_sid_then_truncated.as_slice(),
                Err(DropReason::MalformedFrame),
            ),
            ("empty_duid", empty_duid.as_slice(), Err(DropReason::MalformedFrame)),
            ("short_duid_2_bytes", short_duid.as_slice(), Err(DropReason::MalformedFrame)),
            (
                "oversized_duid_131_bytes",
                oversized_duid.as_slice(),
                Err(DropReason::MalformedFrame),
            ),
        ] {
            assert_eq!(send_req(GUEST_IP, payload), expected, "{label}");
        }

        for (label, duid) in
            [("min_3_bytes", &[0x00, 0x03, 0x01][..]), ("max_130_bytes", &[0xab; 130])]
        {
            let mut valid = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
            push_opt(&mut valid, OPTION_CLIENTID, duid);
            let frame = send_req(GUEST_IP, &valid).expect("ok").expect(label);
            let (_, parsed) = parse_reply(&frame);
            assert!(parsed.contains(&(OPTION_CLIENTID, duid.to_vec())), "{label}");
        }
    }

    #[test]
    fn information_request_without_client_id_replies_with_dns_only() {
        let v6 = Ipv6Config::default();
        let xid = [0x11, 0x22, 0x33];
        let payload = [MSG_INFORMATION_REQUEST, xid[0], xid[1], xid[2]];
        let frame = send_req(GUEST_IP, &payload).expect("ok").expect("reply");
        let (hdr, parsed) = parse_reply(&frame);
        assert_eq!(hdr.msg_type, MSG_REPLY);
        assert_eq!(hdr.transaction_id, xid);
        assert!(!parsed.iter().any(|(code, _)| *code == OPTION_CLIENTID));
        assert!(parsed.contains(&(OPTION_DNS_SERVERS, v6.dns.octets().to_vec())));
    }

    #[test]
    fn rejects_non_unicast_source_addresses() {
        let mut payload = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
        push_opt(&mut payload, OPTION_CLIENTID, &[1, 2, 3, 4]);
        let v4_mapped = Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x0a00, 0x0210);
        for bad_ip in [
            Ipv6Addr::UNSPECIFIED,
            Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
            Ipv6Addr::LOCALHOST,
            GATEWAY_LINK_LOCAL_IPV6,
            v4_mapped,
        ] {
            assert_eq!(send_req(bad_ip, &payload), Err(DropReason::NonUnicastSource), "{bad_ip}");
        }
    }

    #[test]
    fn honors_matching_server_id_and_first_client_id() {
        let first_duid = [0x00, 0x03, 0x00, 0x01, 0x02, 0x15, 0xb2, 0x00, 0x00, 0x01];
        let second_duid = [0x00, 0x03, 0x00, 0x01, 0x02, 0x15, 0xb2, 0x00, 0x00, 0x02];
        let server_duid = [0x00, 0x03, 0x00, 0x01, 0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
        let mut payload = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
        push_opt(&mut payload, OPTION_CLIENTID, &first_duid);
        push_opt(&mut payload, OPTION_CLIENTID, &second_duid);
        push_opt(&mut payload, OPTION_SERVERID, &server_duid);

        let frame = send_req(GUEST_IP, &payload).expect("ok").expect("reply");
        let (_, parsed) = parse_reply(&frame);
        assert!(parsed.contains(&(OPTION_SERVERID, server_duid.to_vec())));
        assert!(parsed.contains(&(OPTION_CLIENTID, first_duid.to_vec())));
        assert!(!parsed.contains(&(OPTION_CLIENTID, second_duid.to_vec())));
    }

    #[test]
    fn discards_information_request_containing_ia_options() {
        for ia_opt in [OPTION_IA_NA, OPTION_IA_TA, OPTION_IA_PD] {
            let mut payload = vec![MSG_INFORMATION_REQUEST, 1, 2, 3];
            push_opt(&mut payload, OPTION_CLIENTID, &[1, 2, 3, 4]);
            push_opt(&mut payload, ia_opt, &[0; 12]);
            assert_eq!(send_req(GUEST_IP, &payload), Ok(None), "ia_opt={ia_opt}");
        }
    }
}
