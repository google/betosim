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

//! Typed error codes for the `daemon` crate (`10000..=19999`, `code % 1000`
//! sub-band `+000..+499`; `common` uses `+500..+999`; `go/netsim-error-stats-dd`).
//!
//! Pass as `code = err::Code::Variant as u32` to `error!` / `warn!` so
//! `ErrorStatsLayer` records them in `NetsimStats.error_stats`. Codes are
//! stable telemetry IDs: never renumber or reuse an existing code.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Code {
    // +0001..+1999: Config & Input
    ChipInfoMissingChip = 10001,
    InvalidEnvPort = 10002,
    /// `--fd_startup_str` failed JSON parsing as `DualFdConfig`.
    #[cfg_attr(not(all(unix, feature = "cuttlefish")), allow(dead_code))]
    InvalidFdStartup = 10003,
    CuttlefishConfigReadFailed = 10004,
    CuttlefishConfigParseFailed = 10005,
    UnsupportedChipKind = 10006,

    // +2000..+3999: OS & System I/O
    /// Discovery `.lock` inode changed; newer daemon owns `netsim.ini`.
    InstanceLockBusy = 12000,
    TcpForwarderBindFailed = 12001,
    /// Querying OS file identity for the open `.lock` handle failed.
    IniLockIdentityFailed = 12002,
    ArtifactZipFailed = 12003,
    StdStreamRedirectFailed = 12004,
    #[cfg_attr(not(unix), allow(dead_code))]
    SigtermListenFailed = 12005,
    ArtifactZipTimeout = 12006,
    ArtifactZipTaskPanicked = 12007,
    /// Acquiring `.init.lock` to unlink `netsim.ini` at teardown failed.
    IniUnlinkLockUnavailable = 12008,
    IniRemoveFailed = 12009,
    /// Deleting the renamed `.lock.retired.*` file after eviction failed.
    RetiredLockRemoveFailed = 12010,
    /// Windows volume returned non-unique 64-bit file index (`0`/`MAX`).
    #[cfg_attr(not(windows), allow(dead_code))]
    IniLockIndexNotUnique = 12011,
    /// Skipped unlinking `netsim.ini` because lock identity was missing.
    IniUnlinkIdentityUnavailable = 12012,
    #[cfg_attr(not(all(unix, feature = "cuttlefish")), allow(dead_code))]
    DualFdListenerAddFailed = 12013,
    #[cfg_attr(not(all(unix, feature = "cuttlefish")), allow(dead_code))]
    DualFdListenerCreateFailed = 12014,
    /// Registering the Windows `CTRL_CLOSE_EVENT` handler failed.
    #[cfg_attr(not(windows), allow(dead_code))]
    CtrlCloseListenFailed = 12015,
    CtrlCListenFailed = 12016,

    // +4000..+5999: Client & Transport
    LoopbackStreamFailed = 14000,
    StreamRegisterFailed = 14001,
    MainListenerAcceptFailed = 14002,
    /// Cuttlefish forwarder read failed on the guest packet stream.
    #[cfg_attr(not(feature = "cuttlefish"), allow(dead_code))]
    BridgeUpstreamGuestFailed = 14003,
    #[cfg_attr(not(feature = "cuttlefish"), allow(dead_code))]
    InitInfoSerializeFailed = 14004,
    /// Cuttlefish forwarder write failed on the guest packet sink.
    #[cfg_attr(not(feature = "cuttlefish"), allow(dead_code))]
    BridgeDownstreamGuestFailed = 14005,
    #[cfg_attr(not(feature = "cuttlefish"), allow(dead_code))]
    ConnectorAcceptFailed = 14006,
    GuestPacketStreamFailed = 14007,
    #[cfg_attr(not(feature = "cuttlefish"), allow(dead_code))]
    InitInfoSendFailed = 14008,

    // +6000..+7999: Internal & State
    /// Lock owner `netsimd` failed liveness probes; evicting stale lock.
    StaleDaemonDetected = 16000,
    DefaultApCreateFailed = 16001,
    SlirpActorShutdownFailed = 16002,
    /// Teardown exceeded `TEARDOWN_WATCHDOG_TIMEOUT` before releasing `.lock`.
    TeardownWatchdogFired = 16003,
    LinkActorShutdownFailed = 16004,
    ChipActorShutdownFailed = 16005,
    CaptureActorShutdownFailed = 16006,
    TestBeaconCreateFailed = 16007,
    DeviceActorPanicked = 16008,
    SecondaryServerPanicked = 16009,
    ActorTeardownTimeout = 16010,
    SecondaryServerExitedEarly = 16011,
    SecondaryServerTaskSetEmpty = 16012,
    BluetoothActorShutdownFailed = 16013,
}

#[cfg(test)]
mod tests {
    use super::Code;

    // Uniqueness is enforced at compile time by rustc (E0081).
    #[test]
    fn test_codes_in_daemon_subband() {
        use Code::*;
        for code in [
            ChipInfoMissingChip,
            InvalidEnvPort,
            InvalidFdStartup,
            CuttlefishConfigReadFailed,
            CuttlefishConfigParseFailed,
            UnsupportedChipKind,
            InstanceLockBusy,
            TcpForwarderBindFailed,
            IniLockIdentityFailed,
            ArtifactZipFailed,
            StdStreamRedirectFailed,
            SigtermListenFailed,
            ArtifactZipTimeout,
            ArtifactZipTaskPanicked,
            IniUnlinkLockUnavailable,
            IniRemoveFailed,
            RetiredLockRemoveFailed,
            IniLockIndexNotUnique,
            IniUnlinkIdentityUnavailable,
            DualFdListenerAddFailed,
            DualFdListenerCreateFailed,
            CtrlCloseListenFailed,
            CtrlCListenFailed,
            LoopbackStreamFailed,
            StreamRegisterFailed,
            MainListenerAcceptFailed,
            BridgeUpstreamGuestFailed,
            InitInfoSerializeFailed,
            BridgeDownstreamGuestFailed,
            ConnectorAcceptFailed,
            GuestPacketStreamFailed,
            InitInfoSendFailed,
            StaleDaemonDetected,
            DefaultApCreateFailed,
            SlirpActorShutdownFailed,
            TeardownWatchdogFired,
            LinkActorShutdownFailed,
            ChipActorShutdownFailed,
            CaptureActorShutdownFailed,
            TestBeaconCreateFailed,
            DeviceActorPanicked,
            SecondaryServerPanicked,
            ActorTeardownTimeout,
            SecondaryServerExitedEarly,
            SecondaryServerTaskSetEmpty,
            BluetoothActorShutdownFailed,
        ] {
            let val = code as u32;
            assert!((10_001..=19_999).contains(&val), "{code:?} ({val}) out of DAEMON band");
            assert!(val % 1000 < 500, "{code:?} ({val}) out of daemon sub-band (+000..=+499)");
            // No wildcard: new variants fail to compile here.
            let band = match code {
                ChipInfoMissingChip
                | InvalidEnvPort
                | InvalidFdStartup
                | CuttlefishConfigReadFailed
                | CuttlefishConfigParseFailed
                | UnsupportedChipKind => 10_001..=11_999,
                InstanceLockBusy
                | TcpForwarderBindFailed
                | IniLockIdentityFailed
                | ArtifactZipFailed
                | StdStreamRedirectFailed
                | SigtermListenFailed
                | ArtifactZipTimeout
                | ArtifactZipTaskPanicked
                | IniUnlinkLockUnavailable
                | IniRemoveFailed
                | RetiredLockRemoveFailed
                | IniLockIndexNotUnique
                | IniUnlinkIdentityUnavailable
                | DualFdListenerAddFailed
                | DualFdListenerCreateFailed
                | CtrlCloseListenFailed
                | CtrlCListenFailed => 12_000..=13_999,
                LoopbackStreamFailed
                | StreamRegisterFailed
                | MainListenerAcceptFailed
                | BridgeUpstreamGuestFailed
                | InitInfoSerializeFailed
                | BridgeDownstreamGuestFailed
                | ConnectorAcceptFailed
                | GuestPacketStreamFailed
                | InitInfoSendFailed => 14_000..=15_999,
                StaleDaemonDetected
                | DefaultApCreateFailed
                | SlirpActorShutdownFailed
                | TeardownWatchdogFired
                | LinkActorShutdownFailed
                | ChipActorShutdownFailed
                | CaptureActorShutdownFailed
                | TestBeaconCreateFailed
                | DeviceActorPanicked
                | SecondaryServerPanicked
                | ActorTeardownTimeout
                | SecondaryServerExitedEarly
                | SecondaryServerTaskSetEmpty
                | BluetoothActorShutdownFailed => 16_000..=17_999,
            };
            assert!(band.contains(&val), "{code:?} ({val}) out of category band {band:?}");
        }
    }
}
