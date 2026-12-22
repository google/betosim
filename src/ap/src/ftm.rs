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
    FRAME_CONTROL_ACTION, FTM_ACTION_FRAME_LEN, FrameControl, MacAddr, MacHeader3Addr,
    SequenceControl, build_ftm_response_frames,
};
use zerocopy::U16;

/// Flight time in picoseconds reported by the direct `ApActor` fallback when
/// `wifi-actor` medium position state is unavailable.
const FALLBACK_FLIGHT_TIME_PS: u64 = 0;

/// FTM Responder Logic
#[derive(Debug)]
pub struct FtmResponder {
    // Stateless responder: responds immediately to each request.
}

impl FtmResponder {
    /// Handle an incoming FTM Request and generate fallback response frames.
    ///
    /// Implements a simplified Single-Burst FTM exchange (ASAP=1):
    /// 1. Receive FTM Request (Trigger=1).
    /// 2. Send Initial FTM Frame (Dialog Token=dialog_token_1, Follow Up=0)
    ///    with placeholder timestamps.
    /// 3. Send Follow-Up FTM Frame (Dialog Token=0,
    ///    Follow Up=dialog_token_1) with 0 ps flight time.
    ///
    /// Station-to-AP FTM requests routed through `wifi-actor` are intercepted
    /// in the wireless medium for position-based RTT calculation.
    /// `FtmResponder` is the 0 ps fallback for direct `ApActor` frames when
    /// `wifi-actor` medium position state is unavailable.
    pub fn handle_ftm_request(
        bssid: MacAddr,
        src: MacAddr,
        dialog_token: u8,
        sequence_control: SequenceControl,
    ) -> [[u8; FTM_ACTION_FRAME_LEN]; 2] {
        let header = MacHeader3Addr {
            frame_control: FrameControl::new(FRAME_CONTROL_ACTION),
            duration_id: U16::new(0),
            addr1: src,
            addr2: bssid,
            addr3: bssid,
            sequence_control,
        };

        build_ftm_response_frames(&header, dialog_token, FALLBACK_FLIGHT_TIME_PS)
    }
}

#[cfg(test)]
mod tests {
    use netsim_packets::{
        ActionHeader, FineTimingMeasurement, SIFS_DURATION_PICOSECONDS, category,
        decode_timestamp_48bit, public_action,
    };
    use zerocopy::FromBytes;

    use super::*;

    fn parse_ftm_frame(
        frame: &[u8],
        expected_da: MacAddr,
        expected_bssid: MacAddr,
        expected_sc: SequenceControl,
    ) -> FineTimingMeasurement {
        let (mac, payload) = MacHeader3Addr::ref_from_prefix(frame).expect("valid MacHeader3Addr");
        assert_eq!(mac.addr1, expected_da);
        assert_eq!(mac.addr2, expected_bssid);
        assert_eq!(mac.addr3, expected_bssid);
        assert_eq!(mac.sequence_control.field, expected_sc.field);
        let (action, rest) = ActionHeader::ref_from_prefix(payload).expect("valid ActionHeader");
        assert_eq!(action.category, category::PUBLIC);
        assert_eq!(action.action, public_action::FINE_TIMING_MEASUREMENT);
        let (ftm, trailing) =
            FineTimingMeasurement::ref_from_prefix(rest).expect("valid FineTimingMeasurement");
        assert!(trailing.is_empty());
        *ftm
    }

    #[test]
    fn test_handle_ftm_request() {
        let bssid = MacAddr::new([0x02, 0x15, 0xb2, 0x00, 0x00, 0x01]);
        let src = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]);
        const DIALOG_TOKEN: u8 = 42;
        let expected_sc = SequenceControl::new(7 << 4);

        let [frame_1, frame_2] =
            FtmResponder::handle_ftm_request(bssid, src, DIALOG_TOKEN, expected_sc);

        let ftm_1 = parse_ftm_frame(&frame_1, src, bssid, expected_sc);
        assert_eq!(ftm_1.dialog_token, DIALOG_TOKEN);
        assert_eq!(ftm_1.follow_up_dialog_token, 0);
        assert_eq!(decode_timestamp_48bit(&ftm_1.tod), 0);
        assert_eq!(decode_timestamp_48bit(&ftm_1.toa), 0);

        let ftm_2 = parse_ftm_frame(&frame_2, src, bssid, expected_sc);
        assert_eq!(ftm_2.dialog_token, 0);
        assert_eq!(ftm_2.follow_up_dialog_token, DIALOG_TOKEN);
        let tod = decode_timestamp_48bit(&ftm_2.tod);
        let toa = decode_timestamp_48bit(&ftm_2.toa);
        assert!(tod > 0);
        assert_eq!(toa.checked_sub(tod), Some(SIFS_DURATION_PICOSECONDS));
    }
}
