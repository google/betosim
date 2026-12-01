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

#![deny(unsafe_code)]

//! Device Actor
//!
//! This crate provides the `DeviceActor` which manages the lifecycle of devices
//! and their associated chips.

mod device_actor;
pub mod err;
mod error;
mod lifecycle;
mod service;
mod stats;
#[cfg(test)]
mod test_utils;
mod utils;

pub mod client;
pub use actor_framework::{ResourceActor, ResourceClient};
pub use client::DeviceClient;
pub use device_actor::DeviceActor;
pub use device_api::{DeviceAction, DeviceActionResult};
pub use error::DeviceError;

/// Creates a new Device actor runner and its client.
pub fn new() -> (ResourceActor<DeviceActor>, DeviceClient) {
    let (runner, client) = ResourceActor::new(32);
    // TODO: Expose configuration for timeouts
    (runner, DeviceClient::new(Box::new(client)))
}
