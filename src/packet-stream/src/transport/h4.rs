// Copyright 2023-2026 The Android Open Source Project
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

/* H4 message type */
const H4_CMD_TYPE: u8 = 1;
const H4_ACL_TYPE: u8 = 2;
const H4_SCO_TYPE: u8 = 3;
const H4_EVT_TYPE: u8 = 4;
const H4_ISO_TYPE: u8 = 5;

/* HCI message preamble size */
const HCI_CMD_PREAMBLE_SIZE: usize = 3;
const HCI_ACL_PREAMBLE_SIZE: usize = 4;
const HCI_SCO_PREAMBLE_SIZE: usize = 3;
const HCI_EVT_PREAMBLE_SIZE: usize = 2;
const HCI_ISO_PREAMBLE_SIZE: usize = 4;

#[derive(Debug, Default)]
pub struct H4Codec {
    recovering: bool,
}

impl Decoder for H4Codec {
    type Item = Bytes;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if self.recovering && !self.scan_for_reset(src) {
            return Ok(None);
        }

        // 1. Peek at the Indicator byte
        let Some(&h4_type) = src.first() else {
            return Ok(None);
        };

        // 2. Check for valid H4 type
        let (h4_type, preamble_size) = match h4_type {
            H4_CMD_TYPE => (h4_type, HCI_CMD_PREAMBLE_SIZE),
            H4_ACL_TYPE => (h4_type, HCI_ACL_PREAMBLE_SIZE),
            H4_SCO_TYPE => (h4_type, HCI_SCO_PREAMBLE_SIZE),
            H4_EVT_TYPE => (h4_type, HCI_EVT_PREAMBLE_SIZE),
            H4_ISO_TYPE => (h4_type, HCI_ISO_PREAMBLE_SIZE),
            _ => {
                if !self.enter_recovery(src, h4_type) {
                    return Ok(None);
                }
                (H4_CMD_TYPE, HCI_CMD_PREAMBLE_SIZE)
            }
        };

        if src.len() < 1 + preamble_size {
            return Ok(None); // Wait for more header data
        }

        // 3. Calculate payload length
        // Note: src has NOT been advanced, so indices are 0-based from start of packet
        let payload_length = match (h4_type, src.as_ref()) {
            (H4_CMD_TYPE | H4_SCO_TYPE, &[_, _, _, len, ..]) | (H4_EVT_TYPE, &[_, _, len, ..]) => {
                len as usize
            }
            (H4_ACL_TYPE, &[_, _, _, l0, l1, ..]) => u16::from_le_bytes([l0, l1]) as usize,
            (H4_ISO_TYPE, &[_, _, _, l0, l1, ..]) => {
                (usize::from(l1 & 0x0f) << 8) | usize::from(l0)
            }
            _ => {
                warn!("Unexpected H4 type: {h4_type:#x}");
                return Ok(None);
            }
        };

        let total_len = 1 + preamble_size + payload_length;

        if src.len() < total_len {
            // Reserve space to avoid reallocations
            src.reserve(total_len - src.len());
            return Ok(None);
        }

        // 4. Extract the full packet including the H4 indicator byte
        let data = src.split_to(total_len);
        let payload = data.freeze(); // Zero-copy conversion to Bytes

        Ok(Some(payload))
    }
}

impl H4Codec {
    /// Enter recovery on an invalid H4 indicator byte and discard bytes until
    /// an HCI Reset command arrives.
    ///
    /// Cuttlefish sometimes sends invalid bytes in the virtio-console to
    /// rootcanal/netsim when the emulator is restarted in the middle of
    /// HCI exchanges. This function recovers from this situation.
    ///
    /// Returns `true` if `src` already contained an HCI Reset command and has
    /// been advanced to it for immediate decoding.
    fn enter_recovery(&mut self, src: &mut BytesMut, h4_type: u8) -> bool {
        warn!(
            code = err::Code::H4InvalidType as u32,
            "Invalid H4 type {h4_type}, entering recovery"
        );
        self.recovering = true;
        self.scan_for_reset(src)
    }

    /// Skip received bytes until the HCI Reset command is present in `src`.
    ///
    /// Returns `true` once `src` has been advanced to the HCI Reset command so
    /// the caller can decode it immediately in the current `decode()` call.
    fn scan_for_reset(&mut self, src: &mut BytesMut) -> bool {
        const RESET_COMMAND: [u8; 4] = [0x01, 0x03, 0x0c, 0x00];

        if let Some(pos) =
            src.windows(RESET_COMMAND.len()).position(|window| window == RESET_COMMAND)
        {
            info!("Recovered at index {pos}");
            src.advance(pos);
            self.recovering = false;
            true
        } else {
            // No full header found. Keep partial match at the end if any.
            let keep = RESET_COMMAND.len() - 1;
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

    const HCI_RESET: [u8; 4] = [0x01, 0x03, 0x0c, 0x00];

    #[test]
    fn test_decode_command() {
        let mut codec = H4Codec::default();
        let mut buf = BytesMut::new();
        // Command: Type(1), Opcode(0x0102), Len(1), Payload(0x03)
        buf.put_u8(H4_CMD_TYPE);
        buf.put_u8(0x02);
        buf.put_u8(0x01);
        buf.put_u8(0x01);
        buf.put_u8(0x03);

        let packet = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(packet.len(), 5);
        assert_eq!(packet.as_ref(), &[H4_CMD_TYPE, 0x02, 0x01, 0x01, 0x03]);
    }

    #[test]
    fn test_decode_partial() {
        let mut codec = H4Codec::default();
        let mut buf = BytesMut::new();
        buf.put_u8(H4_CMD_TYPE);
        buf.put_u8(0x02);

        let res = codec.decode(&mut buf).unwrap();
        assert!(res.is_none());
        assert_eq!(buf.len(), 2);
    }

    #[test]
    fn test_recovery() {
        let mut codec = H4Codec::default();
        let mut buf = BytesMut::new();
        // Invalid type followed by garbage then reset pattern
        buf.put_u8(0xFF);
        buf.put_slice(&[0xaa, 0xbb]);
        buf.put_slice(&[0x01, 0x03, 0x0c, 0x00]); // Reset command

        // Decode skips the invalid prefix and immediately yields the reset
        // command so FramedRead does not stall waiting for more input.
        let packet = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(packet.as_ref(), &[H4_CMD_TYPE, 0x03, 0x0c, 0x00]);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_decode_empty_buffer_returns_none() {
        let mut codec = H4Codec::default();
        let mut empty = BytesMut::new();
        assert!(codec.decode(&mut empty).unwrap().is_none());
    }

    #[test]
    fn test_decode_partial_acl_payload_returns_none() {
        const PARTIAL_ACL_PKT: &[u8] = &[H4_ACL_TYPE, 0x01, 0x20, 0x04, 0x00, 0xaa, 0xbb];

        let mut codec = H4Codec::default();
        // ACL header (1 + 4 bytes) claiming 4 payload bytes, with only 2 present.
        let mut partial_acl = BytesMut::from(PARTIAL_ACL_PKT);
        assert!(codec.decode(&mut partial_acl).unwrap().is_none());
        assert_eq!(partial_acl.len(), 1 + HCI_ACL_PREAMBLE_SIZE + 2);
    }

    #[test]
    fn test_decode_complete_packet_per_h4_type() {
        const ACL_PKT: &[u8] = &[H4_ACL_TYPE, 0x01, 0x20, 0x02, 0x00, 0xaa, 0xbb];
        const SCO_PKT: &[u8] = &[H4_SCO_TYPE, 0x02, 0x00, 0x02, 0xcc, 0xdd];
        const EVT_PKT: &[u8] = &[H4_EVT_TYPE, 0x0e, 0x02, 0x01, 0x03];
        // H4Codec::decode reads the ISO length as ((l1 & 0x0f) << 8) | l0 (12 bits), so the
        // upper bits set in l1=0xc0 are ignored and l0=0x03 yields 3 payload bytes.
        const ISO_PKT: &[u8] = &[H4_ISO_TYPE, 0x10, 0x20, 0x03, 0xc0, 0x11, 0x22, 0x33];

        let test_cases = [("ACL", ACL_PKT), ("SCO", SCO_PKT), ("EVT", EVT_PKT), ("ISO", ISO_PKT)];

        let mut codec = H4Codec::default();
        for (label, expected_frame) in test_cases {
            let mut buf = BytesMut::from(expected_frame);
            let pkt = codec
                .decode(&mut buf)
                .unwrap_or_else(|e| panic!("{label}: decode failed: {e}"))
                .unwrap_or_else(|| panic!("{label}: expected complete frame"));
            assert_eq!(pkt.as_ref(), expected_frame, "{label}: decoded frame mismatch");
            assert!(buf.is_empty(), "{label}: buffer should be empty after decode");
        }
    }

    #[test]
    fn test_decode_iso_extended_length_packet() {
        // H4Codec::decode reads the ISO length as ((l1 & 0x0f) << 8) | l0 (12 bits), so l1=0xc1
        // contributes only 0x01, giving (0x01 << 8) | 0x01 = 257 payload bytes.
        const ISO_LONG_HDR: &[u8] = &[H4_ISO_TYPE, 0x10, 0x20, 0x01, 0xc1];
        const ISO_EXTENDED_LEN: usize = 257;

        let mut codec = H4Codec::default();
        let mut iso_long = BytesMut::from(ISO_LONG_HDR);
        iso_long.put_slice(&vec![0x7e; ISO_EXTENDED_LEN]);
        let iso_long_pkt = codec.decode(&mut iso_long).unwrap().unwrap();
        assert_eq!(iso_long_pkt.len(), 1 + HCI_ISO_PREAMBLE_SIZE + ISO_EXTENDED_LEN);
        assert!(iso_long.is_empty());
    }

    #[test]
    fn test_recover_retains_trailing_prefix_across_chunks() {
        const GARBAGE_PREFIX: &[u8] = &[0xff, 0xaa, 0xbb];
        const RESET_COMMAND: &[u8] = &[H4_CMD_TYPE, 0x03, 0x0c, 0x00];

        let mut codec = H4Codec::default();
        let mut buf = BytesMut::from(GARBAGE_PREFIX);
        buf.put_slice(&RESET_COMMAND[..3]);

        assert!(codec.decode(&mut buf).unwrap().is_none());
        assert_eq!(buf.as_ref(), &RESET_COMMAND[..3]);

        buf.put_u8(RESET_COMMAND[3]);
        let recovered = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(recovered.as_ref(), RESET_COMMAND);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_decode_invalid_type_records_error_code() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();

        let mut codec = H4Codec::default();
        let mut buf = BytesMut::from(&[0xff, 0xaa, 0xbb, H4_CMD_TYPE, 0x03, 0x0c, 0x00][..]);
        let packet = codec.decode(&mut buf).unwrap().unwrap();

        assert_eq!(packet.as_ref(), &[H4_CMD_TYPE, 0x03, 0x0c, 0x00]);
        assert_eq!(table.snapshot(), vec![(err::Code::H4InvalidType as u32, 1)]);
    }

    #[test]
    fn test_multi_chunk_recovery_counts_error_code_once() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();

        let mut codec = H4Codec::default();
        let mut buf = BytesMut::from(&[0x5e, 0xaa, 0xbb, 0xcc][..]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_slice(&[0x40, 0x41, 0x42]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_slice(&[0x43, 0x44]);
        buf.put_slice(&HCI_RESET);
        let recovered = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(recovered.as_ref(), HCI_RESET);
        assert!(buf.is_empty());
        assert_eq!(table.snapshot(), vec![(err::Code::H4InvalidType as u32, 1)]);
    }

    #[test]
    fn test_recovery_ignores_valid_h4_indicator_until_hci_reset() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();

        let mut codec = H4Codec::default();
        let mut buf = BytesMut::from(&[0xff, 0xaa, 0xbb, H4_CMD_TYPE, 0x02, 0x01][..]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        // Appending [0x01, 0x03] would form a fake 5-byte HCI command if
        // recovery exited early, followed by another invalid indicator byte.
        buf.put_slice(&[0x01, 0x03, 0xfe, 0xdd]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_slice(&HCI_RESET);
        let recovered = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(recovered.as_ref(), HCI_RESET);
        assert!(buf.is_empty());
        assert_eq!(table.snapshot(), vec![(err::Code::H4InvalidType as u32, 1)]);
    }

    #[test]
    fn test_separate_recovery_episodes_increment_error_code_each() {
        let (table, _guard) = common::util::netsim_logger::isolated_error_stats();

        let mut codec = H4Codec::default();
        // Episode 1: HCI Reset split across two chunks.
        let mut buf = BytesMut::from(&[0xff, 0xaa, 0xbb][..]);
        buf.put_slice(&HCI_RESET[..3]);
        assert!(codec.decode(&mut buf).unwrap().is_none());

        buf.put_u8(HCI_RESET[3]);
        let first_reset = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(first_reset.as_ref(), HCI_RESET);

        // Episode 2: fresh out-of-sync bytes after recovery completed.
        buf.put_slice(&[0xfe, 0x11, 0x22]);
        buf.put_slice(&HCI_RESET);
        let second_reset = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(second_reset.as_ref(), HCI_RESET);
        assert!(buf.is_empty());
        assert_eq!(table.snapshot(), vec![(err::Code::H4InvalidType as u32, 2)]);
    }
}
