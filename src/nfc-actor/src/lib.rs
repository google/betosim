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

mod accessory;
mod apdu;
pub mod err;
mod error;
mod lifecycle;
mod nfc_actor;
mod scene;
mod service;
mod stats;
mod t4at;
#[cfg(test)]
mod test_utils;

mod client;

// Re-export core types
pub use ::casimir;
pub use accessory::RfAccessory;
use actor_framework::ResourceActor;
pub use client::NfcClient;
pub use error::NfcError;
pub use netsim_model::NfcTagError;
pub use nfc_actor::{NfcAction, NfcActionResult, NfcActor, NfcMode};
pub use scene::{RfReader, RfWriter, SceneClient};
pub use service::NciCodec;
pub use stats::{NfcApi, NfcServiceStats, NfcStats};
pub use t4at::T4atTag;

/// Creates a new NFC actor framework instance and client.
pub fn new() -> (ResourceActor<NfcActor>, NfcClient) {
    let (runner, client) = ResourceActor::new(32);
    (runner, NfcClient::new(client))
}
