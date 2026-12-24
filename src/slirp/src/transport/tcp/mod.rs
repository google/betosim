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

//! Pure-Rust sans-IO TCP proxy, queues, congestion control, and RFC 9293 session logic.

mod congestion_control;
mod frame;
mod proxy;
mod queue;
mod recv;
mod send;
mod seq;
mod session;
#[cfg(test)]
mod tests;

use std::time::Duration;

use netsim_packets::{Ipv4Header, MAX_ETHERNET_IP_MTU, TcpHeader};
pub use proxy::{InboundTcpPacket, TcpProxy};
#[cfg(test)]
pub use session::MAX_MSS_V6;

pub use crate::config::MAX_TCP_SESSIONS;

/// Conservative cap on concurrent half-open connects to limit SYN-flood socket tasks.
pub const MAX_PENDING_CONNECTS: usize = MAX_TCP_SESSIONS / 4;

// 128 KiB per-direction TCP buffer (allocated lazily per flow; wscale = 2 when
// negotiated with the guest), matching C libslirp's TCP_SNDSPACE/RCVSPACE.
pub const TCP_BUFFER_SIZE: usize = 128 * 1024;
/// Maximum bytes allowed in flight between the core and host socket per direction
/// (matches `TCP_BUFFER_SIZE` so one full window stays pipelined).
pub const TCP_MAX_IN_FLIGHT_BYTES: usize = TCP_BUFFER_SIZE;
/// Maximum payload chunk passed in one [`crate::TcpAction::Send`] or
/// [`crate::TcpAction::GrantReadCredits`] unit (keeps 4 pipelined host socket operations without
/// oversizing slabs).
pub const TCP_CHUNK_SIZE: usize = TCP_MAX_IN_FLIGHT_BYTES / 4;
/// Upper bound on bytes a stalled TCP session holds in each direction
/// (`TCP_BUFFER_SIZE` queued plus `TCP_MAX_IN_FLIGHT_BYTES` in flight).
pub const TCP_MAX_STALLED_BYTES: usize = TCP_BUFFER_SIZE + TCP_MAX_IN_FLIGHT_BYTES;

const TCP_MAX_WRITES_IN_FLIGHT: usize = TCP_MAX_IN_FLIGHT_BYTES / TCP_CHUNK_SIZE;
const TCP_INITIAL_READ_CREDITS: usize = TCP_MAX_IN_FLIGHT_BYTES / TCP_CHUNK_SIZE;

// RFC 791 / RFC 1122 minimum IPv4 reassembly buffer size.
const IPV4_MIN_REASSEMBLY_MTU: usize = 576;
// RFC 9293 section 3.7.1 default IPv4 MSS when the peer omits the MSS option.
const DEFAULT_MSS_V4: u16 = (IPV4_MIN_REASSEMBLY_MTU - Ipv4Header::LEN - TcpHeader::LEN) as u16;
pub const MAX_MSS_V4: u16 = (MAX_ETHERNET_IP_MTU - Ipv4Header::LEN - TcpHeader::LEN) as u16;
// RFC 6298 section 2.1 initial retransmission timeout.
const INITIAL_RTO: Duration = Duration::from_secs(1);
// RFC 6298 section 2.4 minimum retransmission timeout.
const MIN_RTO: Duration = Duration::from_secs(1);
// RFC 6298 section 2.5 maximum retransmission timeout lower bound.
const MAX_RTO: Duration = Duration::from_mins(1);
// Matches C libslirp's TCPTV_KEEP_INIT (75 s) while connecting or in SYN-RECEIVED.
pub const TCP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(75);
