// Copyright 2022 The Android Open Source Project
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

use std::{fmt, iter, path::PathBuf, str::FromStr};

use clap::{
    Args, Parser, Subcommand, ValueEnum,
    builder::{PossibleValue, TypedValueParser},
};
use hex::{FromHexError, decode as hex_to_bytes};

#[derive(Debug, Parser)]
pub struct NetsimArgs {
    #[command(subcommand)]
    pub command: Command,
    /// Set verbose mode
    #[arg(short, long)]
    pub verbose: bool,
    /// Set custom grpc port
    #[arg(short, long)]
    pub port: Option<i32>,
    /// Set netsimd instance number to connect
    #[arg(short, long)]
    pub instance: Option<u16>,
    /// Set vsock cid:port pair
    #[arg(long)]
    pub vsock: Option<String>,
    /// Print output in JSON format
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Debug, Subcommand, PartialEq)]
#[command(infer_subcommands = true)]
pub enum Command {
    /// Print Netsim version information
    Version,
    /// Control the radio state of a device
    Radio(Radio),
    /// Set the device location
    Move(Move),
    /// Display device(s) information
    Devices(Devices),
    /// Reset Netsim device scene
    Reset,
    /// Control the packet capture functionalities with commands: list, patch,
    /// get
    #[command(subcommand, visible_alias("pcap"))]
    Capture(Capture),
    /// Opens netsim artifacts directory (log, pcaps)
    Artifact,
    /// A fixed simulated radio node (BLE beacon or UWB anchor)
    #[command(subcommand, visible_alias("anchor"))]
    Beacon(Beacon),
    /// Open Bumble Hive Web Page
    Bumble,
    /// Manage Link properties
    #[command(subcommand)]
    Link(Link),
    /// Manage Access Point (AP) properties
    #[command(subcommand)]
    Ap(crate::ap::args::ApCommand),
    /// Manage Bluetooth Low Energy (BLE) properties
    #[command(subcommand)]
    Ble(crate::ble::args::BleCommand),
    /// Manage GSM properties (cellular/modem)
    #[command(subcommand, visible_aliases(["cell", "modem"]))]
    Gsm(crate::gsm::args::GsmCommand),
    /// Manage SMS properties
    #[command(subcommand)]
    Sms(crate::sms::args::SmsCommand),
    /// Manage Near-Field Communication (NFC) properties
    #[command(subcommand)]
    Nfc(crate::nfc::args::NfcCommand),
}

impl Command {
    /// Rejects commands that cannot produce JSON output before daemon discovery
    /// or local side effects (browser launches, file creation, or banners).
    pub fn validate_json_support(&self) -> crate::error::Result<()> {
        use crate::{ble::args::BleCommand, error::Error, nfc::args::NfcCommand};

        match self {
            Self::Artifact => Err(Error::invalid_argument(
                "--json is not supported for 'artifact' because it is a desktop launcher; omit --json",
            )),
            Self::Bumble => Err(Error::invalid_argument(
                "--json is not supported for 'bumble' because it is a desktop launcher; omit --json",
            )),
            Self::Capture(Capture::Stream(cmd)) if cmd.output.is_some() => {
                Err(Error::invalid_argument(
                    "--json is not supported for 'capture stream -o' because it runs a continuous binary PCAP file stream; omit --json",
                ))
            }
            Self::Capture(Capture::Stream(_)) => Err(Error::invalid_argument(
                "--json is not supported for 'capture stream' because it writes a binary PCAP stream to stdout; omit --json",
            )),
            Self::Ble(BleCommand::Scan(cmd)) if cmd.pcap => Err(Error::invalid_argument(
                "--json is not supported for 'ble scan --pcap' because it writes a binary PCAP stream to stdout; omit --pcap or omit --json",
            )),
            Self::Ble(BleCommand::Sniff(cmd)) if cmd.pcap.as_deref() == Some("-") => {
                Err(Error::invalid_argument(
                    "--json is not supported for 'ble sniff --pcap -' because it writes a binary PCAP stream to stdout; omit --pcap or omit --json",
                ))
            }
            Self::Ble(BleCommand::Sniff(cmd)) if cmd.pcap.is_some() => {
                Err(Error::invalid_argument(
                    "--json is not supported for 'ble sniff --pcap' because it runs a continuous binary PCAP file stream; omit --pcap or omit --json",
                ))
            }
            Self::Gsm(_) => Err(Error::unimplemented(
                "--json is not supported for legacy gRPC command 'gsm' (tracked in b/566532616)",
            )),
            Self::Sms(_) => Err(Error::unimplemented(
                "--json is not supported for legacy gRPC command 'sms' (tracked in b/566532616)",
            )),
            Self::Nfc(
                NfcCommand::Poll { .. } | NfcCommand::Apdu { .. } | NfcCommand::Radio { .. },
            ) => Err(Error::unimplemented(
                "--json is not supported for legacy gRPC NFC command (tracked in b/566532615)",
            )),
            Self::Link(Link::Create(_) | Link::Patch(_) | Link::Delete(_)) => {
                Err(Error::unimplemented(
                    "--json is not supported for legacy gRPC link write command (tracked in b/574092867)",
                ))
            }
            Self::Beacon(Beacon::Create(BeaconCreate::Uwb(_))) => Err(Error::unimplemented(
                "--json is not supported for legacy gRPC command 'beacon create uwb' (tracked in b/574092867)",
            )),
            Self::Version | Self::Capture(Capture::List(_)) => Err(Error::unimplemented(
                "--json is not yet implemented for this command (tracked in b/597801994)",
            )),
            Self::Radio(_)
            | Self::Move(_)
            | Self::Reset
            | Self::Link(Link::List)
            | Self::Capture(Capture::Patch(_) | Capture::Get(_))
            | Self::Ap(_)
            | Self::Ble(_)
            | Self::Beacon(
                Beacon::Create(BeaconCreate::Ble(_))
                | Beacon::Patch(BeaconPatch::Ble(_))
                | Beacon::Remove(_),
            ) => Err(Error::unimplemented(
                "--json is not yet implemented for this command (tracked in b/597802031)",
            )),
            Self::Devices(_) | Self::Nfc(NfcCommand::List { .. }) => Ok(()),
        }
    }
}

#[derive(Debug, Args, PartialEq)]
pub struct Radio {
    /// Radio type
    #[arg(value_enum, ignore_case = true)]
    pub radio_type: RadioType,
    /// Radio status
    #[arg(value_enum, ignore_case = true)]
    pub status: UpDownStatus,
    /// Device name
    pub name: String,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum RadioType {
    Ble,
    Classic,
    Wifi,
    Uwb,
    Nfc,
    Cellular,
    CellularData,
    Ethernet,
}

impl fmt::Display for RadioType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            RadioType::Ble => write!(f, "BLE"),
            RadioType::Classic => write!(f, "CLASSIC"),
            RadioType::Wifi => write!(f, "WIFI"),
            RadioType::Uwb => write!(f, "UWB"),
            RadioType::Nfc => write!(f, "NFC"),
            RadioType::Cellular => write!(f, "CELLULAR"),
            RadioType::CellularData => write!(f, "CELLULAR_DATA"),
            RadioType::Ethernet => write!(f, "ETHERNET"),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ChipKind {
    #[value(alias("bt"))]
    Bluetooth,
    Wifi,
    Uwb,
    Nfc,
    Cellular,
    CellularData,
    Ethernet,
}

impl fmt::Display for ChipKind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ChipKind::Bluetooth => write!(f, "BLUETOOTH"),
            ChipKind::Wifi => write!(f, "WIFI"),
            ChipKind::Uwb => write!(f, "UWB"),
            ChipKind::Nfc => write!(f, "NFC"),
            ChipKind::Cellular => write!(f, "CELLULAR"),
            ChipKind::CellularData => write!(f, "CELLULAR_DATA"),
            ChipKind::Ethernet => write!(f, "ETHERNET"),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum UpDownStatus {
    Up,
    Down,
}

impl fmt::Display for UpDownStatus {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Debug, Args, PartialEq)]
pub struct Move {
    /// Device name
    pub name: String,
    /// x position of device
    pub x: f32,
    /// y position of device
    pub y: f32,
    /// Optional z position of device
    pub z: Option<f32>,
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct Devices {
    /// Continuously print device(s) information every second
    #[arg(short, long)]
    pub continuous: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, Default)]
pub enum OnOffState {
    #[default]
    On,
    Off,
}

#[derive(Debug, Subcommand, PartialEq)]
pub enum Beacon {
    /// Create a beacon chip
    #[command(subcommand)]
    Create(BeaconCreate),
    /// Modify a beacon chip
    #[command(subcommand)]
    Patch(BeaconPatch),
    /// Remove a beacon chip
    #[command(alias("delete"))]
    Remove(BeaconRemove),
}

#[derive(Debug, Subcommand, PartialEq)]
pub enum BeaconCreate {
    /// Create a Bluetooth low-energy beacon chip
    Ble(BeaconCreateBle),
    /// Create an Ultra-wideband anchor chip
    Uwb(BeaconCreateUwb),
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct BeaconCreateUwb {
    /// Name of the device to create
    pub device_name: Option<String>,
    /// Name of the anchor chip to create within the new device
    pub chip_name: Option<String>,
    /// UWB short address of the anchor (e.g. 00:01). Will be allocated if not provided
    #[arg(long)]
    pub address: Option<String>,
    /// x position of device in meters
    #[arg(long, allow_hyphen_values = true)]
    pub x: Option<f32>,
    /// y position of device in meters
    #[arg(long, allow_hyphen_values = true)]
    pub y: Option<f32>,
    /// z position of device in meters
    #[arg(long, allow_hyphen_values = true)]
    pub z: Option<f32>,
    /// Yaw orientation of device in degrees
    #[arg(long, allow_hyphen_values = true)]
    pub yaw: Option<f32>,
    /// Pitch orientation of device in degrees
    #[arg(long, allow_hyphen_values = true)]
    pub pitch: Option<f32>,
    /// Roll orientation of device in degrees
    #[arg(long, allow_hyphen_values = true)]
    pub roll: Option<f32>,
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct BeaconCreateBle {
    /// Name of the device to create
    pub device_name: Option<String>,
    /// Name of the beacon chip to create within the new device. May only be
    /// specified if device_name is specified
    pub chip_name: Option<String>,
    /// Bluetooth address of the beacon. Must be a 6-byte hexadecimal string
    /// with each byte separated by a colon. Will be generated if not provided
    #[arg(long)]
    pub address: Option<String>,
    #[command(flatten)]
    pub settings: BeaconBleSettings,
    #[command(flatten)]
    pub advertise_data: BeaconBleAdvertiseData,
    #[command(flatten)]
    pub scan_response_data: BeaconBleScanResponseData,
}

#[derive(Debug, Subcommand, PartialEq)]
pub enum BeaconPatch {
    /// Modify a Bluetooth low-energy beacon chip
    Ble(BeaconPatchBle),
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct BeaconPatchBle {
    /// Name of the device that contains the chip
    pub device_name: String,
    /// Name of the beacon chip to modify
    pub chip_name: String,
    /// Bluetooth address of the beacon. Must be a 6-byte hexadecimal string
    /// with each byte separated by a colon
    #[arg(long)]
    pub address: Option<String>,
    #[command(flatten)]
    pub settings: BeaconBleSettings,
    #[command(flatten)]
    pub advertise_data: BeaconBleAdvertiseData,
    #[command(flatten)]
    pub scan_response_data: BeaconBleScanResponseData,
}

#[derive(Debug, Args, PartialEq)]
pub struct BeaconRemove {
    /// Name of the device to remove
    pub device_name: String,
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct BeaconBleAdvertiseData {
    /// Whether the device name should be included in the advertise packet
    #[arg(long)]
    pub include_device_name: bool,
    /// Whether the transmission power level should be included in the advertise
    /// packet
    #[arg(long)]
    pub include_tx_power_level: bool,
    /// Manufacturer-specific data given as bytes in hexadecimal
    #[arg(long)]
    pub manufacturer_data: Option<ParsableBytes>,
    /// UUID of a Bluetooth GATT service
    #[arg(long = "uuid", num_args(1..))]
    pub uuids: Vec<String>,
}

#[derive(Debug, Subcommand, PartialEq)]
pub enum Link {
    /// List all current links and their properties
    List,
    /// Create a new link
    Create(LinkCreate),
    /// Add or modify link properties
    Patch(LinkPatch),
    /// Remove link properties
    Delete(LinkDelete),
}

#[derive(Debug, Args, PartialEq)]
pub struct LinkCreate {
    /// Chip kind for the link
    #[arg(value_enum, ignore_case = true)]
    pub chip_kind: ChipKind,
    /// Identifier for the sender chip.
    #[arg(long)]
    pub sender: Option<u32>,
    /// Identifier for the receiver chip.
    #[arg(long)]
    pub receiver: Option<u32>,
    /// Name of the sender device.
    #[arg(long, short = 's')]
    pub sender_name: Option<String>,
    /// Name of the receiver device.
    #[arg(long, short = 'r')]
    pub receiver_name: Option<String>,
    /// RSSI value in dBm (e.g., -60).
    #[arg(long, allow_hyphen_values = true)]
    pub rssi: Option<i32>,
}

#[derive(Debug, Args, PartialEq)]
pub struct LinkPatch {
    /// Chip kind for the link.
    #[arg(value_enum, ignore_case = true)]
    pub chip_kind: ChipKind,
    /// RSSI value in dBm (e.g., -60). Must be between -128 and 127.
    #[arg(long, allow_hyphen_values = true)]
    pub rssi: Option<i8>,
    /// Identifier for the sender chip.
    #[arg(long)]
    pub sender: Option<u32>,
    /// Identifier for the receiver chip.
    #[arg(long)]
    pub receiver: Option<u32>,
    /// Name of the sender device.
    #[arg(long, short = 's')]
    pub sender_name: Option<String>,
    /// Name of the receiver device.
    #[arg(long, short = 'r')]
    pub receiver_name: Option<String>,
}

#[derive(Debug, Args, PartialEq)]
pub struct LinkDelete {
    /// Chip kind for the link.
    #[arg(value_enum, ignore_case = true)]
    pub chip_kind: ChipKind,
    /// Identifier for the sender chip.
    #[arg(long)]
    pub sender: Option<u32>,
    /// Identifier for the receiver chip.
    #[arg(long)]
    pub receiver: Option<u32>,
    /// Name of the sender device.
    #[arg(long, short = 's')]
    pub sender_name: Option<String>,
    /// Name of the receiver device.
    #[arg(long, short = 'r')]
    pub receiver_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsableBytes(pub Vec<u8>);

impl ParsableBytes {
    fn unwrap(self) -> Vec<u8> {
        self.0
    }
}

impl FromStr for ParsableBytes {
    type Err = FromHexError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        hex_to_bytes(s.strip_prefix("0x").unwrap_or(s)).map(ParsableBytes)
    }
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct BeaconBleScanResponseData {
    /// Whether the device name should be included in the scan response packet
    #[arg(long)]
    pub scan_response_include_device_name: bool,
    /// Whether the transmission power level should be included in the scan
    /// response packet
    #[arg(long)]
    pub scan_response_include_tx_power_level: bool,
    /// Manufacturer-specific data to include in the scan response packet given
    /// as bytes in hexadecimal
    #[arg(long, value_name = "MANUFACTURER_DATA")]
    pub scan_response_manufacturer_data: Option<ParsableBytes>,
    /// UUID of a Bluetooth GATT service to include in the scan response packet
    #[arg(long = "scan-response-uuid", num_args(1..))]
    pub scan_response_uuids: Vec<String>,
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct BeaconBleSettings {
    /// Set advertise mode to control the advertising latency
    #[arg(long, value_parser = IntervalParser)]
    pub advertise_mode: Option<Interval>,
    /// Set advertise TX power level to control the beacon's transmission power
    #[arg(long, value_parser = TxPowerParser, allow_hyphen_values = true)]
    pub tx_power_level: Option<TxPower>,
    /// Set whether the beacon will respond to scan requests
    #[arg(long)]
    pub scannable: bool,
    /// Limit advertising to an amount of time given in milliseconds
    #[arg(long, value_name = "MS")]
    pub timeout: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Interval {
    Mode(AdvertiseMode),
    Milliseconds(u64),
}

#[derive(Clone)]
struct IntervalParser;

impl TypedValueParser for IntervalParser {
    type Value = Interval;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let millis_parser = clap::value_parser!(u64);
        let mode_parser = clap::value_parser!(AdvertiseMode);

        mode_parser
            .parse_ref(cmd, arg, value)
            .map(Self::Value::Mode)
            .or(millis_parser.parse_ref(cmd, arg, value).map(Self::Value::Milliseconds))
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        Some(Box::new(
            AdvertiseMode::value_variants().iter().filter_map(ValueEnum::to_possible_value).chain(
                iter::once(
                    PossibleValue::new("<MS>").help("An exact advertise interval in milliseconds"),
                ),
            ),
        ))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TxPower {
    Level(TxPowerLevel),
    Dbm(i8),
}

#[derive(Clone)]
struct TxPowerParser;

impl TypedValueParser for TxPowerParser {
    type Value = TxPower;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let dbm_parser = clap::value_parser!(i8);
        let level_parser = clap::value_parser!(TxPowerLevel);

        level_parser
            .parse_ref(cmd, arg, value)
            .map(Self::Value::Level)
            .or(dbm_parser.parse_ref(cmd, arg, value).map(Self::Value::Dbm))
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        Some(Box::new(
            TxPowerLevel::value_variants().iter().filter_map(ValueEnum::to_possible_value).chain(
                iter::once(
                    PossibleValue::new("<DBM>").help("An exact transmit power level in dBm"),
                ),
            ),
        ))
    }
}

#[derive(Debug, Clone, ValueEnum, PartialEq)]
pub enum AdvertiseMode {
    /// Lowest power consumption, preferred advertising mode
    LowPower,
    /// Balanced between advertising frequency and power consumption
    Balanced,
    /// Highest power consumption
    LowLatency,
}

#[derive(Debug, Clone, ValueEnum, PartialEq)]
pub enum TxPowerLevel {
    /// Lowest transmission power level
    UltraLow,
    /// Low transmission power level
    Low,
    /// Medium transmission power level
    Medium,
    /// High transmission power level
    High,
}

#[derive(Debug, Subcommand, PartialEq)]
pub enum Capture {
    /// List currently available Captures (packet captures)
    List(ListCapture),
    /// Patch a Capture source to turn packet capture on/off
    Patch(PatchCapture),
    /// Download the packet capture content
    Get(GetCapture),
    /// Stream live packet capture content over WebSocket
    Stream(StreamCapture),
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct ListCapture {
    /// Optional strings of pattern for captures to list. Possible filter fields
    /// include Capture ID, Device Name, ADB Serial, and Chip Kind
    pub patterns: Vec<String>,
    /// Continuously print Capture information every second
    #[arg(short, long)]
    pub continuous: bool,
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct PatchCapture {
    /// Packet capture state
    #[arg(value_enum, ignore_case = true)]
    pub state: OnOffState,
    /// Optional strings of pattern for captures to patch. Possible filter
    /// fields include Capture ID, Device Name, ADB Serial, and Chip Kind
    pub patterns: Vec<String>,
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct GetCapture {
    /// Optional strings of pattern for captures to get. Possible filter fields
    /// include Capture ID, Device Name, ADB Serial, and Chip Kind
    pub patterns: Vec<String>,
    /// Directory to store downloaded capture file(s)
    #[arg(short = 'o', long)]
    pub location: Option<String>,
}

#[derive(Debug, Args, PartialEq, Default)]
pub struct StreamCapture {
    /// Capture chip ID to stream
    pub chip_id: u32,
    /// Optional file path to write the PCAP stream (defaults to stdout)
    #[arg(short = 'o', long, value_name = "FILE")]
    pub output: Option<PathBuf>,
}

impl From<&BeaconBleSettings> for netsim_model::AdvertiseSettings {
    fn from(value: &BeaconBleSettings) -> Self {
        Self {
            interval: value.advertise_mode.as_ref().map(netsim_model::Interval::from),
            tx_power: value.tx_power_level.as_ref().map(netsim_model::TxPower::from),
            scannable: value.scannable,
            timeout: value.timeout.unwrap_or_default(),
        }
    }
}

impl From<&Interval> for netsim_model::Interval {
    fn from(value: &Interval) -> Self {
        match value {
            Interval::Mode(mode) => netsim_model::Interval::AdvertiseMode(match mode {
                AdvertiseMode::LowPower => netsim_model::AdvertiseMode::LowPower,
                AdvertiseMode::Balanced => netsim_model::AdvertiseMode::Balanced,
                AdvertiseMode::LowLatency => netsim_model::AdvertiseMode::LowLatency,
            }),
            Interval::Milliseconds(ms) => netsim_model::Interval::Milliseconds(*ms),
        }
    }
}

impl From<&TxPower> for netsim_model::TxPower {
    fn from(value: &TxPower) -> Self {
        match value {
            TxPower::Level(level) => netsim_model::TxPower::TxPowerLevel(match level {
                TxPowerLevel::UltraLow => netsim_model::AdvertiseTxPower::UltraLow,
                TxPowerLevel::Low => netsim_model::AdvertiseTxPower::Low,
                TxPowerLevel::Medium => netsim_model::AdvertiseTxPower::Medium,
                TxPowerLevel::High => netsim_model::AdvertiseTxPower::High,
            }),
            TxPower::Dbm(dbm) => netsim_model::TxPower::Dbm(i32::from(*dbm)),
        }
    }
}

impl From<&BeaconBleAdvertiseData> for netsim_model::AdvertiseData {
    fn from(value: &BeaconBleAdvertiseData) -> Self {
        let services = value
            .uuids
            .iter()
            .map(|uuid| netsim_model::Service { uuid: uuid.clone(), data: Vec::new() })
            .collect();
        Self {
            include_device_name: value.include_device_name,
            include_tx_power_level: value.include_tx_power_level,
            manufacturer_data: value
                .manufacturer_data
                .clone()
                .map(ParsableBytes::unwrap)
                .unwrap_or_default(),
            services,
        }
    }
}

impl From<&BeaconBleScanResponseData> for netsim_model::AdvertiseData {
    fn from(value: &BeaconBleScanResponseData) -> Self {
        let services = value
            .scan_response_uuids
            .iter()
            .map(|uuid| netsim_model::Service { uuid: uuid.clone(), data: Vec::new() })
            .collect();
        Self {
            include_device_name: value.scan_response_include_device_name,
            include_tx_power_level: value.scan_response_include_tx_power_level,
            manufacturer_data: value
                .scan_response_manufacturer_data
                .clone()
                .map(ParsableBytes::unwrap)
                .unwrap_or_default(),
            services,
        }
    }
}

impl From<&BeaconBleSettings> for netsim_model::AdvertiseSettingsUpdate {
    fn from(value: &BeaconBleSettings) -> Self {
        Self {
            interval: value.advertise_mode.as_ref().map(netsim_model::Interval::from),
            tx_power: value.tx_power_level.as_ref().map(netsim_model::TxPower::from),
            scannable: value.scannable.then_some(true),
            timeout: value.timeout,
        }
    }
}

impl From<&BeaconBleAdvertiseData> for netsim_model::AdvertiseDataUpdate {
    fn from(value: &BeaconBleAdvertiseData) -> Self {
        let services = (!value.uuids.is_empty()).then(|| {
            value
                .uuids
                .iter()
                .map(|uuid| netsim_model::Service { uuid: uuid.clone(), data: Vec::new() })
                .collect()
        });
        Self {
            include_device_name: value.include_device_name.then_some(true),
            include_tx_power_level: value.include_tx_power_level.then_some(true),
            manufacturer_data: value.manufacturer_data.clone().map(ParsableBytes::unwrap),
            services,
        }
    }
}

impl From<&BeaconBleScanResponseData> for netsim_model::AdvertiseDataUpdate {
    fn from(value: &BeaconBleScanResponseData) -> Self {
        let services = (!value.scan_response_uuids.is_empty()).then(|| {
            value
                .scan_response_uuids
                .iter()
                .map(|uuid| netsim_model::Service { uuid: uuid.clone(), data: Vec::new() })
                .collect()
        });
        Self {
            include_device_name: value.scan_response_include_device_name.then_some(true),
            include_tx_power_level: value.scan_response_include_tx_power_level.then_some(true),
            manufacturer_data: value
                .scan_response_manufacturer_data
                .clone()
                .map(ParsableBytes::unwrap),
            services,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hex_parser_succeeds() {
        let hex = ParsableBytes::from_str("beef1234");
        assert!(hex.is_ok(), "{}", hex.unwrap_err());
        let hex = hex.unwrap().unwrap();

        assert_eq!(vec![0xbeu8, 0xef, 0x12, 0x34], hex);
    }

    #[test]
    fn test_hex_parser_prefix_succeeds() {
        let hex = ParsableBytes::from_str("0xabcd");
        assert!(hex.is_ok(), "{}", hex.unwrap_err());
        let hex = hex.unwrap().unwrap();

        assert_eq!(vec![0xabu8, 0xcd], hex);
    }

    #[test]
    fn test_hex_parser_empty_str_succeeds() {
        let hex = ParsableBytes::from_str("");
        assert!(hex.is_ok(), "{}", hex.unwrap_err());
        let hex = hex.unwrap().unwrap();

        assert_eq!(Vec::<u8>::new(), hex);
    }

    #[test]
    fn test_hex_parser_bad_digit_fails() {
        assert!(ParsableBytes::from_str("0xabcdefg").is_err());
    }
}
