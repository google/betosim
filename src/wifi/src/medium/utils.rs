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

use netsim_packets::{
    HwsimAttrSet, HwsimCmd, HwsimFrame, HwsimMsg, HwsimMsgHdr, Ieee80211, MacAddress, NlMsgHdr,
    TxRate, TxRateFlag,
};

use crate::error::{WifiError, WifiResult};

const RX_RATE: u32 = 1;
const DEFAULT_SIGNAL_DBM: i32 = -50;
const SIGNAL: u32 = DEFAULT_SIGNAL_DBM as u32;
const NL_MSG_HDR_LEN: usize = 16;
const NLMSG_MIN_TYPE: u16 = 0x10;
const NL_AUTO_SEQ: u16 = 0;
const NL_AUTO_PORT: u32 = 0;
const HWSIM_TX_STAT_ACK: u32 = 1 << 2;
// Linux `struct hwsim_tx_rate` uses `s8` `idx = -1` (0xff) for unused slots,
// and `mac80211` clears `count` to 0 (`struct ieee80211_tx_rate`).
const UNUSED_TX_RATE: TxRate = TxRate { idx: (-1i8).cast_unsigned(), count: 0 };

pub(super) fn create_hwsim_msg_with_attrs(
    frame: &HwsimFrame,
    ieee80211: &Ieee80211,
    dest_hwsim_addr: &MacAddress,
    freq_override: Option<u32>,
    signal_dbm: i32,
) -> WifiResult<HwsimMsg> {
    let attrs = &frame.attrs;
    let frame_bytes = ieee80211.as_bytes();

    let hwsim_msg = construct_hwsim_msg(
        &dest_hwsim_addr.bytes,
        frame_bytes,
        None, // Legacy did not include transmitter for RX frames
        freq_override.or(attrs.freq),
        Some(attrs.rx_rate_idx.unwrap_or(RX_RATE)),
        Some(signal_dbm.cast_unsigned()),
        attrs.flags,
        None, // Do not echo the TX cookie to the RX path
        attrs.tx_info.as_deref(),
        attrs.tx_info_flags.as_deref(),
        frame.hwsim_msg.nl_hdr.nlmsg_flags,
    )?;

    Ok(hwsim_msg)
}

pub(super) fn parse_hwsim_frame(packet: &[u8], client_id: u32) -> WifiResult<HwsimFrame> {
    let hwsim_msg = HwsimMsg::decode_full(packet).map_err(|e| WifiError::Internal(Box::from(e)))?;
    match hwsim_msg.hwsim_hdr.hwsim_cmd {
        HwsimCmd::Frame => {
            let frame = HwsimFrame::parse(&hwsim_msg)
                .map_err(|e| WifiError::Internal(Box::from(e.to_string())))?;
            if frame.transmitter.is_none()
                || frame.flags.is_none()
                || frame.cookie.is_none()
                || frame.tx_info.is_none()
            {
                return Err(WifiError::Internal(Box::from(format!(
                    "Missing Hwsim attributes for incoming packet for client: {client_id}"
                ))));
            }
            let _ = frame.transmitter.ok_or(WifiError::Internal(Box::from(format!(
                "Missing transmitter attribute in frame for client: {client_id}"
            ))))?;
            let _ = frame.flags.ok_or(WifiError::Internal(Box::from(format!(
                "Missing flags attribute in frame for client: {client_id}"
            ))))?;
            let _ = frame.cookie.ok_or(WifiError::Internal(Box::from(format!(
                "Missing cookie attribute in frame for client: {client_id}"
            ))))?;
            Ok(frame)
        }
        _ => Err(WifiError::Internal(Box::from(format!(
            "Another command found {hwsim_msg:?} for client: {client_id}"
        )))),
    }
}

pub fn create_hwsim_msg_from_frame(
    ieee80211: &Ieee80211,
    dest_hwsim_addr: &MacAddress,
    freq: u32,
    transmitter: Option<&MacAddress>,
) -> WifiResult<HwsimMsg> {
    create_hwsim_msg_from_frame_with_signal(
        ieee80211,
        dest_hwsim_addr,
        freq,
        transmitter,
        DEFAULT_SIGNAL_DBM,
    )
}

pub(super) fn create_hwsim_msg_from_frame_with_signal(
    ieee80211: &Ieee80211,
    dest_hwsim_addr: &MacAddress,
    freq: u32,
    transmitter: Option<&MacAddress>,
    signal_dbm: i32,
) -> WifiResult<HwsimMsg> {
    let frame_bytes = ieee80211.as_bytes();
    construct_hwsim_msg(
        &dest_hwsim_addr.bytes,
        frame_bytes,
        transmitter.map(|t| &t.bytes),
        Some(freq),
        Some(RX_RATE),
        Some(signal_dbm.cast_unsigned()),
        Some(0),   // flags
        Some(0),   // cookie
        Some(&[]), // tx_info
        None,      // tx_info_flags
        NL_AUTO_SEQ,
    )
}

#[allow(clippy::too_many_arguments)]
fn construct_hwsim_msg(
    receiver: &[u8; 6],
    frame: &[u8],
    transmitter: Option<&[u8; 6]>,
    freq: Option<u32>,
    rx_rate: Option<u32>,
    signal: Option<u32>,
    flags: Option<u32>,
    cookie: Option<u64>,
    tx_info: Option<&[TxRate]>,
    tx_info_flags: Option<&[TxRateFlag]>,
    nlmsg_flags: u16,
) -> WifiResult<HwsimMsg> {
    let mut builder = HwsimAttrSet::builder();
    builder.receiver(receiver);
    builder.frame(frame);
    if let Some(tx) = transmitter {
        builder.transmitter(tx);
    }
    if let Some(r) = rx_rate {
        builder.rx_rate(r);
    }
    if let Some(s) = signal {
        builder.signal(s);
    }
    if let Some(f) = freq {
        builder.freq(f);
    }
    if let Some(f) = flags {
        builder.flags(f);
    }
    if let Some(c) = cookie {
        builder.cookie(c);
    }
    if let Some(t) = tx_info {
        builder.tx_info(t);
    }
    if let Some(t) = tx_info_flags {
        builder.tx_info_flags(t);
    }

    let attributes =
        builder.build().map_err(|e| WifiError::Internal(Box::from(e.to_string())))?.attributes;
    let hwsim_hdr = HwsimMsgHdr { hwsim_cmd: HwsimCmd::Frame, hwsim_version: 0, reserved: 0 };
    let nlmsg_len = (NL_MSG_HDR_LEN + hwsim_hdr.encoded_len() as usize + attributes.len()) as u32;
    let nl_hdr = NlMsgHdr {
        nlmsg_len,
        nlmsg_type: NLMSG_MIN_TYPE,
        nlmsg_flags,
        nlmsg_seq: NL_AUTO_PORT,
        nlmsg_pid: 0,
    };
    Ok(HwsimMsg { nl_hdr, hwsim_hdr, attributes })
}

pub(super) fn build_tx_info(hwsim_msg: &HwsimMsg, acked: bool) -> WifiResult<HwsimMsg> {
    let attrs = HwsimAttrSet::parse(&hwsim_msg.attributes)
        .map_err(|e| WifiError::Internal(Box::from(e.to_string())))?;

    let hwsim_hdr = &hwsim_msg.hwsim_hdr;
    let nl_hdr = &hwsim_msg.nl_hdr;
    let mut new_attr_builder = HwsimAttrSet::builder();

    let raw_flags =
        attrs.flags.ok_or(WifiError::Internal(Box::from("Missing flags in HwsimAttrSet")))?;
    let tx_flags =
        if acked { raw_flags | HWSIM_TX_STAT_ACK } else { raw_flags & !HWSIM_TX_STAT_ACK };

    let mut tx_info = attrs
        .tx_info
        .ok_or_else(|| WifiError::Internal(Box::from("Missing tx_info in HwsimAttrSet")))?;
    if acked && let Some((first, rest)) = tx_info.split_first_mut() {
        first.count = 1;
        rest.fill(UNUSED_TX_RATE);
    }

    new_attr_builder
        .transmitter(
            &attrs
                .transmitter
                .ok_or(WifiError::Internal(Box::from("Missing transmitter in HwsimAttrSet")))?
                .into(),
        )
        .flags(tx_flags)
        .cookie(
            attrs.cookie.ok_or(WifiError::Internal(Box::from("Missing cookie in HwsimAttrSet")))?,
        )
        .signal(attrs.signal.unwrap_or(SIGNAL))
        .tx_info(tx_info.as_slice());

    let new_attr =
        new_attr_builder.build().map_err(|e| WifiError::Internal(Box::from(e.to_string())))?;
    let nlmsg_len = (NlMsgHdr::SIZE + HwsimMsgHdr::SIZE + new_attr.attributes.len()) as u32;
    let new_hwsim_msg = HwsimMsg {
        attributes: new_attr.attributes,
        hwsim_hdr: HwsimMsgHdr {
            hwsim_cmd: HwsimCmd::TxInfoFrame,
            hwsim_version: 0,
            reserved: hwsim_hdr.reserved,
        },
        nl_hdr: NlMsgHdr {
            nlmsg_len,
            nlmsg_type: NLMSG_MIN_TYPE,
            nlmsg_flags: nl_hdr.nlmsg_flags,
            nlmsg_seq: 0,
            nlmsg_pid: 0,
        },
    };
    Ok(new_hwsim_msg)
}

// mac80211_hwsim_config_mac_nl always populates ADDR_TRANSMITTER (radio)
// and ADDR_RECEIVER (vif/scan).
pub(super) fn parse_mac_addr_attrs(
    cmd: HwsimCmd,
    raw_attrs: &[u8],
    client_id: u32,
) -> WifiResult<(MacAddress, MacAddress)> {
    let attrs = HwsimAttrSet::parse(raw_attrs).map_err(|e| {
        WifiError::Client(Box::from(format!(
            "Invalid HwsimAttrSet in {cmd:?} for client {client_id}: {e}"
        )))
    })?;
    let transmitter = attrs.transmitter.ok_or_else(|| {
        WifiError::Client(Box::from(format!(
            "Missing transmitter attribute in {cmd:?} for client {client_id}"
        )))
    })?;
    let receiver = attrs.receiver.ok_or_else(|| {
        WifiError::Client(Box::from(format!(
            "Missing receiver attribute in {cmd:?} for client {client_id}"
        )))
    })?;
    Ok((transmitter, receiver))
}

/// Converts an uplink 802.11 data frame into an 802.3 Ethernet frame, returning
/// `Ok(None)` for QoS Null Data keep-alives that carry no payload.
pub fn ieee80211_to_ethernet(ieee80211: &Ieee80211) -> WifiResult<Option<Vec<u8>>> {
    if ieee80211.is_qos_nodata() {
        return Ok(None);
    }
    ieee80211.to_ieee8023().map(Some).map_err(|e| {
        let fc = ieee80211.get_fc();
        let ftype = ieee80211.is_data();
        let stype = ieee80211.stype();
        WifiError::Frame(Box::from(format!(
            "802.11-to-Ethernet conversion failed: {e}. Frame (Data: {ftype}), Subtype: {stype}, FC: {fc:#06x}"
        )))
    })
}

#[cfg(test)]
mod tests {
    use netsim_packets::{DataSubType, FrameDirection, FrameType, Ieee80211ToAp};

    use super::*;

    const STA_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x01]);
    const DST_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x01, 0x02]);
    const BSSID: MacAddress = MacAddress::new([0x00, 0x13, 0x10, 0x85, 0xfe, 0x01]);
    const HWSIM_TX_CTL_REQ_TX_STATUS: u32 = 1 << 0;
    const TEST_TX_MAC: [u8; 6] = [0x02, 0x15, 0xb2, 0x00, 0x01, 0x00];
    const TEST_COOKIE: u64 = 42;
    const MULTI_RATE_INPUT: [TxRate; 4] = [
        TxRate { idx: 7, count: 4 },
        TxRate { idx: 5, count: 3 },
        TxRate { idx: 2, count: 2 },
        TxRate { idx: 0xff, count: 0 },
    ];

    fn build_and_expect_tx_info(rates: &[TxRate], flags: u32, acked: bool) -> HwsimAttrSet {
        let msg = construct_hwsim_msg(
            &TEST_TX_MAC,
            &[],
            Some(&TEST_TX_MAC),
            None,
            None,
            None,
            Some(flags),
            Some(TEST_COOKIE),
            Some(rates),
            None,
            0,
        )
        .unwrap();
        let tx_info_msg = build_tx_info(&msg, acked).unwrap();
        assert_eq!(tx_info_msg.hwsim_hdr.hwsim_cmd, HwsimCmd::TxInfoFrame);
        HwsimAttrSet::parse(&tx_info_msg.attributes).unwrap()
    }

    #[test]
    fn test_ieee80211_to_ethernet_data_frame_returns_ethernet() {
        let eth = [&DST_MAC.bytes[..], &STA_MAC.bytes[..], &[0x08, 0x00, 0xaa, 0xbb]].concat();
        let data =
            Ieee80211::from_ieee8023_qos(&eth, BSSID, FrameDirection::ToAp, true, 1).unwrap();
        assert_eq!(ieee80211_to_ethernet(&data).unwrap(), Some(eth));
    }

    #[test]
    fn test_ieee80211_to_ethernet_qos_null_returns_none() {
        let qos_null: Ieee80211 = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: u8::from(DataSubType::QosNodata),
            destination: BSSID,
            source: STA_MAC,
            bssid: BSSID,
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: Some([0, 0]),
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![],
        }
        .try_into()
        .unwrap();
        assert_eq!(ieee80211_to_ethernet(&qos_null).unwrap(), None);
    }

    #[test]
    fn test_ieee80211_to_ethernet_management_frame_returns_frame_error() {
        // Management beacon header (FC=0x0080): cannot convert to Ethernet.
        let mut mgmt_raw = [0u8; 24];
        mgmt_raw[0] = 0x80;
        let mgmt = Ieee80211::decode(&mgmt_raw).unwrap();
        assert!(matches!(ieee80211_to_ethernet(&mgmt), Err(WifiError::Frame(_))));
    }

    #[test]
    fn test_build_tx_info_acked_sets_first_count_and_marks_trailing_unused() {
        let attrs = build_and_expect_tx_info(&MULTI_RATE_INPUT, HWSIM_TX_CTL_REQ_TX_STATUS, true);
        assert_eq!(attrs.flags, Some(HWSIM_TX_CTL_REQ_TX_STATUS | HWSIM_TX_STAT_ACK));
        assert_eq!(
            attrs.tx_info.as_deref(),
            Some(
                [
                    TxRate { idx: 7, count: 1 },
                    TxRate { idx: 0xff, count: 0 },
                    TxRate { idx: 0xff, count: 0 },
                    TxRate { idx: 0xff, count: 0 },
                ]
                .as_slice()
            )
        );
    }

    #[test]
    fn test_build_tx_info_nacked_preserves_rate_list() {
        let attrs = build_and_expect_tx_info(
            &MULTI_RATE_INPUT,
            HWSIM_TX_CTL_REQ_TX_STATUS | HWSIM_TX_STAT_ACK,
            false,
        );
        assert_eq!(attrs.flags, Some(HWSIM_TX_CTL_REQ_TX_STATUS));
        assert_eq!(attrs.tx_info.as_deref(), Some(MULTI_RATE_INPUT.as_slice()));
    }

    #[test]
    fn test_build_tx_info_acked_handles_empty_rate_list() {
        let attrs = build_and_expect_tx_info(&[], HWSIM_TX_CTL_REQ_TX_STATUS, true);
        assert_eq!(attrs.flags, Some(HWSIM_TX_CTL_REQ_TX_STATUS | HWSIM_TX_STAT_ACK));
        assert_eq!(attrs.tx_info.as_deref(), Some([].as_slice()));
    }
}
