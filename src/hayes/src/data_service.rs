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

// src/data_service.rs

use std::{collections::BTreeMap, net::IpAddr};

use netsim_model::{CellNetworkConfig, Quirks};
use nom::IResult;

use crate::{
    RadioAdmission,
    parser::QuotedString,
    types::{
        CmeError, ExecutionResult, Layer2Protocol, PacketEventReportingMode, Parsable,
        PdpContextActivateArgs, PdpType,
    },
};

at_commands! {
    /// Data service AT commands.
    #[derive(Debug, PartialEq, Clone, Copy)]
    pub enum DataCommand<'a> {
        DefinePdpContext(
            u8,
            PdpType,
            QuotedString<'a>,
            Option<QuotedString<'a>>,
            Option<u8>,
            Option<u8>,
        ) => "AT+CGDCONT=",
        QueryPdpContext => "AT+CGDCONT?",
        SetQualityOfServiceMinimum(u8, Qos) => "AT+CGEQMIN=",
        QueryQualityOfServiceMinimum => "AT+CGEQMIN?",
        SetQualityOfServiceRequested(u8, Qos) => "AT+CGEQREQ=",
        QueryQualityOfServiceRequested => "AT+CGEQREQ?",
        SetQualityOfServiceMinimumGprs(u8, Option<Qos>) => "AT+CGQMIN=",
        QueryQualityOfServiceMinimumGprs => "AT+CGQMIN?",
        SetQualityOfServiceRequestedGprs(u8, Option<Qos>) => "AT+CGQREQ=",
        QueryQualityOfServiceRequestedGprs => "AT+CGQREQ?",
        SetPdpContextActivate(PdpContextActivateArgs) => "AT+CGACT=",
        QueryPdpContextActivate => "AT+CGACT?",
        SetPsAttach(bool) => "AT+CGATT=",
        QueryPsAttach => "AT+CGATT?",
        SetPdpContextModify(u8) => "AT+CGCMOD=",
        EnterDataState(Option<QuotedString<'a>>, Option<u8>) => "AT+CGDATA=",
        SetPacketEventReporting(PacketEventReportingMode, Option<bool>) => "AT+CGEREP=",
        ShowPdpAddress(u8) => "AT+CGPADDR=",
        ReadDynamicParam(u8) => "AT+CGCONTRDP=",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QosType {
    Minimum,
    Requested,
    MinimumGprs,
    RequestedGprs,
}

impl QosType {
    const fn command_prefix(self) -> &'static str {
        match self {
            Self::Minimum => "+CGEQMIN",
            Self::Requested => "+CGEQREQ",
            Self::MinimumGprs => "+CGQMIN",
            Self::RequestedGprs => "+CGQREQ",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Qos {
    pub precedence: u8,
    pub delay: u8,
    pub reliability: u8,
    pub peak: u8,
    pub mean: u8,
}

impl Qos {
    pub const fn new(precedence: u8, delay: u8, reliability: u8, peak: u8, mean: u8) -> Self {
        Self { precedence, delay, reliability, peak, mean }
    }
}

impl std::fmt::Display for Qos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{},{},{},{},{}",
            self.precedence, self.delay, self.reliability, self.peak, self.mean
        )
    }
}

impl<'a> Parsable<'a> for Qos {
    fn parse(input: &'a [u8]) -> IResult<&'a [u8], Self> {
        use nom::bytes::complete::tag;
        let (input, precedence) = u8::parse(input)?;
        let (input, _) = tag(b",")(input)?;
        let (input, delay) = u8::parse(input)?;
        let (input, _) = tag(b",")(input)?;
        let (input, reliability) = u8::parse(input)?;
        let (input, _) = tag(b",")(input)?;
        let (input, peak) = u8::parse(input)?;
        let (input, _) = tag(b",")(input)?;
        let (input, mean) = u8::parse(input)?;
        Ok((input, Qos::new(precedence, delay, reliability, peak, mean)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdpContext {
    pub pdp_type: PdpType,
    pub apn: String,
    pub active: bool,
    pub qos: Qos,
    pub req_qos: Qos,
    pub gprs_qos: Qos,
    pub gprs_req_qos: Qos,
}

impl PdpContext {
    fn new(pdp_type: PdpType, apn: String, active: bool) -> Self {
        Self {
            pdp_type,
            apn,
            active,
            qos: Qos::default(),
            req_qos: Qos::default(),
            gprs_qos: Qos::default(),
            gprs_req_qos: Qos::default(),
        }
    }

    fn qos_mut(&mut self, qos_type: QosType) -> &mut Qos {
        match qos_type {
            QosType::Minimum => &mut self.qos,
            QosType::Requested => &mut self.req_qos,
            QosType::MinimumGprs => &mut self.gprs_qos,
            QosType::RequestedGprs => &mut self.gprs_req_qos,
        }
    }

    fn qos(&self, qos_type: QosType) -> &Qos {
        match qos_type {
            QosType::Minimum => &self.qos,
            QosType::Requested => &self.req_qos,
            QosType::MinimumGprs => &self.gprs_qos,
            QosType::RequestedGprs => &self.gprs_req_qos,
        }
    }

    // TODO(b/542980136): Support true dual-stack (IPV4V6) by returning both
    // IPv4 and IPv6 parameters; currently IPV4V6 falls back to IP while other
    // types (including non-IP/PPP) are preserved verbatim.
    fn effective_pdp_type(&self) -> PdpType {
        if self.pdp_type == PdpType::Ipv4v6 { PdpType::Ip } else { self.pdp_type }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PdpAddress {
    pub ip_address: IpAddr,
    pub prefix: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdpContextEntry {
    pub cid: u8,
    pub context: PdpContext,
    pub address: Option<PdpAddress>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataResponse {
    PdpContexts(Vec<PdpContextEntry>),
    Qos {
        qos_type: QosType,
        entries: Vec<(u8, Qos)>,
    },
    PsAttach(bool),
    PdpContextActivate(Vec<(u8, bool)>),
    Connect,
    PdpAddress {
        cid: u8,
        ip_address: IpAddr,
    },
    DynamicParam {
        cid: u8,
        apn: String,
        ip_address: IpAddr,
        prefix: u8,
        gateway: IpAddr,
        dns: IpAddr,
        goldfish_compat: bool,
    },
}

impl std::fmt::Display for DataResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DataResponse::PdpContexts(contexts) => {
                for entry in contexts {
                    let addr_field = entry
                        .address
                        .map(|a| format!("\"{}/{}\"", a.ip_address, a.prefix))
                        .unwrap_or_default();
                    write!(
                        f,
                        "+CGDCONT: {},\"{}\",\"{}\",{addr_field},0,0\r\n",
                        entry.cid, entry.context.pdp_type, entry.context.apn
                    )?;
                }
                Ok(())
            }
            DataResponse::Qos { qos_type, entries } => {
                let prefix = qos_type.command_prefix();
                for (cid, qos) in entries {
                    write!(f, "{prefix}: {cid},{qos}\r\n")?;
                }
                Ok(())
            }
            DataResponse::PsAttach(attached) => {
                let state = i32::from(*attached);
                write!(f, "+CGATT: {state}\r\n")
            }
            DataResponse::PdpContextActivate(active_list) => {
                for (cid, active) in active_list {
                    let state = i32::from(*active);
                    write!(f, "+CGACT: {cid},{state}\r\n")?;
                }
                Ok(())
            }
            DataResponse::Connect => {
                write!(f, "CONNECT\r\n")
            }
            DataResponse::PdpAddress { cid, ip_address } => {
                write!(f, "+CGPADDR: {cid},\"{ip_address}\"\r\n")
            }
            DataResponse::DynamicParam {
                cid,
                apn,
                ip_address,
                prefix,
                gateway,
                dns,
                goldfish_compat,
            } => {
                // TODO(b/563454581): Goldfish RIL AtResponse::CGCONTRDP::parse
                // fails to strip 3GPP TS 27.007 § 10.1.23
                // quotes around IP, gateway, and DNS tokens.
                let q = if *goldfish_compat { "" } else { "\"" };
                write!(
                    f,
                    "+CGCONTRDP: {cid},5,\"{apn}\",{q}{ip_address}/{prefix}{q},{q}{gateway}{q},{q}{dns}{q}\r\n"
                )
            }
        }
    }
}

type DataResult = Result<Option<DataResponse>, ExecutionResult>;

pub struct DataService {
    pdp_contexts: BTreeMap<u8, PdpContext>,
    network_configs: Vec<CellNetworkConfig>,
    ps_attached: bool,
    quirks: Quirks,
}

impl DataService {
    pub fn new(quirks: Quirks, network_configs: Vec<CellNetworkConfig>) -> Self {
        Self { pdp_contexts: BTreeMap::new(), network_configs, ps_attached: true, quirks }
    }

    /// Selects the configuration to use for a PDP type.
    ///
    /// Preference-ordered: `IPV4V6` selects the first matching entry.
    pub fn find_network_config(&self, pdp_type: &PdpType) -> Option<&CellNetworkConfig> {
        let find_ipv4 = || self.network_configs.iter().find(|cfg| cfg.ip_address.is_ipv4());
        match pdp_type {
            PdpType::Ip => find_ipv4(),
            PdpType::Ipv6 => self
                .network_configs
                .iter()
                .find(|cfg| cfg.ip_address.is_ipv6())
                .or_else(|| self.quirks.allow_ipv4_for_ipv6.then(find_ipv4).flatten()),
            PdpType::Ipv4v6 => {
                // TODO(b/542980136): Radio HAL only accepts a single IP in
                // +CGCONTRDP; return the first config to
                // respect the configurator's preference order.
                self.network_configs.first()
            }
            PdpType::Ppp | PdpType::NonIp | PdpType::Cell => None,
        }
    }

    /// Updates network configs for future data calls.
    ///
    /// Active calls retain their existing addresses until reactivated.
    /// Do not signal updates via `+CGEV`: the Goldfish/Cuttlefish parser lacks
    /// `CGEV` support, causing channel teardown (b/562098771).
    pub fn update_network_configs(&mut self, configs: Vec<CellNetworkConfig>) {
        self.network_configs = configs;
    }

    pub fn network_configs(&self) -> &[CellNetworkConfig] {
        &self.network_configs
    }
}

impl Default for DataService {
    fn default() -> Self {
        Self::new(Quirks::default(), Vec::new())
    }
}

impl crate::DataBearerState for DataService {
    fn active_context_ids(&self) -> impl Iterator<Item = u8> {
        self.pdp_contexts.iter().filter(|(_, ctx)| ctx.active).map(|(&cid, _)| cid)
    }
}

impl DataService {
    // --- Pure command handlers ---

    pub fn reset(&mut self) {
        self.pdp_contexts.clear();
        self.ps_attached = true;
    }

    fn handle_define_pdp_context(
        &mut self,
        cid: u8,
        pdp_type: PdpType,
        apn: QuotedString,
        radio: &impl RadioAdmission,
    ) -> DataResult {
        // Goldfish RIL omits AT+CGACT=1,<cid> and queries AT+CGCONTRDP
        // directly, so auto-activate only when data admission allows.
        let active = self.check_data_admission(radio).is_ok();
        self.pdp_contexts.insert(cid, PdpContext::new(pdp_type, apn.as_str().to_string(), active));
        Ok(None)
    }

    pub fn handle_query_pdp_context(&self) -> DataResult {
        if self.pdp_contexts.is_empty() {
            return Ok(None);
        }
        let contexts = self
            .pdp_contexts
            .iter()
            .map(|(&cid, context)| {
                let address = if self.quirks.cgdcont_include_ip && context.active {
                    self.find_network_config(&context.effective_pdp_type())
                        .map(|cfg| PdpAddress { ip_address: cfg.ip_address, prefix: cfg.prefixlen })
                } else {
                    None
                };
                PdpContextEntry { cid, context: context.clone(), address }
            })
            .collect();
        Ok(Some(DataResponse::PdpContexts(contexts)))
    }

    pub fn handle_set_qos(&mut self, qos_type: QosType, cid: u8, qos: Qos) -> DataResult {
        let context = self.pdp_contexts.get_mut(&cid).ok_or_else(ExecutionResult::error)?;
        *context.qos_mut(qos_type) = qos;
        Ok(None)
    }

    pub fn handle_query_qos(&self, qos_type: QosType) -> DataResult {
        if self.pdp_contexts.is_empty() {
            return Ok(None);
        }
        let entries =
            self.pdp_contexts.iter().map(|(&cid, ctx)| (cid, *ctx.qos(qos_type))).collect();
        Ok(Some(DataResponse::Qos { qos_type, entries }))
    }

    fn check_data_admission(&self, radio: &impl RadioAdmission) -> Result<(), CmeError> {
        radio.can_originate_data()?;
        if !self.ps_attached {
            return Err(CmeError::NetworkNotAttachedDueToMTFunctionalRestrictions);
        }
        Ok(())
    }

    fn handle_set_pdp_context_activate(
        &mut self,
        cid: u8,
        state: bool,
        radio: &impl RadioAdmission,
    ) -> DataResult {
        if state {
            self.check_data_admission(radio)?;
        }
        let context = self.pdp_contexts.get_mut(&cid).ok_or_else(ExecutionResult::error)?;
        context.active = state;
        Ok(None)
    }

    pub fn deactivate_all(&mut self) {
        for context in self.pdp_contexts.values_mut() {
            context.active = false;
        }
    }

    pub fn handle_set_ps_attach(&mut self, state: bool) -> DataResult {
        self.ps_attached = state;
        if !self.ps_attached {
            self.deactivate_all();
        }
        Ok(None)
    }

    pub fn handle_query_ps_attach(&self) -> DataResult {
        Ok(Some(DataResponse::PsAttach(self.ps_attached)))
    }

    pub fn handle_query_pdp_context_activate(&self) -> DataResult {
        if self.pdp_contexts.is_empty() {
            return Ok(None);
        }
        let active_list = self.pdp_contexts.iter().map(|(&cid, ctx)| (cid, ctx.active)).collect();
        Ok(Some(DataResponse::PdpContextActivate(active_list)))
    }

    pub fn handle_set_pdp_context_modify(&self, cid: u8) -> DataResult {
        if self.pdp_contexts.contains_key(&cid) { Ok(None) } else { Err(ExecutionResult::error()) }
    }

    fn handle_enter_data_state(
        &self,
        l2p: Option<QuotedString<'_>>,
        cid: Option<u8>,
        radio: &impl RadioAdmission,
    ) -> DataResult {
        self.check_data_admission(radio)?;
        if l2p.is_some_and(|l| l.as_str().parse::<Layer2Protocol>().is_err()) {
            return Err(ExecutionResult::error());
        }
        let cid = cid.unwrap_or(1);
        match self.pdp_contexts.get(&cid) {
            Some(context) if context.active => Ok(Some(DataResponse::Connect)),
            _ => Err(ExecutionResult::error()),
        }
    }

    pub fn handle_set_packet_event_reporting(&self) -> DataResult {
        Ok(None)
    }

    /// Returns the assigned IP address for a PDP context.
    ///
    /// Contexts share the single provisioned IP: the host topology allocates a
    /// /30 subnet per device where CID offsets would hit broadcast or
    /// neighbor subnets. Supporting distinct IPs per APN requires
    /// multi-config host provisioning (TODO: b/562163940).
    pub fn get_ip_address(&self, pdp_type: &PdpType) -> Option<IpAddr> {
        self.find_network_config(pdp_type).map(|cfg| cfg.ip_address)
    }

    fn active_context(&self, cid: u8) -> Result<&PdpContext, ExecutionResult> {
        self.pdp_contexts
            .get(&cid)
            .filter(|ctx| ctx.active)
            .ok_or_else(|| ExecutionResult::cme_error(CmeError::InvalidIndex))
    }

    pub fn handle_show_pdp_address(&self, cid: u8) -> DataResult {
        let context = self.active_context(cid)?;
        let ip_address = self
            .get_ip_address(&context.effective_pdp_type())
            .ok_or_else(|| ExecutionResult::cme_error(CmeError::NoNetworkService))?;
        Ok(Some(DataResponse::PdpAddress { cid, ip_address }))
    }

    pub fn handle_read_dynamic_param(&self, cid: u8) -> DataResult {
        let context = self.active_context(cid)?;
        let cfg = self
            .find_network_config(&context.effective_pdp_type())
            .ok_or_else(|| ExecutionResult::cme_error(CmeError::NoNetworkService))?;
        Ok(Some(DataResponse::DynamicParam {
            cid,
            apn: context.apn.clone(),
            ip_address: cfg.ip_address,
            prefix: cfg.prefixlen,
            gateway: cfg.gateway,
            dns: cfg.dns,
            goldfish_compat: self.quirks.goldfish_ril_37_or_earlier,
        }))
    }

    pub fn handle_gprs_dial(&mut self, number: &str, radio: &impl RadioAdmission) -> DataResult {
        self.check_data_admission(radio)?;
        let context = parse_cid_from_gprs_dial(number)
            .and_then(|cid| self.pdp_contexts.get_mut(&cid))
            .ok_or_else(ExecutionResult::error)?;
        context.active = true;
        Ok(Some(DataResponse::Connect))
    }

    pub fn execute(
        &mut self,
        command: &DataCommand<'_>,
        radio_service: &impl RadioAdmission,
    ) -> ExecutionResult {
        let result: DataResult = match command {
            DataCommand::DefinePdpContext(cid, pdp_type, apn, ..) => {
                self.handle_define_pdp_context(*cid, *pdp_type, *apn, radio_service)
            }
            DataCommand::QueryPdpContext => self.handle_query_pdp_context(),
            DataCommand::QueryQualityOfServiceMinimum => self.handle_query_qos(QosType::Minimum),
            DataCommand::SetQualityOfServiceMinimum(cid, qos) => {
                self.handle_set_qos(QosType::Minimum, *cid, *qos)
            }
            DataCommand::SetQualityOfServiceRequested(cid, qos) => {
                self.handle_set_qos(QosType::Requested, *cid, *qos)
            }
            DataCommand::QueryQualityOfServiceRequested => {
                self.handle_query_qos(QosType::Requested)
            }
            DataCommand::SetQualityOfServiceMinimumGprs(cid, qos) => {
                self.handle_set_qos(QosType::MinimumGprs, *cid, qos.unwrap_or_default())
            }
            DataCommand::QueryQualityOfServiceMinimumGprs => {
                self.handle_query_qos(QosType::MinimumGprs)
            }
            DataCommand::SetQualityOfServiceRequestedGprs(cid, qos) => {
                self.handle_set_qos(QosType::RequestedGprs, *cid, qos.unwrap_or_default())
            }
            DataCommand::QueryQualityOfServiceRequestedGprs => {
                self.handle_query_qos(QosType::RequestedGprs)
            }
            DataCommand::SetPdpContextActivate(args) => {
                self.handle_set_pdp_context_activate(args.cid, args.state, radio_service)
            }
            DataCommand::QueryPdpContextActivate => self.handle_query_pdp_context_activate(),
            DataCommand::SetPsAttach(state) => self.handle_set_ps_attach(*state),
            DataCommand::QueryPsAttach => self.handle_query_ps_attach(),
            DataCommand::SetPdpContextModify(cid) => self.handle_set_pdp_context_modify(*cid),
            DataCommand::EnterDataState(l2p, cid) => {
                self.handle_enter_data_state(*l2p, *cid, radio_service)
            }
            DataCommand::SetPacketEventReporting(_, _) => self.handle_set_packet_event_reporting(),
            DataCommand::ShowPdpAddress(cid) => self.handle_show_pdp_address(*cid),
            DataCommand::ReadDynamicParam(cid) => self.handle_read_dynamic_param(*cid),
        };
        result.into()
    }
}

fn parse_cid_from_gprs_dial(number: &str) -> Option<u8> {
    // GPRS dial format: *99# (defaults to CID 1), or *99*<cid># up to
    // *99***<cid># (at most 3 `*`-separated fields after `*99*`).
    const MAX_DIAL_FIELDS: usize = 3;

    let rest = number.strip_suffix('#')?.strip_prefix("*99")?;
    if rest.is_empty() {
        return Some(1);
    }
    let fields = rest.strip_prefix('*')?;
    if fields.split('*').count() > MAX_DIAL_FIELDS {
        return None;
    }
    fields.rsplit('*').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;
    use crate::{
        capabilities::AdmissionDenial, parser::QuotedString, tests::test_utils::MockRadioAdmission,
        types::Response,
    };

    #[test]
    fn test_data_service_dial_direct() {
        let mut service = DataService::default();
        let res = service.handle_define_pdp_context(
            1,
            PdpType::Ip,
            QuotedString("test"),
            &MockRadioAdmission::default(),
        );
        assert!(res.is_ok());

        // Dial
        let res: ExecutionResult =
            service.handle_gprs_dial("*99***1#", &MockRadioAdmission::default()).into();
        if let ExecutionResult::Success(handled) = res {
            assert_eq!(handled.responses, vec![Response::Data(DataResponse::Connect)]);
        } else {
            panic!("Expected Success");
        }
    }

    #[test]
    fn test_data_service_dial_malformed() {
        let mut service = DataService::default();
        let res = service.handle_define_pdp_context(
            1,
            PdpType::Ip,
            QuotedString("test"),
            &MockRadioAdmission::default(),
        );
        assert!(res.is_ok());

        // Dial malformed alphanumeric CID
        let res: ExecutionResult =
            service.handle_gprs_dial("*99*abc#", &MockRadioAdmission::default()).into();
        assert!(matches!(res, ExecutionResult::Error { .. }));

        // Dial empty trailing CID
        let res: ExecutionResult =
            service.handle_gprs_dial("*99*#", &MockRadioAdmission::default()).into();
        assert!(matches!(res, ExecutionResult::Error { .. }));
    }

    #[test]
    fn test_pdp_context_auto_activation() {
        let mut service = DataService::default();
        let _ = service.handle_define_pdp_context(
            1,
            PdpType::Ip,
            QuotedString(""),
            &MockRadioAdmission::default(),
        );
        assert!(service.pdp_contexts.get(&1).unwrap().active);
    }

    #[test]
    fn test_pdp_context_no_auto_activation_when_detached() {
        let mut service = DataService::default();
        let _ = service.handle_set_ps_attach(false);
        let _ = service.handle_define_pdp_context(
            1,
            PdpType::Ip,
            QuotedString(""),
            &MockRadioAdmission::default(),
        );
        assert!(!service.pdp_contexts.get(&1).unwrap().active);
    }

    #[test]
    fn test_pdp_context_no_auto_activation_when_radio_admission_denied() {
        let mut service = DataService::default();
        let denied = MockRadioAdmission { admission: Err(AdmissionDenial::NoNetworkService) };
        let res = service.handle_define_pdp_context(1, PdpType::Ip, QuotedString(""), &denied);
        assert!(res.is_ok());
        assert!(!service.pdp_contexts.get(&1).unwrap().active);
    }

    #[test]
    fn test_data_service_reset() {
        let network_config = CellNetworkConfig {
            ip_address: IpAddr::V4(Ipv4Addr::new(192, 168, 97, 2)),
            prefixlen: 30,
            gateway: IpAddr::V4(Ipv4Addr::new(192, 168, 97, 1)),
            dns: IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        };
        let quirks = Quirks { auto_ctzv: true, ..Default::default() };
        let mut service = DataService::new(quirks, vec![network_config.clone()]);
        service.ps_attached = false;
        let _ = service.handle_define_pdp_context(
            1,
            PdpType::Ip,
            QuotedString("test"),
            &MockRadioAdmission::default(),
        );
        assert!(service.pdp_contexts.contains_key(&1));
        assert!(!service.ps_attached);

        service.reset();

        assert!(service.pdp_contexts.is_empty());
        assert!(service.ps_attached);
        assert_eq!(service.network_configs(), &[network_config]);
        assert_eq!(service.quirks, quirks);
    }

    #[test]
    fn test_network_configs() {
        let network_config = CellNetworkConfig {
            ip_address: IpAddr::V4(Ipv4Addr::new(192, 168, 97, 2)),
            prefixlen: 30,
            gateway: IpAddr::V4(Ipv4Addr::new(192, 168, 97, 1)),
            dns: IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        };

        let service = DataService::new(Quirks::default(), vec![network_config.clone()]);

        assert_eq!(
            service.get_ip_address(&PdpType::Ip),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 97, 2)))
        );

        assert_eq!(service.get_ip_address(&PdpType::Ipv6), None);
        assert_eq!(
            service.get_ip_address(&PdpType::Ipv4v6),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 97, 2)))
        );
        assert_eq!(service.get_ip_address(&PdpType::Ppp), None);

        let v6_config = CellNetworkConfig {
            ip_address: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x15)),
            prefixlen: 64,
            gateway: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2)),
            dns: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3)),
        };
        let dual_stack_service =
            DataService::new(Quirks::default(), vec![network_config.clone(), v6_config.clone()]);
        assert_eq!(
            dual_stack_service.get_ip_address(&PdpType::Ip),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 97, 2)))
        );
        assert_eq!(
            dual_stack_service.get_ip_address(&PdpType::Ipv6),
            Some(IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x15)))
        );

        let mut unconfigured_service = DataService::default();
        assert_eq!(unconfigured_service.get_ip_address(&PdpType::Ip), None);
        assert_eq!(unconfigured_service.get_ip_address(&PdpType::Ipv6), None);
        assert_eq!(unconfigured_service.get_ip_address(&PdpType::Ipv4v6), None);
        let _ = unconfigured_service.handle_define_pdp_context(
            1,
            PdpType::Ip,
            QuotedString("test"),
            &MockRadioAdmission::default(),
        );
        assert!(unconfigured_service.handle_show_pdp_address(1).is_err());
        assert!(unconfigured_service.handle_read_dynamic_param(1).is_err());

        unconfigured_service.update_network_configs(vec![network_config.clone()]);
        assert_eq!(
            unconfigured_service.get_ip_address(&PdpType::Ip),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 97, 2)))
        );
        assert_eq!(unconfigured_service.network_configs(), &[network_config]);
        assert!(unconfigured_service.handle_show_pdp_address(1).is_ok());
        assert!(unconfigured_service.handle_read_dynamic_param(1).is_ok());
    }

    #[test]
    fn test_ipv6_fallback_to_ipv4() {
        let v4_cfg = CellNetworkConfig {
            ip_address: IpAddr::V4(Ipv4Addr::new(192, 168, 97, 2)),
            prefixlen: 30,
            gateway: IpAddr::V4(Ipv4Addr::new(192, 168, 97, 1)),
            dns: IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        };
        let fallback_service = DataService::new(
            Quirks { allow_ipv4_for_ipv6: true, ..Default::default() },
            vec![v4_cfg.clone()],
        );
        assert_eq!(fallback_service.find_network_config(&PdpType::Ipv6), Some(&v4_cfg));

        let default_service = DataService::new(Quirks::default(), vec![v4_cfg]);
        assert_eq!(default_service.find_network_config(&PdpType::Ipv6), None);
    }

    #[test]
    fn test_dynamic_param_prefix_passthrough() {
        let mut service_v6 = DataService::new(
            Quirks::default(),
            vec![CellNetworkConfig {
                ip_address: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x15)),
                prefixlen: 64,
                gateway: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2)),
                dns: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3)),
            }],
        );
        service_v6
            .pdp_contexts
            .insert(1, PdpContext::new(PdpType::Ipv6, "test.apn".to_string(), true));

        let res = service_v6.handle_read_dynamic_param(1).unwrap();
        match res {
            Some(DataResponse::DynamicParam { prefix, .. }) => {
                assert_eq!(prefix, 64);
            }
            _ => panic!("Expected DynamicParam response"),
        }

        // Prefix is passed through verbatim without validation.
        let mut service_zero = DataService::new(
            Quirks::default(),
            vec![CellNetworkConfig {
                ip_address: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x15)),
                prefixlen: 0,
                gateway: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2)),
                dns: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3)),
            }],
        );
        service_zero
            .pdp_contexts
            .insert(1, PdpContext::new(PdpType::Ipv6, "test.apn".to_string(), true));
        match service_zero.handle_read_dynamic_param(1).unwrap() {
            Some(DataResponse::DynamicParam { prefix, .. }) => assert_eq!(prefix, 0),
            _ => panic!("Expected DynamicParam response"),
        }
    }

    #[test]
    fn test_parse_cid_from_gprs_dial_formats() {
        let cases = [
            ("*99#", Some(1)),
            ("*99*1#", Some(1)),
            ("*99**2#", Some(2)),
            ("*99***3#", Some(3)),
            ("*99*1*2#", Some(2)),
            ("*99***255#", Some(255)),
            ("*99****1#", None),
            ("*999#", None),
            ("*99*#", None),
            ("*99**#", None),
            ("*99*abc#", None),
            ("*99*256#", None),
            ("*99*1", None),
            ("99#", None),
        ];
        for (dial, expected) in cases {
            assert_eq!(parse_cid_from_gprs_dial(dial), expected, "dial={dial}");
        }
    }

    #[test]
    fn test_qos_response_display_all_variants() {
        let entries = vec![(1, Qos::new(1, 2, 3, 4, 5)), (2, Qos::new(2, 3, 4, 5, 6))];
        let cases = [
            (QosType::Minimum, "+CGEQMIN"),
            (QosType::Requested, "+CGEQREQ"),
            (QosType::MinimumGprs, "+CGQMIN"),
            (QosType::RequestedGprs, "+CGQREQ"),
        ];
        for (qos_type, prefix) in cases {
            let response = DataResponse::Qos { qos_type, entries: entries.clone() };
            assert_eq!(
                response.to_string(),
                format!("{prefix}: 1,1,2,3,4,5\r\n{prefix}: 2,2,3,4,5,6\r\n")
            );
        }
    }

    #[test]
    fn test_inactive_context_returns_invalid_index_without_network_config() {
        let mut service = DataService::default();
        service.pdp_contexts.insert(1, PdpContext::new(PdpType::Ip, "test.apn".to_string(), false));

        assert_eq!(
            service.handle_show_pdp_address(1),
            Err(ExecutionResult::cme_error(CmeError::InvalidIndex))
        );
        assert_eq!(
            service.handle_read_dynamic_param(1),
            Err(ExecutionResult::cme_error(CmeError::InvalidIndex))
        );
    }

    #[test]
    fn test_dynamic_param_display() {
        let resp_quoted = DataResponse::DynamicParam {
            cid: 1,
            apn: "epc.tmobile.com".to_string(),
            ip_address: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 15)),
            prefix: 24,
            gateway: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)),
            dns: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 3)),
            goldfish_compat: false,
        };
        assert_eq!(
            resp_quoted.to_string(),
            "+CGCONTRDP: 1,5,\"epc.tmobile.com\",\"10.0.2.15/24\",\"10.0.2.2\",\"10.0.2.3\"\r\n"
        );

        let resp_unquoted = DataResponse::DynamicParam {
            cid: 1,
            apn: "epc.tmobile.com".to_string(),
            ip_address: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 15)),
            prefix: 24,
            gateway: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)),
            dns: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 3)),
            goldfish_compat: true,
        };
        assert_eq!(
            resp_unquoted.to_string(),
            "+CGCONTRDP: 1,5,\"epc.tmobile.com\",10.0.2.15/24,10.0.2.2,10.0.2.3\r\n"
        );
    }

    #[test]
    fn test_cgdcont_include_ip_quirk_enabled() {
        // Order IPv6 before IPv4 to confirm IPV4V6 selects IPv4 like AT+CGCONTRDP.
        let cfgs = vec![
            CellNetworkConfig {
                ip_address: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x20)),
                prefixlen: 64,
                gateway: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2)),
                dns: IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 3)),
            },
            CellNetworkConfig {
                ip_address: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 32)),
                prefixlen: 24,
                gateway: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)),
                dns: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 3)),
            },
        ];
        let radio = MockRadioAdmission::default();
        let mut service =
            DataService::new(Quirks { cgdcont_include_ip: true, ..Default::default() }, cfgs);
        service
            .handle_define_pdp_context(1, PdpType::Ip, QuotedString("epc.tmobile.com"), &radio)
            .unwrap();
        service
            .handle_define_pdp_context(2, PdpType::Ipv6, QuotedString("fast.t-mobile.com"), &radio)
            .unwrap();
        service.handle_define_pdp_context(3, PdpType::Ipv4v6, QuotedString("ims"), &radio).unwrap();
        let resp = service.handle_query_pdp_context().unwrap().unwrap();
        assert_eq!(
            resp.to_string(),
            "+CGDCONT: 1,\"IP\",\"epc.tmobile.com\",\"10.0.2.32/24\",0,0\r\n\
             +CGDCONT: 2,\"IPV6\",\"fast.t-mobile.com\",\"fec0::20/64\",0,0\r\n\
             +CGDCONT: 3,\"IPV4V6\",\"ims\",\"10.0.2.32/24\",0,0\r\n"
        );
    }

    #[test]
    fn test_non_ip_pdp_type_omits_ip_config() {
        let radio = MockRadioAdmission::default();
        let mut service = DataService::new(
            Quirks { cgdcont_include_ip: true, ..Default::default() },
            vec![CellNetworkConfig {
                ip_address: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 32)),
                prefixlen: 24,
                gateway: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)),
                dns: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 3)),
            }],
        );
        service.handle_define_pdp_context(1, PdpType::Ppp, QuotedString("ppp"), &radio).unwrap();
        assert_eq!(
            service.handle_query_pdp_context().unwrap().unwrap().to_string(),
            "+CGDCONT: 1,\"PPP\",\"ppp\",,0,0\r\n"
        );
        assert_eq!(
            service.handle_show_pdp_address(1),
            Err(ExecutionResult::cme_error(CmeError::NoNetworkService))
        );
        assert_eq!(
            service.handle_read_dynamic_param(1),
            Err(ExecutionResult::cme_error(CmeError::NoNetworkService))
        );
    }

    #[test]
    fn test_cgdcont_include_ip_omits_inactive_context() {
        let radio = MockRadioAdmission::default();
        let mut service = DataService::new(
            Quirks { cgdcont_include_ip: true, ..Default::default() },
            vec![CellNetworkConfig {
                ip_address: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 32)),
                prefixlen: 24,
                gateway: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)),
                dns: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 3)),
            }],
        );
        service
            .handle_define_pdp_context(1, PdpType::Ip, QuotedString("epc.tmobile.com"), &radio)
            .unwrap();
        service.deactivate_all();
        let resp = service.handle_query_pdp_context().unwrap().unwrap();
        assert_eq!(resp.to_string(), "+CGDCONT: 1,\"IP\",\"epc.tmobile.com\",,0,0\r\n");
    }

    #[test]
    fn test_cgdcont_omits_ip_by_default() {
        let radio = MockRadioAdmission::default();
        let mut service = DataService::new(
            Quirks::default(),
            vec![CellNetworkConfig {
                ip_address: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 32)),
                prefixlen: 24,
                gateway: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)),
                dns: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 3)),
            }],
        );
        service
            .handle_define_pdp_context(1, PdpType::Ip, QuotedString("epc.tmobile.com"), &radio)
            .unwrap();
        let resp = service.handle_query_pdp_context().unwrap().unwrap();
        assert_eq!(resp.to_string(), "+CGDCONT: 1,\"IP\",\"epc.tmobile.com\",,0,0\r\n");
    }

    #[test]
    fn test_gprs_qos_single_arg_resets_to_default() {
        let radio = MockRadioAdmission::default();
        let mut service = DataService::default();
        service
            .handle_define_pdp_context(1, PdpType::Ip, QuotedString("epc.tmobile.com"), &radio)
            .unwrap();
        let custom = Qos::new(1, 2, 3, 4, 5);
        assert!(matches!(
            service
                .execute(&DataCommand::SetQualityOfServiceRequestedGprs(1, Some(custom)), &radio),
            ExecutionResult::Success(_)
        ));
        assert!(matches!(
            service.execute(&DataCommand::SetQualityOfServiceMinimumGprs(1, Some(custom)), &radio),
            ExecutionResult::Success(_)
        ));
        assert!(matches!(
            service.execute(&DataCommand::SetQualityOfServiceRequestedGprs(1, None), &radio),
            ExecutionResult::Success(_)
        ));
        assert!(matches!(
            service.execute(&DataCommand::SetQualityOfServiceMinimumGprs(1, None), &radio),
            ExecutionResult::Success(_)
        ));
        assert_eq!(
            service.handle_query_qos(QosType::RequestedGprs).unwrap().unwrap(),
            DataResponse::Qos {
                qos_type: QosType::RequestedGprs,
                entries: vec![(1, Qos::default())]
            }
        );
        assert_eq!(
            service.handle_query_qos(QosType::MinimumGprs).unwrap().unwrap(),
            DataResponse::Qos {
                qos_type: QosType::MinimumGprs,
                entries: vec![(1, Qos::default())]
            }
        );
    }
}
