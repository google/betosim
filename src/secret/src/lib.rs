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

#![deny(unsafe_code)]

//! Wrapper for sensitive user inputs such as proxy URLs with credentials or
//! Wi-Fi passphrases.
//!
//! `Secret<T>` formats as `<redacted>` for `Debug` and `Display`, so a derived
//! `Debug` or `tracing` field cannot print the raw value. It intentionally
//! omits `serde::Serialize` so wire structs that derive `Serialize` fail to
//! compile instead of silently sending `"<redacted>"`. Log-only structs can opt
//! in with `#[serde(serialize_with = "Secret::serialize_redacted")]` or
//! `#[serde(serialize_with = "Secret::serialize_option_redacted")]`. Code must
//! call [`Secret::expose_secret`] or [`Secret::into_exposed`] at the point
//! where the raw value is actually consumed.

use std::fmt;

use serde::Serializer;

const REDACTED: &str = "<redacted>";

/// Holds a sensitive value and hides it from `Debug` and `Display`.
///
/// Intentionally omits `serde::Serialize`; see [`Secret::serialize_redacted`]
/// and [`Secret::serialize_option_redacted`] for opt-in redacted serialization
/// on log-only structs.
#[derive(Clone)]
pub struct Secret<T>(T);

impl<T> Secret<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// Returns the raw value. Call this only where the value is consumed.
    pub fn expose_secret(&self) -> &T {
        &self.0
    }

    /// Consumes the wrapper and returns the raw value. Call this only where
    /// the value is handed to code that needs it in plaintext.
    pub fn into_exposed(self) -> T {
        self.0
    }

    /// Serializes this value as `"<redacted>"` for opt-in
    /// `#[serde(serialize_with = "Secret::serialize_redacted")]` on log-only
    /// structs.
    pub fn serialize_redacted<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }

    /// Serializes `Some(_)` as `"<redacted>"` (via `serialize_some`) and `None`
    /// as `None` (via `serialize_none`, `null` in JSON) for opt-in
    /// `#[serde(serialize_with = "Secret::serialize_option_redacted")]` on
    /// log-only structs.
    pub fn serialize_option_redacted<S: Serializer>(
        value: &Option<Self>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(_) => serializer.serialize_some(REDACTED),
            None => serializer.serialize_none(),
        }
    }
}

impl<T> From<T> for Secret<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl<T> fmt::Display for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW: &str = "http://user:password@proxy.example.com:8080";

    #[test]
    fn debug_prints_placeholder() {
        let secret = Secret::new(RAW.to_string());

        assert_eq!(format!("{secret:?}"), "<redacted>");
        assert_eq!(format!("{:?}", Some(secret)), "Some(<redacted>)");
    }

    #[test]
    fn display_prints_placeholder() {
        let secret = Secret::new(RAW.to_string());

        assert_eq!(format!("{secret}"), "<redacted>");
    }

    #[test]
    fn serialize_redacted_emits_placeholder() {
        let secret = Secret::new(RAW.to_string());

        assert_eq!(
            secret.serialize_redacted(serde_json::value::Serializer).unwrap(),
            serde_json::json!("<redacted>")
        );
    }

    #[test]
    fn serialize_option_redacted_emits_placeholder_for_some() {
        let secret = Secret::new(RAW.to_string());

        assert_eq!(
            Secret::serialize_option_redacted(&Some(secret), serde_json::value::Serializer)
                .unwrap(),
            serde_json::json!("<redacted>")
        );
    }

    #[test]
    fn serialize_option_redacted_emits_null_for_none() {
        assert_eq!(
            Secret::serialize_option_redacted(
                &None::<Secret<String>>,
                serde_json::value::Serializer,
            )
            .unwrap(),
            serde_json::Value::Null
        );
    }

    #[test]
    fn secret_does_not_implement_serialize() {
        trait AmbiguousIfSerialize<Marker> {
            fn check() {}
        }
        impl<T: ?Sized> AmbiguousIfSerialize<()> for T {}
        impl<T: ?Sized + serde::Serialize> AmbiguousIfSerialize<u8> for T {}

        // Fails to compile with an ambiguity error if `Serialize` is ever
        // implemented for `Secret`.
        <Secret<String> as AmbiguousIfSerialize<_>>::check();
    }

    #[test]
    fn expose_secret_returns_raw_value() {
        let secret = Secret::from(RAW.to_string());

        assert_eq!(secret.expose_secret(), RAW);
        assert_eq!(secret.into_exposed(), RAW);
    }
}
