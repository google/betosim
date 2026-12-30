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
#![allow(non_snake_case)]

use tracing::error;

use crate::{err::Code, error::ApError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DigestType {
    MD5 = 0,
    SHA1 = 1,
    SHA256 = 2,
    SHA384 = 3,
    SHA512 = 4,
}

#[cxx::bridge(namespace = "netsim::hostap")]
#[allow(unreachable_pub)]
mod hostap_ffi {
    // SAFETY:
    // 1. Necessity: We use C++ FFI because the `bssl-crypto` Rust crate (and
    //    `bssl-sys` bindings) currently lack complete support for:
    //    - Generic AES-CCM (Required for WPA/EAPOL). `bssl-crypto` only supports
    //      GCM.
    //    - AES Key Wrap (RFC 3394). `AES_wrap_key` is not exposed in safe wrappers.
    //    - Legacy HMAC-MD5/SHA1/SHA384. `bssl-crypto` only supports
    //      HMAC-SHA256/512.
    //    Rewriting these using raw `bssl-sys` FFI is redundant given the existing
    // C++ shim.
    // 2. Soundness:
    //    - The `cxx` crate handles ABI compatibility and type safety for `Vec<u8>`
    //      <-> `std::vector`.
    //    - The C++ implementation (`crypto_ffi.cc`) checks all buffer sizes and
    //      OpenSSL return values, returning empty vectors or `false` on failure
    //      rather than triggering undefined behavior.
    //    - No raw pointers are exposed or manipulated without length checks in the
    //      C++ shim.
    unsafe extern "C++" {
        include!("crypto_ffi.h");

        fn Hmac(digest_type: u8, key: &[u8], data: &[u8]) -> Vec<u8>;
        fn Sha(digest_type: u8, data: &[u8]) -> Vec<u8>;
        fn AesWrap(kek: &[u8], plain: &[u8]) -> Vec<u8>;
        fn AesUnwrap(kek: &[u8], cipher: &[u8]) -> Vec<u8>;
        fn AesCcmEncrypt(
            key: &[u8],
            nonce: &[u8],
            aad: &[u8],
            plain: &[u8],
            out_data: &mut Vec<u8>,
            tag_len: usize,
        ) -> bool;
        fn AesCcmDecrypt(
            key: &[u8],
            nonce: &[u8],
            aad: &[u8],
            cipher_with_tag: &[u8],
            out_plain: &mut Vec<u8>,
            tag_len: usize,
        ) -> bool;
        fn RandBytes(len: usize) -> Vec<u8>;
        fn ConstantTimeEq(a: &[u8], b: &[u8]) -> bool;
        // PBKDF2
        fn Pbkdf2HmacSha1(password: &[u8], salt: &[u8], iterations: u32, key_len: usize)
        -> Vec<u8>;
        // SAE / ECC P-256
        fn EcP256CalculatePwe(password: &[u8], address1: &[u8], address2: &[u8]) -> Vec<u8>;
        fn EcP256PointMul(point_src: &[u8], scalar: &[u8]) -> Vec<u8>;
        fn EcP256PointAdd(point_a: &[u8], point_b: &[u8]) -> Vec<u8>;
        fn EcP256ScalarAdd(a: &[u8], b: &[u8]) -> Vec<u8>;
        fn EcP256ScalarSub(a: &[u8], b: &[u8]) -> Vec<u8>;
        fn EcP256IsValidSaeScalar(scalar: &[u8]) -> bool;
        fn EcP256RandomSaeScalar() -> Vec<u8>;
    }
}

pub fn Hmac(digest_type: DigestType, key: &[u8], data: &[u8]) -> Vec<u8> {
    self::hostap_ffi::Hmac(digest_type as u8, key, data)
}

pub fn Sha(digest_type: DigestType, data: &[u8]) -> Vec<u8> {
    self::hostap_ffi::Sha(digest_type as u8, data)
}

pub fn AesWrap(kek: &[u8], plain: &[u8]) -> Vec<u8> {
    self::hostap_ffi::AesWrap(kek, plain)
}

pub fn AesUnwrap(kek: &[u8], cipher: &[u8]) -> Vec<u8> {
    self::hostap_ffi::AesUnwrap(kek, cipher)
}

pub fn AesCcmEncrypt(
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    plain: &[u8],
    out_data: &mut Vec<u8>,
    tag_len: usize,
) -> bool {
    self::hostap_ffi::AesCcmEncrypt(key, nonce, aad, plain, out_data, tag_len)
}

pub fn AesCcmDecrypt(
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    cipher_with_tag: &[u8],
    out_plain: &mut Vec<u8>,
    tag_len: usize,
) -> bool {
    self::hostap_ffi::AesCcmDecrypt(key, nonce, aad, cipher_with_tag, out_plain, tag_len)
}

pub fn RandBytes(len: usize) -> Vec<u8> {
    self::hostap_ffi::RandBytes(len)
}

pub fn ConstantTimeEq(a: &[u8], b: &[u8]) -> bool {
    self::hostap_ffi::ConstantTimeEq(a, b)
}

fn checked_rand_bytes<const N: usize>(bytes: Vec<u8>, purpose: &str) -> Result<[u8; N], ApError> {
    <[u8; N]>::try_from(bytes).map_err(|got| {
        error!(
            code = Code::RandBytesFailed as u32,
            got_len = got.len(),
            expected_len = N,
            "failed to generate {purpose}"
        );
        ApError::Internal(format!("failed to generate {purpose}").into())
    })
}

pub fn rand_bytes<const N: usize>(purpose: &str) -> Result<[u8; N], ApError> {
    checked_rand_bytes(RandBytes(N), purpose)
}

/// Fixed-width big-endian length in octets of a NIST P-256 scalar or field
/// coordinate (256 bits; NIST SP 800-186 3.2.1.3, IEEE Std 802.11-2020
/// 12.4.7.4).
pub const P256_SCALAR_LEN: usize = 32;

/// Samples a uniform 32-byte big-endian P-256 SAE scalar in `(1, q)` via
/// BoringSSL (IEEE Std 802.11-2020 12.4.5.3, RFC 7664 3.3).
pub fn rand_p256_sae_scalar(purpose: &str) -> Result<[u8; P256_SCALAR_LEN], ApError> {
    checked_rand_bytes(self::hostap_ffi::EcP256RandomSaeScalar(), purpose)
}

pub fn Pbkdf2HmacSha1(password: &[u8], salt: &[u8], iterations: u32, key_len: usize) -> Vec<u8> {
    self::hostap_ffi::Pbkdf2HmacSha1(password, salt, iterations, key_len)
}

pub fn EcP256CalculatePwe(password: &[u8], address1: &[u8], address2: &[u8]) -> Vec<u8> {
    self::hostap_ffi::EcP256CalculatePwe(password, address1, address2)
}

pub fn EcP256PointMul(point_src: &[u8], scalar: &[u8]) -> Vec<u8> {
    self::hostap_ffi::EcP256PointMul(point_src, scalar)
}

pub fn EcP256PointAdd(point_a: &[u8], point_b: &[u8]) -> Vec<u8> {
    self::hostap_ffi::EcP256PointAdd(point_a, point_b)
}

pub fn EcP256ScalarAdd(a: &[u8], b: &[u8]) -> Option<[u8; P256_SCALAR_LEN]> {
    self::hostap_ffi::EcP256ScalarAdd(a, b).try_into().ok()
}

pub fn EcP256ScalarSub(a: &[u8], b: &[u8]) -> Option<[u8; P256_SCALAR_LEN]> {
    self::hostap_ffi::EcP256ScalarSub(a, b).try_into().ok()
}

pub fn EcP256IsValidSaeScalar(scalar: &[u8]) -> bool {
    self::hostap_ffi::EcP256IsValidSaeScalar(scalar)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn test_checked_rand_bytes_accepts_expected_length() {
        let input = [0xA5u8; 16];
        let output = checked_rand_bytes::<16>(input.to_vec(), "WPA GTK").unwrap();
        assert_eq!(output, input);
    }

    #[test]
    fn test_checked_rand_bytes_rejects_short_buffer_and_records_error_stat() {
        let table = Arc::new(ErrorStatsTable::new());
        let subscriber =
            tracing_subscriber::registry().with(ErrorStatsLayer::with_table(Arc::clone(&table)));

        let _multi_dispatch_guard = tracing::Dispatch::new(tracing_subscriber::registry());
        let result = tracing::subscriber::with_default(subscriber, || {
            checked_rand_bytes::<32>(Vec::new(), "WPA ANonce")
        });

        assert!(matches!(result, Err(ApError::Internal(_))));
        assert_eq!(table.snapshot(), vec![(Code::RandBytesFailed as u32, 1)]);
    }
}
