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

use std::collections::HashMap;

use bytes::Bytes;
use netsim_packets::{
    HwsimAttrEnum, HwsimCmd, HwsimMsg, HwsimMsgHdr, MacAddress, NLA_F_NESTED, NLA_TYPE_MASK,
    NlAttrHdr, NlMsgHdr, nla_align,
};
use tracing::debug;
use zerocopy::{FromBytes, IntoBytes};

use crate::{
    ftm::{PICOSECONDS_PER_SECOND, SPEED_OF_LIGHT, calculate_distance},
    medium::types::Station,
    types::Position,
};

const MM_PER_METER: f64 = 1_000.0;
// -50 dBm encoded in 0.5 dBm units per nl80211_peer_measurement_ftm_resp.
const DEFAULT_RSSI_HALF_DBM: i32 = -100;
const LOSSLESS_FTMR_COUNT: u32 = 1;

const NLA_HDR_LEN: usize = size_of::<NlAttrHdr>();
const MAC_ADDR_LEN: usize = 6;

// Linux include/uapi/linux/nl80211.h PMSR attributes.
const NL80211_ATTR_PEER_MEASUREMENTS: u16 = 273;
const NL80211_PMSR_ATTR_PEERS: u16 = 5;
const NL80211_PMSR_PEER_ATTR_ADDR: u16 = 1;
const NL80211_PMSR_PEER_ATTR_REQ: u16 = 3;
const NL80211_PMSR_PEER_ATTR_RESP: u16 = 4;
const NL80211_PMSR_REQ_ATTR_DATA: u16 = 1;
const NL80211_PMSR_RESP_ATTR_DATA: u16 = 1;
const NL80211_PMSR_RESP_ATTR_STATUS: u16 = 2;
const NL80211_PMSR_RESP_ATTR_FINAL: u16 = 5;
const NL80211_PMSR_TYPE_FTM: u16 = 1;
const NL80211_PMSR_STATUS_SUCCESS: u32 = 0;
const NL80211_PMSR_STATUS_FAILURE: u32 = 3;
const NL80211_PMSR_FTM_FAILURE_NO_RESPONSE: u32 = 1;

// enum nl80211_peer_measurement_ftm_req
const NL80211_PMSR_FTM_REQ_ATTR_NUM_BURSTS_EXP: u16 = 3;
const NL80211_PMSR_FTM_REQ_ATTR_BURST_DURATION: u16 = 5;
const NL80211_PMSR_FTM_REQ_ATTR_FTMS_PER_BURST: u16 = 6;
const NL80211_PMSR_FTM_REQ_ATTR_REQUEST_LCI: u16 = 8;
const NL80211_PMSR_FTM_REQ_ATTR_REQUEST_CIVICLOC: u16 = 9;

// enum nl80211_peer_measurement_ftm_resp
const NL80211_PMSR_FTM_RESP_ATTR_FAIL_REASON: u16 = 1;
const NL80211_PMSR_FTM_RESP_ATTR_NUM_FTMR_ATTEMPTS: u16 = 3;
const NL80211_PMSR_FTM_RESP_ATTR_NUM_FTMR_SUCCESSES: u16 = 4;
const NL80211_PMSR_FTM_RESP_ATTR_NUM_BURSTS_EXP: u16 = 6;
const NL80211_PMSR_FTM_RESP_ATTR_BURST_DURATION: u16 = 7;
const NL80211_PMSR_FTM_RESP_ATTR_FTMS_PER_BURST: u16 = 8;
const NL80211_PMSR_FTM_RESP_ATTR_RSSI_AVG: u16 = 9;
const NL80211_PMSR_FTM_RESP_ATTR_RSSI_SPREAD: u16 = 10;
const NL80211_PMSR_FTM_RESP_ATTR_RTT_AVG: u16 = 13;
const NL80211_PMSR_FTM_RESP_ATTR_RTT_VARIANCE: u16 = 14;
const NL80211_PMSR_FTM_RESP_ATTR_RTT_SPREAD: u16 = 15;
const NL80211_PMSR_FTM_RESP_ATTR_DIST_AVG: u16 = 16;
const NL80211_PMSR_FTM_RESP_ATTR_DIST_VARIANCE: u16 = 17;
const NL80211_PMSR_FTM_RESP_ATTR_DIST_SPREAD: u16 = 18;
const NL80211_PMSR_FTM_RESP_ATTR_LCI: u16 = 19;
const NL80211_PMSR_FTM_RESP_ATTR_CIVICLOC: u16 = 20;

/// Position and radio-enable state for a peer participating in PMSR.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PmsrTarget {
    pub position: Position,
    pub enabled: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PmsrFtmRequest {
    num_bursts_exp: u8,
    burst_duration: u8,
    ftms_per_burst: u8,
    request_lci: bool,
    request_civicloc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PmsrPeerRequest {
    addr: [u8; MAC_ADDR_LEN],
    ftm: PmsrFtmRequest,
}

#[derive(Debug, Clone, Copy)]
struct PmsrPeer<'a> {
    position: Position,
    lci: Option<&'a str>,
    civicloc: Option<&'a str>,
}

struct NlaIter<'a>(&'a [u8]);

impl<'a> Iterator for NlaIter<'a> {
    type Item = Result<(u16, &'a [u8]), ()>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let Ok((hdr, rest)) = NlAttrHdr::ref_from_prefix(self.0) else {
            self.0 = &[];
            return Some(Err(()));
        };
        let len = usize::from(hdr.length());
        let Some(payload) = len.checked_sub(NLA_HDR_LEN).and_then(|plen| rest.get(..plen)) else {
            self.0 = &[];
            return Some(Err(()));
        };
        self.0 = self.0.get(nla_align(len)..).unwrap_or(&[]);
        Some(Ok((hdr.attr_type() & NLA_TYPE_MASK, payload)))
    }
}

fn add_attr(buffer: &mut Vec<u8>, attr_type: u16, data: &[u8]) -> Option<()> {
    let total_len = NLA_HDR_LEN.checked_add(data.len())?;
    let hdr = NlAttrHdr::new(u16::try_from(total_len).ok()?, attr_type);
    buffer.extend_from_slice(hdr.as_bytes());
    buffer.extend_from_slice(data);
    let pad = nla_align(total_len).saturating_sub(total_len);
    buffer.resize(buffer.len().checked_add(pad)?, 0);
    Some(())
}

fn add_u32(buffer: &mut Vec<u8>, attr_type: u16, val: u32) -> Option<()> {
    add_attr(buffer, attr_type, &val.to_le_bytes())
}

fn add_nla_string(buffer: &mut Vec<u8>, attr_type: u16, value: &str) -> Option<()> {
    // Match kernel NLA_STRING / wmediumd nla_put_string: raw NUL-terminated string.
    let prefix = value.split('\0').next().unwrap_or("");
    if prefix.is_empty() {
        return Some(());
    }
    add_attr(buffer, attr_type, &[prefix.as_bytes(), &[0]].concat())
}

fn add_nested(
    buffer: &mut Vec<u8>,
    attr_type: u16,
    build: impl FnOnce(&mut Vec<u8>) -> Option<()>,
) -> Option<()> {
    let mut nested = Vec::new();
    build(&mut nested)?;
    add_attr(buffer, attr_type | NLA_F_NESTED, &nested)
}

fn parse_ftm_request(buf: &[u8]) -> Option<PmsrFtmRequest> {
    let mut ftm = PmsrFtmRequest::default();
    let one_byte = |p: &[u8]| <[u8; 1]>::try_from(p).ok().map(|[v]| v);
    for entry in NlaIter(buf) {
        let (attr_type, payload) = entry.ok()?;
        match attr_type {
            NL80211_PMSR_FTM_REQ_ATTR_NUM_BURSTS_EXP => ftm.num_bursts_exp = one_byte(payload)?,
            NL80211_PMSR_FTM_REQ_ATTR_BURST_DURATION => ftm.burst_duration = one_byte(payload)?,
            NL80211_PMSR_FTM_REQ_ATTR_FTMS_PER_BURST => ftm.ftms_per_burst = one_byte(payload)?,
            NL80211_PMSR_FTM_REQ_ATTR_REQUEST_LCI => ftm.request_lci = true,
            NL80211_PMSR_FTM_REQ_ATTR_REQUEST_CIVICLOC => ftm.request_civicloc = true,
            _ => {}
        }
    }
    Some(ftm)
}

fn parse_peer_request(buf: &[u8]) -> Option<PmsrPeerRequest> {
    let (mut addr, mut ftm) = (None, None);
    for entry in NlaIter(buf) {
        match entry.ok()? {
            (NL80211_PMSR_PEER_ATTR_ADDR, p) => {
                addr = Some(<[u8; MAC_ADDR_LEN]>::try_from(p).ok()?);
            }
            (NL80211_PMSR_PEER_ATTR_REQ, p) => {
                for req_entry in NlaIter(p) {
                    if let (NL80211_PMSR_REQ_ATTR_DATA, rp) = req_entry.ok()? {
                        for data_entry in NlaIter(rp) {
                            let (NL80211_PMSR_TYPE_FTM, dp) = data_entry.ok()? else { return None };
                            ftm = Some(parse_ftm_request(dp)?);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Some(PmsrPeerRequest { addr: addr?, ftm: ftm? })
}

fn parse_top_level(attrs: &[u8]) -> Option<([u8; MAC_ADDR_LEN], Option<&[u8]>)> {
    let (mut transmitter, mut pmsr_req_payload) = (None, None);
    for entry in NlaIter(attrs) {
        let (attr_type, payload) = entry.ok()?;
        if attr_type == HwsimAttrEnum::AddrTransmitter as u16 {
            transmitter = Some(<[u8; MAC_ADDR_LEN]>::try_from(payload).ok()?);
        } else if attr_type == HwsimAttrEnum::PmsrRequest as u16 {
            pmsr_req_payload = Some(payload);
        }
    }
    Some((transmitter?, pmsr_req_payload))
}

fn parse_pmsr_peers(pmsr_req_payload: &[u8]) -> Option<Vec<PmsrPeerRequest>> {
    let mut peers = Vec::new();
    for entry in NlaIter(pmsr_req_payload) {
        if let (NL80211_ATTR_PEER_MEASUREMENTS, payload) = entry.ok()? {
            for pmsr_entry in NlaIter(payload) {
                if let (NL80211_PMSR_ATTR_PEERS, peer_payload) = pmsr_entry.ok()? {
                    peers.push(parse_peer_request(peer_payload)?);
                }
            }
        }
    }
    (!peers.is_empty()).then_some(peers)
}

fn distance_to_rtt_and_mm(p1: &Position, p2: &Position) -> Option<(u64, u64)> {
    let dist_m = calculate_distance(p1, p2);
    let rtt_ps = (dist_m / SPEED_OF_LIGHT) * 2.0 * PICOSECONDS_PER_SECOND;
    let dist_mm = dist_m * MM_PER_METER;
    // Linux cfg80211_pmsr_ftm_result and wpa_supplicant treat RTT_AVG/DIST_AVG as signed s64;
    // i64::MAX as f64 is exact 2^63, so strict `<` guarantees the rounded value fits in i64.
    let max_s64 = i64::MAX as f64;
    if !rtt_ps.is_finite() || !dist_mm.is_finite() || rtt_ps >= max_s64 || dist_mm >= max_s64 {
        return None;
    }
    Some((rtt_ps.round() as u64, dist_mm.round() as u64))
}

fn encode_ftm_success(
    buf: &mut Vec<u8>,
    req: &PmsrFtmRequest,
    peer: &PmsrPeer<'_>,
    rtt_ps: u64,
    dist_mm: u64,
) -> Option<()> {
    add_u32(buf, NL80211_PMSR_FTM_RESP_ATTR_NUM_FTMR_ATTEMPTS, LOSSLESS_FTMR_COUNT)?;
    add_u32(buf, NL80211_PMSR_FTM_RESP_ATTR_NUM_FTMR_SUCCESSES, LOSSLESS_FTMR_COUNT)?;
    add_attr(buf, NL80211_PMSR_FTM_RESP_ATTR_NUM_BURSTS_EXP, &[req.num_bursts_exp])?;
    add_attr(buf, NL80211_PMSR_FTM_RESP_ATTR_BURST_DURATION, &[req.burst_duration])?;
    add_attr(buf, NL80211_PMSR_FTM_RESP_ATTR_FTMS_PER_BURST, &[req.ftms_per_burst])?;
    add_attr(buf, NL80211_PMSR_FTM_RESP_ATTR_RSSI_AVG, &DEFAULT_RSSI_HALF_DBM.to_le_bytes())?;
    add_attr(buf, NL80211_PMSR_FTM_RESP_ATTR_RSSI_SPREAD, &0i32.to_le_bytes())?;
    for (ty, v) in [
        (NL80211_PMSR_FTM_RESP_ATTR_RTT_AVG, rtt_ps),
        (NL80211_PMSR_FTM_RESP_ATTR_RTT_VARIANCE, 0),
        (NL80211_PMSR_FTM_RESP_ATTR_RTT_SPREAD, 0),
        (NL80211_PMSR_FTM_RESP_ATTR_DIST_AVG, dist_mm),
        (NL80211_PMSR_FTM_RESP_ATTR_DIST_VARIANCE, 0),
        (NL80211_PMSR_FTM_RESP_ATTR_DIST_SPREAD, 0),
    ] {
        add_attr(buf, ty, &v.to_le_bytes())?;
    }
    if let Some(s) = peer.lci.filter(|_| req.request_lci) {
        add_nla_string(buf, NL80211_PMSR_FTM_RESP_ATTR_LCI, s)?;
    }
    if let Some(s) = peer.civicloc.filter(|_| req.request_civicloc) {
        add_nla_string(buf, NL80211_PMSR_FTM_RESP_ATTR_CIVICLOC, s)?;
    }
    Some(())
}

fn encode_peer_result(
    buf: &mut Vec<u8>,
    peer_req: &PmsrPeerRequest,
    peer_info: Option<PmsrPeer<'_>>,
    initiator_pos: Option<&Position>,
) -> Option<()> {
    add_attr(buf, NL80211_PMSR_PEER_ATTR_ADDR, &peer_req.addr)?;
    add_nested(buf, NL80211_PMSR_PEER_ATTR_RESP, |resp_buf| {
        let measured = initiator_pos.zip(peer_info).and_then(|(init_pos, peer)| {
            let (rtt_ps, dist_mm) = distance_to_rtt_and_mm(init_pos, &peer.position)?;
            Some((peer, rtt_ps, dist_mm))
        });

        let status = match measured {
            Some(_) => NL80211_PMSR_STATUS_SUCCESS,
            None => NL80211_PMSR_STATUS_FAILURE,
        };
        add_u32(resp_buf, NL80211_PMSR_RESP_ATTR_STATUS, status)?;
        add_attr(resp_buf, NL80211_PMSR_RESP_ATTR_FINAL, &[])?;

        add_nested(resp_buf, NL80211_PMSR_RESP_ATTR_DATA, |data_buf| {
            add_nested(data_buf, NL80211_PMSR_TYPE_FTM, |ftm_buf| match measured {
                Some((peer, rtt_ps, dist_mm)) => {
                    encode_ftm_success(ftm_buf, &peer_req.ftm, &peer, rtt_ps, dist_mm)
                }
                None => add_u32(
                    ftm_buf,
                    NL80211_PMSR_FTM_RESP_ATTR_FAIL_REASON,
                    NL80211_PMSR_FTM_FAILURE_NO_RESPONSE,
                ),
            })
        })
    })
}

fn build_pmsr_report<'a>(
    msg: &HwsimMsg,
    initiator_pos: Option<&Position>,
    transmitter: [u8; MAC_ADDR_LEN],
    peers: &[PmsrPeerRequest],
    mut lookup_peer: impl FnMut([u8; MAC_ADDR_LEN]) -> Option<PmsrPeer<'a>>,
) -> Option<Bytes> {
    let mut payload = Vec::new();
    add_attr(&mut payload, HwsimAttrEnum::AddrTransmitter as u16, &transmitter)?;
    add_nested(&mut payload, HwsimAttrEnum::PmsrResult as u16, |result_buf| {
        add_nested(result_buf, NL80211_PMSR_ATTR_PEERS, |peers_buf| {
            for (idx, peer_req) in peers.iter().enumerate() {
                let peer_idx = u16::try_from(idx.checked_add(1)?).ok()?;
                let peer_info = lookup_peer(peer_req.addr);
                add_nested(peers_buf, peer_idx, |peer_buf| {
                    encode_peer_result(peer_buf, peer_req, peer_info, initiator_pos)
                })?;
            }
            Some(())
        })
    })?;

    let total_len = NlMsgHdr::SIZE.checked_add(HwsimMsgHdr::SIZE)?.checked_add(payload.len())?;
    let nl_hdr = NlMsgHdr { nlmsg_len: u32::try_from(total_len).ok()?, ..msg.nl_hdr };
    let hwsim_hdr = HwsimMsgHdr { hwsim_cmd: HwsimCmd::ReportPmsr, reserved: 0, ..msg.hwsim_hdr };
    HwsimMsg { nl_hdr, hwsim_hdr, attributes: payload }.encode_to_vec().ok().map(Bytes::from)
}

pub fn handle_start_pmsr(
    msg: &HwsimMsg,
    initiator_id: u32,
    lookup_target: impl Fn(u32) -> Option<PmsrTarget>,
    stations: &HashMap<MacAddress, Station>,
) -> Option<Bytes> {
    debug!("Received HWSIM_CMD_START_PMSR from client {initiator_id}");

    let Some((transmitter, pmsr_req_payload)) = parse_top_level(&msg.attributes) else {
        debug!("Ignoring malformed HWSIM_CMD_START_PMSR from client {initiator_id}");
        return None;
    };

    // Always reply with REPORT_PMSR when AddrTransmitter is known so mac80211_hwsim
    // clears data->pmsr_request instead of stalling subsequent requests with -EBUSY.
    let empty_report = || build_pmsr_report(msg, None, transmitter, &[], |_| None);

    let Some(peers) = pmsr_req_payload.and_then(parse_pmsr_peers) else {
        debug!("Rejected PMSR from client {initiator_id}; sending empty report");
        return empty_report();
    };

    let initiator_pos = lookup_target(initiator_id).filter(|t| t.enabled).map(|t| t.position);

    let enabled_peer = |s: &Station| {
        if s.client_id == initiator_id {
            None
        } else {
            lookup_target(s.client_id).filter(|t| t.enabled)
        }
    };

    build_pmsr_report(msg, initiator_pos.as_ref(), transmitter, &peers, |peer_mac| {
        let peer_mac = MacAddress::from(peer_mac);
        let responder = match stations.get(&peer_mac) {
            Some(station) => enabled_peer(station)?,
            None => {
                stations
                    .values()
                    .filter(|s| s.hwsim_addr == peer_mac)
                    .filter_map(|s| enabled_peer(s).map(|target| (s.client_id, target)))
                    .min_by_key(|(id, _)| *id)?
                    .1
            }
        };
        Some(PmsrPeer { position: responder.position, lci: None, civicloc: None })
    })
    .or_else(|| {
        debug!("Oversized PMSR report for client {initiator_id}; sending empty report");
        empty_report()
    })
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    pub const STATUS_SUCCESS: u32 = NL80211_PMSR_STATUS_SUCCESS;

    pub(super) type AttrList = Vec<(u16, Vec<u8>)>;

    #[derive(Debug, PartialEq, Eq)]
    pub struct DecodedPmsrPeer {
        pub addr: [u8; 6],
        pub status: u32,
        pub is_final: bool,
        pub dist_mm: Option<u64>,
        pub rtt_ps: Option<u64>,
    }

    pub(super) fn collect_attrs(buf: &[u8]) -> AttrList {
        NlaIter(buf).map(|e| e.expect("valid NLA")).map(|(ty, p)| (ty, p.to_vec())).collect()
    }

    pub(super) fn find_attr(attrs: &[(u16, Vec<u8>)], ty: u16) -> Option<&[u8]> {
        attrs.iter().find(|(t, _)| *t == ty).map(|(_, v)| v.as_slice())
    }

    pub(super) fn encode_pmsr_frame(hwsim_cmd: HwsimCmd, attrs: Vec<u8>) -> Bytes {
        let nlmsg_len = u32::try_from(NlMsgHdr::SIZE + HwsimMsgHdr::SIZE + attrs.len()).unwrap();
        let nl_hdr =
            NlMsgHdr { nlmsg_len, nlmsg_type: 0, nlmsg_flags: 0, nlmsg_seq: 0, nlmsg_pid: 0 };
        let hwsim_hdr = HwsimMsgHdr { hwsim_cmd, hwsim_version: 1, reserved: 0 };
        Bytes::from(HwsimMsg { nl_hdr, hwsim_hdr, attributes: attrs }.encode_to_vec().unwrap())
    }

    pub(super) fn wrap_pmsr_peers(
        tx: [u8; 6],
        build_peers: impl FnOnce(&mut Vec<u8>) -> Option<()>,
    ) -> Bytes {
        let mut attrs = Vec::new();
        add_attr(&mut attrs, HwsimAttrEnum::AddrTransmitter as u16, &tx).unwrap();
        add_nested(&mut attrs, HwsimAttrEnum::PmsrRequest as u16, |req| {
            add_nested(req, NL80211_ATTR_PEER_MEASUREMENTS, build_peers)
        })
        .unwrap();
        encode_pmsr_frame(HwsimCmd::StartPmsr, attrs)
    }

    fn encode_ftm_req(buf: &mut Vec<u8>, ftm: PmsrFtmRequest) -> Option<()> {
        add_attr(buf, NL80211_PMSR_FTM_REQ_ATTR_NUM_BURSTS_EXP, &[ftm.num_bursts_exp])?;
        add_attr(buf, NL80211_PMSR_FTM_REQ_ATTR_BURST_DURATION, &[ftm.burst_duration])?;
        add_attr(buf, NL80211_PMSR_FTM_REQ_ATTR_FTMS_PER_BURST, &[ftm.ftms_per_burst])?;
        if ftm.request_lci {
            add_attr(buf, NL80211_PMSR_FTM_REQ_ATTR_REQUEST_LCI, &[])?;
        }
        if ftm.request_civicloc {
            add_attr(buf, NL80211_PMSR_FTM_REQ_ATTR_REQUEST_CIVICLOC, &[])?;
        }
        Some(())
    }

    pub(super) fn build_start_pmsr_peers(tx: [u8; 6], peers: &[PmsrPeerRequest]) -> Bytes {
        wrap_pmsr_peers(tx, |pmsr| {
            for peer in peers {
                add_nested(pmsr, NL80211_PMSR_ATTR_PEERS, |p| {
                    add_attr(p, NL80211_PMSR_PEER_ATTR_ADDR, &peer.addr)?;
                    add_nested(p, NL80211_PMSR_PEER_ATTR_REQ, |pr| {
                        add_nested(pr, NL80211_PMSR_REQ_ATTR_DATA, |d| {
                            add_nested(d, NL80211_PMSR_TYPE_FTM, |f| encode_ftm_req(f, peer.ftm))
                        })
                    })
                })?;
            }
            Some(())
        })
    }

    pub(super) fn decode_report_attrs(msg: &HwsimMsg) -> (AttrList, AttrList) {
        let top = collect_attrs(&msg.attributes);
        let res = collect_attrs(find_attr(&top, HwsimAttrEnum::PmsrResult as u16).unwrap());
        let peers = collect_attrs(find_attr(&res, NL80211_PMSR_ATTR_PEERS).unwrap());
        (top, peers)
    }

    pub(super) fn decode_peer_ftm(peer_payload: &[u8]) -> (AttrList, AttrList, AttrList) {
        let peer = collect_attrs(peer_payload);
        let resp = collect_attrs(find_attr(&peer, NL80211_PMSR_PEER_ATTR_RESP).unwrap());
        let data = collect_attrs(find_attr(&resp, NL80211_PMSR_RESP_ATTR_DATA).unwrap());
        // NL80211_PMSR_TYPE_FTM sits directly inside DATA with no extra nesting.
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].0, NL80211_PMSR_TYPE_FTM);
        (peer, resp, collect_attrs(&data[0].1))
    }

    pub fn build_abort_pmsr_bytes(tx: [u8; 6]) -> Bytes {
        let mut attrs = Vec::new();
        add_attr(&mut attrs, HwsimAttrEnum::AddrTransmitter as u16, &tx).unwrap();
        encode_pmsr_frame(HwsimCmd::AbortPmsr, attrs)
    }

    pub fn build_start_pmsr_bytes(tx: [u8; 6], addr: [u8; 6]) -> Bytes {
        build_start_pmsr_peers(tx, &[PmsrPeerRequest { addr, ftm: PmsrFtmRequest::default() }])
    }

    pub fn decode_report_pmsr_single_peer(msg: &HwsimMsg) -> ([u8; 6], DecodedPmsrPeer) {
        let (top, peers) = decode_report_attrs(msg);
        assert_eq!(peers.len(), 1);
        let (peer, resp, ftm) = decode_peer_ftm(&peers[0].1);
        fn req(a: &AttrList, ty: u16) -> &[u8] {
            find_attr(a, ty).unwrap()
        }
        let u64_of = |ty| find_attr(&ftm, ty).map(|b| u64::from_le_bytes(b.try_into().unwrap()));
        (
            req(&top, HwsimAttrEnum::AddrTransmitter as u16).try_into().unwrap(),
            DecodedPmsrPeer {
                addr: req(&peer, NL80211_PMSR_PEER_ATTR_ADDR).try_into().unwrap(),
                status: u32::from_le_bytes(
                    req(&resp, NL80211_PMSR_RESP_ATTR_STATUS).try_into().unwrap(),
                ),
                is_final: find_attr(&resp, NL80211_PMSR_RESP_ATTR_FINAL) == Some(&[][..]),
                dist_mm: u64_of(NL80211_PMSR_FTM_RESP_ATTR_DIST_AVG),
                rtt_ps: u64_of(NL80211_PMSR_FTM_RESP_ATTR_RTT_AVG),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    const INIT_ID: u32 = 1;
    const INIT_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    const RESP_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
    const RAND_MAC: [u8; 6] = [0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02];
    const PEER2_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x03];
    const UNK_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];

    fn target_map(entries: &[(u32, Position, bool)]) -> HashMap<u32, PmsrTarget> {
        entries
            .iter()
            .map(|&(id, position, enabled)| (id, PmsrTarget { position, enabled }))
            .collect()
    }

    fn station_map(entries: &[(u32, [u8; 6], [u8; 6])]) -> HashMap<MacAddress, Station> {
        entries.iter().map(|&(id, a, h)| (a.into(), Station::new(id, a.into(), h.into()))).collect()
    }

    fn pos_x(x: f32) -> Position {
        Position { x, y: 0.0, z: 0.0 }
    }

    fn start_msg(peers: &[PmsrPeerRequest]) -> HwsimMsg {
        HwsimMsg::decode_full(&build_start_pmsr_peers(INIT_MAC, peers)).unwrap()
    }

    fn decode_peers(raw: &[u8]) -> (HwsimMsg, AttrList, AttrList) {
        assert_eq!(u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize, raw.len());
        let resp_msg = HwsimMsg::decode_full(raw).unwrap();
        let (top, peers) = decode_report_attrs(&resp_msg);
        (resp_msg, top, peers)
    }

    fn assert_attr(attrs: &AttrList, ty: u16, expected: &[u8]) {
        assert_eq!(find_attr(attrs, ty), Some(expected));
    }

    fn assert_u32(attrs: &AttrList, ty: u16, expected: u32) {
        assert_attr(attrs, ty, &expected.to_le_bytes());
    }

    fn assert_peer_no_response(peer_payload: &[u8]) {
        let (_, resp, ftm) = decode_peer_ftm(peer_payload);
        assert_u32(&resp, NL80211_PMSR_RESP_ATTR_STATUS, NL80211_PMSR_STATUS_FAILURE);
        let fail = NL80211_PMSR_FTM_FAILURE_NO_RESPONSE;
        assert_u32(&ftm, NL80211_PMSR_FTM_RESP_ATTR_FAIL_REASON, fail);
    }

    #[test]
    fn test_handle_start_pmsr_kernel_layout_and_3d_distance() {
        // 3D Pythagorean quadruple: sqrt(3^2 + 4^2 + 12^2) = 13.0 m.
        let p2 = Position { x: 3.0, y: 4.0, z: 12.0 };
        let targets = target_map(&[(1, Position::default(), true), (2, p2, true)]);
        let stations = station_map(&[(2, RESP_MAC, RESP_MAC)]);
        let mut ftm =
            PmsrFtmRequest { num_bursts_exp: 1, burst_duration: 15, ..Default::default() };
        ftm.ftms_per_burst = 8;
        let msg = start_msg(&[PmsrPeerRequest { addr: RESP_MAC, ftm }]);
        let resp_bytes =
            handle_start_pmsr(&msg, INIT_ID, |id| targets.get(&id).copied(), &stations)
                .expect("PMSR");
        let (resp_msg, top, peers) = decode_peers(&resp_bytes);
        assert_eq!(resp_msg.hwsim_hdr.hwsim_cmd, HwsimCmd::ReportPmsr);
        assert_eq!(resp_msg.hwsim_hdr.hwsim_version, 1);
        assert_attr(&top, HwsimAttrEnum::AddrTransmitter as u16, &INIT_MAC);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].0, 1);

        let (peer, resp, ftm) = decode_peer_ftm(&peers[0].1);
        assert_attr(&peer, NL80211_PMSR_PEER_ATTR_ADDR, &RESP_MAC);
        assert_u32(&resp, NL80211_PMSR_RESP_ATTR_STATUS, NL80211_PMSR_STATUS_SUCCESS);
        assert_attr(&resp, NL80211_PMSR_RESP_ATTR_FINAL, &[]);
        // 13.0 m round-trip at c = 299,792,458 m/s is 86,727 ps.
        for (ty, val) in [
            (NL80211_PMSR_FTM_RESP_ATTR_NUM_FTMR_ATTEMPTS, 1u32.to_le_bytes().as_slice()),
            (NL80211_PMSR_FTM_RESP_ATTR_NUM_FTMR_SUCCESSES, &1u32.to_le_bytes()),
            (NL80211_PMSR_FTM_RESP_ATTR_NUM_BURSTS_EXP, &[1u8]),
            (NL80211_PMSR_FTM_RESP_ATTR_BURST_DURATION, &[15u8]),
            (NL80211_PMSR_FTM_RESP_ATTR_FTMS_PER_BURST, &[8u8]),
            (NL80211_PMSR_FTM_RESP_ATTR_RSSI_AVG, &(-100i32).to_le_bytes()),
            (NL80211_PMSR_FTM_RESP_ATTR_DIST_AVG, &13_000u64.to_le_bytes()),
            (NL80211_PMSR_FTM_RESP_ATTR_RTT_AVG, &86_727u64.to_le_bytes()),
        ] {
            assert_attr(&ftm, ty, val);
        }
        assert!(find_attr(&ftm, NL80211_PMSR_FTM_RESP_ATTR_LCI).is_none());
        assert!(find_attr(&ftm, NL80211_PMSR_FTM_RESP_ATTR_CIVICLOC).is_none());
    }

    #[test]
    fn test_build_pmsr_report_lci_and_civicloc_nul_terminated_only_when_requested() {
        let both =
            PmsrFtmRequest { request_lci: true, request_civicloc: true, ..Default::default() };
        let peers_req = [
            PmsrPeerRequest { addr: RESP_MAC, ftm: both },
            PmsrPeerRequest { addr: PEER2_MAC, ftm: PmsrFtmRequest::default() },
            PmsrPeerRequest { addr: UNK_MAC, ftm: both },
        ];
        let msg = start_msg(&peers_req);
        let resp = build_pmsr_report(&msg, Some(&Position::default()), INIT_MAC, &peers_req, |m| {
            let (lci, civic) =
                if m == UNK_MAC { ("\0hidden", "") } else { ("01020304", "US-CA-MTV") };
            Some(PmsrPeer { position: pos_x(5.0), lci: Some(lci), civicloc: Some(civic) })
        })
        .unwrap();
        let (_, _, peers) = decode_peers(&resp);
        assert_eq!(peers.len(), 3);
        // Peer 0 gets NUL-terminated strings; unrequested/leading-NUL/empty peers omit both.
        for (idx, (lci, civic)) in [
            (0, (Some(&b"01020304\0"[..]), Some(&b"US-CA-MTV\0"[..]))),
            (1, (None, None)),
            (2, (None, None)),
        ] {
            let (_, _, ftm) = decode_peer_ftm(&peers[idx].1);
            assert_eq!(find_attr(&ftm, NL80211_PMSR_FTM_RESP_ATTR_LCI), lci);
            assert_eq!(find_attr(&ftm, NL80211_PMSR_FTM_RESP_ATTR_CIVICLOC), civic);
        }
    }

    #[test]
    fn test_handle_start_pmsr_multi_peer_mixed_success_and_failure() {
        let targets =
            target_map(&[(1, pos_x(0.0), true), (2, pos_x(10.0), true), (3, pos_x(20.0), false)]);
        // Shared hwsim_addr RESP_MAC verifies fallback skips self and disabled stations.
        let stations = station_map(&[
            (1, INIT_MAC, RESP_MAC),
            (2, RAND_MAC, RESP_MAC),
            (3, PEER2_MAC, RESP_MAC),
        ]);
        let reqs = [RESP_MAC, UNK_MAC, PEER2_MAC, INIT_MAC]
            .map(|addr| PmsrPeerRequest { addr, ftm: PmsrFtmRequest::default() });
        let resp = handle_start_pmsr(
            &start_msg(&reqs),
            INIT_ID,
            |id| targets.get(&id).copied(),
            &stations,
        )
        .expect("PMSR");
        let (_, _, peers) = decode_peers(&resp);
        assert_eq!(peers.len(), 4);
        let (_, p1_resp, p1_ftm) = decode_peer_ftm(&peers[0].1);
        assert_u32(&p1_resp, NL80211_PMSR_RESP_ATTR_STATUS, NL80211_PMSR_STATUS_SUCCESS);
        assert_attr(&p1_ftm, NL80211_PMSR_FTM_RESP_ATTR_DIST_AVG, &10_000u64.to_le_bytes());
        for (_, p) in &peers[1..] {
            assert_peer_no_response(p);
        }
    }

    #[test]
    fn test_handle_start_pmsr_disabled_non_finite_and_overflow_report_failure() {
        let cases = [
            ("disabled initiator", false, pos_x(10.0)),
            ("NaN", true, pos_x(f32::NAN)),
            ("INFINITY", true, pos_x(f32::INFINITY)),
            // ~1.5e15 m yields RTT ~1.0e19 ps >= i64::MAX (9.22e18).
            ("s64 overflow", true, pos_x(1.5e15_f32)),
        ];
        let stations = station_map(&[(2, RESP_MAC, RESP_MAC)]);
        let msg = start_msg(&[PmsrPeerRequest { addr: RESP_MAC, ftm: PmsrFtmRequest::default() }]);
        for (label, init_enabled, responder_pos) in cases {
            let targets = target_map(&[(1, pos_x(0.0), init_enabled), (2, responder_pos, true)]);
            let resp = handle_start_pmsr(&msg, INIT_ID, |id| targets.get(&id).copied(), &stations)
                .unwrap_or_else(|| panic!("expected failure report for {label}"));
            let (_, _, peers) = decode_peers(&resp);
            assert_peer_no_response(&peers[0].1);
        }
    }

    #[test]
    fn test_handle_start_pmsr_rejects_malformed_and_unsupported_requests() {
        let targets = target_map(&[(1, Position::default(), true)]);
        let stations = HashMap::new();
        for (case, attrs) in [
            ("empty attributes", &[][..]),
            ("nla_len shorter than header", &[0x02, 0x00, 0x02, 0x00]),
            ("nla_len past buffer end", &[20, 0, 2, 0, 1, 2, 3, 4]),
        ] {
            let raw = encode_pmsr_frame(HwsimCmd::StartPmsr, attrs.to_vec());
            let msg = HwsimMsg::decode_full(&raw).unwrap();
            assert!(
                handle_start_pmsr(&msg, INIT_ID, |id| targets.get(&id).copied(), &stations)
                    .is_none(),
                "case: {case}"
            );
        }

        // Valid AddrTransmitter with missing FTM or unsupported type returns empty REPORT_PMSR
        // so mac80211_hwsim clears data->pmsr_request without synthesizing an FTM result.
        for unsupported_type in [false, true] {
            let raw = wrap_pmsr_peers(INIT_MAC, |pmsr| {
                add_nested(pmsr, NL80211_PMSR_ATTR_PEERS, |peer| {
                    add_attr(peer, NL80211_PMSR_PEER_ATTR_ADDR, &RESP_MAC)?;
                    if unsupported_type {
                        add_nested(peer, NL80211_PMSR_PEER_ATTR_REQ, |pr| {
                            add_nested(pr, NL80211_PMSR_REQ_ATTR_DATA, |d| {
                                add_nested(d, NL80211_PMSR_TYPE_FTM + 1, |_| Some(()))
                            })
                        })?;
                    }
                    Some(())
                })
            });
            let msg = HwsimMsg::decode_full(&raw).unwrap();
            let resp = handle_start_pmsr(&msg, INIT_ID, |id| targets.get(&id).copied(), &stations)
                .expect("empty REPORT");
            let (resp_msg, top, peers) = decode_peers(&resp);
            assert_eq!(resp_msg.hwsim_hdr.hwsim_cmd, HwsimCmd::ReportPmsr);
            assert_attr(&top, HwsimAttrEnum::AddrTransmitter as u16, &INIT_MAC);
            assert!(peers.is_empty());
        }
    }
}
