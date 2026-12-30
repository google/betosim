// Copyright 2025-2026 The Android Open Source Project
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

//! Simultaneous Authentication of Equals (SAE) state machine for WPA3-Personal
//! using Group 19 (NIST P-256) and Hunt-and-Peck password-element derivation.
//!
//! SAE framing, state transitions, and the SHA-256 KDF counter loop over
//! `ffi::Hmac` live here; elliptic-curve, modular scalar, random-sampling, and
//! HMAC primitives are delegated to BoringSSL via [`crate::ffi`] because this
//! crate does not link hostapd or a Rust SAE crate.
//!
//! References:
//! - IEEE Std 802.11-2020 (DOI 10.1109/IEEESTD.2021.9363693,
//!   <https://standards.ieee.org/ieee/802.11/7028/>): Clause 12.4 (SAE).
//! - RFC 5903 (<https://www.rfc-editor.org/rfc/rfc5903>): Section 3.1, 256-bit
//!   Random ECP Group (IANA IKEv2 Group 19 / NIST P-256).
//! - Informational RFC 7664 (<https://www.rfc-editor.org/rfc/rfc7664>):
//!   Section 3.3, Dragonfly Commit Exchange scalar bounds and algebra.
//! - NIST SP 800-186 (Feb 2023, DOI 10.6028/NIST.SP.800-186,
//!   <https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-186.pdf>):
//!   Section 3.2.1.3, Curve P-256 domain parameters (256-bit prime field,
//!   cofactor h = 1, prime order).
//!
//! Comments below write `q` for the P-256 prime group order (following
//! RFC 7664); IEEE Std 802.11-2020 denotes the same order `r`.

use tracing::{debug, error, info};

use crate::ffi::{self, P256_SCALAR_LEN};

/// SAE Finite Cyclic Group identifier (IEEE Std 802.11-2020 12.4.7.4).
enum SaeGroup {
    /// 256-bit Random ECP Group / NIST P-256 (RFC 5903 3.1, IANA Group 19).
    EccP256 = 19,
}

/// PMKID length in octets: leftmost 128 bits of the padded commit-scalar sum
/// (IEEE Std 802.11-2020 12.4.5.4, `L(..., 0, 128)`).
const SAE_PMKID_LEN: usize = 16;

/// Upper bound on rejection-sampling attempts when `(rand + mask) mod q < 2`,
/// matching hostapd's `dragonfly_generate_scalar` (`src/common/dragonfly.c`)
/// so a broken RNG fails cleanly instead of looping forever.
const MAX_SCALAR_SAMPLE_ATTEMPTS: usize = 100;

/// Validated SAE Commit ephemerals with `rand`, `mask`, and
/// `scalar = (rand + mask) mod q` all strictly inside `(1, q)`.
struct CommitEphemerals {
    rand: [u8; P256_SCALAR_LEN],
    mask: [u8; P256_SCALAR_LEN],
    scalar: [u8; P256_SCALAR_LEN],
}

/// SAE State Machine for WPA3-Personal
#[derive(Debug, Clone)]
pub struct SaeStateMachine {
    // Configuration
    own_addr: Vec<u8>,
    peer_addr: Vec<u8>,
    password: Vec<u8>,

    // State
    state: SaeState,
    pwe: Vec<u8>, // Password Element
    pmk: Vec<u8>, // Pairwise Master Key
    kck: Vec<u8>, // Key Confirmation Key
    pmkid: Vec<u8>,

    // Commit Exchange
    rand: Vec<u8>, // Private scalar for Commit
    own_commit_scalar: Vec<u8>,
    own_commit_element: Vec<u8>,
    peer_commit_scalar: Vec<u8>,
    peer_commit_element: Vec<u8>,

    // Verification
    scounter: u16, // Send Counter
    rcounter: u16, // Receive Counter
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum SaeState {
    Nothing,
    Committed,
    #[allow(dead_code)]
    Confirmed,
}

impl SaeStateMachine {
    pub fn new(own_addr: &[u8], peer_addr: &[u8], password: &[u8]) -> Self {
        Self {
            own_addr: own_addr.to_vec(),
            peer_addr: peer_addr.to_vec(),
            password: password.to_vec(),
            state: SaeState::Nothing,
            pwe: Vec::new(),
            pmk: Vec::new(),
            kck: Vec::new(),
            pmkid: Vec::new(),
            rand: Vec::new(),
            own_commit_scalar: Vec::new(),
            own_commit_element: Vec::new(),
            peer_commit_scalar: Vec::new(),
            peer_commit_element: Vec::new(),
            scounter: 0, // 802.11-2016 12.4.8.2: Initialize to 0 or 1
            rcounter: 0,
        }
    }

    /// Generates an SAE Commit body (and derives the PWE if needed) per
    /// IEEE Std 802.11-2020 12.4.5.3 and 12.4.7.4.
    pub fn build_commit(&mut self) -> Option<Vec<u8>> {
        let ephemerals =
            Self::sample_commit_ephemerals(|purpose| ffi::rand_p256_sae_scalar(purpose).ok())?;
        self.build_commit_from(&ephemerals)
    }

    /// Validates that `rand`, `mask`, and `(rand + mask) mod q` all lie in
    /// `(1, q)` and returns the 32-byte commit scalar (IEEE Std 802.11-2020
    /// 12.4.5.3, RFC 7664 3.3).
    fn commit_scalar(
        rand: &[u8; P256_SCALAR_LEN],
        mask: &[u8; P256_SCALAR_LEN],
    ) -> Option<[u8; P256_SCALAR_LEN]> {
        if !ffi::EcP256IsValidSaeScalar(rand) || !ffi::EcP256IsValidSaeScalar(mask) {
            return None;
        }
        let scalar = ffi::EcP256ScalarAdd(rand, mask)?;
        ffi::EcP256IsValidSaeScalar(&scalar).then_some(scalar)
    }

    /// Samples `(rand, mask)` in `(1, q)` with `(rand + mask) mod q` also in
    /// `(1, q)` (IEEE Std 802.11-2020 12.4.5.3, RFC 7664 3.3).
    fn sample_commit_ephemerals(
        mut next_scalar: impl FnMut(&str) -> Option<[u8; P256_SCALAR_LEN]>,
    ) -> Option<CommitEphemerals> {
        for _ in 0..MAX_SCALAR_SAMPLE_ATTEMPTS {
            // Return immediately on RNG failure; `checked_rand_bytes` logs it.
            let rand = next_scalar("SAE commit rand")?;
            let mask = next_scalar("SAE commit mask")?;
            if let Some(scalar) = Self::commit_scalar(&rand, &mask) {
                return Some(CommitEphemerals { rand, mask, scalar });
            }
        }
        error!(
            code = crate::err::Code::SaeScalarSampleExhausted as u32,
            "SAE: Exhausted {MAX_SCALAR_SAMPLE_ATTEMPTS} attempts sampling commit scalars"
        );
        None
    }

    fn build_commit_from(&mut self, ephemerals: &CommitEphemerals) -> Option<Vec<u8>> {
        // 1. Derive PWE via Hunt-and-Peck if absent (IEEE Std 802.11-2020
        //    12.4.4.2.2).
        if self.pwe.is_empty() {
            info!("SAE: Deriving PWE for peer {:?}", self.peer_addr);
            self.pwe = ffi::EcP256CalculatePwe(&self.password, &self.own_addr, &self.peer_addr);
            if self.pwe.is_empty() {
                error!(
                    code = crate::err::Code::SaePweDeriveFailed as u32,
                    "SAE: Failed to derive PWE"
                );
                return None;
            }
        }

        // 2. IEEE Std 802.11-2020 12.4.5.3 / RFC 7664 3.3:
        //      1 < rand, mask < q
        //      commit-scalar = (rand + mask) mod q  (must satisfy 1 < s < q)
        //      COMMIT-ELEMENT = inverse(mask * PWE) = ((0 - mask) mod q) * PWE
        //    Because q * PWE is the point at infinity on P-256 (NIST SP 800-186
        //    3.2.1.3), multiplying by (0 - mask) mod q negates mask * PWE. Note
        //    that neg_mask == 1 is valid when mask == q - 1, so accept any
        //    `Some(neg_mask)` rather than checking `EcP256IsValidSaeScalar`.
        let own_element = ffi::EcP256ScalarSub(&[0u8; P256_SCALAR_LEN], &ephemerals.mask)
            .map_or_else(Vec::new, |neg_mask| ffi::EcP256PointMul(&self.pwe, &neg_mask));

        if own_element.is_empty() {
            error!(
                code = crate::err::Code::SaeCommitGenerateFailed as u32,
                "SAE: Failed to generate commit values"
            );
            return None;
        }

        self.rand = ephemerals.rand.to_vec();
        self.own_commit_scalar = ephemerals.scalar.to_vec();
        self.own_commit_element = own_element;
        self.state = SaeState::Committed;
        self.scounter += 1;

        // 3. Construct Frame Body (IEEE Std 802.11-2020 12.4.7.4):
        //   Group (2B LE) || Scalar (32B BE, fixed-width) || Element (64B X||Y)
        let mut body = Vec::new();
        body.extend_from_slice(&(SaeGroup::EccP256 as u16).to_le_bytes());
        body.extend_from_slice(&self.own_commit_scalar);

        // Element (Expect 64 bytes for P-256 uncompressed without header? No, usually
        // 04 + X + Y) EcP256PointMul returns (04 || X || Y) [65 bytes] or
        // standard uncompressed. SAE Frame expects just x,y?
        // 802.11-2016 9.4.1.25: Finite Cyclic Group field.
        // For ECC: "The x-coordinate ... followed by the y-coordinate"
        // So we strip the '04' prefix if present.
        if let Some((&0x04, rest)) = self.own_commit_element.split_first()
            && rest.len() == 64
        {
            body.extend_from_slice(rest);
        } else if self.own_commit_element.len() == 64 {
            body.extend_from_slice(&self.own_commit_element);
        } else {
            error!(
                code = crate::err::Code::SaeOwnElementLenInvalid as u32,
                "SAE: Invalid element length {}",
                self.own_commit_element.len()
            );
            return None;
        }

        if !self.peer_commit_scalar.is_empty() {
            let _ = self.process_commit();
        }
        Some(body)
    }

    /// Step 2: Process Peer's Commit Message
    pub fn parse_commit(&mut self, body: &[u8]) -> Option<()> {
        if body.len() < 2 + 32 + 64 {
            error!(
                code = crate::err::Code::SaeCommitTooShort as u32,
                "SAE: Commit body too short: {}",
                body.len()
            );
            return None;
        }

        let (group_bytes, rest) = body.split_first_chunk::<2>()?;
        let group = u16::from_le_bytes(*group_bytes);
        if group != SaeGroup::EccP256 as u16 {
            error!(
                code = crate::err::Code::SaeUnsupportedGroup as u32,
                "SAE: Unsupported group {}", group
            );
            return None;
        }

        // Extract Scalar (32 bytes)
        let (scalar, element_raw) = rest.split_first_chunk::<32>()?;
        self.peer_commit_scalar = scalar.to_vec();

        // Extract Element (Remaining bytes, expect 64 or 65? SAE usually sends raw X,Y
        // [64 bytes]) If peer sends 64 bytes, we need to prefix 0x04 for
        // OpenSSL uncompressed format.
        if element_raw.len() == 64 {
            self.peer_commit_element = vec![0x04];
            self.peer_commit_element.extend_from_slice(element_raw);
        } else {
            error!(
                code = crate::err::Code::SaePeerElementLenInvalid as u32,
                "SAE: Unexpected element length {}",
                element_raw.len()
            );
            return None;
        }

        // At this point, we have Peer Scholar & Element.
        // We can optionally compute K now if we have already sent our commit
        // (Simultaneous) or wait. Usually, 'process_commit' implies we received
        // it. If we haven't sent ours, we should 'build_commit' next.

        // Calculate K if we have everything
        if !self.peer_commit_scalar.is_empty()
            && !self.peer_commit_element.is_empty()
            && !self.own_commit_scalar.is_empty()
        {
            self.process_commit()?;
        }

        Some(())
    }

    fn process_commit(&mut self) -> Option<()> {
        debug!("SAE: process_commit started");
        // K = scalar-op(rand, (elem-op(scalar-op(peer-commit-scalar, PWE),
        // PEER-COMMIT-ELEMENT)))
        // 1. tmp1 = peer_scalar * PWE
        let tmp1 = ffi::EcP256PointMul(&self.pwe, &self.peer_commit_scalar);
        if tmp1.is_empty() {
            error!(
                code = crate::err::Code::SaePeerScalarMulFailed as u32,
                "SAE: Failed to compute peer_scalar * PWE. PWE len: {}, Scalar len: {}",
                self.pwe.len(),
                self.peer_commit_scalar.len()
            );
            return None;
        }

        // 2. tmp2 = tmp1 + peer_element
        let tmp2 = ffi::EcP256PointAdd(&tmp1, &self.peer_commit_element);
        if tmp2.is_empty() {
            error!(
                code = crate::err::Code::SaePointAddFailed as u32,
                "SAE: Failed to compute tmp1 + peer_element"
            );
            return None;
        }

        // 3. K_point = rand * tmp2
        let k_point = ffi::EcP256PointMul(&tmp2, &self.rand);
        if k_point.is_empty() {
            error!(code = crate::err::Code::SaeKComputeFailed as u32, "SAE: Failed to compute K");
            return None;
        }

        // k = K.x (coordinate)
        // EcP256PointMul returns (04 || X || Y) [65 bytes] or uncompressed.
        let k = if let Some((&0x04, rest)) = k_point.split_first()
            && rest.len() == 64
            && let Some((x, _)) = rest.split_first_chunk::<32>()
        {
            x.to_vec()
        } else if let Some((x, rest)) = k_point.split_first_chunk::<32>()
            && rest.len() == 32
        {
            x.to_vec()
        } else {
            error!(
                code = crate::err::Code::SaeKPointLenInvalid as u32,
                "SAE: K point invalid length {}",
                k_point.len()
            );
            return None;
        };

        // Key Derivation (SAE-KDF)
        // keyseed = H(0..0 (32 bytes), k)
        let null_key = vec![0u8; 32];
        let keyseed = ffi::Hmac(ffi::DigestType::SHA256, &null_key, &k);

        // IEEE Std 802.11-2020 12.4.5.4:
        //   KCK || PMK = KDF-SHA256-512(keyseed, "SAE KCK and PMK",
        //     (commit-scalar + peer-commit-scalar) mod q)
        // Left-zero-pad the sum to 32 octets (matching hostapd `sae.c`) so
        // leading zero bytes are preserved in both KDF context and PMKID.
        let Some(scalar_sum) =
            ffi::EcP256ScalarAdd(&self.own_commit_scalar, &self.peer_commit_scalar)
        else {
            error!(
                code = crate::err::Code::SaeScalarSumFailed as u32,
                "SAE: Failed to compute commit scalar sum"
            );
            return None;
        };

        let label = "SAE KCK and PMK";
        let kdf_out = self.sha256_kdf(&keyseed, label, &scalar_sum, 512);

        let Some((kck, pmk)) = kdf_out.split_first_chunk::<32>().filter(|(_, pmk)| pmk.len() == 32)
        else {
            error!(
                code = crate::err::Code::SaeKdfOutputLenInvalid as u32,
                "SAE: KDF output invalid length {}",
                kdf_out.len()
            );
            return None;
        };
        self.kck = kck.to_vec();
        self.pmk = pmk.to_vec();

        // IEEE Std 802.11-2020 12.4.5.4:
        //   PMKID = L((commit-scalar + peer-commit-scalar) mod q, 0, 128)
        let (pmkid, _) = scalar_sum.split_at(SAE_PMKID_LEN);
        self.pmkid = pmkid.to_vec();

        info!("SAE: Derived PMK, KCK, PMKID");
        Some(())
    }

    fn sha256_kdf(&self, key: &[u8], label: &str, context: &[u8], bits: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let buf_len = bits.div_ceil(8);
        let mut counter: u16 = 1;
        let mut pos = 0;
        let len_le = (bits as u16).to_le_bytes();

        while pos < buf_len {
            let mut data = Vec::new();
            data.extend_from_slice(&counter.to_le_bytes());
            data.extend_from_slice(label.as_bytes());
            data.extend_from_slice(context);
            data.extend_from_slice(&len_le);

            let hash = ffi::Hmac(ffi::DigestType::SHA256, key, &data);

            let needed = buf_len - pos;
            let chunk = hash.get(..needed).unwrap_or(&hash);
            out.extend_from_slice(chunk);
            pos += chunk.len();
            counter += 1;
        }
        out
    }

    /// Step 3: Generate Confirm Message
    pub fn build_confirm(&mut self) -> Option<Vec<u8>> {
        if self.kck.is_empty() {
            error!(
                code = crate::err::Code::SaeKckMissing as u32,
                "SAE: KCK not derived, cannot build confirm"
            );
            return None;
        }

        // TODO: Implement Verification Hash (Cn) logic
        // For now, return a placeholder to verify state machine flow
        let mut body = Vec::new();
        // scounter (2 bytes LE)
        body.extend_from_slice(&self.scounter.to_le_bytes());
        // Confirm string (32 bytes)
        body.extend(std::iter::repeat_n(0xAA, 32));

        if !self.peer_commit_scalar.is_empty() {
            let _ = self.process_commit();
        }
        Some(body)
    }

    pub fn parse_confirm(&mut self, body: &[u8]) -> Option<()> {
        if body.len() < 2 + 32 {
            // counter + 32-byte hash
            error!(
                code = crate::err::Code::SaeConfirmTooShort as u32,
                "SAE: Confirm body too short"
            );
            return None;
        }

        let (rc_bytes, _) = body.split_first_chunk::<2>()?;
        let rc = u16::from_le_bytes(*rc_bytes);
        // let peer_confirm = &body[2..34];

        // Verify peer confirm
        self.rcounter = rc;

        Some(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::err::Code;

    const OWN_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    const PEER_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
    const PASSWORD: &[u8] = b"sae-test-password";
    const SHORT_INVALID_MAC: [u8; 5] = [0x02; 5];
    const UNSUPPORTED_GROUP_ID: u16 = 99;
    const P256_ELEMENT_XY_LEN: usize = 64;
    const P256_UNCOMPRESSED_POINT_LEN: usize = 65;
    const SAE_GROUP_ID_LEN: usize = 2;
    const UNCOMPRESSED_POINT_PREFIX: u8 = 0x04;
    const SHA256_DIGEST_LEN: usize = 32;
    const TRUNCATED_BODY_LEN: usize = 10;

    fn hex(s: &str) -> Vec<u8> {
        let (chunks, remainder) = s.as_bytes().as_chunks::<2>();
        assert_eq!(remainder, b"", "odd hex length");
        chunks
            .iter()
            .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 16).unwrap())
            .collect()
    }

    fn hex_scalar(s: &str) -> [u8; P256_SCALAR_LEN] {
        hex(s).try_into().expect("32-byte scalar hex")
    }

    fn small_scalar(last_byte: u8) -> [u8; P256_SCALAR_LEN] {
        let mut scalar = [0u8; P256_SCALAR_LEN];
        scalar[P256_SCALAR_LEN - 1] = last_byte;
        scalar
    }

    impl SaeStateMachine {
        fn build_commit_with_ephemerals(
            &mut self,
            rand: [u8; P256_SCALAR_LEN],
            mask: &[u8; P256_SCALAR_LEN],
        ) -> Option<Vec<u8>> {
            let scalar = Self::commit_scalar(&rand, mask)?;
            self.build_commit_from(&CommitEphemerals { rand, mask: *mask, scalar })
        }
    }

    fn capture_error_stats<F: FnOnce()>(f: F) -> Vec<(u32, u32)> {
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));
        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        tracing::subscriber::with_default(subscriber, f);
        table.snapshot()
    }

    #[test]
    fn test_sae_pwe_derive_failed_records_error_stat() {
        let mut sm = SaeStateMachine::new(&SHORT_INVALID_MAC, &PEER_MAC, PASSWORD);
        let snap = capture_error_stats(|| {
            assert!(sm.build_commit().is_none());
        });
        assert_eq!(snap, vec![(Code::SaePweDeriveFailed as u32, 1)]);
    }

    #[test]
    fn test_sae_commit_generate_failed_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        sm.pwe = vec![0x04, 0x01];
        let snap = capture_error_stats(|| {
            assert!(sm.build_commit().is_none());
        });
        assert_eq!(snap, vec![(Code::SaeCommitGenerateFailed as u32, 1)]);
        assert_eq!((sm.state, sm.scounter), (SaeState::Nothing, 0));
        assert_eq!(sm.rand, Vec::<u8>::new());
        assert_eq!(sm.own_commit_scalar, Vec::<u8>::new());
        assert_eq!(sm.own_commit_element, Vec::<u8>::new());
    }

    #[test]
    fn test_sae_commit_too_short_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let snap = capture_error_stats(|| {
            assert!(sm.parse_commit(&[0u8; TRUNCATED_BODY_LEN]).is_none());
        });
        assert_eq!(snap, vec![(Code::SaeCommitTooShort as u32, 1)]);
    }

    #[test]
    fn test_sae_unsupported_group_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let mut body = UNSUPPORTED_GROUP_ID.to_le_bytes().to_vec();
        body.extend_from_slice(&[0u8; P256_SCALAR_LEN + P256_ELEMENT_XY_LEN]);
        let snap = capture_error_stats(|| {
            assert!(sm.parse_commit(&body).is_none());
        });
        assert_eq!(snap, vec![(Code::SaeUnsupportedGroup as u32, 1)]);
    }

    #[test]
    fn test_sae_peer_element_len_invalid_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let mut body = (SaeGroup::EccP256 as u16).to_le_bytes().to_vec();
        body.extend_from_slice(&[1u8; P256_SCALAR_LEN]);
        body.extend_from_slice(&[2u8; P256_UNCOMPRESSED_POINT_LEN]);
        let snap = capture_error_stats(|| {
            assert!(sm.parse_commit(&body).is_none());
        });
        assert_eq!(snap, vec![(Code::SaePeerElementLenInvalid as u32, 1)]);
    }

    #[test]
    fn test_sae_peer_scalar_mul_failed_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        sm.pwe = vec![0x04, 0x01];
        sm.peer_commit_scalar = vec![1; P256_SCALAR_LEN];
        let snap = capture_error_stats(|| {
            assert!(sm.process_commit().is_none());
        });
        assert_eq!(snap, vec![(Code::SaePeerScalarMulFailed as u32, 1)]);
    }

    #[test]
    fn test_sae_point_add_failed_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        sm.build_commit().expect("valid own commit");
        sm.peer_commit_scalar = vec![1; P256_SCALAR_LEN];
        sm.peer_commit_element = vec![0x04; P256_UNCOMPRESSED_POINT_LEN];
        let snap = capture_error_stats(|| {
            assert!(sm.process_commit().is_none());
        });
        assert_eq!(snap, vec![(Code::SaePointAddFailed as u32, 1)]);
    }

    #[test]
    fn test_sae_empty_rand_scalar_records_k_compute_or_point_len_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let mut peer = SaeStateMachine::new(&PEER_MAC, &OWN_MAC, PASSWORD);
        sm.build_commit().expect("valid own commit");
        peer.build_commit().expect("valid peer commit");

        sm.peer_commit_scalar = peer.own_commit_scalar;
        sm.peer_commit_element = peer.own_commit_element;
        sm.rand.clear();

        let snap = capture_error_stats(|| {
            assert!(sm.process_commit().is_none());
        });
        // OpenSSL 3 encodes the point at infinity as [0x00] (76005);
        // BoringSSL returns 0 (78005).
        assert!(
            snap == vec![(Code::SaeKComputeFailed as u32, 1)]
                || snap == vec![(Code::SaeKPointLenInvalid as u32, 1)],
            "unexpected SAE K error stats: {snap:?}"
        );
    }

    #[test]
    fn test_sae_kck_missing_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let snap = capture_error_stats(|| {
            assert!(sm.build_confirm().is_none());
        });
        assert_eq!(snap, vec![(Code::SaeKckMissing as u32, 1)]);
    }

    #[test]
    fn test_sae_confirm_too_short_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let snap = capture_error_stats(|| {
            assert!(sm.parse_confirm(&[0u8; TRUNCATED_BODY_LEN]).is_none());
        });
        assert_eq!(snap, vec![(Code::SaeConfirmTooShort as u32, 1)]);
    }

    #[test]
    fn test_sae_scalar_sum_failed_records_error_stat() {
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let mut peer = SaeStateMachine::new(&PEER_MAC, &OWN_MAC, PASSWORD);
        sm.build_commit().expect("valid own commit");
        peer.build_commit().expect("valid peer commit");

        sm.peer_commit_scalar = peer.own_commit_scalar;
        sm.peer_commit_element = peer.own_commit_element;
        sm.own_commit_scalar.clear();

        let snap = capture_error_stats(|| {
            assert!(sm.process_commit().is_none());
        });
        assert_eq!(snap, vec![(Code::SaeScalarSumFailed as u32, 1)]);
        assert_eq!(sm.kck, Vec::<u8>::new());
        assert_eq!(sm.pmk, Vec::<u8>::new());
        assert_eq!(sm.pmkid, Vec::<u8>::new());
    }

    #[test]
    fn test_sae_commit_scalar_rejects_out_of_range_scalars() {
        let valid = [0x11u8; P256_SCALAR_LEN];
        let one = small_scalar(1);
        let mask_for_zero =
            ffi::EcP256ScalarSub(&[0u8; P256_SCALAR_LEN], &valid).expect("q - valid");
        let mask_for_one = ffi::EcP256ScalarSub(&one, &valid).expect("q + 1 - valid");

        let cases = [
            ("rand == 1", one, valid),
            ("mask == 1", valid, one),
            ("scalar == 0", valid, mask_for_zero),
            ("scalar == 1", valid, mask_for_one),
        ];
        for (label, rand, mask) in cases {
            assert_eq!(SaeStateMachine::commit_scalar(&rand, &mask), None, "{label}");
        }
    }

    #[test]
    fn test_sae_build_commit_accepts_mask_at_order_minus_one() {
        // When mask == q - 1 and rand == 3, (rand + mask) mod q == 2 and
        // neg_mask == 1, so COMMIT-ELEMENT == 1 * PWE == PWE (not -PWE) per
        // IEEE Std 802.11-2020 12.4.5.3.
        let rand = small_scalar(3);
        let order_minus_one =
            ffi::EcP256ScalarSub(&[0u8; P256_SCALAR_LEN], &small_scalar(1)).expect("q - 1");
        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);

        let commit = sm.build_commit_with_ephemerals(rand, &order_minus_one).expect("valid commit");
        assert_eq!(commit.len(), SAE_GROUP_ID_LEN + P256_SCALAR_LEN + P256_ELEMENT_XY_LEN);
        assert_eq!(sm.own_commit_scalar, small_scalar(2));
        assert_eq!(sm.own_commit_element, sm.pwe);
        assert_eq!(
            commit.get(SAE_GROUP_ID_LEN + P256_SCALAR_LEN..),
            sm.pwe.strip_prefix(&[UNCOMPRESSED_POINT_PREFIX])
        );
    }

    #[test]
    fn test_sae_two_peers_derive_matching_keys() {
        let mut local = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let mut peer = SaeStateMachine::new(&PEER_MAC, &OWN_MAC, PASSWORD);
        let local_commit = local
            .build_commit_with_ephemerals([0x11; P256_SCALAR_LEN], &[0x22; P256_SCALAR_LEN])
            .expect("local commit");
        let peer_commit = peer
            .build_commit_with_ephemerals([0x33; P256_SCALAR_LEN], &[0x44; P256_SCALAR_LEN])
            .expect("peer commit");

        local.parse_commit(&peer_commit).expect("parse peer commit");
        peer.parse_commit(&local_commit).expect("parse local commit");
        assert_eq!(local.kck.len(), SHA256_DIGEST_LEN);
        assert_eq!(local.kck, peer.kck);
        assert_eq!(local.pmk, peer.pmk);
        assert_eq!(local.pmkid, peer.pmkid);
    }

    #[test]
    fn test_sae_sample_commit_ephemerals_retries_invalid_candidates() {
        let valid_rand = [0x11u8; P256_SCALAR_LEN];
        let valid_mask = [0x22u8; P256_SCALAR_LEN];
        let mask_for_zero =
            ffi::EcP256ScalarSub(&[0u8; P256_SCALAR_LEN], &valid_rand).expect("q - rand");
        let mut draws = [valid_rand, mask_for_zero, valid_rand, valid_mask].into_iter();

        let snap = capture_error_stats(|| {
            let sampled = SaeStateMachine::sample_commit_ephemerals(|_| draws.next())
                .expect("valid ephemerals after retry");
            assert_eq!((sampled.rand, sampled.mask), (valid_rand, valid_mask));
            assert_eq!(sampled.scalar, [0x33u8; P256_SCALAR_LEN]);
        });
        assert_eq!(snap, Vec::new());
        assert_eq!(draws.len(), 0);
    }

    #[test]
    fn test_sae_sample_commit_ephemerals_fails_after_max_attempts() {
        let valid_rand = [0x11u8; P256_SCALAR_LEN];
        let mask_for_zero =
            ffi::EcP256ScalarSub(&[0u8; P256_SCALAR_LEN], &valid_rand).expect("q - rand");
        let mut draws = [valid_rand, mask_for_zero].into_iter().cycle();
        let mut calls = 0usize;

        let snap = capture_error_stats(|| {
            let sampled = SaeStateMachine::sample_commit_ephemerals(|_| {
                calls += 1;
                draws.next()
            });
            assert!(sampled.is_none());
        });
        assert_eq!(calls, 2 * MAX_SCALAR_SAMPLE_ATTEMPTS);
        assert_eq!(snap, vec![(Code::SaeScalarSampleExhausted as u32, 1)]);
    }

    #[test]
    fn test_sae_sample_commit_ephemerals_stops_immediately_on_rng_failure() {
        let valid_rand = [0x11u8; P256_SCALAR_LEN];
        for (label, fail_on_call) in [("rand failure", 1usize), ("mask failure", 2)] {
            let mut calls = 0usize;
            let snap = capture_error_stats(|| {
                let sampled = SaeStateMachine::sample_commit_ephemerals(|_| {
                    calls += 1;
                    (calls != fail_on_call).then_some(valid_rand)
                });
                assert!(sampled.is_none(), "{label}");
            });
            assert_eq!(calls, fail_on_call, "{label}");
            assert_eq!(snap, Vec::new(), "{label}");
        }
    }

    #[test]
    fn test_sae_leading_zero_scalar_padded_to_32_bytes() {
        // Choose ephemerals so both `own_commit_scalar` (2 leading 0x00 bytes)
        // and `(own + peer) mod q` (1 leading 0x00 byte) require fixed-width
        // 32-byte big-endian serialization via BoringSSL. PEER_COMMIT, KCK,
        // and PMKID are synthetic vectors for OWN_MAC, PEER_MAC, and PASSWORD
        // (not from IEEE Std 802.11-2020 Annex J.10), independently computed
        // via NIST P-256 Hunt-and-Peck and KDF-SHA256-512.
        const OWN_RAND: &str = "11224578abdf1245789ace01346799bcf0124578abdf1245789ace01346799bd";
        const OWN_MASK: &str = "eeddccbaaa99887866554433221100ffabc4c76951b126fc5a0f0ef61e742650";
        const PEER_COMMIT: &str = concat!(
            "13000001010101010101010101010101010101010101010101010101010101010101",
            "d1cb5a48e613ff8c227964002a689cc34a363be61b8aee6c2a6d8906c7fc991cff5c",
            "725428d3934a6df9079a3df6faebf964d0c67e25997553002219ca87cc1c",
        );
        const OWN_SCALAR: &str = "0000123456789abcdef0123456789abcdef0123456789abcdef0123456789abc";
        const KCK: &str = "4247110677e53c991b58df91ac77d69631cce3a4a4059a61a916c5d494b926e9";
        const PMKID: &str = "0001133557799bbddff1133557799bbd";

        let mut sm = SaeStateMachine::new(&OWN_MAC, &PEER_MAC, PASSWORD);
        let commit = sm
            .build_commit_with_ephemerals(hex_scalar(OWN_RAND), &hex_scalar(OWN_MASK))
            .expect("commit with leading-zero scalar");
        let expected_own_scalar = hex(OWN_SCALAR);
        assert_eq!(commit.len(), SAE_GROUP_ID_LEN + P256_SCALAR_LEN + P256_ELEMENT_XY_LEN);
        assert_eq!(sm.own_commit_scalar, expected_own_scalar);
        assert_eq!(
            commit.get(SAE_GROUP_ID_LEN..SAE_GROUP_ID_LEN + P256_SCALAR_LEN),
            Some(expected_own_scalar.as_slice())
        );

        sm.parse_commit(&hex(PEER_COMMIT)).expect("peer commit");
        assert_eq!(sm.kck, hex(KCK));
        assert_eq!(sm.pmkid, hex(PMKID));
    }
}
