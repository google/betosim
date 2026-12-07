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

//! Information Element (IE) parsing for IEEE 802.11 frames.

use std::fmt;

/// Common Information Element Tags (IDs).
pub mod tags {
    pub const SSID: u8 = 0;
    pub const SUPPORTED_RATES: u8 = 1;
    pub const DS_PARAMETER_SET: u8 = 3;
    pub const TRAFFIC_INDICATION_MAP: u8 = 5;
    pub const TIM: u8 = 5;
    pub const COUNTRY: u8 = 7;
    pub const IBSS_PARAMETER_SET: u8 = 6;
    pub const ERP_INFORMATION: u8 = 42;
    pub const HT_CAPABILITIES: u8 = 45;
    pub const HT_OPERATION: u8 = 61;
    pub const RSN: u8 = 48; // Robust Security Network
    pub const EXTENDED_SUPPORTED_RATES: u8 = 50;
    pub const VENDOR_SPECIFIC: u8 = 221;
    pub const EXTENSION: u8 = 255;

    /// Basic rate bit (bit 7) per IEEE 802.11-2020 §9.4.2.3.
    const BASIC_RATE_FLAG: u8 = 0x80;
    /// Maximum rate octets in Tag 1 (Supported Rates) per IEEE 802.11-2020 §9.4.2.3.
    const MAX_SUPPORTED_RATES: usize = 8;

    /// Country String environment bytes per IEEE 802.11-2020 §9.4.2.9.
    pub const COUNTRY_ENV_ALL: u8 = b' ';
    pub const COUNTRY_ENV_INDOOR: u8 = b'I';
    pub const COUNTRY_ENV_OUTDOOR: u8 = b'O';

    /// Supported Rates resolution (500 kbps per unit) per IEEE 802.11-2020 §9.4.2.3.
    const RATE_UNIT_KBPS: u32 = 500;
    const MAX_RATE_VALUE: u32 = (!BASIC_RATE_FLAG) as u32;

    /// Encodes a data rate in kbps as an IEEE 802.11-2020 §9.4.2.3 rate octet (bits 0..=6).
    const fn encode_rate_kbps(kbps: u32) -> u8 {
        assert!(kbps.is_multiple_of(RATE_UNIT_KBPS));
        let value = kbps / RATE_UNIT_KBPS;
        assert!(value > 0 && value <= MAX_RATE_VALUE);
        value as u8
    }

    /// Encodes a BSS basic rate in kbps (bit 7 set) per IEEE 802.11-2020 §9.4.2.3.
    const fn encode_basic_rate_kbps(kbps: u32) -> u8 {
        encode_rate_kbps(kbps) | BASIC_RATE_FLAG
    }

    /// 2.4 GHz Supported Rates (Tag 1; IEEE 802.11-2020 §9.4.2.3/§16/§18,
    /// matching hostapd `basic_rates_g`).
    pub const SUPPORTED_RATES_DEFAULT: [u8; MAX_SUPPORTED_RATES] = [
        encode_basic_rate_kbps(1_000),
        encode_basic_rate_kbps(2_000),
        encode_basic_rate_kbps(5_500),
        encode_basic_rate_kbps(11_000),
        encode_rate_kbps(6_000),
        encode_rate_kbps(9_000),
        encode_rate_kbps(12_000),
        encode_rate_kbps(18_000),
    ];

    /// 2.4 GHz Extended Supported Rates (Tag 50; IEEE 802.11-2020 §9.4.2.13).
    pub const EXTENDED_SUPPORTED_RATES_DEFAULT: [u8; 4] = [
        encode_rate_kbps(24_000),
        encode_rate_kbps(36_000),
        encode_rate_kbps(48_000),
        encode_rate_kbps(54_000),
    ];

    /// 5 GHz Supported Rates (Tag 1; IEEE 802.11-2020 §9.4.2.3, §17.3.2.2 mandatory OFDM basic
    /// set, matching hostapd `basic_rates_a`).
    pub const SUPPORTED_RATES_5GHZ_DEFAULT: [u8; MAX_SUPPORTED_RATES] = [
        encode_basic_rate_kbps(6_000),
        encode_rate_kbps(9_000),
        encode_basic_rate_kbps(12_000),
        encode_rate_kbps(18_000),
        encode_basic_rate_kbps(24_000),
        encode_rate_kbps(36_000),
        encode_rate_kbps(48_000),
        encode_rate_kbps(54_000),
    ];

    pub const HE_CAPABILITIES: u8 = 35;

    // RSN Constants
    pub const RSN_VER: u16 = 1;
    pub const CIPHER_CCMP: [u8; 4] = [0x00, 0x0F, 0xAC, 0x04];
    pub const AKM_PSK: [u8; 4] = [0x00, 0x0F, 0xAC, 0x02];

    pub const EXTENDED_CAPABILITIES: u8 = 127;
    // Bit 70 is FTM Responder.
    // This requires at least 9 bytes (70 / 8 = 8.75).
    // Byte 0 (Bits 0-7), Byte 8 (Bits 64-71).
    // FTM Responder is Bit 6 in Byte 8 (0-indexed byte).
    // 8 * 8 = 64. 70 - 64 = 6. 1 << 6 = 0x40.
    pub const EXTENDED_CAPABILITIES_FTM_RESPONDER_BIT: u8 = 70;

    // Default Extended Caps (9 bytes) with just FTM Responder enabled for now
    // (if requested) or a helper to build it.
}

/// Helper to set a specific bit in Extended Capabilities
/// Resizes vec if needed.
pub fn set_ext_cap(body: &mut Vec<u8>, bit: u8) {
    let byte_idx = (bit / 8) as usize;
    if byte_idx >= body.len() {
        body.resize(byte_idx + 1, 0);
    }
    if let Some(b) = body.get_mut(byte_idx) {
        *b |= 1 << (bit % 8);
    }
}

/// Represents a parsed Information Element.
#[derive(Clone, Copy)]
pub struct InformationElement<'a> {
    pub id: u8,
    pub length: u8,
    pub body: &'a [u8],
}

impl fmt::Debug for InformationElement<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InformationElement")
            .field("id", &self.id)
            .field("length", &self.length)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Iterator for Information Elements in a byte slice.
pub struct IeIterator<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> IeIterator<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }
}

impl<'a> Iterator for IeIterator<'a> {
    type Item = InformationElement<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (&[id, len], rest) = self.data.get(self.offset..)?.split_first_chunk::<2>()?;
        let body = rest.get(..len as usize)?;
        self.offset += 2 + len as usize;
        Some(InformationElement { id, length: len, body })
    }
}

/// Error returned when an Information Element body exceeds the 255-octet IEEE 802.11 limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IeLengthError {
    pub id: u8,
    pub len: usize,
}

impl fmt::Display for IeLengthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { id, len } = self;
        write!(f, "IE {id} body length {len} exceeds maximum {} octets", u8::MAX)
    }
}

impl std::error::Error for IeLengthError {}

/// Appends an IEEE 802.11 Information Element (`[id, len, body..]`) to `buf`.
///
/// Returns [`IeLengthError`] without modifying `buf` if `body.len()` exceeds `u8::MAX`.
pub fn write_ie(buf: &mut Vec<u8>, id: u8, body: &[u8]) -> Result<(), IeLengthError> {
    let Ok(len) = u8::try_from(body.len()) else {
        return Err(IeLengthError { id, len: body.len() });
    };
    buf.reserve(2 + body.len());
    buf.extend_from_slice(&[id, len]);
    buf.extend_from_slice(body);
    Ok(())
}

/// Appends a fixed-size IEEE 802.11 Information Element whose length is checked at compile time.
pub fn write_ie_fixed<const N: usize>(buf: &mut Vec<u8>, id: u8, body: &[u8; N]) {
    const {
        assert!(N <= u8::MAX as usize, "IE body length exceeds u8::MAX");
    }
    buf.reserve(2 + N);
    buf.extend_from_slice(&[id, N as u8]);
    buf.extend_from_slice(body);
}

/// IEEE 802.11-2020 §9.4.2.9 Country IE subband triplet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountrySubbandTriplet {
    pub first_channel: u8,
    pub num_channels: u8,
    pub max_tx_power_dbm: i8,
}

/// Writes a 6-octet IEEE 802.11-2020 §9.4.2.9 Country IE (3-octet Country String
/// plus one 3-octet subband triplet; already even-length, so no pad byte is needed).
pub fn write_country_ie(buf: &mut Vec<u8>, country: [u8; 3], triplet: CountrySubbandTriplet) {
    let [c0, c1, env] = country;
    write_ie_fixed(
        buf,
        tags::COUNTRY,
        &[
            c0,
            c1,
            env,
            triplet.first_channel,
            triplet.num_channels,
            triplet.max_tx_power_dbm.cast_unsigned(),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_ie_accepts_max_length() {
        let mut out = Vec::new();
        let body = [0xAB; u8::MAX as usize];
        write_ie(&mut out, tags::VENDOR_SPECIFIC, &body).unwrap();
        assert_eq!(out.len(), 2 + u8::MAX as usize);
        assert_eq!(&out[..2], &[tags::VENDOR_SPECIFIC, u8::MAX]);
        assert_eq!(&out[2..], &body);
    }

    #[test]
    fn write_ie_rejects_oversized_body_without_mutating_buf() {
        let mut out = vec![0xAA, 0xBB];
        let body = [0xCD; u8::MAX as usize + 1];
        let err = write_ie(&mut out, tags::SSID, &body).unwrap_err();
        assert_eq!(err, IeLengthError { id: tags::SSID, len: 256 });
        assert_eq!(out, [0xAA, 0xBB]);
    }

    #[test]
    fn write_ie_fixed_writes_header_and_body() {
        let mut out = Vec::new();
        write_ie_fixed(&mut out, tags::DS_PARAMETER_SET, &[6]);
        assert_eq!(out, [tags::DS_PARAMETER_SET, 1, 6]);
    }

    #[test]
    fn write_country_ie_wire_bytes() {
        let mut out = Vec::new();
        write_country_ie(
            &mut out,
            [b'U', b'S', tags::COUNTRY_ENV_ALL],
            CountrySubbandTriplet { first_channel: 1, num_channels: 13, max_tx_power_dbm: 20 },
        );
        assert_eq!(out, [7, 6, b'U', b'S', b' ', 1, 13, 20]);
    }

    #[test]
    fn write_country_ie_encodes_negative_tx_power() {
        let mut out = Vec::new();
        write_country_ie(
            &mut out,
            [b'U', b'S', tags::COUNTRY_ENV_INDOOR],
            CountrySubbandTriplet { first_channel: 1, num_channels: 11, max_tx_power_dbm: -5 },
        );
        assert_eq!(out, [7, 6, b'U', b'S', b'I', 1, 11, 0xFB]);
    }
}
