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

use std::time::Duration;

use bytes::Bytes;
use netsim_packets::{HwsimFrame, Ieee80211, MacAddress};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum InfraTarget {
    None,
    Ap,
    Slirp,
}

#[derive(Debug)]
pub struct TxPacketState {
    pub(super) infra_target: InfraTarget,
    /// delivery to other stations (peers) in the simulated medium.
    /// This covers: unicast to another station, multicast, and broadcast.
    pub(super) stations: bool,
    /// Whether this frame is a valid empty ToDS Null or QoS Null frame for a hosted AP from a
    /// station whose uplink port is unblocked or that is associated with that BSSID.
    pub(super) is_hosted_ap_nullfunc: bool,
    pub(super) frame: HwsimFrame,
    pub(super) plaintext_ieee80211: Option<Ieee80211>,
    pub(super) plaintext_bytes: Option<Bytes>,
}

impl TxPacketState {
    pub(super) fn ieee80211(&self) -> &Ieee80211 {
        self.plaintext_ieee80211.as_ref().unwrap_or(&self.frame.ieee80211)
    }

    pub(super) fn ieee80211_bytes(&self) -> Bytes {
        if let Some(bytes) = &self.plaintext_bytes {
            bytes.clone()
        } else if let Some(ieee80211) = &self.plaintext_ieee80211 {
            Bytes::copy_from_slice(ieee80211.as_bytes())
        } else {
            self.frame.data.clone().into()
        }
    }

    pub(super) fn into_ieee80211(self) -> Ieee80211 {
        self.plaintext_ieee80211.unwrap_or(self.frame.ieee80211)
    }
}

/// Unresolved unicast FTM Action frame targeting an AP BSSID that requires an
/// asynchronous AP lookup before completing TX processing.
#[derive(Debug)]
pub struct PendingApFtm {
    pub(super) client_id: u32,
    pub(super) tx_state: TxPacketState,
    pub(super) acked: bool,
    pub(super) now: Duration,
}

impl PendingApFtm {
    /// Returns the destination BSSID/DA for the pending AP FTM request.
    pub fn destination(&self) -> MacAddress {
        self.tx_state.ieee80211().get_destination()
    }
}

/// Synchronous outcome of [`crate::Medium::handle_guest_packet`].
#[must_use]
#[derive(Debug)]
pub enum GuestPacketOutcome {
    Done,
    PendingApFtm(Box<PendingApFtm>),
}
