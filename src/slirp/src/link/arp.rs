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

//! Stateless ARP responder for virtual gateway and DNS IPv4 addresses.

use std::net::{IpAddr, Ipv4Addr};

use bytes::Bytes;
use netsim_packets::{ArpPacket, IPV4_ADDR_LEN, MacAddr, arp_hardware, arp_op, ether_type};

use crate::{
    config::Config,
    link::frame::{ArpFields, FrameBuilder},
    stats::DropReason,
};

pub struct ArpInput<'a> {
    pub config: &'a Config,
    pub guest_mac: MacAddr,
    pub payload: &'a [u8],
}

impl ArpInput<'_> {
    pub fn handle(&self) -> Result<Option<Bytes>, DropReason> {
        if self.config.ipv4.is_none() {
            return Err(DropReason::UnsupportedProtocol);
        }
        let Some(arp) = ArpPacket::parse(self.payload) else {
            return Err(DropReason::MalformedFrame);
        };
        if arp.hardware_type.get() != arp_hardware::ETHERNET
            || arp.protocol_type.get() != ether_type::IPV4
            || usize::from(arp.hardware_addr_len) != MacAddr::LEN
            || usize::from(arp.protocol_addr_len) != IPV4_ADDR_LEN
        {
            return Err(DropReason::UnsupportedProtocol);
        }

        let sender_mac = arp.sender_hardware_addr;
        if !sender_mac.is_unicast() {
            return Err(DropReason::NonUnicastSourceMac);
        }
        if sender_mac != self.guest_mac {
            return Err(DropReason::MismatchedGuestMac);
        }
        let sender_ip = Ipv4Addr::from(arp.sender_protocol_addr);
        let target_ip = Ipv4Addr::from(arp.target_protocol_addr);

        if arp.opcode.get() != arp_op::REQUEST
            || !self.config.is_local_virtual_ip(IpAddr::V4(target_ip))
        {
            return Ok(None);
        }

        Ok(FrameBuilder { src_mac: self.config.gateway_mac, dst_mac: sender_mac }.arp(&ArpFields {
            opcode: arp_op::REPLY,
            sender_mac: self.config.gateway_mac,
            sender_ip: target_ip,
            target_mac: sender_mac,
            target_ip: sender_ip,
        }))
    }
}

#[cfg(test)]
mod tests {
    use netsim_packets::{EthernetFrame, MacAddr};

    use super::*;

    fn handle_arp(
        config: &Config,
        guest_mac: MacAddr,
        payload: &[u8],
    ) -> Result<Option<Bytes>, DropReason> {
        ArpInput { config, guest_mac, payload }.handle()
    }

    fn arp_request(guest_mac: MacAddr, guest_ip: Ipv4Addr, target: Ipv4Addr) -> Bytes {
        FrameBuilder { src_mac: guest_mac, dst_mac: MacAddr::BROADCAST }
            .arp(&ArpFields {
                opcode: arp_op::REQUEST,
                sender_mac: guest_mac,
                sender_ip: guest_ip,
                target_mac: MacAddr::new([0; MacAddr::LEN]),
                target_ip: target,
            })
            .expect("arp request")
    }

    #[test]
    fn arp_replies_for_gateway_and_dns() {
        let config = Config::default();
        let v4 = config.ipv4.as_ref().expect("default ipv4");
        let guest_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
        let guest_ip = Ipv4Addr::new(10, 0, 2, 16);

        for target in [v4.gateway, v4.dns] {
            let req = arp_request(guest_mac, guest_ip, target);
            let (_, payload) = EthernetFrame::parse(&req).expect("valid eth");
            let reply =
                handle_arp(&config, guest_mac, payload).expect("ok").expect("expected ARP reply");
            let (_, reply_payload) = EthernetFrame::parse(&reply).expect("valid reply eth");
            let reply_arp = ArpPacket::parse(reply_payload).expect("valid reply arp");
            assert_eq!(reply_arp.opcode.get(), arp_op::REPLY);
            assert_eq!(reply_arp.sender_hardware_addr, config.gateway_mac);
            assert_eq!(reply_arp.sender_protocol_addr, target.octets());
            assert_eq!(reply_arp.target_hardware_addr, guest_mac);
            assert_eq!(reply_arp.target_protocol_addr, guest_ip.octets());
        }
    }

    #[test]
    fn arp_ignores_request_for_peer_ip() {
        let config = Config::default();
        let guest_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
        let peer_req =
            arp_request(guest_mac, Ipv4Addr::new(10, 0, 2, 16), Ipv4Addr::new(10, 0, 2, 32));
        let (_, payload) = EthernetFrame::parse(&peer_req).expect("valid eth");
        assert_eq!(handle_arp(&config, guest_mac, payload), Ok(None));
    }

    #[test]
    fn arp_ignores_dedicated_dns_when_virtual_dns_disabled() {
        let config = Config { virtual_dns_enabled: false, ..Config::default() };
        let v4 = config.ipv4.as_ref().expect("default ipv4");
        let guest_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
        let guest_ip = Ipv4Addr::new(10, 0, 2, 16);

        let dns_req = arp_request(guest_mac, guest_ip, v4.dns);
        let (_, dns_payload) = EthernetFrame::parse(&dns_req).expect("valid eth");
        assert_eq!(handle_arp(&config, guest_mac, dns_payload), Ok(None));

        let gw_req = arp_request(guest_mac, guest_ip, v4.gateway);
        let (_, gw_payload) = EthernetFrame::parse(&gw_req).expect("valid eth");
        assert!(handle_arp(&config, guest_mac, gw_payload).expect("ok").is_some());
    }

    #[test]
    fn arp_rejects_short_packet() {
        let config = Config::default();
        let guest_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
        assert_eq!(handle_arp(&config, guest_mac, &[0u8; 4]), Err(DropReason::MalformedFrame));
    }

    #[test]
    fn arp_rejects_unsupported_header_fields() {
        let config = Config::default();
        let guest_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
        let peer_req =
            arp_request(guest_mac, Ipv4Addr::new(10, 0, 2, 16), Ipv4Addr::new(10, 0, 2, 32));
        let (_, payload) = EthernetFrame::parse(&peer_req).expect("valid eth");
        for (idx, val) in [(1usize, 2u8), (3, 1), (4, 8), (5, 16)] {
            let mut bad = payload.to_vec();
            bad[idx] = val;
            assert_eq!(handle_arp(&config, guest_mac, &bad), Err(DropReason::UnsupportedProtocol));
        }
    }

    #[test]
    fn arp_rejects_mismatched_ethernet_and_arp_sender_mac() {
        let config = Config::default();
        let v4 = config.ipv4.as_ref().expect("default ipv4");
        let eth_src = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
        let spoofed_sender = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x22]);
        let req = arp_request(spoofed_sender, Ipv4Addr::new(10, 0, 2, 16), v4.gateway);
        let (_, payload) = EthernetFrame::parse(&req).expect("valid eth");
        assert_eq!(handle_arp(&config, eth_src, payload), Err(DropReason::MismatchedGuestMac));
    }

    #[test]
    fn arp_ignores_reply_opcode_and_rejects_multicast_sender_or_disabled_ipv4() {
        let config = Config::default();
        let v4 = config.ipv4.as_ref().expect("default ipv4");
        let guest_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
        let reply_frame = FrameBuilder { src_mac: guest_mac, dst_mac: config.gateway_mac }
            .arp(&ArpFields {
                opcode: arp_op::REPLY,
                sender_mac: guest_mac,
                sender_ip: Ipv4Addr::new(10, 0, 2, 16),
                target_mac: config.gateway_mac,
                target_ip: v4.gateway,
            })
            .expect("arp reply");
        let (_, reply_payload) = EthernetFrame::parse(&reply_frame).expect("eth");
        assert_eq!(handle_arp(&config, guest_mac, reply_payload), Ok(None));

        let mcast_mac = MacAddr::new([0x01, 0x00, 0x5e, 0x00, 0x00, 0x01]);
        let mcast_req = arp_request(mcast_mac, Ipv4Addr::new(10, 0, 2, 16), v4.gateway);
        let (_, mcast_payload) = EthernetFrame::parse(&mcast_req).expect("eth");
        assert_eq!(
            handle_arp(&config, mcast_mac, mcast_payload),
            Err(DropReason::NonUnicastSourceMac)
        );

        let no_v4 = Config { ipv4: None, ..Config::default() };
        let req = arp_request(guest_mac, Ipv4Addr::new(10, 0, 2, 16), v4.gateway);
        let (_, req_payload) = EthernetFrame::parse(&req).expect("eth");
        assert_eq!(
            handle_arp(&no_v4, guest_mac, req_payload),
            Err(DropReason::UnsupportedProtocol)
        );
    }
}
