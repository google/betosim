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

//! Virtual UDP DNS proxy tracking pending queries.

use std::time::Duration;

use bytes::Bytes;
use netsim_packets::{DnsFlags, DnsHeader, MacAddr};
use zerocopy::FromBytes;

use crate::{
    actions::{DnsAction, DnsEvent, DnsQueryId, HostAction, IpFamily, SocketPair},
    config::MAX_UDP_FLOWS,
    core::CoreCtx,
    link::frame::FrameBuilder,
    stats::DropReason,
    table::{IdleTable, TableEntry},
};

/// Conservative cap at one quarter of `MAX_UDP_FLOWS` to bound memory under query floods.
pub const MAX_PENDING_DNS: usize = MAX_UDP_FLOWS / 4;
/// Maximum UDP DNS message size (matches RFC 6891 common EDNS0 ceiling).
pub const MAX_DNS_UDP_BYTES: usize = 4 * 1024;
// Covers glibc's default 5 s timeout across two attempts so slow replies still match.
pub const DNS_QUERY_TIMEOUT: Duration = Duration::from_secs(2 * 5);
// RFC 1035 section 2.3.4 max wire-format domain name length (including length octets and root 0).
const MAX_DNS_NAME_LEN: usize = 255;
// RFC 1035 section 4.1.2: 2-octet QTYPE + 2-octet QCLASS after QNAME.
const DNS_QUESTION_TRAILER_LEN: usize = size_of::<u16>() * 2;
const DNS_LABEL_TYPE_MASK: u8 = 0xc0;
const LABEL_BITSET_WORDS: usize = MAX_DNS_UDP_BYTES.div_ceil(u64::BITS as usize);

struct PendingQuery {
    flow: SocketPair,
    guest_mac: MacAddr,
    tx_id: u16,
}

/// Validated DNS query message whose header and declared question wire bounds
/// are structurally valid.
///
/// Validates raw wire bounds directly rather than `simple_dns::Packet::parse`
/// so unknown or private-use QTYPEs remain transparent per RFC 5625.
struct ValidatedDnsQuery<'a> {
    bytes: &'a [u8],
    tx_id: u16,
}

impl<'a> TryFrom<&'a [u8]> for ValidatedDnsQuery<'a> {
    type Error = DropReason;

    fn try_from(bytes: &'a [u8]) -> Result<Self, Self::Error> {
        if bytes.len() > MAX_DNS_UDP_BYTES {
            return Err(DropReason::InvalidDnsQuery);
        }
        let Ok((hdr, _)) = DnsHeader::ref_from_prefix(bytes) else {
            return Err(DropReason::InvalidDnsQuery);
        };
        if (hdr.flags.get() & DnsFlags::RESPONSE) != 0 {
            return Err(DropReason::InvalidDnsQuery);
        }
        DnsLabelTable::new()
            .walk_questions(bytes, hdr.num_questions.get())
            .ok_or(DropReason::InvalidDnsQuery)?;
        Ok(Self { bytes, tx_id: hdr.transaction_id.get() })
    }
}

pub struct DnsProxy {
    pending: IdleTable<DnsQueryId, PendingQuery>,
    next_id: u64,
}

impl Default for DnsProxy {
    fn default() -> Self {
        Self { pending: IdleTable::new(MAX_PENDING_DNS, DNS_QUERY_TIMEOUT), next_id: 0 }
    }
}

impl DnsProxy {
    #[must_use = "queries are removed only as the iterator is consumed"]
    pub fn reap_expired(&mut self, now: Duration) -> impl Iterator<Item = DnsAction> {
        self.pending.reap_expired(now).map(|TableEntry { key: id, .. }| DnsAction::Cancel { id })
    }

    #[must_use = "queries are removed only as the iterator is consumed"]
    pub fn remove_guest_mac(&mut self, mac: MacAddr) -> impl Iterator<Item = DnsAction> {
        self.pending
            .remove_where(move |_, entry| entry.guest_mac == mac)
            .map(|TableEntry { key: id, .. }| DnsAction::Cancel { id })
    }

    pub fn handle_query(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        guest_mac: MacAddr,
        flow: SocketPair,
        payload: &[u8],
    ) -> Result<(), DropReason> {
        let validated = ValidatedDnsQuery::try_from(payload)?;
        let servers = ctx.config.matching_dns_servers(IpFamily::of(flow.dest_ip()));
        if servers.is_empty() {
            return Err(DropReason::DnsUnconfigured);
        }
        ctx.actions.extend(self.reap_expired(ctx.now).map(HostAction::Dns));
        if self.pending.is_full() {
            return Err(DropReason::SessionLimitReached);
        }
        let query = Bytes::copy_from_slice(validated.bytes);
        self.next_id = self.next_id.wrapping_add(1);
        let id = DnsQueryId(self.next_id);
        let _ = self.pending.upsert(
            ctx.now,
            id,
            PendingQuery { flow, guest_mac, tx_id: validated.tx_id },
        );
        ctx.actions.push(HostAction::Dns(DnsAction::Query { id, servers, query }));
        Ok(())
    }

    pub fn handle_event(
        &mut self,
        ctx: &mut CoreCtx<'_>,
        event: DnsEvent,
    ) -> Result<(), DropReason> {
        let event_id = match event {
            DnsEvent::Reply { id, .. } | DnsEvent::Failed { id } => id,
        };
        let expired_entry = self.pending.remove_if_expired(&event_id, ctx.now);
        ctx.actions.extend(self.reap_expired(ctx.now).map(HostAction::Dns));
        let (pending, payload) = match event {
            DnsEvent::Reply { id, payload } => {
                let pending = self.pending.remove(&id).ok_or(DropReason::StaleHostEvent)?;
                if !Self::is_valid_reply(&payload, pending.tx_id) {
                    return Err(DropReason::InvalidHostEvent);
                }
                (pending, payload)
            }
            DnsEvent::Failed { id } => {
                if expired_entry.is_none() && self.pending.remove(&id).is_none() {
                    return Err(DropReason::StaleHostEvent);
                }
                return Ok(());
            }
        };
        let frame = (FrameBuilder { src_mac: ctx.config.gateway_mac, dst_mac: pending.guest_mac })
            .udp_reply(pending.flow, &payload)
            .ok_or(DropReason::InvalidHostEvent)?;
        ctx.actions.push(HostAction::SendGuestFrame(frame));
        Ok(())
    }

    fn is_valid_reply(payload: &[u8], expected_tx_id: u16) -> bool {
        if payload.len() > MAX_DNS_UDP_BYTES {
            return false;
        }
        let Ok((hdr, _)) = DnsHeader::ref_from_prefix(payload) else {
            return false;
        };
        (hdr.flags.get() & DnsFlags::RESPONSE) != 0 && hdr.transaction_id.get() == expected_tx_id
    }
}

/// Bitset of prior wire label-start offsets used to validate RFC 1035 section
/// 4.1.4 DNS names and backward-only compression pointers.
struct DnsLabelTable([u64; LABEL_BITSET_WORDS]);

impl DnsLabelTable {
    const fn new() -> Self {
        Self([0u64; LABEL_BITSET_WORDS])
    }

    fn mark(&mut self, pos: usize) {
        if let Some(word) = self.0.get_mut(pos / 64) {
            *word |= 1u64 << (pos % 64);
        }
    }

    fn contains(&self, pos: usize) -> bool {
        self.0.get(pos / 64).is_some_and(|word| (word & (1u64 << (pos % 64))) != 0)
    }

    fn advance_label(
        bytes: &[u8],
        pos: usize,
        label_len: usize,
        name_len: &mut usize,
    ) -> Option<usize> {
        *name_len += 1 + label_len;
        if *name_len > MAX_DNS_NAME_LEN {
            return None;
        }
        let next = pos.checked_add(1 + label_len)?;
        (next <= bytes.len()).then_some(next)
    }

    fn resolve_pointer(
        &self,
        bytes: &[u8],
        pos: usize,
        len_byte: u8,
        max_target: usize,
    ) -> Option<usize> {
        let &lo = bytes.get(pos + 1)?;
        let target = (usize::from(len_byte & !DNS_LABEL_TYPE_MASK) << 8) | usize::from(lo);
        let valid = target >= DnsHeader::LEN && target < max_target && self.contains(target);
        valid.then_some(target)
    }

    fn parse_name_end(&mut self, bytes: &[u8], start: usize) -> Option<usize> {
        let mut pos = start;
        // RFC 1035 section 4.1.4 compression pointers reference prior label starts
        // only; strictly decreasing `max_target` plus the prior-label bitset keeps
        // resolution acyclic and forbids jumping into QTYPE/QCLASS or label bytes.
        let mut max_target = start;
        let mut after_name = None;
        let mut name_len = 0usize;
        let mut jumps = 0usize;
        loop {
            let &len_byte = bytes.get(pos)?;
            match len_byte & DNS_LABEL_TYPE_MASK {
                0 => {
                    if after_name.is_none() {
                        self.mark(pos);
                    }
                    let label_len = usize::from(len_byte);
                    pos = Self::advance_label(bytes, pos, label_len, &mut name_len)?;
                    if label_len == 0 {
                        return Some(after_name.unwrap_or(pos));
                    }
                }
                DNS_LABEL_TYPE_MASK => {
                    jumps += 1;
                    if jumps > MAX_DNS_NAME_LEN {
                        return None;
                    }
                    let target = self.resolve_pointer(bytes, pos, len_byte, max_target)?;
                    after_name.get_or_insert(pos + 2);
                    max_target = target;
                    pos = target;
                }
                _ => return None,
            }
        }
    }

    fn walk_questions(&mut self, bytes: &[u8], qdcount: u16) -> Option<usize> {
        let mut offset = DnsHeader::LEN;
        for _ in 0..qdcount {
            offset = self.parse_name_end(bytes, offset)?;
            offset = offset.checked_add(DNS_QUESTION_TRAILER_LEN)?;
            if offset > bytes.len() {
                return None;
            }
        }
        Some(offset)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    };

    use netsim_packets::{
        DnsPacketBuilder, EthernetFrame, Ipv4Header, Ipv6Packet, ResourceClass, ResourceType,
        UdpHeader,
    };

    use super::*;
    use crate::{config::Config, stats::SlirpStats};

    const TEST_GUEST_MAC: MacAddr = MacAddr { bytes: [0x02, 0x00, 0x00, 0x00, 0x00, 0x16] };

    fn test_config() -> Config {
        Config { dns_servers: vec![SocketAddr::from(([127, 0, 0, 1], 5353))], ..Default::default() }
    }

    fn test_flow(src_port: u16) -> SocketPair {
        SocketPair::v4(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), src_port),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 3), 53),
        )
    }

    fn build_query(id: u16, flags: u16, name: &str, qtype: u16) -> Vec<u8> {
        let mut buf = [0u8; 256];
        let mut builder = DnsPacketBuilder::new(&mut buf).expect("builder");
        builder.transaction_id(id);
        builder.flags(flags);
        builder.add_question(name, qtype, ResourceClass::Internet as u16).expect("question");
        let len = builder.build();
        buf[..len].to_vec()
    }

    fn sample_query() -> Vec<u8> {
        build_query(0x4242, DnsFlags::RECURSION_DESIRED, "example.com", ResourceType::A as u16)
    }

    fn sample_reply(tx_id: u16) -> Bytes {
        let [hi, lo] = tx_id.to_be_bytes();
        Bytes::copy_from_slice(&[hi, lo, 0x81, 0x80, 0, 0, 0, 0, 0, 0, 0, 0])
    }

    struct TestDns {
        config: Config,
        proxy: DnsProxy,
        actions: Vec<HostAction>,
        stats: SlirpStats,
    }

    impl TestDns {
        fn new() -> Self {
            Self {
                config: test_config(),
                proxy: DnsProxy::default(),
                actions: Vec::new(),
                stats: SlirpStats::default(),
            }
        }

        fn query(
            &mut self,
            now: Duration,
            mac: MacAddr,
            flow: SocketPair,
            payload: &[u8],
        ) -> Result<(), DropReason> {
            let mut ctx = CoreCtx {
                config: &self.config,
                now,
                actions: &mut self.actions,
                stats: &mut self.stats,
            };
            self.proxy.handle_query(&mut ctx, mac, flow, payload)
        }

        fn event(&mut self, now: Duration, event: DnsEvent) -> Result<(), DropReason> {
            let mut ctx = CoreCtx {
                config: &self.config,
                now,
                actions: &mut self.actions,
                stats: &mut self.stats,
            };
            self.proxy.handle_event(&mut ctx, event)
        }

        fn fill_pending(&mut self, flow: SocketPair, query: &[u8]) -> Vec<DnsQueryId> {
            let mut ids = Vec::with_capacity(MAX_PENDING_DNS);
            for _ in 0..MAX_PENDING_DNS {
                self.query(Duration::ZERO, TEST_GUEST_MAC, flow, query).expect("admit");
                match self.actions.pop() {
                    Some(HostAction::Dns(DnsAction::Query { id, .. })) => ids.push(id),
                    other => panic!("expected DnsQuery, got {other:?}"),
                }
            }
            ids
        }
    }

    fn canceled_ids(actions: &[HostAction]) -> BTreeSet<DnsQueryId> {
        actions
            .iter()
            .map(|a| match a {
                HostAction::Dns(DnsAction::Cancel { id }) => *id,
                other => panic!("expected DnsAction::Cancel, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn validates_dns_queries_and_rejects_malformed_or_response_packets() {
        assert!(ValidatedDnsQuery::try_from(sample_query().as_slice()).is_ok());
        assert!(
            ValidatedDnsQuery::try_from(
                build_query(0x1337, DnsFlags::RECURSION_DESIRED, "", 1).as_slice()
            )
            .is_ok()
        );
        assert!(
            ValidatedDnsQuery::try_from(
                build_query(0x1337, DnsFlags::RECURSION_DESIRED, "example.com", 65_280).as_slice()
            )
            .is_ok()
        );

        // Q2 compresses against Q1's "com" label at offset 20.
        let mut two_q = sample_query();
        two_q[4..6].copy_from_slice(&2u16.to_be_bytes());
        two_q.extend_from_slice(&[3, b'w', b'w', b'w', 0xc0, 20, 0, 1, 0, 1]);
        assert!(ValidatedDnsQuery::try_from(two_q.as_slice()).is_ok());

        // Q2 pointing at Q1's QTYPE high byte (0x00 at offset 25) is not a valid label start.
        let mut ptr_into_qtype = sample_query();
        ptr_into_qtype[4..6].copy_from_slice(&2u16.to_be_bytes());
        ptr_into_qtype.extend_from_slice(&[3, b'w', b'w', b'w', 0xc0, 25, 0, 1, 0, 1]);
        assert!(ValidatedDnsQuery::try_from(ptr_into_qtype.as_slice()).is_err());

        // Q2 pointing inside Q1's 1-byte label data (offset 13 < max_target) is not a valid label start.
        let mut ptr_into_label_data =
            vec![0x12, 0x34, 0x01, 0x00, 0, 2, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 1];
        ptr_into_label_data.extend_from_slice(&[0xc0, 13, 0, 1, 0, 1]);
        assert!(ValidatedDnsQuery::try_from(ptr_into_label_data.as_slice()).is_err());

        // MAX_DNS_NAME_LEN (255 vs 256 bytes) uncompressed and across a compression pointer.
        let mut q255 = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for _ in 0..3 {
            q255.push(63);
            q255.extend_from_slice(&[b'a'; 63]);
        }
        q255.push(61);
        q255.extend_from_slice(&[b'b'; 61]);
        q255.extend_from_slice(&[0, 0, 1, 0, 1]);
        assert!(ValidatedDnsQuery::try_from(q255.as_slice()).is_ok());

        let mut q256 = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for _ in 0..4 {
            q256.push(63);
            q256.extend_from_slice(&[b'a'; 63]);
        }
        q256.extend_from_slice(&[0, 0, 1, 0, 1]);
        assert!(ValidatedDnsQuery::try_from(q256.as_slice()).is_err());

        // Q1 is 255 bytes (ends at offset 267, trailer 267..271); Q2 prepends 1-byte label + ptr to Q1 (257 B > 255).
        let mut ptr_overflow = q255.clone();
        ptr_overflow[5] = 2;
        ptr_overflow.extend_from_slice(&[1, b'x', 0xc0, 12, 0, 1, 0, 1]);
        assert!(ValidatedDnsQuery::try_from(ptr_overflow.as_slice()).is_err());

        // Pointer with non-zero high 6 bits targeting offset 266 (root label of Q1 in a >256-byte query).
        let mut high_offset_ptr = q255;
        high_offset_ptr[5] = 2;
        // Offset 266 = 0x010a -> pointer bytes [0xc1, 0x0a].
        high_offset_ptr.extend_from_slice(&[1, b'x', 0xc1, 0x0a, 0, 1, 0, 1]);
        assert!(ValidatedDnsQuery::try_from(high_offset_ptr.as_slice()).is_ok());

        let mut at_limit = sample_query();
        at_limit.resize(MAX_DNS_UDP_BYTES, 0);
        assert!(ValidatedDnsQuery::try_from(at_limit.as_slice()).is_ok());
        at_limit.push(0);
        assert!(ValidatedDnsQuery::try_from(at_limit.as_slice()).is_err());

        let response = build_query(0x4242, DnsFlags::RESPONSE, "example.com", 1);
        let qdcount_1_header_only = [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
        let truncated_label =
            [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 10, b'a', b'b'];
        let truncated_ptr = [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0xc0];
        let missing_trailer = [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let reserved_label =
            [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 1, 0, 1];
        let self_pointer =
            [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0xc0, 12, 0, 1, 0, 1];
        let header_pointer =
            [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 1, 0, 1];
        let oob_pointer =
            [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0xc0, 99, 0, 1, 0, 1];
        for (label, bad) in [
            ("short", &[0u8; 4][..]),
            ("response", &response),
            ("qdcount_1_header_only", &qdcount_1_header_only),
            ("truncated_label", &truncated_label),
            ("truncated_ptr", &truncated_ptr),
            ("missing_trailer", &missing_trailer),
            ("reserved_label", &reserved_label),
            ("self_pointer", &self_pointer),
            ("header_pointer", &header_pointer),
            ("oob_pointer", &oob_pointer),
        ] {
            assert_eq!(
                ValidatedDnsQuery::try_from(bad).err(),
                Some(DropReason::InvalidDnsQuery),
                "{label}"
            );
        }
    }

    #[test]
    fn handle_query_rejects_header_only_with_nonzero_qdcount() {
        let mut harness = TestDns::new();
        let truncated = [0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            harness.query(Duration::ZERO, TEST_GUEST_MAC, test_flow(54001), &truncated),
            Err(DropReason::InvalidDnsQuery)
        );
        assert!(harness.actions.is_empty());
    }

    #[test]
    fn handle_query_rejects_unconfigured_family_and_filters_matching_servers() {
        let v4_dns = SocketAddr::from(([192, 0, 2, 53], 53));
        let v6_dns: SocketAddr = "[2001:db8::53]:53".parse().expect("v6");
        let mut harness = TestDns::new();
        harness.config.dns_servers = vec![v6_dns];
        assert_eq!(
            harness.query(Duration::ZERO, TEST_GUEST_MAC, test_flow(54003), &sample_query()),
            Err(DropReason::DnsUnconfigured)
        );
        assert!(harness.actions.is_empty());

        harness.config.dns_servers = vec![v6_dns, v4_dns];
        harness
            .query(Duration::ZERO, TEST_GUEST_MAC, test_flow(54004), &sample_query())
            .expect("v4 admitted");
        assert!(matches!(
            harness.actions.as_slice(),
            [HostAction::Dns(DnsAction::Query { servers, .. })] if servers == &[v4_dns]
        ));
    }

    #[test]
    fn emits_query_and_frames_reply_for_matching_id() {
        let mut harness = TestDns::new();
        let flow = test_flow(54000);
        let input_query = sample_query();
        harness.query(Duration::ZERO, TEST_GUEST_MAC, flow, &input_query).expect("query");
        let Some(HostAction::Dns(DnsAction::Query { id, query, .. })) = harness.actions.pop()
        else {
            panic!("expected DnsQuery action");
        };
        assert_eq!(query.as_ref(), input_query.as_slice());

        let mut max_reply = sample_reply(0x4242).to_vec();
        max_reply.resize(MAX_DNS_UDP_BYTES, 0);
        let reply = Bytes::from(max_reply);
        harness
            .event(Duration::from_secs(1), DnsEvent::Reply { id, payload: reply.clone() })
            .expect("exact MAX_DNS_UDP_BYTES reply accepted");
        let Some(HostAction::SendGuestFrame(frame)) = harness.actions.pop() else {
            panic!("expected SendGuestFrame reply");
        };
        let (_, eth_p) = EthernetFrame::parse(&frame).expect("eth");
        let (_, ip_p) = Ipv4Header::parse(eth_p).expect("ip");
        let (udp, udp_p) = UdpHeader::parse(ip_p).expect("udp");
        assert_eq!(udp.source_port.get(), 53);
        assert_eq!(udp.dest_port.get(), 54000);
        assert_eq!(udp_p, reply.as_ref());
    }

    #[test]
    fn emits_ipv6_query_and_frames_ipv6_reply() {
        let v6_dns: SocketAddr = "[2001:db8::53]:53".parse().expect("v6");
        let mut harness = TestDns::new();
        harness.config.dns_servers = vec![v6_dns];
        let flow = SocketPair::v6(
            SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 54099, 0, 0),
            SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3), 53, 0, 0),
        );
        harness.query(Duration::ZERO, TEST_GUEST_MAC, flow, &sample_query()).expect("v6 query");
        let Some(HostAction::Dns(DnsAction::Query { id, servers, .. })) = harness.actions.pop()
        else {
            panic!("expected v6 DnsQuery");
        };
        assert_eq!(servers, vec![v6_dns]);
        let reply = sample_reply(0x4242);
        harness
            .event(Duration::from_secs(1), DnsEvent::Reply { id, payload: reply.clone() })
            .expect("v6 reply");
        let Some(HostAction::SendGuestFrame(frame)) = harness.actions.pop() else {
            panic!("expected v6 SendGuestFrame");
        };
        let (_, eth_p) = EthernetFrame::parse(&frame).expect("eth");
        let ip6 = Ipv6Packet::parse(eth_p).expect("ip6");
        let (udp, udp_p) = UdpHeader::parse(ip6.payload).expect("udp");
        assert_eq!(udp.source_port.get(), 53);
        assert_eq!(udp.dest_port.get(), 54099);
        assert_eq!(udp_p, reply.as_ref());
    }

    #[test]
    fn reap_expired_yields_cancel_actions_for_timed_out_queries() {
        let mut harness = TestDns::new();
        harness
            .query(Duration::ZERO, TEST_GUEST_MAC, test_flow(54002), &sample_query())
            .expect("q");
        let Some(HostAction::Dns(DnsAction::Query { id, .. })) = harness.actions.pop() else {
            panic!("expected DnsQuery");
        };
        assert_eq!(
            harness.proxy.reap_expired(DNS_QUERY_TIMEOUT).collect::<Vec<_>>(),
            vec![DnsAction::Cancel { id }]
        );
    }

    #[test]
    fn rejects_new_query_when_pending_table_is_full() {
        let mut harness = TestDns::new();
        let flow = test_flow(54010);
        let query = sample_query();
        let _ = harness.fill_pending(flow, &query);

        assert_eq!(
            harness.query(Duration::from_secs(1), TEST_GUEST_MAC, flow, &query),
            Err(DropReason::SessionLimitReached)
        );
        assert!(harness.actions.is_empty());
    }

    #[test]
    fn late_reply_after_timeout_cancels_only_other_expired_entries_and_returns_stale() {
        let mut harness = TestDns::new();
        let flow = test_flow(54012);
        let ids = harness.fill_pending(flow, &sample_query());

        assert_eq!(
            harness.event(
                DNS_QUERY_TIMEOUT,
                DnsEvent::Reply { id: ids[0], payload: sample_reply(0x4242) },
            ),
            Err(DropReason::StaleHostEvent)
        );
        let expected_canceled: BTreeSet<_> = ids[1..].iter().copied().collect();
        assert_eq!(harness.actions.len(), expected_canceled.len());
        assert_eq!(canceled_ids(&harness.actions), expected_canceled);
    }

    #[test]
    fn expired_failed_event_completes_without_self_cancel_while_unknown_returns_stale() {
        let mut harness = TestDns::new();
        let flow = test_flow(54019);
        harness.query(Duration::ZERO, TEST_GUEST_MAC, flow, &sample_query()).expect("q1");
        let Some(HostAction::Dns(DnsAction::Query { id: id_1, .. })) = harness.actions.pop() else {
            panic!("expected q1");
        };
        harness.query(Duration::ZERO, TEST_GUEST_MAC, flow, &sample_query()).expect("q2");
        let Some(HostAction::Dns(DnsAction::Query { id: id_2, .. })) = harness.actions.pop() else {
            panic!("expected q2");
        };

        harness
            .event(DNS_QUERY_TIMEOUT, DnsEvent::Failed { id: id_1 })
            .expect("host timeout arriving at DNS_QUERY_TIMEOUT completes cleanly");
        assert_eq!(harness.actions, vec![HostAction::Dns(DnsAction::Cancel { id: id_2 })]);
        assert_eq!(
            harness.event(DNS_QUERY_TIMEOUT, DnsEvent::Failed { id: DnsQueryId(9999) }),
            Err(DropReason::StaleHostEvent)
        );
    }

    #[test]
    fn readmits_new_query_after_expired_entries_reap_on_insert() {
        let mut harness = TestDns::new();
        let flow = test_flow(54013);
        let query = sample_query();
        let ids = harness.fill_pending(flow, &query);

        harness.query(DNS_QUERY_TIMEOUT, TEST_GUEST_MAC, flow, &query).expect("reaped on admit");
        let (last, canceled) = harness.actions.split_last().expect("actions");
        assert_eq!(canceled.len(), ids.len());
        assert_eq!(canceled_ids(canceled), ids.into_iter().collect());
        assert!(matches!(last, HostAction::Dns(DnsAction::Query { .. })));
    }

    #[test]
    fn failed_event_frees_pending_slot_immediately() {
        let mut harness = TestDns::new();
        let flow = test_flow(54011);
        let query = sample_query();
        let ids = harness.fill_pending(flow, &query);

        harness.event(Duration::ZERO, DnsEvent::Failed { id: ids[0] }).expect("failed frees slot");
        harness.query(Duration::ZERO, TEST_GUEST_MAC, flow, &query).expect("slot freed");
        assert!(matches!(harness.actions.as_slice(), [HostAction::Dns(DnsAction::Query { .. })]));
    }

    #[test]
    fn invalid_host_replies_return_invalid_host_event() {
        let mut oversized = sample_reply(0x4242).to_vec();
        oversized.resize(MAX_DNS_UDP_BYTES + 1, 0);
        let query_as_reply = sample_query();
        let wrong_tx_id = sample_reply(0x9999);
        for (label, bad_payload) in [
            ("short", Bytes::from_static(&[0x42, 0x42, 0x81, 0x80])),
            ("qr_zero", Bytes::from(query_as_reply)),
            ("wrong_tx_id", wrong_tx_id),
            ("over_4096_bytes", Bytes::from(oversized)),
        ] {
            let mut harness = TestDns::new();
            harness
                .query(Duration::ZERO, TEST_GUEST_MAC, test_flow(54014), &sample_query())
                .expect("query");
            let Some(HostAction::Dns(DnsAction::Query { id, .. })) = harness.actions.pop() else {
                panic!("expected DnsQuery");
            };
            assert_eq!(
                harness.event(Duration::ZERO, DnsEvent::Reply { id, payload: bad_payload }),
                Err(DropReason::InvalidHostEvent),
                "{label}"
            );
            assert!(harness.actions.is_empty(), "{label}");
        }
    }

    #[test]
    fn remove_guest_mac_cancels_only_target_mac_queries() {
        let mut harness = TestDns::new();
        let other_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x22]);
        let flow_a = test_flow(54015);
        let flow_b = SocketPair::v4(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 17), 54016),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 3), 53),
        );
        harness.query(Duration::ZERO, TEST_GUEST_MAC, flow_a, &sample_query()).expect("query a");
        let Some(HostAction::Dns(DnsAction::Query { id: id_a, .. })) = harness.actions.pop() else {
            panic!("expected query a");
        };
        harness.query(Duration::ZERO, other_mac, flow_b, &sample_query()).expect("query b");
        let Some(HostAction::Dns(DnsAction::Query { id: id_b, .. })) = harness.actions.pop() else {
            panic!("expected query b");
        };

        let canceled: Vec<DnsAction> = harness.proxy.remove_guest_mac(TEST_GUEST_MAC).collect();
        assert_eq!(canceled, vec![DnsAction::Cancel { id: id_a }]);

        let reply = sample_reply(0x4242);
        assert_eq!(
            harness.event(Duration::ZERO, DnsEvent::Reply { id: id_a, payload: reply.clone() }),
            Err(DropReason::StaleHostEvent)
        );
        harness
            .event(Duration::ZERO, DnsEvent::Reply { id: id_b, payload: reply })
            .expect("other guest reply still delivered");
        assert_eq!(harness.actions.len(), 1);
        assert!(matches!(harness.actions[0], HostAction::SendGuestFrame(_)));
    }
}
