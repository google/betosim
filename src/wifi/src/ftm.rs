// Copyright 2025 The Android Open Source Project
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

use bytes::Bytes;
use netsim_packets::{
    ActionHeader, FRAME_CONTROL_ACTION, Ieee80211, MacHeader3Addr, build_ftm_response_frames,
    category, management_subtype, public_action,
};
use tracing::{debug, warn};
use zerocopy::FromBytes;

use crate::{Position, err::Code};

pub const SPEED_OF_LIGHT: f64 = 299_792_458.0; // m/s
pub const PICOSECONDS_PER_SECOND: f64 = 1_000_000_000_000.0;
const FTM_TRIGGER_TERMINATE: u8 = 0;
/// Responder-assigned dialog token for the first FTM frame
/// (IEEE 802.11-2016 §9.6.8.33; §9.6.8.32 FTM Requests carry no dialog token).
const INITIAL_DIALOG_TOKEN: u8 = 1;

/// Checks if a frame is an 802.11 Public Action FTM Request header (26 bytes),
/// even if the trailing `trigger` byte is absent.
pub fn is_ftm_action_frame(packet: &Ieee80211) -> bool {
    parse_ftm_action_body(packet).is_some()
}

/// Handles an FTM Request packet and generates responses.
///
/// If the packet is a valid FTM Request, this function calculates the
/// distance-based timestamps (Time of Flight) in f64 Euclidean space and
/// returns a list of response frames (FTM Initial + FTM Measurement).
///
/// If Trigger == 0, the session is terminated and an empty response list is
/// returned (so the caller can send an ACK only).
pub fn handle_ftm_request(
    packet: &Ieee80211,
    initiator_pos: &Position,
    responder_pos: &Position,
) -> Option<Vec<Bytes>> {
    let trigger = parse_ftm_request(packet)?;

    debug!("FTM Request received. Trigger: {trigger}");

    if trigger == FTM_TRIGGER_TERMINATE {
        return Some(Vec::new());
    }

    let distance = calculate_distance(initiator_pos, responder_pos);
    let flight_ps = distance_to_tof_picoseconds(distance);

    // Source/Dest are swapped for response
    // Initiator (Source of Request) -> Destination of Response
    // Responder (Dest of Request) -> Source of Response
    let dest = packet.get_source(); // SA of request
    let src = packet.get_destination(); // DA of request (us)
    let bssid = packet.get_addr3();

    let header = MacHeader3Addr {
        frame_control: netsim_packets::FrameControl::new(FRAME_CONTROL_ACTION),
        duration_id: zerocopy::U16::new(0),
        addr1: dest,
        addr2: src,
        addr3: bssid,
        sequence_control: netsim_packets::SequenceControl::new(0),
    };

    let responses = build_ftm_response_frames(&header, INITIAL_DIALOG_TOKEN, flight_ps)
        .iter()
        .map(|frame| Bytes::copy_from_slice(frame))
        .collect();

    Some(responses)
}

fn parse_ftm_action_body(packet: &Ieee80211) -> Option<&[u8]> {
    // Ensure frame is an unencrypted Management Action frame with ToDS=0 and
    // FromDS=0 (IEEE 802.11-2016 §9.2.4.1.4) to avoid misinterpreting Data
    // frames sharing numeric subtype 13, undecrypted Protected Management frames
    // (MFP) whose CCMP header starts with [0x04, 0x20], or DS-flagged frames
    // whose address roles differ from (DA, SA, BSSID).
    if !packet.is_mgmt()
        || packet.stype() != management_subtype::ACTION
        || packet.needs_decryption()
        || packet.is_to_ds()
        || packet.is_from_ds()
    {
        return None;
    }

    let (_, action_payload) = MacHeader3Addr::ref_from_prefix(packet.as_bytes()).ok()?;
    let (action_hdr, body) = ActionHeader::ref_from_prefix(action_payload).ok()?;
    if action_hdr.category != category::PUBLIC || action_hdr.action != public_action::FTM_REQUEST {
        return None;
    }

    Some(body)
}

pub fn parse_ftm_request(packet: &Ieee80211) -> Option<u8> {
    netsim_packets::FtmRequest::ref_from_prefix(parse_ftm_action_body(packet)?)
        .ok()
        .map(|(req, _)| req.trigger)
}

pub fn calculate_distance(p1: &Position, p2: &Position) -> f64 {
    let dx = f64::from(p1.x) - f64::from(p2.x);
    let dy = f64::from(p1.y) - f64::from(p2.y);
    let dz = f64::from(p1.z) - f64::from(p2.z);
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn distance_to_tof_picoseconds(distance: f64) -> u64 {
    if !distance.is_finite() || distance < 0.0 {
        warn!(
            code = Code::FtmInvalidDistance as u32,
            distance, "FTM distance is non-finite or negative; clamping ToF to 0"
        );
        return 0;
    }

    (distance / SPEED_OF_LIGHT * PICOSECONDS_PER_SECOND) as u64
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
    use netsim_packets::{
        DataSubType, FineTimingMeasurement, FrameControl, FrameType, MacAddress,
        SIFS_DURATION_PICOSECONDS, SequenceControl, decode_timestamp_48bit,
    };
    use tracing_subscriber::layer::SubscriberExt;
    use zerocopy::IntoBytes;

    use super::*;

    const FTM_TRIGGER_START: u8 = 1;
    const FC_TYPE_SHIFT: u16 = 2;
    const FC_SUBTYPE_SHIFT: u16 = 4;
    const FC_TO_DS_BIT: u16 = 0x0100;
    const FC_FROM_DS_BIT: u16 = 0x0200;
    const FC_PROTECTED_BIT: u16 = 0x4000;
    const INITIATOR_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    const RESPONDER_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];

    fn decode_ftm_response(frame: &[u8]) -> FineTimingMeasurement {
        let (_, action_payload) =
            MacHeader3Addr::ref_from_prefix(frame).expect("valid MacHeader3Addr");
        let (action_hdr, ftm_bytes) =
            ActionHeader::ref_from_prefix(action_payload).expect("valid ActionHeader");
        assert_eq!(action_hdr.category, category::PUBLIC);
        assert_eq!(action_hdr.action, public_action::FINE_TIMING_MEASUREMENT);
        let (ftm, _) = FineTimingMeasurement::ref_from_prefix(ftm_bytes).expect("valid FTM");
        *ftm
    }

    struct WarnCaptureLayer {
        warn_count: Arc<AtomicUsize>,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCaptureLayer {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() == tracing::Level::WARN {
                struct Visitor(bool);
                impl tracing::field::Visit for Visitor {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "message"
                            && format!("{value:?}").contains("FTM distance")
                        {
                            self.0 = true;
                        }
                    }
                }
                let mut v = Visitor(false);
                event.record(&mut v);
                if v.0 {
                    self.warn_count.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    fn count_ftm_distance_warn_logs<F: FnOnce() -> R, R>(f: F) -> (R, usize) {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let warn_count = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(WarnCaptureLayer { warn_count: warn_count.clone() });
        let result = tracing::subscriber::with_default(subscriber, f);
        let count = warn_count.load(Ordering::Relaxed);
        (result, count)
    }

    fn build_frame_with_fc_and_body(frame_control: FrameControl, body: &[u8]) -> Ieee80211 {
        let header = MacHeader3Addr {
            frame_control,
            duration_id: zerocopy::U16::new(0),
            addr1: MacAddress::from(RESPONDER_MAC),
            addr2: MacAddress::from(INITIATOR_MAC),
            addr3: MacAddress::from(RESPONDER_MAC),
            sequence_control: SequenceControl::new(0),
        };
        let frame_bytes = [header.as_bytes(), body].concat();
        Ieee80211::decode(&frame_bytes).expect("valid 802.11 frame")
    }

    fn build_action_frame_with_body(body: &[u8]) -> Ieee80211 {
        build_frame_with_fc_and_body(FrameControl::new(FRAME_CONTROL_ACTION), body)
    }

    fn build_test_ftm_request() -> Ieee80211 {
        build_action_frame_with_body(&[
            category::PUBLIC,
            public_action::FTM_REQUEST,
            FTM_TRIGGER_START,
        ])
    }

    fn assert_handle_ftm_request_returns_zero_rtt(initiator_pos: Position, expected_warns: usize) {
        let packet = build_test_ftm_request();

        let (responses, warn_count) = count_ftm_distance_warn_logs(|| {
            handle_ftm_request(&packet, &initiator_pos, &Position::default())
                .expect("handle_ftm_request should succeed")
        });

        assert_eq!(responses.len(), 2);
        assert_eq!(warn_count, expected_warns);

        let ftm1 = decode_ftm_response(&responses[0]);
        assert_eq!(ftm1.dialog_token, 1);
        assert_eq!(ftm1.follow_up_dialog_token, 0);
        assert_eq!(ftm1.tod, [0; 6]);
        assert_eq!(ftm1.toa, [0; 6]);

        let ftm2 = decode_ftm_response(&responses[1]);
        assert_eq!(ftm2.dialog_token, 0);
        assert_eq!(ftm2.follow_up_dialog_token, 1);
        let t1 = decode_timestamp_48bit(&ftm2.tod);
        let t4 = decode_timestamp_48bit(&ftm2.toa);
        assert!(t1 > 0, "expected non-zero FTM t1 timestamp, got {t1}");
        assert_eq!(
            t4.checked_sub(t1),
            Some(SIFS_DURATION_PICOSECONDS),
            "expected zero-RTT FTM elapsed time (t4={t4}, t1={t1}) to equal SIFS"
        );
    }

    #[test]
    fn test_distance_to_tof_picoseconds_positive_distance_computes_tof_without_warning() {
        let (tof, count) = count_ftm_distance_warn_logs(|| distance_to_tof_picoseconds(300.0));
        assert!(tof.abs_diff(1_000_692) < 10);
        assert_eq!(count, 0);
    }

    #[test]
    fn test_distance_to_tof_picoseconds_zero_returns_zero_without_warning() {
        let (tof, count) = count_ftm_distance_warn_logs(|| distance_to_tof_picoseconds(0.0));
        assert_eq!(tof, 0);
        assert_eq!(count, 0);
    }

    #[test]
    fn test_distance_to_tof_picoseconds_negative_zero_returns_zero_without_warning() {
        let (tof, count) = count_ftm_distance_warn_logs(|| distance_to_tof_picoseconds(-0.0));
        assert_eq!(tof, 0);
        assert_eq!(count, 0);
    }

    #[test]
    fn test_distance_to_tof_picoseconds_negative_warns_and_clamps_to_zero() {
        let (tof, count) = count_ftm_distance_warn_logs(|| distance_to_tof_picoseconds(-1.0));
        assert_eq!(tof, 0);
        assert_eq!(count, 1);
    }

    #[test]
    fn test_distance_to_tof_picoseconds_nan_warns_and_clamps_to_zero() {
        let (tof, count) = count_ftm_distance_warn_logs(|| distance_to_tof_picoseconds(f64::NAN));
        assert_eq!(tof, 0);
        assert_eq!(count, 1);
    }

    #[test]
    fn test_distance_to_tof_picoseconds_positive_infinity_warns_and_clamps_to_zero() {
        let (tof, count) =
            count_ftm_distance_warn_logs(|| distance_to_tof_picoseconds(f64::INFINITY));
        assert_eq!(tof, 0);
        assert_eq!(count, 1);
    }

    #[test]
    fn test_distance_to_tof_picoseconds_negative_infinity_warns_and_clamps_to_zero() {
        let (tof, count) =
            count_ftm_distance_warn_logs(|| distance_to_tof_picoseconds(f64::NEG_INFINITY));
        assert_eq!(tof, 0);
        assert_eq!(count, 1);
    }

    #[test]
    fn test_handle_ftm_request_positive_distance_computes_rtt() {
        let initiator_pos = Position::default();
        let responder_pos = Position { x: 300.0, y: 0.0, z: 0.0 };
        let packet = build_test_ftm_request();

        let responses = handle_ftm_request(&packet, &initiator_pos, &responder_pos)
            .expect("should return responses");
        assert_eq!(responses.len(), 2);

        let ftm = decode_ftm_response(&responses[1]);
        let t1 = decode_timestamp_48bit(&ftm.tod);
        let t4 = decode_timestamp_48bit(&ftm.toa);
        // IEEE 802.11mc §11.24.6: RTT = (t4 - t1) - SIFS; 300 m -> ~2,001,384 ps.
        let rtt = (t4 - t1) - SIFS_DURATION_PICOSECONDS;
        assert!(rtt.abs_diff(2_001_384) < 100, "unexpected 300m RTT {rtt}");
    }

    #[test]
    fn test_handle_ftm_request_zero_distance_returns_zero_rtt_without_warning() {
        assert_handle_ftm_request_returns_zero_rtt(Position::default(), 0);
    }

    #[test]
    fn test_handle_ftm_request_nan_position_warns_and_clamps_rtt() {
        assert_handle_ftm_request_returns_zero_rtt(Position { x: f32::NAN, y: 0.0, z: 0.0 }, 1);
    }

    #[test]
    fn test_handle_ftm_request_positive_infinity_position_warns_and_clamps_rtt() {
        assert_handle_ftm_request_returns_zero_rtt(
            Position { x: f32::INFINITY, y: 0.0, z: 0.0 },
            1,
        );
    }

    #[test]
    fn test_handle_ftm_request_negative_infinity_position_warns_and_clamps_rtt() {
        assert_handle_ftm_request_returns_zero_rtt(
            Position { x: f32::NEG_INFINITY, y: 0.0, z: 0.0 },
            1,
        );
    }

    #[test]
    fn handle_ftm_request_invalid_distance_records_invalid_distance_error() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));
        let packet = build_test_ftm_request();
        let origin = Position::default();
        let invalid = Position { x: f32::NAN, y: 0.0, z: 0.0 };

        tracing::subscriber::with_default(subscriber, || {
            let responses =
                handle_ftm_request(&packet, &origin, &invalid).expect("co-located FTM succeeds");
            assert_eq!(responses.len(), 2);
        });

        assert_eq!(table.snapshot(), vec![(Code::FtmInvalidDistance as u32, 1)]);
    }

    #[test]
    fn handle_ftm_request_zero_distance_records_no_error_stats() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));
        let packet = build_test_ftm_request();
        let origin = Position::default();

        tracing::subscriber::with_default(subscriber, || {
            let responses =
                handle_ftm_request(&packet, &origin, &origin).expect("co-located FTM succeeds");
            assert_eq!(responses.len(), 2);
        });

        assert!(table.snapshot().is_empty());
    }

    #[test]
    fn handle_ftm_request_positive_distance_records_no_error_stats() {
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));
        let packet = build_test_ftm_request();
        let origin = Position::default();
        let peer = Position { x: 3.0, y: 4.0, z: 0.0 };

        tracing::subscriber::with_default(subscriber, || {
            let responses =
                handle_ftm_request(&packet, &origin, &peer).expect("positive-distance FTM");
            assert_eq!(responses.len(), 2);
        });

        assert!(table.snapshot().is_empty());
    }

    #[test]
    fn test_calculate_distance_f64_precision() {
        // 2^24 is exact in f32, but adding 1.0 in f32 rounds back to 2^24.
        let p1 = Position { x: 16_777_216.0, y: 0.0, z: 0.0 };
        let p2 = Position { x: -1.0, y: 0.0, z: 0.0 };
        assert_eq!(calculate_distance(&p1, &p2), 16_777_217.0);
    }

    #[test]
    fn test_parse_ftm_request_rejects_header_only_action_frame() {
        let packet = build_action_frame_with_body(&[]);
        assert!(
            handle_ftm_request(
                &packet,
                &Position::default(),
                &Position { x: 50.0, y: 0.0, z: 0.0 }
            )
            .is_none()
        );
    }

    #[test]
    fn test_parse_ftm_request_rejects_truncated_ftm_body_missing_trigger() {
        let packet = build_action_frame_with_body(&[category::PUBLIC, public_action::FTM_REQUEST]);
        assert!(
            handle_ftm_request(
                &packet,
                &Position::default(),
                &Position { x: 50.0, y: 0.0, z: 0.0 }
            )
            .is_none()
        );
    }

    #[test]
    fn test_is_ftm_action_frame_accepts_truncated_header_without_trigger() {
        let packet = build_action_frame_with_body(&[category::PUBLIC, public_action::FTM_REQUEST]);
        assert!(is_ftm_action_frame(&packet));
        assert!(parse_ftm_request(&packet).is_none());
    }

    #[test]
    fn test_is_ftm_action_frame_rejects_one_byte_action_body() {
        let packet = build_action_frame_with_body(&[category::PUBLIC]);
        assert!(!is_ftm_action_frame(&packet));
        assert!(parse_ftm_request(&packet).is_none());
        assert!(
            handle_ftm_request(
                &packet,
                &Position::default(),
                &Position { x: 300.0, y: 0.0, z: 0.0 }
            )
            .is_none()
        );
    }

    #[test]
    fn test_is_ftm_action_frame_rejects_non_mgmt_action_subtype() {
        // Construct Data frame sharing numeric subtype 13 (QoS CF-Ack) with Management Action.
        let fc = FrameControl::new(
            ((FrameType::Data as u16) << FC_TYPE_SHIFT)
                | (u16::from(u8::from(DataSubType::QosCfAck)) << FC_SUBTYPE_SHIFT),
        );
        let packet = build_frame_with_fc_and_body(
            fc,
            &[category::PUBLIC, public_action::FTM_REQUEST, FTM_TRIGGER_START],
        );

        assert!(!packet.is_mgmt());
        assert_eq!(packet.stype(), management_subtype::ACTION);
        assert!(!is_ftm_action_frame(&packet));
        assert!(parse_ftm_request(&packet).is_none());
        assert!(
            handle_ftm_request(
                &packet,
                &Position::default(),
                &Position { x: 300.0, y: 0.0, z: 0.0 }
            )
            .is_none()
        );
    }

    #[test]
    fn test_is_ftm_action_frame_rejects_protected_action_frame() {
        let fc = FrameControl::new(FRAME_CONTROL_ACTION | FC_PROTECTED_BIT);
        let packet = build_frame_with_fc_and_body(
            fc,
            &[category::PUBLIC, public_action::FTM_REQUEST, FTM_TRIGGER_START],
        );

        assert!(packet.needs_decryption());
        assert!(!is_ftm_action_frame(&packet));
        assert!(parse_ftm_request(&packet).is_none());
        assert!(
            handle_ftm_request(
                &packet,
                &Position::default(),
                &Position { x: 300.0, y: 0.0, z: 0.0 }
            )
            .is_none()
        );
    }

    #[test]
    fn test_is_ftm_action_frame_accepts_valid_request() {
        let packet = build_test_ftm_request();
        assert!(is_ftm_action_frame(&packet));
        assert_eq!(parse_ftm_request(&packet), Some(FTM_TRIGGER_START));
    }

    fn assert_ftm_request_rejected(fc: FrameControl) {
        let initiator_pos = Position { x: 10.0, y: 20.0, z: 30.0 };
        let responder_pos = Position { x: 40.0, y: 60.0, z: 150.0 };
        let body = [category::PUBLIC, public_action::FTM_REQUEST, FTM_TRIGGER_START];
        let packet = build_frame_with_fc_and_body(fc, &body);
        assert!(!is_ftm_action_frame(&packet));
        assert!(parse_ftm_request(&packet).is_none());
        assert!(handle_ftm_request(&packet, &initiator_pos, &responder_pos).is_none());
    }

    #[test]
    fn test_is_ftm_action_frame_rejects_to_ds_flag() {
        assert_ftm_request_rejected(FrameControl::new(FRAME_CONTROL_ACTION | FC_TO_DS_BIT));
    }

    #[test]
    fn test_is_ftm_action_frame_rejects_from_ds_flag() {
        assert_ftm_request_rejected(FrameControl::new(FRAME_CONTROL_ACTION | FC_FROM_DS_BIT));
    }
}
