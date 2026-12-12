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

#[cfg(feature = "testing")]
mod logger;
#[cfg(feature = "testing")]
pub use logger::setup;

#[cfg(feature = "testing")]
mod mocks;
#[cfg(feature = "testing")]
pub use mocks::{DisconnectedSink, PinnedSink, mock_broken_sink, mock_sink, mock_stream};

#[cfg(feature = "testing")]
mod net;
#[cfg(feature = "testing")]
pub use net::ReservedClosedPort;
