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

use super::*;

#[test]
fn test_cops_query_registered_numeric() {
    let response = NetworkResponse::OperatorQuery {
        is_registered: true,
        mode: CopsMode::Automatic,
        format: CopsFormat::Numeric,
        plmn: "310260".to_string(),
        quirks: Quirks::default(),
    };
    assert_eq!(format!("{response}"), "+COPS: 0,2,\"310260\"\r\n");
}

#[test]
fn test_cops_query_unregistered_standard() {
    let quirks = Quirks { goldfish_ril_37_or_earlier: false, ..Default::default() };
    let response = NetworkResponse::OperatorQuery {
        is_registered: false,
        mode: CopsMode::Automatic,
        format: CopsFormat::Numeric,
        plmn: "310260".to_string(),
        quirks,
    };
    assert_eq!(format!("{response}"), "+COPS: 0\r\n");
}

#[test]
fn test_cops_query_unregistered_goldfish_37_standalone() {
    let quirks = Quirks { goldfish_ril_37_or_earlier: true, ..Default::default() };
    for (mode, expected_mode_code) in
        [(CopsMode::Automatic, "0"), (CopsMode::Manual, "1"), (CopsMode::Deregister, "2")]
    {
        for fmt in
            [CopsFormat::LongAlphanumeric, CopsFormat::ShortAlphanumeric, CopsFormat::Numeric]
        {
            let response = NetworkResponse::OperatorQuery {
                is_registered: false,
                mode,
                format: fmt,
                plmn: "310260".to_string(),
                quirks,
            };
            assert_eq!(format!("{response}"), format!("+COPS: {expected_mode_code},0,0\r\n"));
        }
    }
}

#[test]
fn test_compound_query_operator_goldfish_37_radio_off_vs_host_rf_off_errors() {
    let quirks = Quirks { goldfish_ril_37_or_earlier: true, ..Default::default() };
    let mut service = NetworkService::new(quirks, Plmn::parse("310260").ok());

    service.radio_power = RadioPowerLevel::Minimum;
    assert_eq!(
        service.execute_compound_query_operator(),
        ExecutionResult::cme_error(CmeError::OperationNotAllowed)
    );

    service.radio_power = RadioPowerLevel::Full;
    service.set_host_radio_enabled(false);
    assert_eq!(
        service.execute_compound_query_operator(),
        ExecutionResult::cme_error(CmeError::NoNetworkService)
    );
}

#[test]
fn test_query_operator_missing_plmn_treated_as_unregistered() {
    let quirks = Quirks { goldfish_ril_37_or_earlier: true, ..Default::default() };
    let mut service = NetworkService::new(quirks, None);
    service.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);

    let standalone = service
        .handle_query_operator()
        .expect("standalone query should succeed")
        .expect("standalone query should return a response");
    assert_eq!(format!("{standalone}"), "+COPS: 0,0,0\r\n");
    assert_eq!(
        service.execute_compound_query_operator(),
        ExecutionResult::cme_error(CmeError::NoNetworkService)
    );

    let mut standard = NetworkService::new(
        Quirks { goldfish_ril_37_or_earlier: false, ..Default::default() },
        None,
    );
    standard.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);
    let standard_resp = standard
        .handle_query_operator()
        .expect("standard standalone query should succeed")
        .expect("standard standalone query should return a response");
    assert_eq!(format!("{standard_resp}"), "+COPS: 0\r\n");
}

#[test]
fn test_query_operator_guest_radio_off_with_registration_treated_as_unregistered() {
    let quirks = Quirks { goldfish_ril_37_or_earlier: true, ..Default::default() };
    let mut service = NetworkService::new(quirks, Plmn::parse("310260").ok());
    service.radio_power = RadioPowerLevel::Minimum;
    service.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);

    let standalone = service
        .handle_query_operator()
        .expect("standalone query should succeed")
        .expect("standalone query should return a response");
    assert_eq!(format!("{standalone}"), "+COPS: 0,0,0\r\n");
    assert_eq!(
        service.execute_compound_query_operator(),
        ExecutionResult::cme_error(CmeError::OperationNotAllowed)
    );

    let mut standard = NetworkService::new(
        Quirks { goldfish_ril_37_or_earlier: false, ..Default::default() },
        Plmn::parse("310260").ok(),
    );
    standard.radio_power = RadioPowerLevel::Minimum;
    standard.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);
    let standard_resp = standard
        .handle_query_operator()
        .expect("standard standalone query should succeed")
        .expect("standard standalone query should return a response");
    assert_eq!(format!("{standard_resp}"), "+COPS: 0\r\n");
}

#[test]
fn test_query_operator_deregister_mode_with_registration_treated_as_unregistered() {
    let mut goldfish = NetworkService::new(
        Quirks { goldfish_ril_37_or_earlier: true, ..Default::default() },
        Plmn::parse("310260").ok(),
    );
    goldfish.cops_mode = CopsMode::Deregister;
    goldfish.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);
    assert!(goldfish.is_radio_on() && goldfish.is_normal_registered());
    assert!(!goldfish.has_selected_operator());
    assert_eq!(
        goldfish.execute_compound_query_operator(),
        ExecutionResult::cme_error(CmeError::NoNetworkService)
    );
    let goldfish_resp = goldfish
        .handle_query_operator()
        .expect("goldfish standalone query should succeed")
        .expect("goldfish standalone query should return a response");
    assert!(matches!(
        goldfish_resp,
        NetworkResponse::OperatorQuery { is_registered: false, mode: CopsMode::Deregister, .. }
    ));
    assert_eq!(format!("{goldfish_resp}"), "+COPS: 2,0,0\r\n");

    let mut standard = NetworkService::new(
        Quirks { goldfish_ril_37_or_earlier: false, ..Default::default() },
        Plmn::parse("310260").ok(),
    );
    standard.cops_mode = CopsMode::Deregister;
    standard.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);
    assert!(standard.is_radio_on() && standard.is_normal_registered());
    assert!(!standard.has_selected_operator());
    let standard_resp = standard
        .handle_query_operator()
        .expect("standard standalone query should succeed")
        .expect("standard standalone query should return a response");
    assert!(matches!(
        standard_resp,
        NetworkResponse::OperatorQuery { is_registered: false, mode: CopsMode::Deregister, .. }
    ));
    assert_eq!(format!("{standard_resp}"), "+COPS: 2\r\n");
}

#[test]
fn test_radio_admission_truth_table() {
    let mut net = NetworkService::new(Quirks::default(), None);
    // Default: radio_power is Full, voice/data are NotRegistered.
    assert!(net.is_radio_on());

    assert_eq!(net.can_originate_voice_call(false), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(net.can_originate_voice_call(true), Ok(()));
    assert_eq!(net.can_originate_data(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_sms());

    net.set_registration(RegistrationType::Voice, RegistrationStatus::Searching);
    net.set_registration(RegistrationType::Data, RegistrationStatus::Searching);
    assert_eq!(net.can_originate_voice_call(false), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(net.can_originate_voice_call(true), Ok(()));
    assert_eq!(net.can_originate_data(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_sms());

    net.set_registration(RegistrationType::Voice, RegistrationStatus::Denied);
    net.set_registration(RegistrationType::Data, RegistrationStatus::Denied);
    assert_eq!(net.can_originate_voice_call(false), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(net.can_originate_voice_call(true), Ok(()));
    assert_eq!(net.can_originate_data(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_sms());

    net.set_registration(RegistrationType::Voice, RegistrationStatus::Unknown);
    net.set_registration(RegistrationType::Data, RegistrationStatus::Unknown);
    assert_eq!(net.can_originate_voice_call(false), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(net.can_originate_voice_call(true), Ok(()));
    assert_eq!(net.can_originate_data(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_sms());

    net.set_registration(RegistrationType::Voice, RegistrationStatus::Emergency);
    net.set_registration(RegistrationType::Data, RegistrationStatus::Emergency);
    assert_eq!(net.can_originate_voice_call(false), Err(AdmissionDenial::EmergencyCallsOnly));
    assert_eq!(net.can_originate_voice_call(true), Ok(()));
    assert_eq!(net.can_originate_data(), Err(AdmissionDenial::EmergencyCallsOnly));
    assert!(!net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_sms());

    net.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);
    net.set_registration(RegistrationType::Data, RegistrationStatus::RegisteredHome);
    assert_eq!(net.can_originate_voice_call(false), Ok(()));
    assert_eq!(net.can_originate_voice_call(true), Ok(()));
    assert_eq!(net.can_originate_data(), Ok(()));
    assert!(net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Ok(()));
    assert!(net.can_terminate_sms());

    net.set_registration(RegistrationType::Voice, RegistrationStatus::Roaming);
    net.set_registration(RegistrationType::Data, RegistrationStatus::Roaming);
    assert_eq!(net.can_originate_voice_call(false), Ok(()));
    assert_eq!(net.can_originate_voice_call(true), Ok(()));
    assert_eq!(net.can_originate_data(), Ok(()));
    assert!(net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Ok(()));
    assert!(net.can_terminate_sms());

    net.radio_power = RadioPowerLevel::Minimum;
    assert!(!net.is_radio_on());
    assert_eq!(net.can_originate_voice_call(false), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(net.can_originate_voice_call(true), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(net.can_originate_data(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_sms());

    net.radio_power = RadioPowerLevel::DisableRf;
    assert!(!net.is_radio_on());
    assert_eq!(net.can_originate_voice_call(false), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(net.can_originate_voice_call(true), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(net.can_originate_data(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_voice_call());
    assert_eq!(net.can_originate_sms(), Err(AdmissionDenial::NoNetworkService));
    assert!(!net.can_terminate_sms());
}

#[test]
fn test_emergency_registration_wire_status_quirk_gating() {
    let mut legacy_service = NetworkService::new(
        Quirks { goldfish_ril_37_or_earlier: true, ..Default::default() },
        None,
    );
    let mut modern_service = NetworkService::new(
        Quirks { goldfish_ril_37_or_earlier: false, ..Default::default() },
        None,
    );

    assert_eq!(
        legacy_service.wire_registration_status(RegistrationStatus::Emergency),
        RegistrationStatus::NotRegistered
    );
    assert_eq!(
        modern_service.wire_registration_status(RegistrationStatus::Emergency),
        RegistrationStatus::Emergency
    );

    legacy_service.voice_registration = RegistrationStatus::Emergency;
    let query_legacy =
        legacy_service.handle_query_registration(RegistrationType::Voice).unwrap().unwrap();
    assert_eq!(format!("{query_legacy}"), "+CREG: 0,0\r\n");

    modern_service.voice_registration = RegistrationStatus::Emergency;
    let query_modern =
        modern_service.handle_query_registration(RegistrationType::Voice).unwrap().unwrap();
    assert_eq!(format!("{query_modern}"), "+CREG: 0,8\r\n");

    legacy_service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;
    modern_service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;
    legacy_service.voice_registration = RegistrationStatus::NotRegistered;
    modern_service.voice_registration = RegistrationStatus::NotRegistered;

    let legacy_urc =
        legacy_service.set_registration(RegistrationType::Voice, RegistrationStatus::Emergency);
    assert_eq!(legacy_urc, None);

    let modern_urc =
        modern_service.set_registration(RegistrationType::Voice, RegistrationStatus::Emergency);
    assert_eq!(modern_urc, Some("+CREG: 8\r\n".to_string()));
}

#[test]
fn test_operator_validation_and_selection() {
    use crate::tests::test_utils::MockCardState;

    let mut service = NetworkService::new(
        Quirks::default(),
        Some(Plmn::parse("310260").expect("valid test PLMN")),
    );
    let sim = MockCardState::default();
    let data = MockDataBearerState::default();

    // Verify is_valid_operator helper matching PLMN and standard long/short operator names
    assert!(service.is_valid_operator("310260"));
    assert!(service.is_valid_operator(crate::constants::DEFAULT_OPERATOR_NAME_LONG));
    assert!(service.is_valid_operator(crate::constants::DEFAULT_OPERATOR_NAME_SHORT));
    assert!(!service.is_valid_operator("999999"));

    // Test CopsMode::Automatic attaches and returns URCs
    let auto_res = service
        .handle_set_operator(
            CopsMode::Automatic,
            Some(CopsFormat::Numeric),
            None,
            None,
            &sim,
            &data,
        )
        .unwrap();
    assert!(auto_res.is_some());
    assert!(service.is_attached);
    assert_eq!(service.cops_mode, CopsMode::Automatic);
    assert_eq!(service.cops_format, CopsFormat::Numeric);

    // Test CopsMode::Manual with valid operator
    let manual_valid_res = service
        .handle_set_operator(
            CopsMode::Manual,
            Some(CopsFormat::LongAlphanumeric),
            Some("310260"),
            None,
            &sim,
            &data,
        )
        .unwrap();
    assert_eq!(service.cops_mode, CopsMode::Manual);
    assert_eq!(service.cops_format, CopsFormat::LongAlphanumeric);
    // Already attached without tech change, so no new URCs emitted
    assert_eq!(manual_valid_res, None);

    // Test CopsMode::Manual with invalid operator denies registration
    let manual_invalid_res =
        service.handle_set_operator(CopsMode::Manual, None, Some("InvalidOp"), None, &sim, &data);
    assert!(manual_invalid_res.is_err());
    assert!(!service.is_attached);
    assert_eq!(service.voice_registration, RegistrationStatus::Denied);
    assert_eq!(service.data_registration, RegistrationStatus::Denied);

    // Test CopsMode::ManualAutomatic with invalid operator falls back to Automatic
    let manual_auto_res = service
        .handle_set_operator(
            CopsMode::ManualAutomatic,
            Some(CopsFormat::Numeric),
            Some("NonExistentOp"),
            None,
            &sim,
            &data,
        )
        .unwrap();
    assert_eq!(service.cops_mode, CopsMode::Automatic);
    assert!(service.is_attached);
    assert!(manual_auto_res.is_some());
}

#[derive(Default)]
struct MockDataBearerState<'a>(&'a [u8]);

impl DataBearerState for MockDataBearerState<'_> {
    fn active_context_ids(&self) -> impl Iterator<Item = u8> {
        self.0.iter().copied()
    }
}

#[test]
fn test_physical_channel_config_formatting_lte() {
    let mut service = NetworkService::new(Quirks::default(), None);
    service.voice_registration = RegistrationStatus::RegisteredHome;
    service.data_registration = RegistrationStatus::RegisteredHome;
    service.current_network_mode = CtecTechnology::Lte;

    let formatted: Vec<String> = service
        .physical_channel_config_urcs(&MockDataBearerState(&[1, 2]))
        .map(|u| u.to_string())
        .collect();
    assert_eq!(
        formatted,
        &[
            "%CGFPCCFG: 1,5000,5,0,1\r\n",
            "%CGFPCCFG: 2,5000,5,0,1\r\n",
            "%CGFPCCFG: 1,5000,5,0,2\r\n",
            "%CGFPCCFG: 2,5000,5,0,2\r\n",
        ]
    );
}

#[test]
fn test_physical_channel_config_formatting_nr() {
    let mut service = NetworkService::new(Quirks::default(), None);
    service.voice_registration = RegistrationStatus::RegisteredHome;
    service.data_registration = RegistrationStatus::RegisteredHome;
    service.current_network_mode = CtecTechnology::Nr;

    let formatted: Vec<String> = service
        .physical_channel_config_urcs(&MockDataBearerState(&[1]))
        .map(|u| u.to_string())
        .collect();
    assert_eq!(formatted, &["%CGFPCCFG: 1,50000,6,4,1\r\n", "%CGFPCCFG: 2,50000,6,4,1\r\n"]);
}

#[test]
fn test_physical_channel_config_formatting_gsm_and_wcdma() {
    let mut service = NetworkService::new(Quirks::default(), None);
    service.voice_registration = RegistrationStatus::RegisteredHome;
    service.data_registration = RegistrationStatus::RegisteredHome;

    service.current_network_mode = CtecTechnology::Gsm;
    let gsm_formatted: Vec<String> = service
        .physical_channel_config_urcs(&MockDataBearerState(&[1]))
        .map(|u| u.to_string())
        .collect();
    assert_eq!(gsm_formatted, &["%CGFPCCFG: 1,5000,0,0,1\r\n", "%CGFPCCFG: 2,5000,0,0,1\r\n"]);

    service.current_network_mode = CtecTechnology::Wcdma;
    let wcdma_formatted: Vec<String> = service
        .physical_channel_config_urcs(&MockDataBearerState(&[1]))
        .map(|u| u.to_string())
        .collect();
    assert_eq!(wcdma_formatted, &["%CGFPCCFG: 1,5000,1,0,1\r\n", "%CGFPCCFG: 2,5000,1,0,1\r\n"]);
}

#[test]
fn test_physical_channel_config_suppression_when_radio_off() {
    let mut service = NetworkService::new(Quirks::default(), None);
    let data = MockDataBearerState(&[1]);
    service.radio_power = RadioPowerLevel::Minimum;
    service.voice_registration = RegistrationStatus::RegisteredHome;
    assert_eq!(service.physical_channel_config_urcs(&data).next(), None);
}

#[test]
fn test_physical_channel_config_suppression_when_unregistered() {
    let mut service = NetworkService::new(Quirks::default(), None);
    let data = MockDataBearerState(&[1]);
    service.radio_power = RadioPowerLevel::Full;
    service.voice_registration = RegistrationStatus::NotRegistered;
    service.data_registration = RegistrationStatus::NotRegistered;
    assert_eq!(service.physical_channel_config_urcs(&data).next(), None);
}

#[test]
fn test_physical_channel_config_suppression_when_emergency_only() {
    let mut service = NetworkService::new(Quirks::default(), None);
    let data = MockDataBearerState(&[1]);
    service.radio_power = RadioPowerLevel::Full;
    service.voice_registration = RegistrationStatus::Emergency;
    service.data_registration = RegistrationStatus::Emergency;
    assert_eq!(service.physical_channel_config_urcs(&data).next(), None);
}

#[test]
fn test_physical_channel_config_suppression_when_no_active_cids() {
    let mut service = NetworkService::new(Quirks::default(), None);
    service.voice_registration = RegistrationStatus::RegisteredHome;
    assert_eq!(service.physical_channel_config_urcs(&MockDataBearerState(&[])).next(), None);
}

#[test]
fn test_handle_set_ctec_nr_unclamped_with_physical_channel_configs() {
    let mut service = NetworkService::new(Quirks::default(), None);
    service.is_attached = true;
    service.voice_registration = RegistrationStatus::RegisteredHome;
    service.data_registration = RegistrationStatus::RegisteredHome;
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;

    let data = MockDataBearerState(&[1]);
    let res = service.handle_set_ctec(CtecTechnology::Nr, None, &data).unwrap();
    assert_eq!(service.act, AccessTechnology::Nr);
    assert_eq!(service.current_network_mode, CtecTechnology::Nr);

    let Some(NetworkResponse::CtecSetResult { urcs }) = res else {
        panic!("Expected CtecSetResult with URCs");
    };
    let formatted: Vec<String> = urcs
        .into_iter()
        .filter(|u| matches!(u, NetworkUrc::PhysicalChannelConfig(_)))
        .map(|u| u.to_string())
        .collect();
    assert_eq!(formatted, &["%CGFPCCFG: 1,50000,6,4,1\r\n", "%CGFPCCFG: 2,50000,6,4,1\r\n"]);
}

fn registered_network_service() -> NetworkService {
    let mut service = NetworkService::new(
        Quirks::default(),
        Some(Plmn::parse("310260").expect("valid test PLMN")),
    );
    service.voice_registration = RegistrationStatus::RegisteredHome;
    service.data_registration = RegistrationStatus::RegisteredHome;
    service.is_attached = true;
    service
}

#[test]
fn test_physical_channel_timer_coalesces_while_pending() {
    let mut service = registered_network_service();
    let data = MockDataBearerState(&[1]);

    let token1 = service
        .schedule_physical_channel_update(&data)
        .expect("scheduling should succeed when registered with active CIDs");
    assert_eq!(service.schedule_physical_channel_update(&data), None);

    let formatted: Vec<String> =
        service.handle_physical_channel_timeout(token1, &data).map(|u| u.to_string()).collect();
    assert_eq!(formatted, &["%CGFPCCFG: 1,5000,5,0,1\r\n", "%CGFPCCFG: 2,5000,5,0,1\r\n"]);
}

#[test]
fn test_physical_channel_timer_canceled_on_detach_and_ignores_stale_token() {
    let mut service = registered_network_service();
    let data = MockDataBearerState(&[1]);

    let token1 = service
        .schedule_physical_channel_update(&data)
        .expect("scheduling should succeed when registered with active CIDs");
    service.detach_network();
    assert_eq!(service.handle_physical_channel_timeout(token1, &data).next(), None);

    service.voice_registration = RegistrationStatus::RegisteredHome;
    service.data_registration = RegistrationStatus::RegisteredHome;
    service.is_attached = true;
    let token2 = service
        .schedule_physical_channel_update(&data)
        .expect("scheduling should succeed after re-registration");
    assert_ne!(token1, token2);

    assert_eq!(service.handle_physical_channel_timeout(token1, &data).next(), None);

    let formatted: Vec<String> =
        service.handle_physical_channel_timeout(token2, &data).map(|u| u.to_string()).collect();
    assert_eq!(formatted, &["%CGFPCCFG: 1,5000,5,0,1\r\n", "%CGFPCCFG: 2,5000,5,0,1\r\n"]);
}

#[test]
fn test_physical_channel_timer_canceled_on_operator_denial() {
    use crate::tests::test_utils::MockCardState;

    let mut service = registered_network_service();
    let sim = MockCardState::default();
    let data = MockDataBearerState(&[1]);

    let token = service
        .schedule_physical_channel_update(&data)
        .expect("scheduling should succeed when registered with active CIDs");
    let res =
        service.handle_set_operator(CopsMode::Manual, None, Some("InvalidOp"), None, &sim, &data);
    assert!(res.is_err());
    assert_eq!(service.voice_registration, RegistrationStatus::Denied);

    service.voice_registration = RegistrationStatus::RegisteredHome;
    service.data_registration = RegistrationStatus::RegisteredHome;
    service.is_attached = true;
    assert_eq!(service.handle_physical_channel_timeout(token, &data).next(), None);
}

fn voice_registration_urc(status: RegistrationStatus) -> NetworkUrc {
    NetworkUrc::Registration { reg_type: RegistrationType::Voice, status, location: None }
}

fn data_registration_urc(status: RegistrationStatus) -> NetworkUrc {
    NetworkUrc::Registration { reg_type: RegistrationType::Data, status, location: None }
}

fn lte_registration_urc(status: RegistrationStatus) -> NetworkUrc {
    NetworkUrc::Registration { reg_type: RegistrationType::Lte, status, location: None }
}

#[test]
fn test_host_radio_disable_detaches_and_reports_deregistration() {
    let mut service = registered_network_service();
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;

    let urcs = service.set_host_radio_enabled(false);

    assert_eq!(urcs, &[voice_registration_urc(RegistrationStatus::NotRegistered)]);
    assert!(!service.is_attached());
    assert_eq!(service.voice_registration(), RegistrationStatus::NotRegistered);
    assert_eq!(service.data_registration(), RegistrationStatus::NotRegistered);
}

#[test]
fn test_host_radio_disable_while_unregistered_reports_nothing() {
    let mut service = NetworkService::new(Quirks::default(), None);
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.data_unsol_mode = RegistrationUnsolicitedMode::Enable;

    let urcs = service.set_host_radio_enabled(false);

    assert!(urcs.is_empty(), "unexpected URCs: {urcs:?}");
}

#[test]
fn test_host_radio_disable_denies_radio_admission() {
    let mut service = registered_network_service();

    service.set_host_radio_enabled(false);

    assert!(!service.is_radio_on());
    assert_eq!(service.can_originate_voice_call(true), Err(AdmissionDenial::NoNetworkService));
    assert_eq!(service.can_originate_data(), Err(AdmissionDenial::NoNetworkService));
}

#[test]
fn test_redundant_host_radio_disable_is_noop() {
    let mut service = registered_network_service();
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.set_host_radio_enabled(false);

    assert!(service.set_host_radio_enabled(false).is_empty());
}

#[test]
fn test_redundant_host_radio_enable_keeps_registration() {
    let mut service = registered_network_service();
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;

    let urcs = service.set_host_radio_enabled(true);

    assert!(urcs.is_empty(), "unexpected URCs: {urcs:?}");
    assert_eq!(service.voice_registration(), RegistrationStatus::RegisteredHome);
}

#[test]
fn test_host_radio_enable_restores_radio_at_full_power() {
    let mut service = registered_network_service();
    service.set_host_radio_enabled(false);

    service.set_host_radio_enabled(true);

    assert!(service.is_radio_on());
}

#[test]
fn test_host_radio_enable_keeps_radio_off_when_guest_radio_off() {
    let mut service = registered_network_service();
    service.set_host_radio_enabled(false);
    service.radio_power = RadioPowerLevel::Minimum;

    service.set_host_radio_enabled(true);

    assert!(!service.is_radio_on());
}

#[test]
fn test_host_registration_ignored_while_host_radio_disabled() {
    let mut service = NetworkService::new(Quirks::default(), None);
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.set_host_radio_enabled(false);

    let urc = service.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);

    assert_eq!(urc, None);
    assert_eq!(service.voice_registration(), RegistrationStatus::NotRegistered);
}

#[test]
fn test_invalid_manual_operator_while_host_radio_disabled_stays_unregistered() {
    use crate::tests::test_utils::MockCardState;

    let mut service = NetworkService::new(
        Quirks::default(),
        Some(Plmn::parse("310260").expect("valid test PLMN")),
    );
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.data_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.set_host_radio_enabled(false);
    let sim = MockCardState::default();
    let data = MockDataBearerState::default();

    let res =
        service.handle_set_operator(CopsMode::Manual, None, Some("999999"), None, &sim, &data);

    assert_eq!(res, Err(ExecutionResult::cme_error(CmeError::NoNetworkService)));
    assert_eq!(service.voice_registration(), RegistrationStatus::NotRegistered);
    assert_eq!(service.data_registration(), RegistrationStatus::NotRegistered);
}

#[test]
fn test_network_service_reset_restores_defaults_and_detaches() {
    let mut service = registered_network_service();
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.data_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.lte_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.radio_power = RadioPowerLevel::Minimum;
    service.cops_mode = CopsMode::Manual;

    let urcs = service.reset();

    assert!(service.is_radio_on());
    assert!(!service.is_attached());
    assert_eq!(service.voice_registration(), RegistrationStatus::NotRegistered);
    assert_eq!(service.data_registration(), RegistrationStatus::NotRegistered);
    assert_eq!(service.radio_power, RadioPowerLevel::Full);
    assert_eq!(service.cops_mode, CopsMode::Automatic);
    assert_eq!(service.signal_quality(), SignalQuality::default());
    assert_eq!(
        urcs,
        &[
            voice_registration_urc(RegistrationStatus::NotRegistered),
            data_registration_urc(RegistrationStatus::NotRegistered),
            lte_registration_urc(RegistrationStatus::NotRegistered),
        ]
    );
}

#[test]
fn test_network_service_reset_after_host_disable() {
    let mut service = registered_network_service();
    service.voice_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.data_unsol_mode = RegistrationUnsolicitedMode::Enable;
    service.radio_power = RadioPowerLevel::Minimum;
    let _ = service.set_host_radio_enabled(false);

    let urcs = service.reset();

    assert!(service.is_radio_on());
    assert!(!service.is_attached());
    assert_eq!(service.voice_registration(), RegistrationStatus::NotRegistered);
    assert_eq!(service.data_registration(), RegistrationStatus::NotRegistered);
    assert_eq!(service.radio_power, RadioPowerLevel::Full);
    assert_eq!(service.cops_mode, CopsMode::Automatic);
    assert_eq!(service.signal_quality(), SignalQuality::default());
    assert!(urcs.is_empty(), "expected no duplicate detach URCs on reset after disable");
}

#[test]
fn test_cops_unquoted_operator_quirk() {
    let cases = [
        (true, CopsFormat::LongAlphanumeric, "+COPS: 0,0,Android Virtual Operator\r\n"),
        (true, CopsFormat::ShortAlphanumeric, "+COPS: 0,1,Android\r\n"),
        (true, CopsFormat::Numeric, "+COPS: 0,2,310260\r\n"),
        (false, CopsFormat::Numeric, "+COPS: 0,2,\"310260\"\r\n"),
    ];
    for (unquoted, fmt, expected) in cases {
        let mut service = NetworkService::new(
            Quirks { cops_unquoted_operator: unquoted, ..Default::default() },
            Plmn::parse("310260").ok(),
        );
        service.set_registration(RegistrationType::Voice, RegistrationStatus::RegisteredHome);
        service.cops_format = fmt;
        assert_eq!(
            format!("{}", service.handle_query_operator().unwrap().unwrap()),
            expected,
            "unquoted={unquoted} fmt={fmt:?}"
        );
    }
}
