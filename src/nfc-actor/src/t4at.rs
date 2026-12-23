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

//! Netsim model adapter wrapping `casimir_tag::T4atTag`.

use casimir::packets::rf;
use casimir_tag::{FaultTrigger, T4atConfig, T4atError, T4atTag as CasimirT4atTag, T4atUpdate};
use netsim_model::{
    NfcFaultTrigger, NfcTag, NfcTagError, NfcTagProtocol, NfcTagUpdate, decode_ndef_hex,
    normalize_uid_hex,
};

use crate::accessory::RfAccessory;

const fn to_casimir_fault_trigger(trigger: NfcFaultTrigger) -> FaultTrigger {
    match trigger {
        NfcFaultTrigger::None => FaultTrigger::None,
        NfcFaultTrigger::OnNextApdu => FaultTrigger::OnNextApdu,
        NfcFaultTrigger::OnFirstWrite => FaultTrigger::OnFirstWrite,
        NfcFaultTrigger::AfterNApdus(count) => FaultTrigger::AfterNApdus(count),
    }
}

const fn from_casimir_fault_trigger(trigger: FaultTrigger) -> NfcFaultTrigger {
    match trigger {
        FaultTrigger::None => NfcFaultTrigger::None,
        FaultTrigger::OnNextApdu => NfcFaultTrigger::OnNextApdu,
        FaultTrigger::OnFirstWrite => NfcFaultTrigger::OnFirstWrite,
        FaultTrigger::AfterNApdus(count) => NfcFaultTrigger::AfterNApdus(count),
    }
}

const fn map_t4at_error(err: T4atError) -> NfcTagError {
    match err {
        T4atError::InvalidUidLength { len_bytes } => NfcTagError::InvalidUidLength { len_bytes },
        T4atError::InvalidUidCascadeByte => NfcTagError::InvalidUidCascadeByte,
        T4atError::NdefTooLarge { len_bytes, max_bytes } => {
            NfcTagError::NdefTooLarge { len_bytes, max_bytes }
        }
    }
}

/// Sans-I/O NFC Forum Type 4A / DESFire tag adapter backed by `casimir_tag::T4atTag`.
#[derive(Debug)]
pub struct T4atTag {
    inner: CasimirT4atTag,
}

impl T4atTag {
    /// Creates a validated Type 4A tag state machine from model parameters.
    pub fn try_from_tag(tag: &NfcTag, casimir_rf_id: u16) -> Result<Self, NfcTagError> {
        if tag.protocol != NfcTagProtocol::T4at {
            return Err(NfcTagError::UnknownProtocol(tag.protocol.to_string()));
        }
        let normalized_uid = normalize_uid_hex(&tag.uid)?;
        let uid = decode_ndef_hex(&normalized_uid, NfcTagProtocol::T4at)?;
        let ndef_bytes = decode_ndef_hex(&tag.ndef_bytes, NfcTagProtocol::T4at)?;
        let config = T4atConfig {
            rf_id: casimir_rf_id,
            uid: &uid,
            ndef_message: &ndef_bytes,
            visible: tag.visible,
            read_only: tag.read_only,
            formatted: tag.formatted,
            fault_trigger: to_casimir_fault_trigger(tag.fault_trigger),
        };
        CasimirT4atTag::try_new(&config).map(|inner| Self { inner }).map_err(map_t4at_error)
    }

    /// Returns the normalized UID bytes of the tag.
    pub fn uid_bytes(&self) -> &[u8] {
        self.inner.uid_bytes()
    }
}

impl RfAccessory for T4atTag {
    fn set_casimir_id(&mut self, casimir_rf_id: u16) {
        self.inner.set_rf_id(casimir_rf_id);
    }

    fn handle_packet(&mut self, packet: &rf::RfPacket) -> Option<rf::RfPacket> {
        self.inner.handle_packet(packet)
    }

    fn deactivate_active_reader(&mut self, reason: rf::DeactivateReason) -> Option<rf::RfPacket> {
        self.inner.deactivate_active_reader(reason)
    }

    fn active_reader(&self) -> Option<u16> {
        self.inner.active_reader()
    }

    fn apply_update(&mut self, patch: &NfcTagUpdate) -> Result<(), NfcTagError> {
        let decoded_ndef = patch
            .ndef_bytes
            .as_deref()
            .map(|hex| decode_ndef_hex(hex, NfcTagProtocol::T4at))
            .transpose()?;
        let current_trigger = from_casimir_fault_trigger(self.inner.fault_trigger());
        let fault_trigger =
            patch.resolved_fault_trigger(current_trigger).map(to_casimir_fault_trigger);
        let update = T4atUpdate {
            ndef_message: decoded_ndef.as_deref(),
            visible: patch.visible,
            read_only: patch.read_only,
            formatted: patch.formatted,
            fault_trigger,
        };
        self.inner.apply_update(&update).map_err(map_t4at_error)
    }

    fn live_ndef_bytes(&self) -> &[u8] {
        self.inner.live_ndef_bytes()
    }

    fn sync_to_model(&self, tag: &mut NfcTag) {
        tag.visible = self.inner.is_visible();
        tag.read_only = self.inner.is_read_only();
        tag.formatted = self.inner.is_formatted();
        tag.fault_trigger = from_casimir_fault_trigger(self.inner.fault_trigger());
        tag.tx_count = self.inner.tx_count();
        tag.rx_count = self.inner.rx_count();
        tag.set_ndef_bytes(self.inner.live_ndef_bytes());
    }

    fn is_visible(&self) -> bool {
        self.inner.is_visible()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn is_formatted(&self) -> bool {
        self.inner.is_formatted()
    }

    fn tx_count(&self) -> u32 {
        self.inner.tx_count()
    }

    fn rx_count(&self) -> u32 {
        self.inner.rx_count()
    }
}

#[cfg(test)]
mod tests {
    use netsim_model::{
        MAX_T4AT_NDEF_MESSAGE_BYTES, NfcTagId, Position, encode_hex_lower, encode_ndef_text_record,
    };

    use super::*;

    const APDU_SELECT_T4T_V2_APP: [u8; 13] =
        [0x00, 0xA4, 0x04, 0x00, 0x07, 0xD2, 0x76, 0x00, 0x00, 0x85, 0x01, 0x01, 0x00];
    const APDU_SELECT_NDEF_FILE: [u8; 7] = [0x00, 0xA4, 0x00, 0x0C, 0x02, 0xE1, 0x04];
    const APDU_UPDATE_NLEN_ZERO: [u8; 7] = [0x00, 0xD6, 0x00, 0x00, 0x02, 0x00, 0x00];
    const APDU_UPDATE_BODY: [u8; 9] = [0x00, 0xD6, 0x00, 0x02, 0x04, 0xDE, 0xAD, 0xBE, 0xEF];
    const APDU_UPDATE_NLEN_FOUR: [u8; 7] = [0x00, 0xD6, 0x00, 0x00, 0x02, 0x00, 0x04];
    const SW_OK: [u8; 2] = [0x90, 0x00];

    fn make_test_tag(formatted: bool, read_only: bool, ndef_text: &str) -> NfcTag {
        let ndef_bytes = if ndef_text.is_empty() {
            String::new()
        } else {
            let encoded = encode_ndef_text_record(ndef_text, "en").expect("valid ndef text");
            encode_hex_lower(&encoded)
        };
        NfcTag {
            id: NfcTagId(1),
            name: "test-tag".to_string(),
            protocol: NfcTagProtocol::T4at,
            uid: "04:01:02:03:04:05:06".to_string(),
            position: Position { x: 0.0, y: 0.0, z: 0.0 },
            visible: true,
            ndef_bytes,
            payload_text: None,
            read_only,
            formatted,
            fault_trigger: NfcFaultTrigger::None,
            tx_count: 0,
            rx_count: 0,
        }
    }

    fn activate_reader(tag: &mut T4atTag, reader_id: u16, tag_rf_id: u16) {
        let poll: rf::RfPacket = rf::PollCommand {
            sender: reader_id,
            receiver: u16::MAX,
            technology: rf::Technology::NfcA,
            protocol: rf::Protocol::Undetermined,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level: 10,
            format: rf::PollingFrameFormat::Short,
            payload: Vec::new(),
        }
        .try_into()
        .expect("poll packet encodes");
        let poll_resp = tag.handle_packet(&poll).expect("tag answers poll");
        assert!(matches!(poll_resp.specialize().unwrap(), rf::RfPacketChild::NfcAPollResponse(_)));

        let select: rf::RfPacket = rf::IsoDepT4ATSelectCommand {
            sender: reader_id,
            receiver: tag_rf_id,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level: 10,
            param: 0x00,
        }
        .try_into()
        .expect("select packet encodes");
        let select_resp = tag.handle_packet(&select).expect("tag answers select");
        assert!(matches!(
            select_resp.specialize().unwrap(),
            rf::RfPacketChild::IsoDepT4ATSelectResponse(_)
        ));
    }

    fn send_apdu(tag: &mut T4atTag, reader_id: u16, tag_rf_id: u16, apdu: &[u8]) -> rf::RfPacket {
        let pkt: rf::RfPacket = rf::Data {
            sender: reader_id,
            receiver: tag_rf_id,
            technology: rf::Technology::NfcA,
            protocol: rf::Protocol::IsoDep,
            bitrate: rf::BitRate::BitRate106KbitS,
            power_level: 10,
            data: apdu.to_vec(),
        }
        .try_into()
        .expect("data packet encodes");
        tag.handle_packet(&pkt).expect("tag responds to APDU")
    }

    #[test]
    fn try_from_tag_normalizes_uid_lengths_and_initializes_formatted_ndef() {
        let mut model_4b = make_test_tag(true, false, "Hello");
        model_4b.uid = "01:02:03:04".to_string();
        let mut model_7b = make_test_tag(true, false, "Hello");
        model_7b.uid = "04010203040506".to_string();
        let mut model_10b = make_test_tag(true, false, "Hello");
        model_10b.uid = "0102030405060708090A".to_string();

        let tag_4b = T4atTag::try_from_tag(&model_4b, 10).unwrap();
        let tag_7b = T4atTag::try_from_tag(&model_7b, 11).unwrap();
        let tag_10b = T4atTag::try_from_tag(&model_10b, 12).unwrap();

        assert_eq!(tag_4b.uid_bytes(), &[0x01, 0x02, 0x03, 0x04]);
        assert_eq!(tag_7b.uid_bytes(), &[0x04, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
        assert_eq!(
            tag_10b.uid_bytes(),
            &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A]
        );
        let expected_ndef = encode_ndef_text_record("Hello", "en").unwrap();
        assert_eq!(tag_7b.live_ndef_bytes(), expected_ndef.as_slice());
        assert!(tag_7b.is_formatted());
        assert!(tag_7b.is_visible());
        assert!(!tag_7b.is_read_only());
    }

    #[test]
    fn try_from_tag_preserves_hidden_and_read_only_flags() {
        let mut model = make_test_tag(true, true, "ReadOnly");
        model.visible = false;

        let tag = T4atTag::try_from_tag(&model, 13).unwrap();

        assert!(!tag.is_visible());
        assert!(tag.is_read_only());
        assert!(tag.is_formatted());
    }

    #[test]
    fn try_from_tag_rejects_unsupported_protocol() {
        let mut model = make_test_tag(true, false, "Hello");
        model.protocol = NfcTagProtocol::T2t;
        assert!(matches!(T4atTag::try_from_tag(&model, 1), Err(NfcTagError::UnknownProtocol(_))));
    }

    #[test]
    fn try_from_tag_rejects_invalid_uid_hex() {
        let mut model = make_test_tag(true, false, "Hello");
        model.uid = "123".to_string();
        assert!(matches!(
            T4atTag::try_from_tag(&model, 2),
            Err(NfcTagError::InvalidHex { field: "uid", .. })
        ));
    }

    #[test]
    fn try_from_tag_rejects_seven_byte_uid_cascade_byte() {
        let mut model = make_test_tag(true, false, "Hello");
        model.uid = "04010288040506".to_string();
        assert!(matches!(
            T4atTag::try_from_tag(&model, 3),
            Err(NfcTagError::InvalidUidCascadeByte)
        ));
    }

    #[test]
    fn try_from_tag_accepts_seven_byte_uid_starting_with_cascade_byte() {
        let mut model = make_test_tag(true, false, "Hello");
        model.uid = "88010203040506".to_string();
        let tag = T4atTag::try_from_tag(&model, 3).unwrap();
        assert_eq!(tag.uid_bytes(), &[0x88, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
    }

    #[test]
    fn try_from_tag_rejects_invalid_ndef_hex_when_unformatted() {
        let mut model = make_test_tag(false, false, "");
        model.ndef_bytes = "123".to_string();
        assert!(matches!(
            T4atTag::try_from_tag(&model, 4),
            Err(NfcTagError::InvalidHex { field: "ndef_bytes", .. })
        ));
    }

    #[test]
    fn try_from_tag_rejects_oversized_ndef() {
        let mut model = make_test_tag(true, false, "");
        model.ndef_bytes = encode_hex_lower(&[0xA5u8; MAX_T4AT_NDEF_MESSAGE_BYTES + 1]);
        assert!(matches!(
            T4atTag::try_from_tag(&model, 5),
            Err(NfcTagError::NdefTooLarge {
                len_bytes: 4095,
                max_bytes: MAX_T4AT_NDEF_MESSAGE_BYTES,
            })
        ));
    }

    #[test]
    fn map_t4at_error_preserves_all_variants_and_bounds() {
        assert_eq!(
            map_t4at_error(T4atError::InvalidUidLength { len_bytes: 5 }),
            NfcTagError::InvalidUidLength { len_bytes: 5 }
        );
        assert_eq!(
            map_t4at_error(T4atError::InvalidUidCascadeByte),
            NfcTagError::InvalidUidCascadeByte
        );
        assert_eq!(
            map_t4at_error(T4atError::NdefTooLarge { len_bytes: 300, max_bytes: 254 }),
            NfcTagError::NdefTooLarge { len_bytes: 300, max_bytes: 254 }
        );
    }

    #[test]
    fn apply_update_maps_fields_fault_triggers_and_syncs_to_model() {
        let model = make_test_tag(false, false, "");
        let mut tag = T4atTag::try_from_tag(&model, 30).unwrap();
        assert!(!tag.is_formatted());

        let new_ndef = encode_ndef_text_record("After", "en").unwrap();
        let patch = NfcTagUpdate {
            visible: Some(false),
            read_only: Some(true),
            formatted: Some(true),
            ndef_bytes: Some(encode_hex_lower(&new_ndef)),
            fault_trigger: Some(NfcFaultTrigger::AfterNApdus(4)),
            ..Default::default()
        };
        tag.apply_update(&patch).unwrap();

        let mut synced = model;
        synced.ndef_bytes.clear();
        tag.sync_to_model(&mut synced);

        assert!(!synced.visible);
        assert!(synced.read_only);
        assert!(synced.formatted);
        assert_eq!(synced.fault_trigger, NfcFaultTrigger::AfterNApdus(4));
        assert_eq!(synced.ndef_bytes, encode_hex_lower(&new_ndef));
    }

    #[test]
    fn apply_update_unformat_clears_model_formatted_and_ndef_bytes() {
        let model = make_test_tag(true, false, "Formatted");
        let expected_ndef = encode_ndef_text_record("Formatted", "en").unwrap();
        let mut tag = T4atTag::try_from_tag(&model, 33).unwrap();
        assert!(tag.is_formatted());
        assert_eq!(tag.live_ndef_bytes(), expected_ndef.as_slice());

        tag.apply_update(&NfcTagUpdate { formatted: Some(false), ..Default::default() }).unwrap();

        let mut synced = model;
        tag.sync_to_model(&mut synced);

        assert!(!tag.is_formatted());
        assert_eq!(tag.live_ndef_bytes(), &[]);
        assert!(!synced.formatted);
        assert_eq!(synced.ndef_bytes, "");
    }

    #[test]
    fn apply_update_resolves_legacy_disconnect_on_transceive_toggle() {
        let mut model = make_test_tag(true, false, "LegacyFault");
        let mut tag = T4atTag::try_from_tag(&model, 31).unwrap();

        tag.apply_update(&NfcTagUpdate {
            disconnect_on_transceive: Some(true),
            ..Default::default()
        })
        .unwrap();
        tag.sync_to_model(&mut model);
        assert_eq!(model.fault_trigger, NfcFaultTrigger::OnFirstWrite);

        tag.apply_update(&NfcTagUpdate {
            fault_trigger: Some(NfcFaultTrigger::OnNextApdu),
            ..Default::default()
        })
        .unwrap();
        tag.apply_update(&NfcTagUpdate {
            disconnect_on_transceive: Some(true),
            ..Default::default()
        })
        .unwrap();
        tag.sync_to_model(&mut model);
        assert_eq!(model.fault_trigger, NfcFaultTrigger::OnNextApdu);

        tag.apply_update(&NfcTagUpdate {
            disconnect_on_transceive: Some(false),
            ..Default::default()
        })
        .unwrap();
        tag.sync_to_model(&mut model);
        assert_eq!(model.fault_trigger, NfcFaultTrigger::None);
    }

    #[test]
    fn apply_update_rejects_invalid_ndef_hex_without_mutating_state() {
        let mut tag = T4atTag::try_from_tag(&make_test_tag(true, false, "Valid"), 32).unwrap();

        let bad_hex = NfcTagUpdate {
            visible: Some(false),
            ndef_bytes: Some("xyz_invalid".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            tag.apply_update(&bad_hex),
            Err(NfcTagError::InvalidHex { field: "ndef_bytes", .. })
        ));
        assert!(tag.is_visible());
    }

    #[test]
    fn rf_accessory_delegates_ndef_write_and_syncs_counters_and_payload() {
        let model = make_test_tag(true, false, "Initial");
        let mut tag = T4atTag::try_from_tag(&model, 40).unwrap();
        activate_reader(&mut tag, 7, 40);

        for apdu in [
            &APDU_SELECT_T4T_V2_APP[..],
            &APDU_SELECT_NDEF_FILE[..],
            &APDU_UPDATE_NLEN_ZERO[..],
            &APDU_UPDATE_BODY[..],
            &APDU_UPDATE_NLEN_FOUR[..],
        ] {
            let resp = send_apdu(&mut tag, 7, 40, apdu);
            match resp.specialize().unwrap() {
                rf::RfPacketChild::Data(data) => assert_eq!(data.data(), &SW_OK),
                other => panic!("expected Data response, got {other:?}"),
            }
        }

        let mut synced = model;
        tag.sync_to_model(&mut synced);
        assert_eq!(tag.live_ndef_bytes(), &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(synced.ndef_bytes, "deadbeef");
        assert_eq!(synced.rx_count, 7);
        assert_eq!(synced.tx_count, 7);
    }

    #[test]
    fn rf_accessory_delegates_fault_trigger_and_clears_model_state() {
        let mut model = make_test_tag(true, false, "Fault");
        model.fault_trigger = NfcFaultTrigger::OnNextApdu;
        let mut tag = T4atTag::try_from_tag(&model, 50).unwrap();
        tag.set_casimir_id(55);
        activate_reader(&mut tag, 9, 55);

        let fault_pkt = send_apdu(&mut tag, 9, 55, &APDU_SELECT_T4T_V2_APP);
        match fault_pkt.specialize().unwrap() {
            rf::RfPacketChild::DeactivateNotification(notif) => {
                assert_eq!(notif.sender(), 55);
                assert_eq!(notif.receiver(), 9);
                assert_eq!(notif.reason(), rf::DeactivateReason::RfLinkLoss);
            }
            other => panic!("expected DeactivateNotification on fault, got {other:?}"),
        }
        let mut synced = model;
        tag.sync_to_model(&mut synced);
        assert!(!synced.visible);
        assert_eq!(synced.fault_trigger, NfcFaultTrigger::None);
    }

    #[test]
    fn rf_accessory_delegates_set_casimir_id_and_deactivate_active_reader() {
        let mut tag = T4atTag::try_from_tag(&make_test_tag(true, false, "LinkLoss"), 50).unwrap();
        tag.set_casimir_id(55);
        activate_reader(&mut tag, 12, 55);
        assert_eq!(tag.active_reader(), Some(12));

        let deact = tag
            .deactivate_active_reader(rf::DeactivateReason::RfLinkLoss)
            .expect("must emit DeactivateNotification");
        assert_eq!(tag.active_reader(), None);
        match deact.specialize().unwrap() {
            rf::RfPacketChild::DeactivateNotification(notif) => {
                assert_eq!(notif.sender(), 55);
                assert_eq!(notif.receiver(), 12);
                assert_eq!(notif.type_(), rf::DeactivateType::Discovery);
                assert_eq!(notif.reason(), rf::DeactivateReason::RfLinkLoss);
            }
            other => panic!("expected DeactivateNotification, got {other:?}"),
        }
    }
}
