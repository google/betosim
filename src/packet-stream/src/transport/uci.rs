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

use bytes::{Buf, Bytes, BytesMut};
use tokio_util::codec::Decoder;
use tracing::{info, warn};

use crate::err;

const UCI_HEADER_SIZE: usize = 4;
// MT=1 Command, PBF=0 Complete, GID=0 Core, OID=0 DeviceReset, RFU=0, len=1,
// ResetConfig=0 UWBS reset.
const CORE_DEVICE_RESET_CMD: [u8; 5] = [0x20, 0x00, 0x00, 0x01, 0x00];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UciMessageType {
    Data,
    Command,
}

impl UciMessageType {
    const MASK: u8 = 0xE0;
    const SHIFT: u8 = 5;
    const DATA: u8 = 0;
    const COMMAND: u8 = 1;

    const fn raw(header_byte: u8) -> u8 {
        (header_byte & Self::MASK) >> Self::SHIFT
    }

    const fn from_header_byte(header_byte: u8) -> Option<Self> {
        match Self::raw(header_byte) {
            Self::DATA => Some(Self::Data),
            Self::COMMAND => Some(Self::Command),
            _ => None,
        }
    }
}

/// Frames incoming Host-to-UWBS UCI packets and resyncs on
/// `CORE_DEVICE_RESET_CMD` if invalid header bytes appear.
#[derive(Debug, Default)]
pub struct UciCodec {
    recovering: bool,
}

impl Decoder for UciCodec {
    type Item = Bytes;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if self.recovering && !self.scan_for_reset(src) {
            return Ok(None);
        }

        let Some(&b0) = src.first() else {
            return Ok(None);
        };

        let mt = if let Some(mt) = UciMessageType::from_header_byte(b0) {
            mt
        } else if self.enter_recovery(src, b0) {
            UciMessageType::Command
        } else {
            return Ok(None);
        };

        let &[_, _, b2, b3, ..] = src.as_ref() else {
            return Ok(None);
        };

        let payload_len = match mt {
            UciMessageType::Data => usize::from(u16::from_le_bytes([b2, b3])),
            UciMessageType::Command => usize::from(b3),
        };

        let total_len = UCI_HEADER_SIZE + payload_len;

        if src.len() < total_len {
            src.reserve(total_len - src.len());
            return Ok(None);
        }

        let data = src.split_to(total_len);
        Ok(Some(data.freeze()))
    }
}

impl UciCodec {
    /// Enters recovery on an invalid UCI header byte and discards bytes until
    /// `CORE_DEVICE_RESET_CMD` arrives.
    ///
    /// Returns `true` if `src` already contained `CORE_DEVICE_RESET_CMD` and
    /// has been advanced to it for immediate decoding.
    fn enter_recovery(&mut self, src: &mut BytesMut, header_byte: u8) -> bool {
        let mt = UciMessageType::raw(header_byte);
        warn!(
            code = err::Code::UciInvalidHeader as u32,
            "Invalid UCI header byte {header_byte:#04x} (MT={mt}), entering recovery"
        );
        self.recovering = true;
        self.scan_for_reset(src)
    }

    /// Discards bytes until `CORE_DEVICE_RESET_CMD` appears in `src`.
    ///
    /// Returns `true` once `src` is positioned at `CORE_DEVICE_RESET_CMD` so
    /// `decode()` can yield it immediately.
    fn scan_for_reset(&mut self, src: &mut BytesMut) -> bool {
        if let Some(pos) = src
            .windows(CORE_DEVICE_RESET_CMD.len())
            .position(|window| window == CORE_DEVICE_RESET_CMD)
        {
            info!("Recovered UCI stream at index {pos}");
            src.advance(pos);
            self.recovering = false;
            true
        } else {
            // Retain up to len - 1 trailing bytes for a split reset prefix.
            let keep = CORE_DEVICE_RESET_CMD.len() - 1;
            if src.len() > keep {
                src.advance(src.len() - keep);
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::BufMut;

    use super::*;

    const CORE_DEVICE_RESET: [u8; 5] = [0x20, 0x00, 0x00, 0x01, 0x00];

    #[test]
    fn test_decode_uci_control_packet() {
        let mut codec = UciCodec::default();
        let mut buf = BytesMut::new();
        buf.put_slice(&[0x21, 0x01, 0x00, 0x02, 0xaa, 0xbb]);

        let packet = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(packet.len(), 6);
        assert_eq!(packet.as_ref(), &[0x21, 0x01, 0x00, 0x02, 0xaa, 0xbb]);
    }

    #[test]
    fn test_decode_uci_data_packet() {
        let mut codec = UciCodec::default();
        let mut buf = BytesMut::new();
        buf.put_slice(&[0x00, 0x01, 0x02, 0x00, 0xcc, 0xdd]);

        let packet = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(packet.len(), 6);
        assert_eq!(packet.as_ref(), &[0x00, 0x01, 0x02, 0x00, 0xcc, 0xdd]);
    }

    #[test]
    fn test_decode_uci_partial() {
        let mut codec = UciCodec::default();
        let mut buf = BytesMut::new();
        buf.put_slice(&[0x00, 0x01]);

        let res = codec.decode(&mut buf).unwrap();
        assert!(res.is_none());
        assert_eq!(buf.len(), 2);

        buf.put_slice(&[0x02, 0x00]);
        let res = codec.decode(&mut buf).unwrap();
        assert!(res.is_none());
        assert_eq!(buf.len(), 4);

        buf.put_slice(&[0xcc, 0xdd]);
        let packet = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(packet.len(), 6);
        assert_eq!(packet.as_ref(), &[0x00, 0x01, 0x02, 0x00, 0xcc, 0xdd]);
    }

    #[test]
    fn test_boot_echo_recovers_on_core_device_reset_and_decodes_followup() {
        const BOOT_ECHO: [u8; 9] = [0x60, 0x5e, 0x41, 0x5e, 0x40, 0x5e, 0x41, 0x5e, 0x41];
        const CORE_GET_DEVICE_INFO: [u8; 4] = [0x20, 0x02, 0x00, 0x00];

        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let mut codec = UciCodec::default();
        let mut buf = BytesMut::new();
        buf.put_slice(&BOOT_ECHO);
        buf.put_slice(&CORE_DEVICE_RESET);
        buf.put_slice(&CORE_GET_DEVICE_INFO);

        let first = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(first.as_ref(), &CORE_DEVICE_RESET);

        let second = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(second.as_ref(), &CORE_GET_DEVICE_INFO);
        assert!(buf.is_empty());
        assert_eq!(table.snapshot(), vec![(err::Code::UciInvalidHeader as u32, 1)]);
    }

    #[test]
    fn test_multi_chunk_recovery_counts_error_code_once() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let mut codec = UciCodec::default();
        let mut buf = BytesMut::from(&[0x60, 0x5e, 0x41][..]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_slice(&[0x5e, 0x40, 0x5e, 0x41, 0x5e, 0x41]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_slice(&CORE_DEVICE_RESET);
        let recovered = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(recovered.as_ref(), &CORE_DEVICE_RESET);
        assert!(buf.is_empty());
        assert_eq!(table.snapshot(), vec![(err::Code::UciInvalidHeader as u32, 1)]);
    }

    #[test]
    fn test_recovery_retains_trailing_reset_prefix_across_chunks() {
        let mut codec = UciCodec::default();
        let mut buf = BytesMut::from(&[0x60, 0x5e, 0x41][..]);
        buf.put_slice(&CORE_DEVICE_RESET[..4]);

        assert!(codec.decode(&mut buf).unwrap().is_none());
        assert_eq!(buf.as_ref(), &CORE_DEVICE_RESET[..4]);

        buf.put_u8(CORE_DEVICE_RESET[4]);
        let recovered = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(recovered.as_ref(), &CORE_DEVICE_RESET);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_recovery_ignores_valid_headers_until_core_device_reset() {
        const RESPONSE_HEADER: [u8; 4] = [0x40, 0x00, 0x00, 0x01];
        const VALID_COMMAND: [u8; 4] = [0x21, 0x01, 0x00, 0x00];
        const VALID_DATA: [u8; 5] = [0x01, 0x00, 0x01, 0x00, 0xaa];

        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let mut codec = UciCodec::default();
        let mut buf = BytesMut::from(&RESPONSE_HEADER[..]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_slice(&VALID_COMMAND);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_slice(&VALID_DATA);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_slice(&CORE_DEVICE_RESET);
        let recovered = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(recovered.as_ref(), &CORE_DEVICE_RESET);
        assert!(buf.is_empty());
        assert_eq!(table.snapshot(), vec![(err::Code::UciInvalidHeader as u32, 1)]);
    }

    #[test]
    fn test_separate_recovery_episodes_increment_error_code_each() {
        const RESERVED_MT4_BYTES: [u8; 3] = [0x80, 0x11, 0x22];

        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();
        let mut codec = UciCodec::default();

        // Episode 1: invalid MT=3 followed by split CORE_DEVICE_RESET.
        let mut buf = BytesMut::from(&[0x60, 0x5e, 0x41][..]);
        buf.put_slice(&CORE_DEVICE_RESET[..4]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_u8(CORE_DEVICE_RESET[4]);
        let first = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(first.as_ref(), &CORE_DEVICE_RESET);

        // Episode 2: invalid MT=4 after recovery completed.
        buf.put_slice(&RESERVED_MT4_BYTES);
        buf.put_slice(&CORE_DEVICE_RESET);
        let second = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(second.as_ref(), &CORE_DEVICE_RESET);
        assert!(buf.is_empty());
        assert_eq!(table.snapshot(), vec![(err::Code::UciInvalidHeader as u32, 2)]);
    }

    #[test]
    fn test_all_invalid_message_types_trigger_recovery() {
        // One header byte per invalid Host-to-UWBS message type (MT 2..=7).
        const INVALID_HEADER_BYTES: [u8; 6] = [0x40, 0x60, 0x80, 0xa0, 0xc0, 0xe0];

        for header_byte in INVALID_HEADER_BYTES {
            let mut codec = UciCodec::default();
            let mut buf = BytesMut::from(&[header_byte, 0x00, 0x00, 0x00][..]);
            buf.put_slice(&CORE_DEVICE_RESET);

            let recovered = codec.decode(&mut buf).unwrap().unwrap();
            assert_eq!(recovered.as_ref(), &CORE_DEVICE_RESET, "header={header_byte:#04x}");
            assert!(buf.is_empty(), "header={header_byte:#04x}");
        }
    }
}
