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

use cell_actor::{CellAction, CellClient};
use device_actor::DeviceClient;
use grpcio::{RpcContext, UnarySink};
use netsim_model::{ChipClient, MODEM_STATE_RINGING};
use netsim_proto::{
    cell::{Cell, ExecuteCellRequest, GetCellRequest, ListCellsRequest, ListCellsResponse},
    cell_grpc::CellService,
};
use protobuf::well_known_types::empty::Empty;

use crate::err::{Code, log_actor_error};

#[derive(Clone)]
pub(crate) struct CellServiceImpl {
    client: CellClient,
    device_client: DeviceClient,
}

impl CellServiceImpl {
    pub(crate) fn new(client: CellClient, device_client: DeviceClient) -> Self {
        Self { client, device_client }
    }
}

fn map_proto_reg_status(
    proto_status: netsim_proto::cell::RegistrationStatus,
) -> netsim_model::RegistrationStatus {
    match proto_status {
        netsim_proto::cell::RegistrationStatus::NOT_REGISTERED => {
            netsim_model::RegistrationStatus::NotRegistered
        }
        netsim_proto::cell::RegistrationStatus::REGISTERED_HOME => {
            netsim_model::RegistrationStatus::RegisteredHome
        }
        netsim_proto::cell::RegistrationStatus::SEARCHING => {
            netsim_model::RegistrationStatus::Searching
        }
        netsim_proto::cell::RegistrationStatus::DENIED => netsim_model::RegistrationStatus::Denied,
        netsim_proto::cell::RegistrationStatus::ROAMING => {
            netsim_model::RegistrationStatus::Roaming
        }
        netsim_proto::cell::RegistrationStatus::SMS_ONLY_HOME => {
            netsim_model::RegistrationStatus::RegisteredSmsOnlyHome
        }
        netsim_proto::cell::RegistrationStatus::SMS_ONLY_ROAMING => {
            netsim_model::RegistrationStatus::RegisteredSmsOnlyRoaming
        }
        netsim_proto::cell::RegistrationStatus::EMERGENCY => {
            netsim_model::RegistrationStatus::Emergency
        }
        netsim_proto::cell::RegistrationStatus::UNKNOWN => {
            netsim_model::RegistrationStatus::Unknown
        }
    }
}

fn map_model_reg_status(
    model_status: netsim_model::RegistrationStatus,
) -> protobuf::EnumOrUnknown<netsim_proto::cell::RegistrationStatus> {
    match model_status {
        netsim_model::RegistrationStatus::NotRegistered => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::NOT_REGISTERED)
        }
        netsim_model::RegistrationStatus::RegisteredHome => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::REGISTERED_HOME)
        }
        netsim_model::RegistrationStatus::Searching => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::SEARCHING)
        }
        netsim_model::RegistrationStatus::Denied => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::DENIED)
        }
        netsim_model::RegistrationStatus::Roaming => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::ROAMING)
        }
        netsim_model::RegistrationStatus::RegisteredSmsOnlyHome => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::SMS_ONLY_HOME)
        }
        netsim_model::RegistrationStatus::RegisteredSmsOnlyRoaming => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::SMS_ONLY_ROAMING)
        }
        netsim_model::RegistrationStatus::Emergency => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::EMERGENCY)
        }
        netsim_model::RegistrationStatus::Unknown => {
            protobuf::EnumOrUnknown::new(netsim_proto::cell::RegistrationStatus::UNKNOWN)
        }
    }
}

fn map_model_to_proto_cell(chip_id: u32, cell_info: &netsim_model::Cell) -> Cell {
    let mut cell = Cell::new();
    cell.id = chip_id;
    cell.state.clone_from(&cell_info.state);
    cell.ringing = cell.state == MODEM_STATE_RINGING;
    cell.sms_count = cell_info.sms_count;
    cell.rssi = cell_info.rssi;
    cell.ber = cell_info.ber;
    cell.voice_registration = map_model_reg_status(cell_info.voice_registration);
    cell.data_registration = map_model_reg_status(cell_info.data_registration);
    cell.active_calls = cell_info
        .active_calls
        .iter()
        .map(|c| {
            let mut proto_call = netsim_proto::cell::Call::new();
            proto_call.number.clone_from(&c.number);
            proto_call.state = protobuf::EnumOrUnknown::new(match c.state {
                netsim_model::CallState::Unknown => netsim_proto::cell::call::State::UNKNOWN,
                netsim_model::CallState::Active => netsim_proto::cell::call::State::ACTIVE,
                netsim_model::CallState::Holding => netsim_proto::cell::call::State::HOLDING,
                netsim_model::CallState::Dialing => netsim_proto::cell::call::State::DIALING,
                netsim_model::CallState::Alerting => netsim_proto::cell::call::State::ALERTING,
                netsim_model::CallState::Incoming => netsim_proto::cell::call::State::INCOMING,
                netsim_model::CallState::Waiting => netsim_proto::cell::call::State::WAITING,
            });
            proto_call.direction = protobuf::EnumOrUnknown::new(match c.direction {
                netsim_model::CallDirection::Unknown => {
                    netsim_proto::cell::call::Direction::DIR_UNKNOWN
                }
                netsim_model::CallDirection::MobileOriginated => {
                    netsim_proto::cell::call::Direction::MOBILE_ORIGINATED
                }
                netsim_model::CallDirection::MobileTerminated => {
                    netsim_proto::cell::call::Direction::MOBILE_TERMINATED
                }
            });
            proto_call
        })
        .collect();
    cell
}

impl CellService for CellServiceImpl {
    fn get(&mut self, ctx: RpcContext, req: GetCellRequest, sink: UnarySink<Cell>) {
        let client = self.client.clone();
        let dc = self.device_client.clone();
        ctx.spawn(async move {
            let chip_id = netsim_model::ChipId(req.id);
            match client.read(chip_id).await {
                Ok(chip) => {
                    let cell =
                        if let Some(netsim_model::ChipVariant::Cell(cell_info)) = chip.variant {
                            map_model_to_proto_cell(chip.id, &cell_info)
                        } else {
                            Cell::new()
                        };
                    let _ = sink.success(cell).await;
                }
                Err(error) => {
                    log_actor_error(&error, dc.is_shutting_down(), Code::CellGet, "Cell get");
                    let status = grpcio::RpcStatus::with_message(
                        grpcio::RpcStatusCode::NOT_FOUND,
                        format!("Failed to get cell: {error}"),
                    );
                    let _ = sink.fail(status).await;
                }
            }
        });
    }

    fn list(
        &mut self,
        ctx: RpcContext,
        _req: ListCellsRequest,
        sink: UnarySink<ListCellsResponse>,
    ) {
        let client = self.client.clone();
        let dc = self.device_client.clone();
        ctx.spawn(async move {
            match client.list().await {
                Ok(chips) => {
                    let mut response = ListCellsResponse::new();
                    for chip in chips {
                        if let Some(netsim_model::ChipVariant::Cell(cell_info)) = chip.variant {
                            response.cells.push(map_model_to_proto_cell(chip.id, &cell_info));
                        }
                    }
                    let _ = sink.success(response).await;
                }
                Err(error) => {
                    log_actor_error(&error, dc.is_shutting_down(), Code::CellList, "Cell list");
                    let status = grpcio::RpcStatus::with_message(
                        grpcio::RpcStatusCode::INTERNAL,
                        format!("Failed to list cells: {error}"),
                    );
                    let _ = sink.fail(status).await;
                }
            }
        });
    }

    fn execute(&mut self, ctx: RpcContext, req: ExecuteCellRequest, sink: UnarySink<Empty>) {
        let client = self.client.clone();
        let dc = self.device_client.clone();
        ctx.spawn(async move {
            let chip_id = netsim_model::ChipId(req.id);

            let action = match req.action {
                Some(netsim_proto::cell::execute_cell_request::Action::IncomingCall(call_info)) => {
                    CellAction::IncomingCall { number: call_info.number }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::UpdateCall(_)) => {
                    CellAction::UpdateCall
                }
                Some(netsim_proto::cell::execute_cell_request::Action::EndCall(_)) => {
                    CellAction::EndCall
                }
                Some(netsim_proto::cell::execute_cell_request::Action::ReceiveSms(s)) => {
                    CellAction::ReceiveSms { sender: s.sender, text: s.text }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::ReceivePdu(p)) => {
                    CellAction::ReceivePdu { pdu: p.pdu }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::SetSignalStrength(s)) => {
                    CellAction::SetSignalStrength { rssi: s.rssi, ber: s.ber }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::SetVoiceRegistration(r)) => {
                    let status = map_proto_reg_status(r.status.enum_value_or_default());
                    CellAction::SetVoiceRegistration { status }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::SetDataRegistration(r)) => {
                    let status = map_proto_reg_status(r.status.enum_value_or_default());
                    CellAction::SetDataRegistration { status }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::RemoteAnswer(_)) => {
                    CellAction::RemoteAnswer
                }
                Some(netsim_proto::cell::execute_cell_request::Action::RemoteHold(h)) => {
                    CellAction::RemoteHold { on_hold: h.on_hold }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::SetSimStatus(s)) => {
                    let present = match s.state.enum_value_or_default() {
                        netsim_proto::cell::set_sim_status::SimState::ABSENT => false,
                        netsim_proto::cell::set_sim_status::SimState::PRESENT => true,
                    };
                    CellAction::SetSimStatus { present }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::SetNetworkTechnology(t)) => {
                    let tech = match t.tech.enum_value_or_default() {
                        netsim_proto::cell::set_network_technology::RadioTechnology::GSM => {
                            netsim_model::RadioTechnology::Gsm
                        }
                        netsim_proto::cell::set_network_technology::RadioTechnology::LTE => {
                            netsim_model::RadioTechnology::Lte
                        }
                        netsim_proto::cell::set_network_technology::RadioTechnology::NR => {
                            netsim_model::RadioTechnology::Nr
                        }
                        netsim_proto::cell::set_network_technology::RadioTechnology::UNKNOWN => {
                            netsim_model::RadioTechnology::Unknown
                        }
                    };
                    CellAction::SetNetworkTechnology { tech }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::SetOperator(o)) => {
                    CellAction::SetOperator { operator: o.operator.clone() }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::SetPhoneNumber(p)) => {
                    CellAction::SetPhoneNumber { number: p.number }
                }
                Some(netsim_proto::cell::execute_cell_request::Action::SetNetworkTimezone(tz)) => {
                    CellAction::SetNetworkTimezone { timezone: tz.timezone }
                }
                Some(_) => {
                    let _ = sink
                        .fail(grpcio::RpcStatus::with_message(
                            grpcio::RpcStatusCode::UNIMPLEMENTED,
                            "unsupported action".into(),
                        ))
                        .await;
                    return;
                }
                None => {
                    let _ = sink
                        .fail(grpcio::RpcStatus::with_message(
                            grpcio::RpcStatusCode::INVALID_ARGUMENT,
                            "missing action".into(),
                        ))
                        .await;
                    return;
                }
            };

            match client.perform_action(chip_id, action).await {
                Ok(_) => {
                    let _ = sink.success(Empty::new()).await;
                }
                Err(error) => {
                    let down = dc.is_shutting_down();
                    log_actor_error(&error, down, Code::CellExecute, "Cell execute");
                    let _ = sink.fail(execute_error_to_rpc_status(&error)).await;
                }
            }
        });
    }
}

fn execute_error_to_rpc_status(error: &netsim_model::ClientError) -> grpcio::RpcStatus {
    match error.as_chip_error() {
        Some(netsim_model::ChipError::InvalidArguments(_)) => grpcio::RpcStatus::with_message(
            grpcio::RpcStatusCode::INVALID_ARGUMENT,
            format!("Invalid argument: {error}"),
        ),
        Some(netsim_model::ChipError::ChipNotFound(_)) => grpcio::RpcStatus::with_message(
            grpcio::RpcStatusCode::NOT_FOUND,
            format!("Chip not found: {error}"),
        ),
        _ => grpcio::RpcStatus::with_message(
            grpcio::RpcStatusCode::INTERNAL,
            format!("Failed to execute action: {error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use actor_framework::FrameworkError;
    use cell_actor::CellError;
    use grpcio::RpcStatusCode;
    use netsim_model::{ChipError, ChipId, ClientError};
    use netsim_proto::cell_grpc::{CellServiceClient, create_cell_service};

    use super::*;
    use crate::err::*;

    fn cell_client(
        rc: actor_framework::ResourceClient<cell_actor::CellActor>,
    ) -> (grpcio::Server, CellServiceClient) {
        let svc = CellServiceImpl::new(CellClient(rc), dummy_device_client());
        let (s, ch) = start_grpc_service(create_cell_service(svc));
        (s, CellServiceClient::new(ch))
    }

    #[test]
    fn test_execute_error_invalid_arguments_maps_to_invalid_argument() {
        let error: ClientError = FrameworkError::ServiceError(CellError::Chip(
            ChipError::InvalidArguments("Invalid phone number: 123abc".into()),
        ))
        .into();

        let status = execute_error_to_rpc_status(&error);

        assert_eq!(status.code(), RpcStatusCode::INVALID_ARGUMENT);
        assert_eq!(
            status.message(),
            "Invalid argument: Framework error: Service error: Chip error: \
             Invalid arguments: Invalid phone number: 123abc"
        );
    }

    #[test]
    fn test_execute_error_chip_not_found_maps_to_not_found() {
        let error: ClientError =
            FrameworkError::ServiceError(CellError::Chip(ChipError::ChipNotFound(ChipId(99))))
                .into();

        let status = execute_error_to_rpc_status(&error);

        assert_eq!(status.code(), RpcStatusCode::NOT_FOUND);
        assert_eq!(
            status.message(),
            "Chip not found: Framework error: Service error: Chip error: Chip not found error: 99"
        );
    }

    #[test]
    fn test_execute_error_direct_chip_not_found_maps_to_not_found() {
        let error = ClientError::Chip(ChipError::ChipNotFound(ChipId(99)));

        let status = execute_error_to_rpc_status(&error);

        assert_eq!(status.code(), RpcStatusCode::NOT_FOUND);
    }

    #[test]
    fn test_execute_error_other_chip_error_maps_to_internal() {
        let error: ClientError =
            FrameworkError::ServiceError(CellError::Chip(ChipError::Unsupported)).into();

        let status = execute_error_to_rpc_status(&error);

        assert_eq!(status.code(), RpcStatusCode::INTERNAL);
    }

    #[test]
    fn test_execute_error_generic_maps_to_internal() {
        let error = ClientError::Send("connection refused".to_string());

        let status = execute_error_to_rpc_status(&error);

        assert_eq!(status.code(), RpcStatusCode::INTERNAL);
        assert_eq!(
            status.message(),
            "Failed to execute action: Failed to send command: connection refused"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_list_failure_records_error_stats() {
        assert_locked_error_stats(Some(Code::CellList), async {
            let (_s, c) = cell_client(closed_resource_client());
            assert!(c.list(&ListCellsRequest::new()).is_err());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_get_not_found_records_no_error_stats() {
        assert_locked_error_stats(None, async {
            let (_s, c) = cell_client(one_shot_client(|r| {
                if let actor_framework::ResourceRequest::Get { respond_to, .. } = r {
                    let _ = respond_to.send(Ok(None));
                }
            }));
            assert!(c.get(&GetCellRequest { id: 99, ..Default::default() }).is_err());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_execute_set_network_timezone_forwards_action() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (_server, client) = cell_client(one_shot_client(move |req| {
            let actor_framework::ResourceRequest::Action { id, action, respond_to } = req else {
                panic!("Expected Action request");
            };
            let _ = tx.send((id, action));
            let _ = respond_to.send(Ok(cell_actor::CellActionResult::Success));
        }));

        let mut req = ExecuteCellRequest::new();
        req.id = 1;
        let mut tz_action = netsim_proto::cell::SetNetworkTimezone::new();
        tz_action.timezone = "America/New_York".to_string();
        req.set_set_network_timezone(tz_action);
        client.execute(&req).expect("execute set_network_timezone");

        let (id, action) = rx.await.unwrap();
        assert_eq!(id, Some(ChipId(1)));
        let CellAction::SetNetworkTimezone { timezone } = action else {
            panic!("Unexpected action: {action:?}");
        };
        assert_eq!(timezone, "America/New_York");
    }
}
