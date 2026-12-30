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

#pragma once

#include <vector>

#include "rust/cxx.h"

namespace netsim {
namespace hostap {

enum class DigestType : uint8_t { MD5, SHA1, SHA256, SHA384, SHA512 };

// Hmac
rust::Vec<uint8_t> Hmac(uint8_t digest_type, rust::Slice<const uint8_t> key,
                        rust::Slice<const uint8_t> data);
// SHA Hash
rust::Vec<uint8_t> Sha(uint8_t digest_type, rust::Slice<const uint8_t> data);
rust::Vec<uint8_t> AesWrap(rust::Slice<const uint8_t> kek,
                           rust::Slice<const uint8_t> plain);
rust::Vec<uint8_t> AesUnwrap(rust::Slice<const uint8_t> kek,
                             rust::Slice<const uint8_t> cipher);

bool AesCcmEncrypt(rust::Slice<const uint8_t> key,
                   rust::Slice<const uint8_t> nonce,
                   rust::Slice<const uint8_t> aad,
                   rust::Slice<const uint8_t> plain,
                   rust::Vec<uint8_t> &out_data, size_t tag_len);

bool AesCcmDecrypt(rust::Slice<const uint8_t> key,
                   rust::Slice<const uint8_t> nonce,
                   rust::Slice<const uint8_t> aad,
                   rust::Slice<const uint8_t> cipher_with_tag,
                   rust::Vec<uint8_t> &out_plain, size_t tag_len);

// PBKDF2
rust::Vec<uint8_t> Pbkdf2HmacSha1(rust::Slice<const uint8_t> password,
                                  rust::Slice<const uint8_t> salt,
                                  uint32_t iterations, size_t key_len);

// SAE / ECC P-256 Primitives
rust::Vec<uint8_t> EcP256CalculatePwe(rust::Slice<const uint8_t> password,
                                      rust::Slice<const uint8_t> address1,
                                      rust::Slice<const uint8_t> address2);

// Returns (x, y) concatenated (32 bytes each) or empty on failure
rust::Vec<uint8_t> EcP256PointMul(rust::Slice<const uint8_t> point_src,
                                  rust::Slice<const uint8_t> scalar);

// Returns (x, y) concatenated (32 bytes each) or empty on failure
rust::Vec<uint8_t> EcP256PointAdd(rust::Slice<const uint8_t> point_a,
                                  rust::Slice<const uint8_t> point_b);

// Returns (a + b) mod q as a fixed-width 32-byte big-endian scalar, or empty
// on failure. Requires 32-byte unsigned big-endian inputs a and b (values >= q
// are reduced mod q). q is the NIST P-256 group order (NIST SP 800-186
// 3.2.1.3, RFC 5903 3.1), preserving leading zeros for IEEE Std 802.11-2020
// 12.4.5.3, 12.4.5.4, and 12.4.7.4.
rust::Vec<uint8_t> EcP256ScalarAdd(rust::Slice<const uint8_t> a,
                                   rust::Slice<const uint8_t> b);

// Returns (a - b) mod q as a fixed-width 32-byte big-endian scalar, or empty
// on failure. Requires 32-byte unsigned big-endian inputs a and b (values >= q
// are reduced mod q). Used to compute (0 - mask) mod q for
// COMMIT-ELEMENT = inverse(mask * PWE) (IEEE Std 802.11-2020 12.4.5.3).
rust::Vec<uint8_t> EcP256ScalarSub(rust::Slice<const uint8_t> a,
                                   rust::Slice<const uint8_t> b);

// Returns true iff scalar is a fixed-width 32-byte big-endian integer in
// (1, q) for NIST P-256 (IEEE Std 802.11-2020 12.4.5.3 / 12.4.5.4).
bool EcP256IsValidSaeScalar(rust::Slice<const uint8_t> scalar);

// Samples a uniform NIST P-256 scalar in [2, q) as a fixed-width 32-byte
// big-endian integer, or empty on failure (IEEE Std 802.11-2020 12.4.5.3,
// RFC 7664 3.3).
rust::Vec<uint8_t> EcP256RandomSaeScalar();

// Returns len random bytes or empty on failure
rust::Vec<uint8_t> RandBytes(size_t len);

// Returns false on length mismatch; compares equal-length contents in constant
// time via BoringSSL CRYPTO_memcmp (used to verify SAE Confirm digests,
// IEEE Std 802.11-2020 12.4.5.6).
bool ConstantTimeEq(rust::Slice<const uint8_t> a, rust::Slice<const uint8_t> b);

}  // namespace hostap
}  // namespace netsim
