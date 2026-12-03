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

use std::{
    fmt::{Display, Formatter},
    str::FromStr,
    sync::Arc,
};

use hayes_derive::CommandParser;
use jiff::{Zoned, civil::DateTime, tz::TimeZone};
use netsim_model::Quirks;
use nom::IResult;

use crate::{
    parser::QuotedString,
    time::{Clock, SystemClock},
    types::{
        CallMode, CharacterSet, CmeeMode, ExecutionResult, FlowControlMode, IcfFormat, IcfParity,
        Parsable, ProductSerialNumberType, SpeakerMuteMode, SpeakerVolume,
    },
};

const DEFAULT_IMEI: &str = "867400022047199";
const DEFAULT_SVN: &str = "01";
const DEFAULT_INFO: &str = "modem simulator";

/// Miscellaneous modem service AT commands.
#[derive(Debug, PartialEq, Clone, Copy, CommandParser)]
pub enum MiscCommand {
    #[command(tag = "AT+CMEE=?")]
    QuerySupportedReportMobileEquipmentError,
    #[command(tag = "AT+CMEE?")]
    QueryReportMobileEquipmentError,
    #[command(tag = "AT+CMEE=")]
    SetReportMobileEquipmentError(CmeeMode),
    /// Goldfish specific concatenated init command
    #[command(tag = "ATE0Q0V1")]
    GoldfishInitSequence,
    #[command(tag = "ATE")]
    SetEcho(bool),
    #[command(tag = "ATL")]
    SetSpeakerVolume(SpeakerVolume),
    #[command(tag = "ATM")]
    SetSpeakerMute(SpeakerMuteMode),
    #[command(tag = "ATQ")]
    SetQuietMode(bool),
    #[command(tag = "ATV")]
    SetVerboseMode(bool),
    #[command(tag = "AT&F")]
    ResetToFactoryDefaults,
    #[command(tag = "AT&V")]
    ViewActiveConfiguration,
    #[command(tag = "AT&W")]
    WriteActiveConfiguration,
    #[command(tag = "ATZ")]
    Reset,
    #[command(tag = "ATI")]
    GetIdentificationInformation,
    #[command(tag = "ATS0=")]
    SetAutoAnswer(u8),
    #[command(tag = "ATS3=")]
    SetCommandTerminationCharacter(u8),
    #[command(tag = "ATS4=")]
    SetResponseFormattingCharacter(u8),
    #[command(tag = "ATS5=")]
    SetCommandLineEditingCharacter(u8),
    #[command(tag = "ATS6=")]
    SetPauseBeforeBlindDialing(u8),
    #[command(tag = "ATS7=")]
    SetConnectionCompletionTimeout(u8),
    #[command(tag = "ATS8=")]
    SetCommaDialModifierTime(u8),
    #[command(tag = "ATS10=")]
    SetAutomaticDisconnectDelay(u8),
    #[command(tag = "AT+GCAP")]
    GetCapabilities,
    #[command(tag = "AT+GMI")]
    GetManufacturerIdentification,
    #[command(tag = "AT+GMM")]
    GetModelId,
    #[command(tag = "AT+GMR")]
    GetRevision,
    #[command(tag = "AT+GSN")]
    GetSerialNumber,
    #[command(tag = "AT+CGSN=")]
    GetProductSerialNumberGsmWithType(ProductSerialNumberType),
    #[command(tag = "AT+CGSN")]
    GetProductSerialNumberGsm,
    #[command(tag = "AT+ICF=")]
    SetTeTaControlCharacterFraming(IcfFormat, Option<IcfParity>),
    #[command(tag = "AT+IFC=")]
    SetTeTaLocalDataFlowControl(FlowControlMode, Option<FlowControlMode>),
    #[command(tag = "AT+IPR=")]
    SetTeTaFixedLocalRate(u32),
    #[command(tag = "AT+CCLK=")]
    SetTime(CclkTime),
    #[command(tag = "AT+CCLK?")]
    QueryTime,
    #[command(tag = "AT%CTZV=")]
    SetCtzv(bool),
    #[command(tag = "AT%CTZV?")]
    QueryCtzv,
    #[command(tag = "AT+CMOD=")]
    SetCallMode(CallMode),
    #[command(tag = "AT+CSCS=")]
    SetCharacterSet(CharacterSet),
    #[command(tag = "AT")]
    Test,
}

/// Characters that Android `NitzData` splits NITZ tokens on (`[/:,+-]`),
/// excluding `'/'` because `%CTZV` translates `'/'` to `'!'`.
const NITZ_DISALLOWED_TZ_CHARS: [char; 4] = ['+', '-', ':', ','];

/// Network Identity and Time Zone (NITZ) unsolicited result (%CTZV, 3GPP TS
/// 22.042 / TS 24.008).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NitzTime(pub Zoned);

impl Display for NitzTime {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let utc = self.0.with_time_zone(TimeZone::UTC);
        let offset = self.0.offset().seconds() / 900;
        let sign = if offset >= 0 { '+' } else { '-' };
        let is_dst =
            i32::from(self.0.time_zone().to_offset_info(self.0.timestamp()).dst().is_dst());
        write!(
            f,
            "{}{sign}{:02}:{is_dst}",
            utc.strftime("%y/%m/%d:%H:%M:%S"),
            offset.unsigned_abs(),
        )
    }
}

impl From<Zoned> for NitzTime {
    fn from(now: Zoned) -> Self {
        Self(now)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CclkTime {
    pub datetime: DateTime,
    pub offset_quarter_hours: Option<i8>,
}

impl Display for CclkTime {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.datetime.strftime("%y/%m/%d,%H:%M:%S"))?;
        if let Some(offset) = self.offset_quarter_hours {
            let sign = if offset >= 0 { '+' } else { '-' };
            write!(f, "{sign}{:02}", offset.unsigned_abs())?;
        }
        Ok(())
    }
}

impl From<Zoned> for CclkTime {
    fn from(now: Zoned) -> Self {
        let offset_quarter_hours = (now.offset().seconds() / 900) as i8;
        let utc = now.with_time_zone(TimeZone::UTC).datetime();
        Self { datetime: utc, offset_quarter_hours: Some(offset_quarter_hours) }
    }
}

impl From<NitzTime> for CclkTime {
    fn from(nitz: NitzTime) -> Self {
        Self::from(nitz.0)
    }
}

impl FromStr for CclkTime {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // 3GPP TS 27.007 §8.15: "yy/MM/dd,hh:mm:ss[+/-zz]"
        let dt_str = s.get(..17).ok_or("timestamp too short")?;
        let datetime = DateTime::strptime("%y/%m/%d,%H:%M:%S", dt_str)
            .map_err(|_e| "invalid datetime format")?;
        let offset_quarter_hours = match s.get(17..) {
            None | Some("") => None,
            Some(tz) => {
                let offset = tz.parse::<i8>().map_err(|_e| "invalid timezone offset")?;
                // 3GPP TS 27.007 §8.15: Time zone offset in 15-minute intervals (-96..=96, max
                // ±24h)
                if !(-96..=96).contains(&offset) {
                    return Err("timezone offset out of range");
                }
                Some(offset)
            }
        };
        Ok(Self { datetime, offset_quarter_hours })
    }
}

impl<'a> Parsable<'a> for CclkTime {
    fn parse(input: &'a [u8]) -> IResult<&'a [u8], Self> {
        let (rem, quoted) = QuotedString::parse(input)?;
        let cclk = quoted.as_str().parse::<Self>().map_err(|_e| {
            nom::Err::Error(nom::error::Error::new(input, nom::error::ErrorKind::Verify))
        })?;
        Ok((rem, cclk))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiscResponse {
    Clock(CclkTime),
    CtzvMode(bool),
    TimeUpdate {
        nitz: NitzTime,
        include_tz_name: bool,
        goldfish_compat: bool,
    },
    ModelId(String),
    Revision(String),
    SerialNumber(String),
    ProductSerialNumberGsm(ProductSerialNumberType),
    ErrorReportingMode(CmeeMode),
    ErrorReportingSupported,
    ActiveConfiguration {
        speaker_volume: SpeakerVolume,
        speaker_mute: SpeakerMuteMode,
        quiet_mode: bool,
        verbose_mode: bool,
        icf_format: IcfFormat,
        icf_parity: IcfParity,
        ifc_dce: FlowControlMode,
        ifc_dte: FlowControlMode,
    },
    ManufacturerIdentification(String),
    Capabilities,
}

impl Display for MiscResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            MiscResponse::Clock(clock) => write!(f, "+CCLK: \"{clock}\"\r\n"),
            MiscResponse::CtzvMode(mode) => write!(f, "%CTZV: {}\r\n", i32::from(*mode)),
            MiscResponse::TimeUpdate { nitz, include_tz_name, goldfish_compat } => {
                write!(f, "%CTZV: {nitz}")?;
                let tz_name = include_tz_name
                    .then(|| nitz.0.time_zone().iana_name())
                    .flatten()
                    .filter(|tz_name| !tz_name.contains(NITZ_DISALLOWED_TZ_CHARS));
                match tz_name {
                    Some(tz_name) => write!(f, ":{}", tz_name.replace('/', "!"))?,
                    None if *goldfish_compat => write!(f, ":")?,
                    None => {}
                }
                write!(f, "\r\n")
            }
            MiscResponse::ModelId(model_id) => write!(f, "{model_id}\r\n"),
            MiscResponse::Revision(revision) => write!(f, "{revision}\r\n"),
            MiscResponse::SerialNumber(serial_number) => write!(f, "{serial_number}\r\n"),
            MiscResponse::ProductSerialNumberGsm(snt) => match snt {
                ProductSerialNumberType::ImeiWithInfo => {
                    write!(f, "{DEFAULT_IMEI}{DEFAULT_INFO}\r\n")
                }
                ProductSerialNumberType::Imei => write!(f, "{DEFAULT_IMEI}\r\n"),
                ProductSerialNumberType::ImeiWithSvn => {
                    write!(f, "{DEFAULT_IMEI}{DEFAULT_SVN}\r\n")
                }
                ProductSerialNumberType::Svn => write!(f, "{DEFAULT_SVN}\r\n"),
            },
            MiscResponse::ErrorReportingMode(mode) => write!(f, "+CMEE: {mode}\r\n"),
            MiscResponse::ErrorReportingSupported => write!(f, "+CMEE: (0-2)\r\n"),
            MiscResponse::ActiveConfiguration {
                speaker_volume,
                speaker_mute,
                quiet_mode,
                verbose_mode,
                icf_format,
                icf_parity,
                ifc_dce,
                ifc_dte,
            } => {
                let quiet = i32::from(*quiet_mode);
                let verbose = i32::from(*verbose_mode);
                write!(
                    f,
                    "ACTIVE PROFILE:\r\nL:{speaker_volume} M:{speaker_mute} Q:{quiet} V:{verbose} ICF:{icf_format},{icf_parity} IFC:{ifc_dce},{ifc_dte}\r\n"
                )
            }
            MiscResponse::ManufacturerIdentification(manufacturer) => {
                write!(f, "{manufacturer}\r\n")
            }
            MiscResponse::Capabilities => write!(f, "+GCAP: +FCLASS,+DS\r\n"),
        }
    }
}

type MiscResult = Result<Option<MiscResponse>, ExecutionResult>;

pub struct MiscService {
    quirks: Quirks,
    clock: Arc<dyn Clock>,
    timezone: Option<TimeZone>,
    ctzv_mode: bool,
    cclk: Option<CclkTime>,
    cmee_mode: CmeeMode,
    speaker_volume: SpeakerVolume,
    speaker_mute: SpeakerMuteMode,
    quiet_mode: bool,
    verbose_mode: bool,
    icf_format: IcfFormat,
    icf_parity: IcfParity,
    ifc_dce: FlowControlMode,
    ifc_dte: FlowControlMode,
}

impl Default for MiscService {
    fn default() -> Self {
        Self::new(Quirks::default(), Arc::new(SystemClock))
    }
}

impl MiscService {
    pub fn new(quirks: Quirks, clock: Arc<dyn Clock>) -> Self {
        Self {
            quirks,
            clock,
            timezone: None,
            ctzv_mode: quirks.auto_ctzv,
            cclk: None,
            cmee_mode: CmeeMode::default(),
            speaker_volume: SpeakerVolume::default(),
            speaker_mute: SpeakerMuteMode::default(),
            quiet_mode: false,
            verbose_mode: true,
            icf_format: IcfFormat::default(),
            icf_parity: IcfParity::default(),
            ifc_dce: FlowControlMode::default(),
            ifc_dte: FlowControlMode::default(),
        }
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new(self.quirks, self.clock.clone());
    }

    pub fn cmee_mode(&self) -> CmeeMode {
        self.cmee_mode
    }

    #[cfg(test)]
    pub fn set_ctzv_mode(&mut self, enabled: bool) {
        self.ctzv_mode = enabled;
    }

    pub fn ctzv_enabled(&self) -> bool {
        self.ctzv_mode
    }

    pub(crate) fn set_timezone(&mut self, timezone: &str) -> Result<(), String> {
        let tz = parse_timezone(timezone)?;
        self.timezone = Some(tz);
        Ok(())
    }

    fn now_zoned(&self) -> Zoned {
        let now = self.clock.now_zoned();
        match &self.timezone {
            Some(tz) => now.with_time_zone(tz.clone()),
            None => now,
        }
    }

    pub fn current_time_update(&self) -> MiscResponse {
        MiscResponse::TimeUpdate {
            nitz: NitzTime::from(self.now_zoned()),
            include_tz_name: self.quirks.ctzv_tz_name,
            goldfish_compat: self.quirks.goldfish_ril_37_or_earlier,
        }
    }

    fn handle_set_ctzv(&mut self, mode: bool) -> MiscResult {
        self.ctzv_mode = mode;
        Ok(None)
    }

    fn handle_query_ctzv(&self) -> MiscResult {
        Ok(Some(MiscResponse::CtzvMode(self.ctzv_mode)))
    }

    // --- Pure command handlers ---

    fn handle_set_time(&mut self, time: CclkTime) -> MiscResult {
        self.cclk = Some(time);
        Ok(None)
    }

    fn handle_query_time(&self) -> MiscResult {
        let cclk = match self.cclk {
            Some(time) => time,
            None => CclkTime::from(self.now_zoned()),
        };
        Ok(Some(MiscResponse::Clock(cclk)))
    }

    fn handle_get_model_id(&self) -> MiscResult {
        Ok(Some(MiscResponse::ModelId("gLinux".to_string())))
    }

    fn handle_get_revision(&self) -> MiscResult {
        Ok(Some(MiscResponse::Revision("1.0".to_string())))
    }

    fn handle_get_serial_number(&self) -> MiscResult {
        Ok(Some(MiscResponse::SerialNumber("0123456789".to_string())))
    }

    fn handle_get_product_serial_number_gsm(&self) -> MiscResult {
        Ok(Some(MiscResponse::ProductSerialNumberGsm(ProductSerialNumberType::Imei)))
    }

    fn handle_get_product_serial_number_gsm_with_type(
        &self,
        snt: ProductSerialNumberType,
    ) -> MiscResult {
        Ok(Some(MiscResponse::ProductSerialNumberGsm(snt)))
    }

    fn handle_set_icf(&mut self, format: IcfFormat, parity: Option<IcfParity>) -> MiscResult {
        self.icf_format = format;
        if let Some(p) = parity {
            self.icf_parity = p;
        }
        Ok(None)
    }

    fn handle_set_ifc(&mut self, dce: FlowControlMode, dte: Option<FlowControlMode>) -> MiscResult {
        self.ifc_dce = dce;
        if let Some(d) = dte {
            self.ifc_dte = d;
        }
        Ok(None)
    }

    fn handle_set_report_mobile_equipment_error(&mut self, mode: CmeeMode) -> MiscResult {
        self.cmee_mode = mode;
        Ok(None)
    }

    fn handle_query_report_mobile_equipment_error(&self) -> MiscResult {
        Ok(Some(MiscResponse::ErrorReportingMode(self.cmee_mode)))
    }

    fn handle_query_supported_report_mobile_equipment_error(&self) -> MiscResult {
        Ok(Some(MiscResponse::ErrorReportingSupported))
    }

    fn handle_goldfish_init_sequence(&mut self) -> MiscResult {
        self.quiet_mode = false;
        self.verbose_mode = true;
        Ok(None)
    }

    fn handle_reset_to_factory_defaults(&mut self) -> MiscResult {
        self.cmee_mode = CmeeMode::default();
        self.speaker_volume = SpeakerVolume::default();
        self.speaker_mute = SpeakerMuteMode::default();
        self.quiet_mode = false;
        self.verbose_mode = true;
        self.icf_format = IcfFormat::default();
        self.icf_parity = IcfParity::default();
        self.ifc_dce = FlowControlMode::default();
        self.ifc_dte = FlowControlMode::default();
        Ok(None)
    }

    fn handle_view_active_configuration(&self) -> MiscResult {
        Ok(Some(MiscResponse::ActiveConfiguration {
            speaker_volume: self.speaker_volume,
            speaker_mute: self.speaker_mute,
            quiet_mode: self.quiet_mode,
            verbose_mode: self.verbose_mode,
            icf_format: self.icf_format,
            icf_parity: self.icf_parity,
            ifc_dce: self.ifc_dce,
            ifc_dte: self.ifc_dte,
        }))
    }

    fn handle_get_manufacturer_identification(&self) -> MiscResult {
        Ok(Some(MiscResponse::ManufacturerIdentification("Android".to_string())))
    }

    fn handle_get_capabilities(&self) -> MiscResult {
        Ok(Some(MiscResponse::Capabilities))
    }

    pub fn execute(&mut self, command: &MiscCommand) -> ExecutionResult {
        let misc_result = match command {
            MiscCommand::GetManufacturerIdentification => {
                self.handle_get_manufacturer_identification()
            }
            MiscCommand::GetCapabilities => self.handle_get_capabilities(),
            MiscCommand::GetModelId => self.handle_get_model_id(),
            MiscCommand::GetRevision => self.handle_get_revision(),
            MiscCommand::GetSerialNumber => self.handle_get_serial_number(),
            MiscCommand::GetProductSerialNumberGsm => self.handle_get_product_serial_number_gsm(),
            MiscCommand::GetProductSerialNumberGsmWithType(snt) => {
                self.handle_get_product_serial_number_gsm_with_type(*snt)
            }
            MiscCommand::SetTeTaControlCharacterFraming(f, p) => self.handle_set_icf(*f, *p),
            MiscCommand::SetTeTaLocalDataFlowControl(d1, d2) => self.handle_set_ifc(*d1, *d2),
            MiscCommand::SetTime(time) => self.handle_set_time(*time),
            MiscCommand::QueryTime => self.handle_query_time(),
            MiscCommand::SetCtzv(mode) => self.handle_set_ctzv(*mode),
            MiscCommand::QueryCtzv => self.handle_query_ctzv(),
            MiscCommand::SetReportMobileEquipmentError(mode) => {
                self.handle_set_report_mobile_equipment_error(*mode)
            }
            MiscCommand::QueryReportMobileEquipmentError => {
                self.handle_query_report_mobile_equipment_error()
            }
            MiscCommand::QuerySupportedReportMobileEquipmentError => {
                self.handle_query_supported_report_mobile_equipment_error()
            }
            MiscCommand::GoldfishInitSequence => self.handle_goldfish_init_sequence(),
            MiscCommand::SetSpeakerVolume(vol) => {
                self.speaker_volume = *vol;
                Ok(None)
            }
            MiscCommand::SetSpeakerMute(mute) => {
                self.speaker_mute = *mute;
                Ok(None)
            }
            MiscCommand::SetQuietMode(quiet) => {
                self.quiet_mode = *quiet;
                Ok(None)
            }
            MiscCommand::SetVerboseMode(verbose) => {
                self.verbose_mode = *verbose;
                Ok(None)
            }
            MiscCommand::ResetToFactoryDefaults => self.handle_reset_to_factory_defaults(),
            MiscCommand::ViewActiveConfiguration => self.handle_view_active_configuration(),
            MiscCommand::SetTeTaFixedLocalRate(_)
            | MiscCommand::WriteActiveConfiguration
            | MiscCommand::Reset
            | MiscCommand::GetIdentificationInformation
            | MiscCommand::SetAutoAnswer(_)
            | MiscCommand::SetCommandTerminationCharacter(_)
            | MiscCommand::SetResponseFormattingCharacter(_)
            | MiscCommand::SetCommandLineEditingCharacter(_)
            | MiscCommand::SetPauseBeforeBlindDialing(_)
            | MiscCommand::SetConnectionCompletionTimeout(_)
            | MiscCommand::SetCommaDialModifierTime(_)
            | MiscCommand::SetAutomaticDisconnectDelay(_)
            | MiscCommand::SetCallMode(_)
            | MiscCommand::SetCharacterSet(_)
            | MiscCommand::SetEcho(_)
            | MiscCommand::Test => Ok(None),
        };

        misc_result.into()
    }
}

/// Parses an IANA timezone name (e.g. `"America/New_York"`, `"UTC"`) or an
/// ISO 8601 fixed UTC offset (e.g. `"-05:00"`, `"+05:30"`) via Jiff.
///
/// # Errors
/// Returns `Err` if `timezone` is not a recognized IANA timezone (including
/// `Etc/Unknown`) or a valid ISO 8601 fixed UTC offset within `+/-24:00` in
/// 15-minute steps.
pub fn parse_timezone(timezone: &str) -> Result<TimeZone, String> {
    static PARSER: jiff::fmt::temporal::DateTimeParser = jiff::fmt::temporal::DateTimeParser::new();
    // 3GPP TS 22.042 / TS 27.007 §8.15 encode NITZ and +CCLK offsets in
    // 15-minute quarter-hours (-96..=96, max +/-24:00).
    const SECONDS_PER_QUARTER_HOUR: i32 = 15 * 60;
    const MAX_NITZ_OFFSET_SECONDS: i32 = 96 * SECONDS_PER_QUARTER_HOUR;

    let trimmed = timezone.trim();
    // Route only +/- ISO offsets through DateTimeParser so TimeZone::get rejects
    // POSIX TZ strings (where e.g. "GMT-5" has an inverted +05:00 sign).
    let tz = if trimmed.starts_with(['+', '-']) {
        PARSER.parse_time_zone(trimmed)
    } else {
        TimeZone::get(trimmed)
    }
    .map_err(|e| format!("invalid timezone '{timezone}': {e}"))?;
    if tz.is_unknown() {
        return Err(format!("invalid timezone '{timezone}': unknown timezone"));
    }
    if tz.to_fixed_offset().is_ok_and(|offset| {
        let secs = offset.seconds();
        secs.abs() > MAX_NITZ_OFFSET_SECONDS || secs % SECONDS_PER_QUARTER_HOUR != 0
    }) {
        return Err(format!(
            "invalid timezone '{timezone}': offset must be within +/-24:00 in 15-minute steps"
        ));
    }
    Ok(tz)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::MockClock;

    #[test]
    fn test_parse_timezone_accepts_iana_names() {
        for (input, expected) in [
            ("America/New_York", "America/New_York"),
            ("  America/New_York  ", "America/New_York"),
            ("america/new_york", "America/New_York"),
            ("Asia/Tokyo", "Asia/Tokyo"),
            ("UTC", "UTC"),
            ("America/Port-au-Prince", "America/Port-au-Prince"),
            ("Etc/GMT+5", "Etc/GMT+5"),
        ] {
            assert_eq!(
                parse_timezone(input).unwrap().iana_name(),
                Some(expected),
                "input: {input}"
            );
        }
    }

    #[test]
    fn test_parse_timezone_accepts_iso_fixed_offsets() {
        let now = jiff::Timestamp::UNIX_EPOCH;
        for (input, expected_seconds) in [
            ("-05:00", -18_000),
            ("  -05:00  ", -18_000),
            ("+05:30", 19_800),
            ("-0500", -18_000),
            ("+05:45", 20_700),
            ("-05", -18_000),
            ("+24:00", 86_400),
            ("-24:00", -86_400),
            ("+00:00", 0),
            ("-00:00", 0),
        ] {
            let tz = parse_timezone(input).unwrap();
            assert_eq!(tz.to_offset(now).seconds(), expected_seconds, "input: {input}");
        }
    }

    #[test]
    fn test_parse_timezone_rejects_invalid_and_preserves_state() {
        let clock = Arc::new(MockClock::default());
        clock.set_zoned("2026-06-15T12:30:45-07:00[America/Los_Angeles]".parse().unwrap());
        let mut service =
            MiscService::new(Quirks { ctzv_tz_name: true, ..Default::default() }, clock);
        service.set_timezone("UTC").unwrap();

        for invalid in [
            "",
            "   ",
            "Invalid/Timezone",
            "Etc/Unknown",
            "GMT-5",
            "UTC+2",
            "EST5EDT,M3.2.0,M11.1.0",
            "Asia!Tokyo",
            "+24:15",
            "-24:15",
            "+25:00",
            "+5:30",
            "+05:60",
            "+05:07",
            "-00:10",
            "+05:00:30",
            "--05",
            "America/Los Angeles",
            "+👍",
        ] {
            assert!(service.set_timezone(invalid).is_err(), "expected error for {invalid:?}");
        }
        assert_eq!(
            service.current_time_update().to_string(),
            "%CTZV: 26/06/15:19:30:45+00:0:UTC\r\n"
        );
    }

    #[test]
    fn test_set_timezone_resets_to_clock_timezone() {
        let clock = Arc::new(MockClock::default());
        clock.set_zoned("2026-06-15T12:30:45-07:00[America/Los_Angeles]".parse().unwrap());
        let mut service =
            MiscService::new(Quirks { ctzv_tz_name: true, ..Default::default() }, clock);

        service.set_timezone("America/New_York").unwrap();
        assert_eq!(
            service.current_time_update().to_string(),
            "%CTZV: 26/06/15:19:30:45-16:1:America!New_York\r\n"
        );

        service.reset();
        assert_eq!(
            service.current_time_update().to_string(),
            "%CTZV: 26/06/15:19:30:45-28:1:America!Los_Angeles\r\n"
        );
    }

    #[test]
    fn test_nitz_time_formatting() {
        let zoned: Zoned = "2026-06-15T12:30:45-07:00[America/Los_Angeles]".parse().unwrap();
        let nitz = NitzTime::from(zoned);
        assert_eq!(nitz.to_string(), "26/06/15:19:30:45-28:1");

        let offset = jiff::tz::Offset::from_hours(-7).unwrap();
        let zoned_no_iana = DateTime::new(2026, 6, 15, 12, 30, 45, 0)
            .unwrap()
            .to_zoned(offset.to_time_zone())
            .unwrap();
        let nitz_no_iana = NitzTime::from(zoned_no_iana);
        assert_eq!(nitz_no_iana.to_string(), "26/06/15:19:30:45-28:0");
        assert_eq!(
            MiscResponse::TimeUpdate {
                nitz: nitz_no_iana,
                include_tz_name: true,
                goldfish_compat: false,
            }
            .to_string(),
            "%CTZV: 26/06/15:19:30:45-28:0\r\n"
        );
    }

    #[test]
    fn test_current_time_update_omits_tz_name_by_default() {
        let clock = Arc::new(MockClock::default());
        clock.set_zoned("2026-06-15T12:30:45-07:00[America/Los_Angeles]".parse().unwrap());
        let service = MiscService::new(Quirks::default(), clock);

        assert_eq!(service.current_time_update().to_string(), "%CTZV: 26/06/15:19:30:45-28:1\r\n");
    }

    #[test]
    fn test_current_time_update_includes_tz_name_for_ctzv_tz_name_quirk() {
        let clock = Arc::new(MockClock::default());
        clock.set_zoned("2026-06-15T12:30:45-07:00[America/Los_Angeles]".parse().unwrap());
        let quirks = Quirks { ctzv_tz_name: true, ..Default::default() };
        let service = MiscService::new(quirks, clock);

        assert_eq!(
            service.current_time_update().to_string(),
            "%CTZV: 26/06/15:19:30:45-28:1:America!Los_Angeles\r\n"
        );
    }

    #[test]
    fn test_current_time_update_omits_tz_name_with_android_delimiters() {
        let clock = Arc::new(MockClock::default());
        clock.set_zoned("2026-06-15T15:30:45-04:00[America/Port-au-Prince]".parse().unwrap());
        let quirks = Quirks { ctzv_tz_name: true, ..Default::default() };
        let service = MiscService::new(quirks, clock);

        assert_eq!(service.current_time_update().to_string(), "%CTZV: 26/06/15:19:30:45-16:1\r\n");
    }

    #[test]
    fn test_current_time_update_appends_trailing_colon_for_goldfish_37_without_tz_name() {
        let clock = Arc::new(MockClock::default());
        clock.set_zoned("2026-06-15T14:30:45-05:00[Etc/GMT+5]".parse().unwrap());
        let quirks =
            Quirks { ctzv_tz_name: true, goldfish_ril_37_or_earlier: true, ..Default::default() };
        let service = MiscService::new(quirks, clock);

        assert_eq!(service.current_time_update().to_string(), "%CTZV: 26/06/15:19:30:45-20:0:\r\n");
    }

    #[test]
    fn test_current_time_update_preserves_tz_name_for_goldfish_37() {
        let clock = Arc::new(MockClock::default());
        clock.set_zoned("2026-06-15T12:30:45-07:00[America/Los_Angeles]".parse().unwrap());
        let quirks =
            Quirks { ctzv_tz_name: true, goldfish_ril_37_or_earlier: true, ..Default::default() };
        let service = MiscService::new(quirks, clock);

        assert_eq!(
            service.current_time_update().to_string(),
            "%CTZV: 26/06/15:19:30:45-28:1:America!Los_Angeles\r\n"
        );
    }

    #[test]
    fn test_ctzv_at_commands() {
        let clock = Arc::new(MockClock::default());
        let mut service = MiscService::new(Quirks::default(), clock.clone());

        assert!(!service.ctzv_enabled());

        // AT%CTZV?
        let res = service.execute(&MiscCommand::QueryCtzv);
        if let ExecutionResult::Success(handled) = res {
            assert_eq!(
                handled.responses,
                vec![
                    crate::types::Response::Misc(MiscResponse::CtzvMode(false)),
                    crate::types::Response::Ok,
                ]
            );
        } else {
            panic!("Expected Success for QueryCtzv");
        }

        // AT%CTZV=1
        let res = service.execute(&MiscCommand::SetCtzv(true));
        assert!(matches!(res, ExecutionResult::Success(_)));
        assert!(service.ctzv_enabled());

        // AT%CTZV?
        let res = service.execute(&MiscCommand::QueryCtzv);
        if let ExecutionResult::Success(handled) = res {
            assert_eq!(
                handled.responses,
                vec![
                    crate::types::Response::Misc(MiscResponse::CtzvMode(true)),
                    crate::types::Response::Ok,
                ]
            );
        } else {
            panic!("Expected Success for QueryCtzv");
        }

        // AT%CTZV=0
        let res = service.execute(&MiscCommand::SetCtzv(false));
        assert!(matches!(res, ExecutionResult::Success(_)));
        assert!(!service.ctzv_enabled());
    }

    #[test]
    fn test_cclk_time_parsing_and_display() {
        let (rem, cclk) = CclkTime::parse(b"\"25/08/02,12:30:00+00\"").unwrap();
        assert_eq!(rem, b"");
        assert_eq!(cclk.to_string(), "25/08/02,12:30:00+00");

        let (_, cclk_no_tz) = CclkTime::parse(b"\"25/08/02,12:30:00\"").unwrap();
        assert_eq!(cclk_no_tz.to_string(), "25/08/02,12:30:00");

        // Verify out-of-range offsets are rejected (e.g. -128 i8::MIN, +100, -97)
        assert!(CclkTime::parse(b"\"25/08/02,12:30:00-128\"").is_err());
        assert!(CclkTime::parse(b"\"25/08/02,12:30:00+100\"").is_err());
        assert!(CclkTime::parse(b"\"25/08/02,12:30:00-97\"").is_err());

        // Verify that formatting i8::MIN does not panic and uses unsigned_abs()
        let min_cclk = CclkTime {
            datetime: DateTime::new(2025, 8, 2, 12, 30, 0, 0).unwrap(),
            offset_quarter_hours: Some(i8::MIN),
        };
        assert_eq!(min_cclk.to_string(), "25/08/02,12:30:00-128");
    }

    #[test]
    fn test_cclk_at_commands() {
        let clock = Arc::new(MockClock::default());
        let zoned: Zoned = "2026-06-15T12:30:45-07:00[America/Los_Angeles]".parse().unwrap();
        clock.set_zoned(zoned);
        let mut service = MiscService::new(Quirks::default(), clock.clone());

        // Default AT+CCLK? queries clock
        let res = service.execute(&MiscCommand::QueryTime);
        if let ExecutionResult::Success(handled) = res {
            assert_eq!(
                handled.responses,
                vec![
                    crate::types::Response::Misc(MiscResponse::Clock(CclkTime {
                        datetime: DateTime::new(2026, 6, 15, 19, 30, 45, 0).unwrap(),
                        offset_quarter_hours: Some(-28),
                    })),
                    crate::types::Response::Ok,
                ]
            );
        } else {
            panic!("Expected Success for QueryTime");
        }

        // AT+CCLK="25/08/02,12:30:00+00"
        let manual_time = CclkTime {
            datetime: DateTime::new(2025, 8, 2, 12, 30, 0, 0).unwrap(),
            offset_quarter_hours: Some(0),
        };
        let res = service.execute(&MiscCommand::SetTime(manual_time));
        assert!(matches!(res, ExecutionResult::Success(_)));

        // AT+CCLK? returns manually set time
        let res = service.execute(&MiscCommand::QueryTime);
        if let ExecutionResult::Success(handled) = res {
            assert_eq!(
                handled.responses,
                vec![
                    crate::types::Response::Misc(MiscResponse::Clock(manual_time)),
                    crate::types::Response::Ok,
                ]
            );
        } else {
            panic!("Expected Success for QueryTime after SetTime");
        }
    }

    #[test]
    fn test_from_nitz_to_cclk() {
        let zoned: Zoned = "2026-06-15T12:30:45-07:00[America/Los_Angeles]".parse().unwrap();
        let nitz = NitzTime::from(zoned);
        let cclk = CclkTime::from(nitz);
        assert_eq!(cclk.to_string(), "26/06/15,19:30:45-28");
    }

    #[test]
    fn test_reset_to_factory_defaults() {
        let mut service = MiscService::default();
        service.cmee_mode = CmeeMode::Verbose;
        service.speaker_volume = SpeakerVolume::High;
        service.speaker_mute = SpeakerMuteMode::AlwaysOn;
        service.icf_format = IcfFormat::Data7Stop1;
        service.icf_parity = IcfParity::Odd;
        service.ifc_dce = FlowControlMode::None;
        service.ifc_dte = FlowControlMode::None;

        service.execute(&MiscCommand::ResetToFactoryDefaults);

        assert_eq!(service.cmee_mode, CmeeMode::default());
        assert_eq!(service.speaker_volume, SpeakerVolume::default());
        assert_eq!(service.speaker_mute, SpeakerMuteMode::default());
        assert_eq!(service.icf_format, IcfFormat::default());
        assert_eq!(service.icf_parity, IcfParity::default());
        assert_eq!(service.ifc_dce, FlowControlMode::default());
        assert_eq!(service.ifc_dte, FlowControlMode::default());
    }

    #[test]
    fn test_misc_service_reset() {
        let quirks = Quirks { auto_ctzv: true, ..Default::default() };
        let mut service = MiscService::new(quirks, Arc::new(SystemClock));
        service.set_ctzv_mode(false);
        assert!(!service.ctzv_mode);

        service.reset();

        assert!(service.ctzv_mode);
    }
}
