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

//! Inbound TCP segment parsing, option decoding, and outbound frame encoding.

use std::{ops::Range, time::Duration};

use bytes::{Bytes, BytesMut};
use netsim_packets::{
    EthernetFrame, IP_P_TCP, Ipv4Builder, Ipv4Header, Ipv6Builder, Ipv6Header, MacAddr,
    TCP_DATA_OFFSET_WORD_LEN, TCP_FLAG_ACK, TCP_FLAG_FIN, TCP_FLAG_PSH, TCP_FLAG_RST, TCP_FLAG_SYN,
    TcpBuilder, TcpHeader, TcpOptionMss, TcpOptionWindowScale, TcpSegment, ether_type, option_kind,
};
use zerocopy::FromBytes;

use super::{
    queue::SendQueue,
    seq::{Seq, WindowScale},
};
use crate::{
    actions::{HostAction, IpPair, SocketPair},
    core::CoreCtx,
    link::frame::FrameBuilder,
    stats::DropReason,
};

// Reusable per-proxy transmit slab (64 KiB, ~43 full Ethernet frames) across burst flushes.
pub const TX_FRAME_SLAB_SIZE: usize = 64 * 1024;
const TCP_OPT_WS_PADDED_LEN: usize = 1 + TcpOptionWindowScale::LEN;

/// Reusable transmit slab and monotonic IPv4 identification counter paired with [`CoreCtx`].
pub struct TxCtx<'s, 'c, 'a> {
    pub slab: &'s mut BytesMut,
    pub next_ipv4_id: &'s mut u16,
    pub core: &'c mut CoreCtx<'a>,
}

impl TxCtx<'_, '_, '_> {
    pub const fn now(&self) -> Duration {
        self.core.now
    }

    fn alloc_ipv4_id(&mut self) -> u16 {
        let id = *self.next_ipv4_id;
        *self.next_ipv4_id = id.wrapping_add(1).max(1);
        id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundKind {
    Data,
    Syn { options: ParsedSynOptions },
    Fin,
    Rst,
}

impl InboundKind {
    fn from_header(hdr: &TcpHeader, raw_options: &[u8]) -> Option<Self> {
        let syn = hdr.syn();
        let fin = hdr.fin();
        let rst = hdr.rst();
        if syn && (fin || rst) {
            return None;
        }
        Some(if rst {
            Self::Rst
        } else if syn {
            Self::Syn { options: ParsedSynOptions::parse(raw_options) }
        } else if fin {
            Self::Fin
        } else {
            Self::Data
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ParsedSynOptions {
    pub mss: Option<u16>,
    pub wscale: Option<WindowScale>,
}

pub struct InboundSegment {
    pub seq: Seq,
    pub ack: Option<Seq>,
    pub window: u16,
    pub kind: InboundKind,
    pub payload_range: Range<usize>,
}

/// Decoded TCP segment paired with its 4-tuple endpoint pair.
pub struct ParsedInboundSegment {
    pub pair: SocketPair,
    pub segment: InboundSegment,
}

impl InboundSegment {
    pub fn parse(
        addrs: IpPair,
        raw_l3: &Bytes,
        tcp_range: Range<usize>,
    ) -> Result<ParsedInboundSegment, DropReason> {
        let Some(tcp_bytes) = raw_l3.get(tcp_range.clone()) else {
            return Err(DropReason::MalformedFrame);
        };
        let Some(seg) = TcpSegment::parse(tcp_bytes) else {
            return Err(DropReason::MalformedFrame);
        };
        let TcpSegment { header: hdr, options, payload, .. } = seg;
        let src_port = hdr.source_port.get();
        let dst_port = hdr.dest_port.get();
        if src_port == 0 || dst_port == 0 {
            return Err(DropReason::InvalidTcpFlagsOrPort);
        }
        let valid_checksum = match addrs {
            IpPair::V4 { guest, dest } => seg.verify_checksum_v4(guest, dest),
            IpPair::V6 { guest, dest } => seg.verify_checksum_v6(guest, dest),
        };
        if !valid_checksum {
            return Err(DropReason::BadChecksum);
        }
        let Some(kind) = InboundKind::from_header(hdr, options) else {
            return Err(DropReason::InvalidTcpFlagsOrPort);
        };
        let payload_start = tcp_range.start + hdr.header_length();
        Ok(ParsedInboundSegment {
            pair: addrs.with_ports(src_port, dst_port),
            segment: Self {
                seq: Seq(hdr.sequence_num.get()),
                ack: hdr.ack().then_some(Seq(hdr.ack_num.get())),
                window: hdr.window_size.get(),
                kind,
                payload_range: payload_start..payload_start + payload.len(),
            },
        })
    }

    pub fn payload_len(&self) -> usize {
        self.payload_range.len()
    }

    pub fn payload_slice<'a>(
        &self,
        raw_l3: &'a Bytes,
        skip: usize,
        len: usize,
    ) -> Option<&'a [u8]> {
        let start = self.payload_range.start.checked_add(skip)?;
        let end = start.checked_add(len)?;
        if end <= self.payload_range.end { raw_l3.get(start..end) } else { None }
    }

    pub fn seg_len(&self) -> u32 {
        let ctrl = matches!(self.kind, InboundKind::Syn { .. } | InboundKind::Fin);
        u32::try_from(self.payload_len()).unwrap_or(u32::MAX).saturating_add(u32::from(ctrl))
    }

    pub fn is_fin(&self) -> bool {
        self.kind == InboundKind::Fin
    }
}

#[derive(Clone, Copy)]
pub struct SynOptions {
    pub mss: u16,
    pub wscale: Option<WindowScale>,
}

#[derive(Clone, Copy)]
pub enum OutboundKind {
    Data { psh: bool },
    Syn { options: SynOptions },
    Fin { psh: bool },
    Rst,
}

impl OutboundKind {
    const fn wire_flags(self, has_ack: bool) -> u16 {
        let base = match self {
            Self::Data { psh } => {
                if psh {
                    TCP_FLAG_PSH
                } else {
                    0
                }
            }
            Self::Syn { .. } => TCP_FLAG_SYN,
            Self::Fin { psh } => TCP_FLAG_FIN | if psh { TCP_FLAG_PSH } else { 0 },
            Self::Rst => TCP_FLAG_RST,
        };
        base | if has_ack { TCP_FLAG_ACK } else { 0 }
    }

    const fn syn_options(self) -> Option<SynOptions> {
        match self {
            Self::Syn { options } => Some(options),
            Self::Data { .. } | Self::Fin { .. } | Self::Rst => None,
        }
    }
}

pub struct OutboundFrame<'a> {
    pub pair: SocketPair,
    pub dst_mac: MacAddr,
    pub seq: Seq,
    pub ack: Option<Seq>,
    pub window: u16,
    pub kind: OutboundKind,
    pub payload: PayloadRef<'a>,
}

pub enum PayloadRef<'a> {
    Empty,
    SendRange { buf: &'a SendQueue, offset: usize, len: usize },
}

impl PayloadRef<'_> {
    const fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::SendRange { len, .. } => *len,
        }
    }

    #[must_use]
    fn copy_into(&self, dst: &mut [u8]) -> bool {
        match self {
            Self::Empty => true,
            Self::SendRange { buf, offset, len } => {
                dst.get_mut(..*len).is_some_and(|slice| buf.copy_range(*offset, slice))
            }
        }
    }
}

pub struct ResetTarget {
    pub pair: SocketPair,
    pub dst_mac: MacAddr,
    pub seq: Seq,
    pub ack: Option<Seq>,
}

impl ParsedSynOptions {
    pub fn parse(mut options: &[u8]) -> Self {
        let mut parsed = Self::default();
        while let Some((&kind, rest)) = options.split_first() {
            match kind {
                option_kind::EOL => break,
                option_kind::NOP => options = rest,
                option_kind::MSS => {
                    let Ok((opt, next)) = TcpOptionMss::ref_from_prefix(options) else {
                        break;
                    };
                    if usize::from(opt.len) != TcpOptionMss::LEN {
                        break;
                    }
                    parsed.mss = Some(opt.mss.get());
                    options = next;
                }
                option_kind::WS => {
                    let Ok((opt, next)) = TcpOptionWindowScale::ref_from_prefix(options) else {
                        break;
                    };
                    if usize::from(opt.len) != TcpOptionWindowScale::LEN {
                        break;
                    }
                    parsed.wscale = Some(WindowScale::clamped(opt.shift));
                    options = next;
                }
                _ => {
                    let Some(next) = rest.split_first().and_then(|(&len, after_len)| {
                        usize::from(len).checked_sub(2).and_then(|n| after_len.get(n..))
                    }) else {
                        break;
                    };
                    options = next;
                }
            }
        }
        parsed
    }
}

impl TxCtx<'_, '_, '_> {
    pub fn emit_rst(&mut self, target: &ResetTarget) {
        let frame = OutboundFrame {
            pair: target.pair,
            dst_mac: target.dst_mac,
            seq: target.seq,
            ack: target.ack,
            window: 0,
            kind: OutboundKind::Rst,
            payload: PayloadRef::Empty,
        };
        if self.emit_tcp_frame(&frame) {
            self.core.stats.record_tcp_reset();
        }
    }

    /// Emits a reset answering a segment with no matching flow (RFC 9293 section 3.10.7.1).
    pub fn emit_rst_for_segment(
        &mut self,
        pair: SocketPair,
        dst_mac: MacAddr,
        seg: &InboundSegment,
    ) {
        let (seq, ack) = match seg.ack {
            Some(ack) => (ack, None),
            None => (Seq(0), Some(seg.seq.add(seg.seg_len()))),
        };
        self.emit_rst(&ResetTarget { pair, dst_mac, seq, ack });
    }

    pub fn emit_tcp_frame(&mut self, frame: &OutboundFrame<'_>) -> bool {
        let ipv4_id = match frame.pair {
            SocketPair::V4 { .. } => self.alloc_ipv4_id(),
            SocketPair::V6 { .. } => 0,
        };
        let Some(bytes) = frame.build(self.slab, self.core.config.gateway_mac, ipv4_id) else {
            return false;
        };
        self.core.actions.push(HostAction::SendGuestFrame(bytes));
        true
    }
}

impl OutboundFrame<'_> {
    fn build(&self, slab: &mut BytesMut, gateway_mac: MacAddr, ipv4_id: u16) -> Option<Bytes> {
        let syn_options = self.kind.syn_options();
        let opts_len = match syn_options {
            Some(SynOptions { wscale: Some(_), .. }) => TcpOptionMss::LEN + TCP_OPT_WS_PADDED_LEN,
            Some(SynOptions { wscale: None, .. }) => TcpOptionMss::LEN,
            None => 0,
        };
        let tcp_hdr_len = TcpHeader::LEN + opts_len;
        let data_offset = u8::try_from(tcp_hdr_len / TCP_DATA_OFFSET_WORD_LEN).ok()?;
        let payload_len = self.payload.len();
        let tcp_len = tcp_hdr_len.checked_add(payload_len)?;
        let (ip_hdr_len, ethertype) = match self.pair {
            SocketPair::V4 { .. } => (Ipv4Header::LEN, ether_type::IPV4),
            SocketPair::V6 { .. } => (Ipv6Header::LEN, ether_type::IPV6),
        };
        let total_len = EthernetFrame::LEN.checked_add(ip_hdr_len)?.checked_add(tcp_len)?;
        if slab.capacity() < total_len {
            slab.reserve(TX_FRAME_SLAB_SIZE.max(total_len));
        }
        slab.resize(total_len, 0);
        let mut buf = slab.split();
        let eth_payload = FrameBuilder { src_mac: gateway_mac, dst_mac: self.dst_mac }
            .write_eth_header(buf.as_mut(), ethertype)?;
        let (ip_slice, tcp_slice) = eth_payload.split_at_mut_checked(ip_hdr_len)?;

        let mut tcp = match self.pair {
            SocketPair::V4 { guest, dest } => TcpBuilder::new(tcp_slice, *dest.ip(), *guest.ip())?,
            SocketPair::V6 { guest, dest } => {
                TcpBuilder::new_v6(tcp_slice, *dest.ip(), *guest.ip())?
            }
        };
        tcp.data_offset(data_offset)
            .source_port(self.pair.dest().port())
            .dest_port(self.pair.guest().port())
            .sequence_num(self.seq.0)
            .ack_num(self.ack.map_or(0, |ack| ack.0))
            .flags(self.kind.wire_flags(self.ack.is_some()))
            .window_size(self.window)
            .payload_len(payload_len);

        if let Some(options) = syn_options {
            let written = options.write_into(tcp.options_mut()?);
            if !written {
                return None;
            }
        }
        if !self.payload.copy_into(tcp.payload_mut()?) {
            return None;
        }
        let written = tcp.build()?;

        match self.pair {
            SocketPair::V4 { guest, dest } => {
                let mut ip = Ipv4Builder::new(ip_slice, IP_P_TCP, *dest.ip(), *guest.ip())?;
                // Pre-stamp a non-zero ID before freezing out of `tx_slab` so
                // `Fragmenter::stamp_ipv4_ident` preserves the zero-copy path.
                ip.identification(ipv4_id);
                ip.payload_len(written);
                ip.build()?;
            }
            SocketPair::V6 { guest, dest } => {
                let mut ip = Ipv6Builder::new(ip_slice, IP_P_TCP, *dest.ip(), *guest.ip())?;
                ip.payload_len(written);
                ip.build()?;
            }
        }
        Some(buf.freeze())
    }
}

impl SynOptions {
    #[must_use]
    fn write_into(self, opts: &mut [u8]) -> bool {
        let Some((mss_buf, rest)) = opts.split_at_mut_checked(TcpOptionMss::LEN) else {
            return false;
        };
        let Ok(mss_opt) = TcpOptionMss::mut_from_bytes(mss_buf) else {
            return false;
        };
        mss_opt.kind = option_kind::MSS;
        mss_opt.len = TcpOptionMss::LEN as u8;
        mss_opt.mss.set(self.mss);
        if let Some(ws) = self.wscale {
            let Some((nop, ws_buf)) = rest.split_first_mut() else {
                return false;
            };
            *nop = option_kind::NOP;
            let Ok(ws_opt) = TcpOptionWindowScale::mut_from_bytes(ws_buf) else {
                return false;
            };
            ws_opt.kind = option_kind::WS;
            ws_opt.len = TcpOptionWindowScale::LEN as u8;
            ws_opt.shift = ws.shift();
        }
        true
    }
}
