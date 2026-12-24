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

//! Ethernet/IP/UDP/ICMP frame builders.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

use bytes::Bytes;
use netsim_packets::{
    ArpPacket, DEFAULT_IP_HOP_LIMIT, EthernetFrame, IP_P_ICMP, IP_P_ICMPV6, IP_P_UDP,
    IPV4_ADDR_LEN, IcmpHeader, IcmpType, Icmpv6Header, Icmpv6Type, Ipv4Builder, Ipv4Header,
    Ipv6Builder, Ipv6Header, MacAddr, UdpBuilder, UdpHeader, arp_hardware, ether_type,
    icmpv6_checksum, ipv4_checksum,
};
use zerocopy::FromBytes;

use crate::actions::{IpPair, SocketPair};

pub struct ArpFields {
    pub opcode: u16,
    pub sender_mac: MacAddr,
    pub sender_ip: Ipv4Addr,
    pub target_mac: MacAddr,
    pub target_ip: Ipv4Addr,
}

pub struct IcmpMessage<'a, K> {
    pub kind: K,
    pub code: u8,
    pub rest: [u8; 4],
    pub body: &'a [u8],
}

/// Ethernet/IP frame builder bound to explicit source and destination MACs.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBuilder {
    pub src_mac: MacAddr,
    pub dst_mac: MacAddr,
}

impl FrameBuilder {
    pub fn write_eth_header(self, buf: &mut [u8], ethertype: u16) -> Option<&mut [u8]> {
        let (eth, rest) = EthernetFrame::mut_from_prefix(buf).ok()?;
        *eth = EthernetFrame::new(self.dst_mac, self.src_mac, ethertype);
        Some(rest)
    }

    pub fn arp(self, arp: &ArpFields) -> Option<Bytes> {
        let mut buf = vec![0u8; EthernetFrame::LEN + ArpPacket::LEN];
        let payload = self.write_eth_header(buf.as_mut_slice(), ether_type::ARP)?;
        *ArpPacket::mut_from_bytes(payload).ok()? = ArpPacket {
            hardware_type: arp_hardware::ETHERNET.into(),
            protocol_type: ether_type::IPV4.into(),
            hardware_addr_len: MacAddr::LEN as u8,
            protocol_addr_len: IPV4_ADDR_LEN as u8,
            opcode: arp.opcode.into(),
            sender_hardware_addr: arp.sender_mac,
            sender_protocol_addr: arp.sender_ip.octets(),
            target_hardware_addr: arp.target_mac,
            target_protocol_addr: arp.target_ip.octets(),
        };
        Some(Bytes::from(buf))
    }

    pub fn udp_v4(
        self,
        src_addr: SocketAddrV4,
        dst_addr: SocketAddrV4,
        payload: &[u8],
    ) -> Option<Bytes> {
        let udp_len = UdpHeader::LEN.checked_add(payload.len())?;
        let total_len = EthernetFrame::LEN.checked_add(Ipv4Header::LEN)?.checked_add(udp_len)?;
        u16::try_from(Ipv4Header::LEN.checked_add(udp_len)?).ok()?;
        let mut buf = vec![0u8; total_len];
        let eth_payload = self.write_eth_header(buf.as_mut_slice(), ether_type::IPV4)?;
        let mut ipv4 = Ipv4Builder::new(eth_payload, IP_P_UDP, *src_addr.ip(), *dst_addr.ip())?;
        let mut udp = UdpBuilder::new(
            ipv4.payload_mut(),
            *src_addr.ip(),
            *dst_addr.ip(),
            src_addr.port(),
            dst_addr.port(),
        )?;
        udp.payload(payload)?;
        let written = udp.build()?;
        ipv4.payload_len(written);
        ipv4.build()?;
        Some(Bytes::from(buf))
    }

    pub fn udp_v6(
        self,
        src_addr: SocketAddrV6,
        dst_addr: SocketAddrV6,
        payload: &[u8],
    ) -> Option<Bytes> {
        let udp_len = UdpHeader::LEN.checked_add(payload.len())?;
        u16::try_from(udp_len).ok()?;
        let total_len = EthernetFrame::LEN.checked_add(Ipv6Header::LEN)?.checked_add(udp_len)?;
        let mut buf = vec![0u8; total_len];
        let eth_payload = self.write_eth_header(buf.as_mut_slice(), ether_type::IPV6)?;
        let mut ipv6 = Ipv6Builder::new(eth_payload, IP_P_UDP, *src_addr.ip(), *dst_addr.ip())?;
        let mut udp = UdpBuilder::new_v6(
            ipv6.payload_mut(),
            *src_addr.ip(),
            *dst_addr.ip(),
            src_addr.port(),
            dst_addr.port(),
        )?;
        udp.payload(payload)?;
        let written = udp.build()?;
        ipv6.payload_len(written);
        ipv6.build()?;
        Some(Bytes::from(buf))
    }

    /// Builds a downlink UDP reply frame from `flow.dest` back to `flow.guest`.
    pub fn udp_reply(self, flow: SocketPair, payload: &[u8]) -> Option<Bytes> {
        match flow {
            SocketPair::V4 { guest, dest } => self.udp_v4(dest, guest, payload),
            SocketPair::V6 { guest, dest } => self.udp_v6(dest, guest, payload),
        }
    }

    /// Builds a downlink ICMP/ICMPv6 echo reply from `addrs.dest` back to `addrs.guest`.
    pub fn icmp_echo_reply(self, addrs: IpPair, rest: [u8; 4], body: &[u8]) -> Option<Bytes> {
        match addrs {
            IpPair::V4 { guest, dest } => self.icmpv4(
                dest,
                guest,
                &IcmpMessage { kind: IcmpType::EchoReply, code: 0, rest, body },
            ),
            IpPair::V6 { guest, dest } => self.icmpv6(
                dest,
                guest,
                DEFAULT_IP_HOP_LIMIT,
                &IcmpMessage { kind: Icmpv6Type::EchoReply, code: 0, rest, body },
            ),
        }
    }

    pub fn icmpv4(
        self,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        msg: &IcmpMessage<'_, IcmpType>,
    ) -> Option<Bytes> {
        let icmp_len = IcmpHeader::LEN.checked_add(msg.body.len())?;
        u16::try_from(Ipv4Header::LEN.checked_add(icmp_len)?).ok()?;
        let total_len = EthernetFrame::LEN.checked_add(Ipv4Header::LEN)?.checked_add(icmp_len)?;
        let mut buf = vec![0u8; total_len];
        let eth_payload = self.write_eth_header(buf.as_mut_slice(), ether_type::IPV4)?;
        let mut ipv4 = Ipv4Builder::new(eth_payload, IP_P_ICMP, src_ip, dst_ip)?;
        {
            let icmp_slice = ipv4.payload_mut().get_mut(..icmp_len)?;
            let (hdr, body_dst) = IcmpHeader::mut_from_prefix(icmp_slice).ok()?;
            hdr.icmp_type = msg.kind as u8;
            hdr.icmp_code = msg.code;
            hdr.icmp_checksum = 0.into();
            hdr.rest = msg.rest;
            body_dst.copy_from_slice(msg.body);
            let csum = ipv4_checksum(icmp_slice);
            let (hdr, _) = IcmpHeader::mut_from_prefix(icmp_slice).ok()?;
            hdr.icmp_checksum.set(csum);
        }
        ipv4.payload_len(icmp_len);
        ipv4.build()?;
        Some(Bytes::from(buf))
    }

    pub fn icmpv6(
        self,
        src_ip: Ipv6Addr,
        dst_ip: Ipv6Addr,
        hop_limit: u8,
        msg: &IcmpMessage<'_, Icmpv6Type>,
    ) -> Option<Bytes> {
        let icmp_len = Icmpv6Header::LEN.checked_add(msg.body.len())?;
        u16::try_from(icmp_len).ok()?;
        let total_len = EthernetFrame::LEN.checked_add(Ipv6Header::LEN)?.checked_add(icmp_len)?;
        let mut buf = vec![0u8; total_len];
        let eth_payload = self.write_eth_header(buf.as_mut_slice(), ether_type::IPV6)?;
        let mut ipv6 = Ipv6Builder::new(eth_payload, IP_P_ICMPV6, src_ip, dst_ip)?;
        ipv6.hop_limit(hop_limit);
        {
            let icmp_slice = ipv6.payload_mut().get_mut(..icmp_len)?;
            let (hdr, body_dst) = Icmpv6Header::mut_from_prefix(icmp_slice).ok()?;
            hdr.icmpv6_type = msg.kind as u8;
            hdr.icmpv6_code = msg.code;
            hdr.icmpv6_checksum = 0.into();
            hdr.rest = msg.rest;
            body_dst.copy_from_slice(msg.body);
            let csum = icmpv6_checksum(icmp_slice, src_ip, dst_ip);
            let (hdr, _) = Icmpv6Header::mut_from_prefix(icmp_slice).ok()?;
            hdr.icmpv6_checksum.set(csum);
        }
        ipv6.payload_len(icmp_len);
        ipv6.build()?;
        Some(Bytes::from(buf))
    }
}

#[cfg(test)]
mod tests {
    use netsim_packets::{Ipv4Packet, UdpDatagram};

    use super::*;

    #[test]
    fn udp_v4_sets_valid_checksums_and_detects_corruption() {
        let src = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 5000);
        let dst = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 8080);
        let src_mac = MacAddr::new([0x02, 0, 0, 0, 0, 1]);
        let dst_mac = MacAddr::new([0x02, 0, 0, 0, 0, 2]);
        let frame =
            FrameBuilder { src_mac, dst_mac }.udp_v4(src, dst, b"hello").expect("udp frame");
        let ip = Ipv4Packet::parse(&frame[EthernetFrame::LEN..]).expect("ipv4");
        assert!(ip.verify_checksum());
        let udp = UdpDatagram::parse(ip.payload).expect("udp");
        assert_eq!(udp.payload, b"hello");
        assert!(udp.verify_checksum_v4(*src.ip(), *dst.ip()));

        let mut bad_udp = udp.raw.to_vec();
        bad_udp[UdpHeader::LEN] ^= 0x01;
        assert!(
            !UdpDatagram::parse(&bad_udp).expect("udp").verify_checksum_v4(*src.ip(), *dst.ip())
        );
    }
}
