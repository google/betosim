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

//! IPv4 fragment reassembly (RFC 791 with RFC 5722-style overlap rejection) and outbound MTU fragmentation.

use std::{collections::BTreeMap, net::Ipv4Addr, time::Duration};

use bytes::{Bytes, BytesMut};
use netsim_packets::{
    EthernetFrame, IP_FRAG_OFFSET_UNIT, IP_P_IPV6_FRAG, IPV4_FLAG_MORE_FRAGS, Ipv4Header,
    Ipv4Packet, Ipv6FragmentHeader, Ipv6Header, Ipv6Packet, MAX_ETHERNET_FRAME_LEN,
    MAX_ETHERNET_IP_MTU, MacAddr, ether_type,
};
use zerocopy::{FromBytes, IntoBytes};

use crate::{
    stats::{DropReason, SlirpStats},
    table::{GetOrInsert, IdleTable},
};

// Caps concurrent incomplete IPv4 datagrams at 64 (~4 MiB worst-case reassembly
// memory at 64 KiB/packet) while accommodating bursty multi-flow UDP traffic.
const MAX_REASSEMBLY_ENTRIES: usize = 64;
// A full 65,535-byte IPv4 datagram fits in 45 fragments at 1,500-byte Ethernet MTU; capping at 64
// leaves headroom for smaller fragments while bounding map work under tiny-fragment floods.
const MAX_FRAGMENTS_PER_PACKET: usize = 64;
// Matches Linux's net.ipv4.ipfrag_time default (30 s; shorter than RFC 1122 section 3.3.2's 60 s).
const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(30);

/// Distinguishes fragments addressed to the gateway MAC from L2 broadcast or
/// multicast frames so mixed delivery classes cannot merge during reassembly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum L2Delivery {
    Gateway,
    Group,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct FragKey {
    guest_mac: [u8; MacAddr::LEN],
    delivery: L2Delivery,
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: u8,
    id: u16,
}

#[derive(Default)]
struct FragEntry {
    // 20..=60-byte IPv4 header copied from fragment 0 so reassembly does not pin the uplink frame.
    header: Option<Vec<u8>>,
    // Non-overlapping fragment payloads keyed by byte offset; `FragmentPart::parse` bounds
    // `offset + len + header_len <= u16::MAX`, so the combined payload is at most 65,515 bytes
    // (typically <= 1,480 bytes per fragment on Ethernet MTU).
    fragments: BTreeMap<usize, Vec<u8>>,
    total_payload_len: Option<usize>,
}

struct FragmentPart<'a> {
    key: FragKey,
    header: &'a [u8],
    payload: &'a [u8],
    offset: usize,
    end_offset: usize,
    more_frags: bool,
}

impl<'a> FragmentPart<'a> {
    fn parse(
        guest_mac: MacAddr,
        delivery: L2Delivery,
        raw_ipv4: &'a [u8],
    ) -> Result<Self, DropReason> {
        let Some(Ipv4Packet { header: pkt, payload, .. }) = Ipv4Packet::parse(raw_ipv4) else {
            return Err(DropReason::ReassemblyFailed);
        };
        let header_len = pkt.header_length();
        let offset = usize::from(pkt.frag_offset_bytes());
        let more_frags = pkt.more_frags();
        if (offset == 0 && !more_frags)
            || payload.is_empty()
            || (more_frags && !payload.len().is_multiple_of(IP_FRAG_OFFSET_UNIT))
        {
            return Err(DropReason::ReassemblyFailed);
        }
        let end_offset = offset.checked_add(payload.len()).ok_or(DropReason::ReassemblyFailed)?;
        if end_offset.checked_add(header_len).is_none_or(|n| n > usize::from(u16::MAX)) {
            return Err(DropReason::ReassemblyFailed);
        }
        let header = raw_ipv4.get(..header_len).ok_or(DropReason::ReassemblyFailed)?;
        Ok(Self {
            key: FragKey {
                guest_mac: guest_mac.bytes,
                delivery,
                src: Ipv4Addr::from(pkt.source_addr),
                dst: Ipv4Addr::from(pkt.dest_addr),
                proto: pkt.protocol,
                id: pkt.identification.get(),
            },
            header,
            payload,
            offset,
            end_offset,
            more_frags,
        })
    }
}

/// Bounded IPv4 fragment reassembly table.
///
/// Entries are removed on completion or entry-level validation error after
/// parsing (overlap, conflicting duplicate/EOF, past-EOF, or reaching
/// `MAX_FRAGMENTS_PER_PACKET`), on expiry after `REASSEMBLY_TIMEOUT` from first
/// fragment insertion (since [`IdleTable::get_or_insert_with`] does not refresh
/// `last_touched`; swept on every parsed [`Self::insert`] and periodic GC), and
/// by evicting the oldest entry when `MAX_REASSEMBLY_ENTRIES` is reached.
///
/// Worst-case memory per instance is roughly 4.5 to 5 MiB: at most
/// 64 * 65,575 B (~4.0 MiB) of raw packet bytes (60 B fragment-0 header plus
/// 65,515 B non-overlapping payload; totals over `u16::MAX` are rejected on
/// completion), up to ~0.4 MiB of `BTreeMap`/`Vec` metadata across at most
/// 4,096 fragment slots, and allocator size-class rounding, plus one transient
/// 64 KiB buffer when assembling a completed packet.
pub struct Ipv4Reassembler {
    entries: IdleTable<FragKey, FragEntry>,
}

impl Default for Ipv4Reassembler {
    fn default() -> Self {
        Self { entries: IdleTable::new(MAX_REASSEMBLY_ENTRIES, REASSEMBLY_TIMEOUT) }
    }
}

impl Ipv4Reassembler {
    pub fn expire(&mut self, now: Duration, stats: &mut SlirpStats) {
        let expired = self.entries.reap_expired(now).count() as u64;
        if expired > 0 {
            stats.record_drops(DropReason::ReassemblyExpired, expired);
        }
    }

    pub fn remove_guest_mac(&mut self, mac: MacAddr) {
        self.entries.remove_where(move |key, _| key.guest_mac == mac.bytes).for_each(drop);
    }

    /// Feeds a fragmented IPv4 packet. Returns `Ok(Some(packet))` once all
    /// fragments covering `0..total_payload_len` have arrived, `Ok(None)` while
    /// waiting for more fragments, or `Err(DropReason::ReassemblyFailed)` on error.
    pub fn insert(
        &mut self,
        now: Duration,
        guest_mac: MacAddr,
        delivery: L2Delivery,
        raw_ipv4: &[u8],
        stats: &mut SlirpStats,
    ) -> Result<Option<Vec<u8>>, DropReason> {
        let part = FragmentPart::parse(guest_mac, delivery, raw_ipv4)?;
        self.expire(now, stats);
        let GetOrInsert { value: entry, evicted } =
            self.entries.get_or_insert_with(now, part.key, FragEntry::default);
        if evicted.is_some() {
            stats.record_drop(DropReason::ReassemblyFailed);
        }
        let completed = match entry.insert_part(&part) {
            Ok(Some(expected)) => expected,
            Ok(None) => return Ok(None),
            Err(err) => {
                self.entries.remove(&part.key);
                return Err(err);
            }
        };
        let Some(entry) = self.entries.remove(&part.key) else {
            return Ok(None);
        };
        entry.into_packet(completed).map(Some).ok_or(DropReason::ReassemblyFailed)
    }
}

impl FragEntry {
    fn insert_part(&mut self, part: &FragmentPart<'_>) -> Result<Option<usize>, DropReason> {
        if let Some(prev) = self.fragments.get(&part.offset) {
            let conflicting_eof =
                part.more_frags == (self.total_payload_len == Some(part.end_offset));
            if prev.as_slice() != part.payload || conflicting_eof {
                return Err(DropReason::ReassemblyFailed);
            }
            return Ok(None);
        }
        let prev_overlaps = self
            .fragments
            .range(..part.offset)
            .next_back()
            .is_some_and(|(&prev_off, prev)| prev_off.saturating_add(prev.len()) > part.offset);
        let next_overlaps = self
            .fragments
            .range(part.offset..)
            .next()
            .is_some_and(|(&next_off, _)| part.end_offset > next_off);
        let past_eof = self.total_payload_len.is_some_and(|total| part.end_offset > total);
        if prev_overlaps
            || next_overlaps
            || past_eof
            || self.fragments.len() >= MAX_FRAGMENTS_PER_PACKET
        {
            return Err(DropReason::ReassemblyFailed);
        }
        if part.offset == 0 {
            self.header = Some(part.header.to_vec());
        }
        if !part.more_frags {
            let exceeds_end = self
                .fragments
                .last_key_value()
                .is_some_and(|(&off, data)| off.saturating_add(data.len()) > part.end_offset);
            if exceeds_end || self.total_payload_len.is_some_and(|prev| prev != part.end_offset) {
                return Err(DropReason::ReassemblyFailed);
            }
            self.total_payload_len = Some(part.end_offset);
        }
        self.fragments.insert(part.offset, part.payload.to_vec());

        let (Some(expected_payload), Some(_)) = (self.total_payload_len, &self.header) else {
            return Ok(None);
        };
        let mut cursor = 0usize;
        for (&frag_off, frag_data) in &self.fragments {
            if frag_off != cursor {
                return Ok(None);
            }
            cursor = frag_off.checked_add(frag_data.len()).ok_or(DropReason::ReassemblyFailed)?;
        }
        Ok((cursor == expected_payload).then_some(expected_payload))
    }

    fn into_packet(self, expected_payload: usize) -> Option<Vec<u8>> {
        let header = self.header?;
        let out_header_len = header.len();
        let assembled_len = out_header_len.checked_add(expected_payload)?;
        let total_u16 = u16::try_from(assembled_len).ok()?;

        let mut out = vec![0u8; assembled_len];
        out.get_mut(..out_header_len)?.copy_from_slice(&header);
        for (frag_off, frag_data) in self.fragments {
            let end = out_header_len + frag_off + frag_data.len();
            if let Some(dst) = out.get_mut(out_header_len + frag_off..end) {
                dst.copy_from_slice(&frag_data);
            }
        }

        if !Ipv4Header::update_with_checksum(out.get_mut(..out_header_len)?, |hdr| {
            hdr.total_length.set(total_u16);
            hdr.flags_fragment_offset.set(0);
        }) {
            return None;
        }
        Some(out)
    }
}

// RFC 791 section 3.1 IPv4 Don't Fragment (DF) flag bit in flags_fragment_offset.
const IPV4_FLAG_DONT_FRAG: u16 = 0x4000;

/// Tracks monotonic non-zero IPv4 and IPv6 identification counters and splits
/// oversized downlink Ethernet frames into MTU-sized fragments.
#[derive(Default)]
pub struct Fragmenter {
    next_v4_ident: u16,
    next_v6_ident: u32,
}

impl Fragmenter {
    pub const fn new() -> Self {
        Self { next_v4_ident: 0, next_v6_ident: 0 }
    }

    /// Emits `frame` as a single frame when within Ethernet MTU (stamping a fresh
    /// non-zero IPv4 identification per RFC 6864 section 4.2 in place when uniquely
    /// owned), or splits oversized IPv4/IPv6 frames into MTU-sized fragments.
    /// Oversized IPv4 datagrams with the Don't Fragment (DF) flag set are silently
    /// dropped without invoking `emit` (RFC 791 section 3.1).
    pub fn fragment(&mut self, frame: Bytes, mut emit: impl FnMut(Bytes)) {
        if frame.len() > MAX_ETHERNET_FRAME_LEN && self.emit_fragments(&frame, &mut emit) {
            return;
        }
        emit(self.stamp_ipv4_ident(frame));
    }

    /// Stamps a fresh non-zero IPv4 identification (RFC 6864 section 4.2) in
    /// place when uniquely owned, leaving non-IPv4, already-fragmented, or
    /// already-stamped (`identification != 0`) frames unchanged without copying.
    pub fn stamp_ipv4_ident(&mut self, frame: Bytes) -> Bytes {
        let Some((eth, eth_payload)) = EthernetFrame::parse(&frame) else {
            return frame;
        };
        if eth.ethertype.get() != ether_type::IPV4 {
            return frame;
        }
        let Some(Ipv4Packet { header: ip, .. }) = Ipv4Packet::parse(eth_payload) else {
            return frame;
        };
        if ip.more_frags() || ip.frag_offset_bytes() != 0 || ip.identification.get() != 0 {
            return frame;
        }
        let header_len = ip.header_length();
        let ident = self.next_v4_ident.wrapping_add(1).max(1);
        self.next_v4_ident = ident;
        let mut owned = frame.try_into_mut().unwrap_or_else(|b| BytesMut::from(b.as_ref()));
        if let Some(ip_hdr) = owned.get_mut(EthernetFrame::LEN..EthernetFrame::LEN + header_len) {
            let updated = Ipv4Header::update_with_checksum(ip_hdr, |hdr| {
                hdr.identification.set(ident);
            });
            debug_assert!(updated, "validated IPv4 header slice must update checksum");
        }
        owned.freeze()
    }

    /// Splits an oversized IPv4/IPv6 frame into MTU-sized fragments; returns
    /// `true` when handled (skipping the single-frame fallback).
    fn emit_fragments(&mut self, frame: &[u8], emit: &mut impl FnMut(Bytes)) -> bool {
        let Some((eth, eth_payload)) = EthernetFrame::parse(frame) else {
            return false;
        };
        match eth.ethertype.get() {
            ether_type::IPV4 => self.emit_ipv4_fragments(frame, eth_payload, emit),
            ether_type::IPV6 => self.emit_ipv6_fragments(frame, eth_payload, emit),
            _ => false,
        }
    }

    fn emit_ipv4_fragments(
        &mut self,
        frame: &[u8],
        eth_payload: &[u8],
        emit: &mut impl FnMut(Bytes),
    ) -> bool {
        let Some(Ipv4Packet { header: ip, payload, .. }) = Ipv4Packet::parse(eth_payload) else {
            return false;
        };
        if ip.more_frags() || ip.frag_offset_bytes() != 0 || payload.is_empty() {
            return false;
        }
        if (ip.flags_fragment_offset.get() & IPV4_FLAG_DONT_FRAG) != 0 {
            // RFC 791 section 3.1: drop unfragmentable oversized IPv4 datagrams with DF set.
            return true;
        }
        let header_len = ip.header_length();
        // Floor-divide into 8-byte fragment offset units (RFC 791 section 3.1).
        let max_chunk_units = MAX_ETHERNET_IP_MTU.saturating_sub(header_len) / IP_FRAG_OFFSET_UNIT;
        let max_chunk = max_chunk_units * IP_FRAG_OFFSET_UNIT;
        let Some(prefix) = frame.get(..EthernetFrame::LEN + header_len) else {
            return false;
        };
        if max_chunk == 0 {
            return false;
        }
        let ident = self.next_v4_ident.wrapping_add(1).max(1);
        self.next_v4_ident = ident;
        let total_chunks = payload.len().div_ceil(max_chunk);
        for (idx, chunk) in payload.chunks(max_chunk).enumerate() {
            let Ok(offset_units) = u16::try_from(idx * max_chunk_units) else {
                break;
            };
            let Ok(frag_total) = u16::try_from(header_len + chunk.len()) else {
                break;
            };
            let more_frags = idx + 1 < total_chunks;
            let flags_offset = offset_units | if more_frags { IPV4_FLAG_MORE_FRAGS } else { 0 };
            let mut buf = [prefix, chunk].concat();
            if let Some(hdr_slice) =
                buf.get_mut(EthernetFrame::LEN..EthernetFrame::LEN + header_len)
            {
                let updated = Ipv4Header::update_with_checksum(hdr_slice, |hdr| {
                    hdr.identification.set(ident);
                    hdr.total_length.set(frag_total);
                    hdr.flags_fragment_offset.set(flags_offset);
                });
                debug_assert!(updated, "validated IPv4 header slice must update checksum");
            }
            emit(Bytes::from(buf));
        }
        true
    }

    fn emit_ipv6_fragments(
        &mut self,
        frame: &[u8],
        eth_payload: &[u8],
        emit: &mut impl FnMut(Bytes),
    ) -> bool {
        // Downlink frames emitted by SlirpCore carry no IPv6 extension headers, so
        // the Fragment header immediately follows the 40-byte base header (RFC 8200 §4.5).
        let Some(Ipv6Packet { header: ip, payload }) = Ipv6Packet::parse(eth_payload) else {
            return false;
        };
        if ip.next_header == IP_P_IPV6_FRAG || payload.is_empty() {
            return false;
        }
        // Floor-divide into 8-byte fragment offset units (RFC 8200 section 4.5).
        let max_chunk_units = MAX_ETHERNET_IP_MTU
            .saturating_sub(Ipv6Header::LEN + Ipv6FragmentHeader::LEN)
            / IP_FRAG_OFFSET_UNIT;
        let max_chunk = max_chunk_units * IP_FRAG_OFFSET_UNIT;
        let Some(prefix) = frame.get(..EthernetFrame::LEN + Ipv6Header::LEN) else {
            return false;
        };
        if max_chunk == 0 {
            return false;
        }
        let ident = self.next_v6_ident.wrapping_add(1).max(1);
        self.next_v6_ident = ident;
        let total_chunks = payload.len().div_ceil(max_chunk);
        for (idx, chunk) in payload.chunks(max_chunk).enumerate() {
            let Ok(offset_units) = u16::try_from(idx * max_chunk_units) else {
                break;
            };
            let Ok(frag_payload_len) = u16::try_from(Ipv6FragmentHeader::LEN + chunk.len()) else {
                break;
            };
            let more_frags = idx + 1 < total_chunks;
            let Some(frag_hdr) =
                Ipv6FragmentHeader::try_new(ip.next_header, offset_units, more_frags, ident)
            else {
                break;
            };
            let mut buf = [prefix, frag_hdr.as_bytes(), chunk].concat();
            if let Some(ip_slice) =
                buf.get_mut(EthernetFrame::LEN..EthernetFrame::LEN + Ipv6Header::LEN)
                && let Ok((frag_ip, _)) = Ipv6Header::mut_from_prefix(ip_slice)
            {
                frag_ip.next_header = IP_P_IPV6_FRAG;
                frag_ip.payload_length.set(frag_payload_len);
            }
            emit(Bytes::from(buf));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

    use netsim_packets::{IP_P_UDP, Ipv4Builder};

    use super::*;
    use crate::link::frame::FrameBuilder;

    const TEST_GW_MAC: MacAddr = MacAddr { bytes: [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02] };
    const TEST_GUEST_MAC: MacAddr = MacAddr { bytes: [0x02, 0x00, 0x00, 0x00, 0x00, 0x01] };

    // Largest prime below 256 so the pattern never aligns with power-of-2 fragment boundaries.
    const PATTERN_PRIME: usize = 251;

    fn patterned_payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % PATTERN_PRIME) as u8).collect()
    }

    fn udp_v4_frame(src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8]) -> Bytes {
        FrameBuilder { src_mac: TEST_GW_MAC, dst_mac: TEST_GUEST_MAC }
            .udp_v4(src, dst, payload)
            .expect("udp v4")
    }

    fn udp_v6_frame(src: SocketAddrV6, dst: SocketAddrV6, payload: &[u8]) -> Bytes {
        FrameBuilder { src_mac: TEST_GW_MAC, dst_mac: TEST_GUEST_MAC }
            .udp_v6(src, dst, payload)
            .expect("udp v6")
    }

    fn collect_fragments(fragmenter: &mut Fragmenter, frame: Bytes) -> Vec<Bytes> {
        let mut out = Vec::new();
        fragmenter.fragment(frame, |f| out.push(f));
        out
    }

    fn fragment_to_vec(frame: Bytes) -> Vec<Bytes> {
        collect_fragments(&mut Fragmenter::new(), frame)
    }

    fn insert_gw(
        reassembler: &mut Ipv4Reassembler,
        now: Duration,
        frag: &[u8],
        stats: &mut SlirpStats,
    ) -> Result<Option<Vec<u8>>, DropReason> {
        reassembler.insert(now, TEST_GUEST_MAC, L2Delivery::Gateway, frag, stats)
    }

    #[test]
    fn fragments_and_reassembles_by_ip_tuple() {
        let payload = patterned_payload(3001);
        let big = udp_v4_frame(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 53),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 40000),
            &payload,
        );

        let frags = fragment_to_vec(big.clone());
        assert_eq!(frags.len(), 3);
        assert!(frags.iter().all(|f| f.len() <= MAX_ETHERNET_FRAME_LEN));
        for frag in &frags {
            let (_, eth_payload) = EthernetFrame::parse(frag).expect("eth");
            let pkt = Ipv4Packet::parse(eth_payload).expect("frag ipv4");
            assert!(pkt.verify_checksum());
        }

        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        let [f0, f1, f2]: [Bytes; 3] = frags.try_into().expect("three fragments");
        // Insert f0 then f2 before f1 so `self.header` and `total_payload_len` are both set
        // while a middle gap remains.
        for frag in [&f0, &f2] {
            let (_, eth_payload) = EthernetFrame::parse(frag).expect("eth");
            assert_eq!(
                insert_gw(&mut reassembler, Duration::ZERO, eth_payload, &mut stats),
                Ok(None)
            );
        }
        let (_, eth_payload) = EthernetFrame::parse(&f1).expect("eth");
        let reassembled = insert_gw(&mut reassembler, Duration::ZERO, eth_payload, &mut stats)
            .expect("ok")
            .expect("reassembled ipv4");
        let (_, orig_ip) = EthernetFrame::parse(&big).expect("eth");
        let reassembled_pkt = Ipv4Packet::parse(&reassembled).expect("reassembled pkt");
        assert!(reassembled_pkt.verify_checksum());
        assert!(!reassembled_pkt.header.more_frags());
        assert_eq!(reassembled_pkt.header.frag_offset_bytes(), 0);
        let Ipv4Packet { payload: orig_payload, .. } =
            Ipv4Packet::parse(orig_ip).expect("orig pkt");
        assert_eq!(reassembled_pkt.payload, orig_payload);
    }

    #[test]
    fn reassembler_isolates_same_ip_id_across_different_sources() {
        let big_a = udp_v4_frame(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 40000),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 53),
            &vec![0x11; 2000],
        );
        let big_b = udp_v4_frame(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 17), 40000),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 53),
            &vec![0x22; 2000],
        );

        let frags_a = fragment_to_vec(big_a.clone());
        let frags_b = fragment_to_vec(big_b.clone());
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();

        let (_, eth_a0) = EthernetFrame::parse(frags_a.first().expect("a0")).expect("eth");
        let (_, eth_b0) = EthernetFrame::parse(frags_b.first().expect("b0")).expect("eth");
        let (_, eth_a1) = EthernetFrame::parse(frags_a.get(1).expect("a1")).expect("eth");
        let (_, eth_b1) = EthernetFrame::parse(frags_b.get(1).expect("b1")).expect("eth");

        assert_eq!(insert_gw(&mut reassembler, Duration::ZERO, eth_a0, &mut stats), Ok(None));
        assert_eq!(insert_gw(&mut reassembler, Duration::ZERO, eth_b0, &mut stats), Ok(None));
        let done_a = insert_gw(&mut reassembler, Duration::ZERO, eth_a1, &mut stats)
            .expect("ok")
            .expect("done a");
        let done_b = insert_gw(&mut reassembler, Duration::ZERO, eth_b1, &mut stats)
            .expect("ok")
            .expect("done b");

        assert_eq!(
            Ipv4Packet::parse(&done_a).expect("a").payload,
            Ipv4Packet::parse(EthernetFrame::parse(&big_a).expect("eth").1)
                .expect("orig a")
                .payload
        );
        assert_eq!(
            Ipv4Packet::parse(&done_b).expect("b").payload,
            Ipv4Packet::parse(EthernetFrame::parse(&big_b).expect("eth").1)
                .expect("orig b")
                .payload
        );
    }

    fn raw_ipv4_frag(id: u16, offset: u16, more_frags: bool, payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; Ipv4Header::LEN + payload.len()];
        let mut builder = Ipv4Builder::new(
            buf.as_mut_slice(),
            IP_P_UDP,
            Ipv4Addr::new(10, 0, 2, 16),
            Ipv4Addr::new(10, 0, 2, 2),
        )
        .expect("builder");
        builder
            .identification(id)
            .flags_fragment_offset((offset / 8) | if more_frags { IPV4_FLAG_MORE_FRAGS } else { 0 })
            .payload(payload)
            .expect("payload");
        builder.build().expect("build");
        buf
    }

    fn insert_raw(
        reassembler: &mut Ipv4Reassembler,
        now: Duration,
        id: u16,
        offset: u16,
        more_frags: bool,
        payload: &[u8],
        stats: &mut SlirpStats,
    ) -> Result<Option<Vec<u8>>, DropReason> {
        insert_gw(reassembler, now, &raw_ipv4_frag(id, offset, more_frags, payload), stats)
    }

    fn assert_clean_pair_reassembles(reassembler: &mut Ipv4Reassembler, now: Duration, id: u16) {
        let mut stats = SlirpStats::default();
        assert_eq!(insert_raw(reassembler, now, id, 0, true, &[0x33; 16], &mut stats), Ok(None));
        let assembled = insert_raw(reassembler, now, id, 16, false, &[0x44; 8], &mut stats)
            .expect("ok")
            .expect("stale entry should be dropped");
        let Ipv4Packet { payload, .. } =
            Ipv4Packet::parse(assembled.as_slice()).expect("valid ipv4");
        assert_eq!(payload, [&[0x33; 16][..], &[0x44; 8][..]].concat());
    }

    #[test]
    fn fragmented_datagrams_get_distinct_non_zero_identifications() {
        let big = udp_v4_frame(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 53),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 40000),
            &[0xab; 3000],
        );
        let mut fragmenter = Fragmenter { next_v4_ident: u16::MAX, next_v6_ident: 0 };
        let first = collect_fragments(&mut fragmenter, big.clone());
        let second = collect_fragments(&mut fragmenter, big);
        let ids = |frames: &[Bytes]| -> Vec<u16> {
            frames
                .iter()
                .map(|f| {
                    let (_, eth_payload) = EthernetFrame::parse(f).expect("eth");
                    Ipv4Packet::parse(eth_payload).expect("ip").header.identification.get()
                })
                .collect()
        };
        let first_ids = ids(&first);
        let second_ids = ids(&second);
        let (&first_id, _) = first_ids.split_first().expect("first fragments");
        let (&second_id, _) = second_ids.split_first().expect("second fragments");
        assert!(first_ids.len() >= 3);
        assert_ne!(first_id, 0);
        assert!(first_ids.iter().all(|&id| id == first_id));
        assert!(second_ids.iter().all(|&id| id == second_id));
        assert_ne!(first_id, second_id);
    }

    #[test]
    fn fragments_oversized_ipv6_datagram_within_mtu() {
        let payload = patterned_payload(3000);
        let big = udp_v6_frame(
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9000, 0, 0),
            SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 5000, 0, 0),
            &payload,
        );
        let (_, orig_eth) = EthernetFrame::parse(&big).expect("eth");
        let Ipv6Packet { payload: orig_payload, .. } = Ipv6Packet::parse(orig_eth).expect("ipv6");

        let frags = fragment_to_vec(big.clone());
        assert_eq!(frags.len(), 3);
        assert!(frags.iter().all(|f| f.len() <= MAX_ETHERNET_FRAME_LEN));

        let mut expected_id = None;
        let mut reassembled = Vec::new();
        for (frag, (want_offset, want_len, want_more)) in
            frags.iter().zip([(0usize, 1448usize, true), (1448, 1448, true), (2896, 112, false)])
        {
            let (_, eth_payload) = EthernetFrame::parse(frag).expect("eth");
            let Ipv6Packet { header: ip, payload: ip_payload } =
                Ipv6Packet::parse(eth_payload).expect("ipv6");
            assert_eq!(ip.next_header, IP_P_IPV6_FRAG);
            let (frag_hdr, data) =
                Ipv6FragmentHeader::ref_from_prefix(ip_payload).expect("frag hdr");
            assert_eq!(frag_hdr.next_header, IP_P_UDP);
            assert_eq!(frag_hdr.reserved, 0);
            let off_m = frag_hdr.offset_and_flags.get();
            let frag_offset = usize::from(off_m >> 3) * 8;
            let more_frags = (off_m & 1) != 0;
            let frag_id = frag_hdr.identification.get();
            assert_ne!(frag_id, 0);
            assert_eq!(*expected_id.get_or_insert(frag_id), frag_id);
            assert_eq!((frag_offset, data.len(), more_frags), (want_offset, want_len, want_more));
            reassembled.extend_from_slice(data);
        }
        assert_eq!(reassembled, orig_payload);
    }

    #[test]
    fn fragmented_ipv6_datagrams_get_distinct_non_zero_identifications() {
        let big = udp_v6_frame(
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9000, 0, 0),
            SocketAddrV6::new(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x10), 5000, 0, 0),
            &[0xcd; 3000],
        );
        let mut fragmenter = Fragmenter { next_v4_ident: 0, next_v6_ident: u32::MAX };
        let first = collect_fragments(&mut fragmenter, big.clone());
        let second = collect_fragments(&mut fragmenter, big);
        let first_id = |frame: &Bytes| {
            let (_, eth_payload) = EthernetFrame::parse(frame).expect("eth");
            let Ipv6Packet { payload: ip_payload, .. } =
                Ipv6Packet::parse(eth_payload).expect("ipv6");
            Ipv6FragmentHeader::ref_from_prefix(ip_payload).expect("frag").0.identification.get()
        };
        let id1 = first_id(first.first().expect("first"));
        let id2 = first_id(second.first().expect("second"));
        assert_ne!(id1, 0);
        assert_ne!(id1, id2);
    }

    #[test]
    fn reassembler_rejects_empty_non_final_fragment() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 1, 0, true, &[], &mut stats),
            Err(DropReason::ReassemblyFailed)
        );
        assert_clean_pair_reassembles(&mut reassembler, Duration::ZERO, 1);
    }

    #[test]
    fn reassembler_rejects_empty_final_fragment() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 1, 0, true, &[0x33; 16], &mut stats),
            Ok(None)
        );
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 1, 16, false, &[], &mut stats),
            Err(DropReason::ReassemblyFailed)
        );
        let assembled =
            insert_raw(&mut reassembler, Duration::ZERO, 1, 16, false, &[0x44; 8], &mut stats)
                .expect("ok")
                .expect("empty final fragment should not complete or drop pending entry");
        let Ipv4Packet { payload, .. } =
            Ipv4Packet::parse(assembled.as_slice()).expect("valid ipv4");
        assert_eq!(payload, [&[0x33; 16][..], &[0x44; 8][..]].concat());
    }

    #[test]
    fn reassembler_rejects_unaligned_non_final_fragment() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 1, 0, true, &[0xaa; 10], &mut stats),
            Err(DropReason::ReassemblyFailed)
        );
        assert_clean_pair_reassembles(&mut reassembler, Duration::ZERO, 1);
    }

    #[test]
    fn reassembler_drops_entry_on_overlapping_fragment() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 2, 0, true, &[0x11; 16], &mut stats),
            Ok(None)
        );
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 2, 8, true, &[0x22; 16], &mut stats),
            Err(DropReason::ReassemblyFailed)
        );
        assert_clean_pair_reassembles(&mut reassembler, Duration::ZERO, 2);
    }

    #[test]
    fn reassembler_drops_entry_on_conflicting_duplicate_fragment() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 3, 0, true, &[0x11; 16], &mut stats),
            Ok(None)
        );
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 3, 0, true, &[0x22; 16], &mut stats),
            Err(DropReason::ReassemblyFailed)
        );
        assert_clean_pair_reassembles(&mut reassembler, Duration::ZERO, 3);
    }

    #[test]
    fn reassembler_drops_entry_on_conflicting_final_length() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 4, 16, false, &[0x11; 8], &mut stats),
            Ok(None)
        );
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 4, 24, false, &[0x22; 8], &mut stats),
            Err(DropReason::ReassemblyFailed)
        );
        assert_clean_pair_reassembles(&mut reassembler, Duration::ZERO, 4);
    }

    #[test]
    fn reassembler_expires_stale_entry_at_timeout() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 5, 0, true, &[0x11; 8], &mut stats),
            Ok(None)
        );
        assert_eq!(
            insert_raw(
                &mut reassembler,
                REASSEMBLY_TIMEOUT / 2,
                5,
                8,
                true,
                &[0x22; 8],
                &mut stats,
            ),
            Ok(None)
        );
        reassembler.expire(REASSEMBLY_TIMEOUT - Duration::from_secs(1), &mut stats);
        assert_eq!(stats.drop_count(DropReason::ReassemblyExpired), 0);
        reassembler.expire(REASSEMBLY_TIMEOUT, &mut stats);
        assert_eq!(stats.drop_count(DropReason::ReassemblyExpired), 1);
        assert_clean_pair_reassembles(&mut reassembler, REASSEMBLY_TIMEOUT, 5);
    }

    #[test]
    fn reassembler_handles_identical_and_conflicting_mf_duplicates() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        // Identical duplicate keeps entry alive to completion.
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 60, 0, true, &[0x11; 8], &mut stats),
            Ok(None)
        );
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 60, 0, true, &[0x11; 8], &mut stats),
            Ok(None)
        );
        let done =
            insert_raw(&mut reassembler, Duration::ZERO, 60, 8, false, &[0x22; 8], &mut stats)
                .expect("ok")
                .expect("completed");
        assert_eq!(
            Ipv4Packet::parse(&done).expect("ipv4").payload,
            [&[0x11; 8][..], &[0x22; 8][..]].concat()
        );

        for (id, first_mf, second_mf) in [(61u16, true, false), (62, false, true)] {
            assert_eq!(
                insert_raw(
                    &mut reassembler,
                    Duration::ZERO,
                    id,
                    8,
                    first_mf,
                    &[0x11; 8],
                    &mut stats,
                ),
                Ok(None)
            );
            assert_eq!(
                insert_raw(
                    &mut reassembler,
                    Duration::ZERO,
                    id,
                    8,
                    second_mf,
                    &[0x11; 8],
                    &mut stats,
                ),
                Err(DropReason::ReassemblyFailed),
                "first_mf={first_mf} second_mf={second_mf}"
            );
        }
    }

    #[test]
    fn reassembler_enforces_entry_cap_and_expires_on_insert() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        for id in 1..=(MAX_REASSEMBLY_ENTRIES as u16) {
            assert_eq!(
                insert_raw(
                    &mut reassembler,
                    Duration::from_millis(u64::from(id)),
                    id,
                    0,
                    true,
                    &[0xaa; 8],
                    &mut stats,
                ),
                Ok(None)
            );
        }
        assert_eq!(stats.drop_count(DropReason::ReassemblyFailed), 0);
        // Inserting one past MAX_REASSEMBLY_ENTRIES evicts the oldest entry (id=1)
        // and records DropReason::ReassemblyFailed.
        assert_eq!(
            insert_raw(
                &mut reassembler,
                Duration::from_millis(u64::from(MAX_REASSEMBLY_ENTRIES as u16) + 1),
                (MAX_REASSEMBLY_ENTRIES as u16) + 1,
                0,
                true,
                &[0xbb; 8],
                &mut stats,
            ),
            Ok(None)
        );
        assert_eq!(stats.drop_count(DropReason::ReassemblyFailed), 1);

        // At REASSEMBLY_TIMEOUT after all entries, insert expires them first with no eviction.
        let after_all_expire = REASSEMBLY_TIMEOUT + Duration::from_secs(1);
        assert_eq!(
            insert_raw(
                &mut reassembler,
                after_all_expire,
                (MAX_REASSEMBLY_ENTRIES as u16) + 2,
                0,
                true,
                &[0xcc; 8],
                &mut stats,
            ),
            Ok(None)
        );
        assert_eq!(stats.drop_count(DropReason::ReassemblyExpired), MAX_REASSEMBLY_ENTRIES as u64);
        assert_eq!(stats.drop_count(DropReason::ReassemblyFailed), 1);
    }

    #[test]
    fn reassembler_rejects_fragment_exceeding_max_ipv4_length() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 7, 65_528, false, &[0x11; 8], &mut stats),
            Err(DropReason::ReassemblyFailed)
        );
    }

    #[test]
    fn reassembler_drops_entry_exceeding_max_fragments() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        for i in 0..MAX_FRAGMENTS_PER_PACKET {
            assert_eq!(
                insert_raw(
                    &mut reassembler,
                    Duration::ZERO,
                    8,
                    (i as u16) * 8,
                    true,
                    &[0xaa; 8],
                    &mut stats,
                ),
                Ok(None)
            );
        }
        assert_eq!(
            insert_raw(
                &mut reassembler,
                Duration::ZERO,
                8,
                (MAX_FRAGMENTS_PER_PACKET as u16) * 8,
                false,
                &[0xaa; 8],
                &mut stats,
            ),
            Err(DropReason::ReassemblyFailed)
        );
    }

    #[test]
    fn reassembler_rejects_out_of_order_overlap_past_eof_and_short_final() {
        for (label, id, first, second) in [
            ("next_overlaps", 9u16, (16u16, true, 8usize), (8u16, true, 16usize)),
            ("past_eof", 10, (8, false, 8), (16, true, 8)),
            ("short_final", 11, (24, true, 8), (8, false, 8)),
        ] {
            let mut reassembler = Ipv4Reassembler::default();
            let mut stats = SlirpStats::default();
            assert_eq!(
                insert_raw(
                    &mut reassembler,
                    Duration::ZERO,
                    id,
                    first.0,
                    first.1,
                    &vec![0x11; first.2],
                    &mut stats,
                ),
                Ok(None),
                "{label} first"
            );
            assert_eq!(
                insert_raw(
                    &mut reassembler,
                    Duration::ZERO,
                    id,
                    second.0,
                    second.1,
                    &vec![0x22; second.2],
                    &mut stats,
                ),
                Err(DropReason::ReassemblyFailed),
                "{label} second"
            );
        }
    }

    #[test]
    fn reassembler_assembles_out_of_order_pair() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        assert_eq!(
            insert_raw(&mut reassembler, Duration::ZERO, 12, 8, false, &[0xbb; 8], &mut stats),
            Ok(None)
        );
        let assembled =
            insert_raw(&mut reassembler, Duration::ZERO, 12, 0, true, &[0xaa; 8], &mut stats)
                .expect("ok")
                .expect("out-of-order pair reassembles");
        let Ipv4Packet { payload, .. } = Ipv4Packet::parse(&assembled).expect("valid ipv4");
        assert_eq!(payload, [&[0xaa; 8][..], &[0xbb; 8][..]].concat());
    }

    #[test]
    fn reassembler_isolates_guests_by_mac_and_purges_on_disconnect() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        let now = Duration::ZERO;
        let mac_a = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x1a]);
        let mac_b = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x1b]);

        assert_eq!(
            reassembler.insert(
                now,
                mac_a,
                L2Delivery::Gateway,
                &raw_ipv4_frag(20, 0, true, &[0xaa; 8]),
                &mut stats,
            ),
            Ok(None)
        );
        assert_eq!(
            reassembler.insert(
                now,
                mac_b,
                L2Delivery::Gateway,
                &raw_ipv4_frag(20, 8, false, &[0xbb; 8]),
                &mut stats,
            ),
            Ok(None)
        );

        reassembler.remove_guest_mac(mac_a);
        assert_eq!(
            reassembler.insert(
                now,
                mac_a,
                L2Delivery::Gateway,
                &raw_ipv4_frag(20, 8, false, &[0xcc; 8]),
                &mut stats,
            ),
            Ok(None)
        );
        let assembled_b = reassembler
            .insert(
                now,
                mac_b,
                L2Delivery::Gateway,
                &raw_ipv4_frag(20, 0, true, &[0xdd; 8]),
                &mut stats,
            )
            .expect("ok")
            .expect("guest B reassembles independently");
        let Ipv4Packet { payload, .. } = Ipv4Packet::parse(&assembled_b).expect("valid ipv4");
        assert_eq!(payload, [&[0xdd; 8][..], &[0xbb; 8][..]].concat());
    }

    #[test]
    fn reassembler_isolates_gateway_and_group_delivery_classes() {
        let mut reassembler = Ipv4Reassembler::default();
        let mut stats = SlirpStats::default();
        let now = Duration::ZERO;
        let head = raw_ipv4_frag(21, 0, true, &[0xaa; 8]);
        let tail = raw_ipv4_frag(21, 8, false, &[0xbb; 8]);
        assert_eq!(insert_gw(&mut reassembler, now, &head, &mut stats), Ok(None));
        assert_eq!(
            reassembler.insert(now, TEST_GUEST_MAC, L2Delivery::Group, &tail, &mut stats),
            Ok(None)
        );
        let assembled = insert_gw(&mut reassembler, now, &tail, &mut stats)
            .expect("ok")
            .expect("matching gateway tail completes gateway entry");
        let Ipv4Packet { payload, .. } = Ipv4Packet::parse(&assembled).expect("valid ipv4");
        assert_eq!(payload, [&[0xaa; 8][..], &[0xbb; 8][..]].concat());
    }

    #[test]
    fn sub_mtu_ipv4_frames_receive_distinct_non_zero_identifications() {
        let small = udp_v4_frame(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 53),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 40000),
            b"hello",
        );
        let mut fragmenter = Fragmenter::new();
        let first = collect_fragments(&mut fragmenter, small.clone());
        let second = collect_fragments(&mut fragmenter, small);
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        let extract_id = |frame: &Bytes| {
            let (_, ep) = EthernetFrame::parse(frame).expect("eth");
            let pkt = Ipv4Packet::parse(ep).expect("ipv4");
            assert!(pkt.verify_checksum());
            pkt.header.identification.get()
        };
        let id1 = extract_id(first.first().expect("first frame"));
        let id2 = extract_id(second.first().expect("second frame"));
        assert_ne!(id1, 0);
        assert_ne!(id2, 0);
        assert_ne!(id1, id2);
    }

    #[test]
    fn drops_oversized_ipv4_datagram_with_df_set() {
        let big = udp_v4_frame(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 53),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 40000),
            &[0xab; 3000],
        );
        let mut raw = big.to_vec();
        assert!(Ipv4Header::update_with_checksum(
            &mut raw[EthernetFrame::LEN..EthernetFrame::LEN + Ipv4Header::LEN],
            |hdr| hdr.flags_fragment_offset.set(IPV4_FLAG_DONT_FRAG),
        ));
        assert!(fragment_to_vec(Bytes::from(raw)).is_empty());
    }

    #[test]
    fn stamp_ipv4_ident_preserves_pre_stamped_frame_without_copy() {
        let small = udp_v4_frame(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 53),
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 16), 40000),
            b"hello",
        );
        let mut raw = small.to_vec();
        assert!(Ipv4Header::update_with_checksum(
            &mut raw[EthernetFrame::LEN..EthernetFrame::LEN + Ipv4Header::LEN],
            |hdr| hdr.identification.set(0x1234),
        ));
        let shared = Bytes::from(raw);
        let kept_ref = shared.clone();
        let orig_ptr = shared.as_ptr();
        let out = Fragmenter::new().stamp_ipv4_ident(shared);
        assert_eq!(out.as_ptr(), orig_ptr);
        let (_, ep) = EthernetFrame::parse(&out).expect("eth");
        let ip = Ipv4Packet::parse(ep).expect("ipv4");
        assert_eq!(ip.header.identification.get(), 0x1234);
        assert!(ip.verify_checksum());
        drop(kept_ref);
    }
}
