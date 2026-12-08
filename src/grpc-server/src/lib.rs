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

pub(crate) mod frontend;

pub(crate) mod access_point;
pub(crate) mod ble_service;
pub mod casimir;
pub(crate) mod cell;
mod err;
pub(crate) mod frontend_converter;
pub mod nfc;
pub(crate) mod packet_stream_converter;
pub(crate) mod reflection;
pub(crate) mod wifi;

pub(crate) mod packet_streamer;
pub(crate) mod server;

pub use packet_streamer::{ChannelTransportListener, PacketStreamerService};
pub use server::{start, start_ephemeral_loopback_server};
