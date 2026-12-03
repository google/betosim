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

//! Typed `grpc-server` error codes (`40_001..=49_999`, sub-band `+000..=+499`; `40_000` untyped).

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum Code {
    CasimirRfDecode = 40001,
    CasimirRfEncode = 40002,
    PacketStreamEncode = 40003,
    #[cfg(unix)]
    UdsBind = 42001,
    #[cfg(unix)]
    UdsSetPermissions = 42002,
    TcpBind = 42003,
    BleScanStream = 44001,
    BleSniffStream = 44002,
    ReflectionSink = 44003,
    ReflectionStream = 44004,
    PacketStreamInitialInfoRead = 44005,
    FrontendGetCaptureSend = 44006,
    FrontendGetCaptureClose = 44007,
    BleCreateScanner = 46001,
    BleCreateSniffer = 46002,
    WifiGetStatusList = 46003,
    FrontendGetRadioStats = 46004,
    FrontendRollbackDelete = 46005,
    CellList = 46006,
    NfcGetStatusList = 46007,
    CellExecute = 46008,
    NfcSetPower = 46009,
    WifiGetStatusRead = 46010,
    WifiSetPower = 46011,
    CellGet = 46012,
    NfcGetStatusRead = 46013,
    CasimirRfWrite = 48001,
}

pub(crate) fn is_expected_client_disconnect(error: &grpcio::Error) -> bool {
    use grpcio::{Error as E, RpcStatusCode as Sc};
    match error {
        E::QueueShutdown | E::RemoteStopped | E::RpcFinished(None) => true,
        E::RpcFinished(Some(s)) => matches!(s.code(), Sc::OK | Sc::CANCELLED),
        E::RpcFailure(s) => s.code() == Sc::CANCELLED,
        _ => false,
    }
}

pub(crate) fn warn_unless_client_disconnect(error: &grpcio::Error, code: Code, context: &str) {
    if is_expected_client_disconnect(error) {
        tracing::debug!(%error, "{context}: disconnected by client");
    } else {
        tracing::warn!(code = code as u32, %error, "{context}");
    }
}

fn is_caller_chip_error(error: &netsim_model::ClientError) -> bool {
    use netsim_model::ChipError::{ChipNotFound, InvalidArguments};
    matches!(error.as_chip_error(), Some(InvalidArguments(_) | ChipNotFound(_)))
}

pub(crate) fn log_actor_error(e: &netsim_model::ClientError, down: bool, code: Code, ctx: &str) {
    if is_caller_chip_error(e) || down {
        tracing::debug!(%e, "{ctx}");
    } else {
        tracing::error!(code = code as u32, %e, "{ctx}");
    }
}

#[cfg(test)]
pub(crate) use test_support::*;

#[cfg(test)]
mod test_support {
    use std::{collections::BTreeMap, future::Future, sync::OnceLock};

    use actor_framework::{ActorService, ResourceClient, ResourceRequest};
    use common::util::netsim_logger::{init_for_test, isolated_error_stats, snapshot_error_stats};
    use tokio::sync::{Mutex, MutexGuard, mpsc};

    use super::Code;

    pub(crate) fn closed_resource_client<T: ActorService>() -> ResourceClient<T> {
        ResourceClient::new(mpsc::channel(1).0)
    }

    pub(crate) fn dummy_device_client() -> device_actor::DeviceClient {
        device_actor::DeviceClient::new(Box::new(closed_resource_client()))
    }

    pub(crate) async fn shutting_down_device_client() -> device_actor::DeviceClient {
        let dc = dummy_device_client();
        let _ = dc.shutdown().await;
        dc
    }

    pub(crate) fn one_shot_client<T: ActorService>(
        handle: impl FnOnce(ResourceRequest<T>) + Send + 'static,
    ) -> ResourceClient<T> {
        let (tx, mut rx) = mpsc::channel(1);
        tokio::spawn(async move {
            if let Some(req) = rx.recv().await {
                handle(req);
            }
        });
        ResourceClient::new(tx)
    }

    pub(crate) fn start_grpc_service(s: grpcio::Service) -> (grpcio::Server, grpcio::Channel) {
        use grpcio::{ChannelBuilder as Cb, Environment, ServerBuilder as Sb, ServerCredentials};
        static ENV: OnceLock<std::sync::Arc<Environment>> = OnceLock::new();
        let env = ENV.get_or_init(|| std::sync::Arc::new(Environment::new(1))).clone();
        let args = Cb::new(env.clone()).reuse_port(false).build_args();
        let mut srv = Sb::new(env.clone()).register_service(s).channel_args(args).build().unwrap();
        let port = srv.add_listening_port("127.0.0.1:0", ServerCredentials::insecure()).unwrap();
        srv.start();
        (srv, Cb::new(env).connect(&format!("127.0.0.1:{port}")))
    }

    pub(crate) async fn shutdown_grpc(mut s: grpcio::Server) {
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(5), s.shutdown()).await.unwrap();
    }

    pub(crate) async fn send_undecodable_duplex_frame(client: &grpcio::Client, name: &'static str) {
        use futures::{SinkExt, StreamExt};
        use grpcio::{CallOption as Opt, GrpcSlice, Marshaller, Method, MethodType, WriteFlags};
        let ser = |(): &(), b: &mut GrpcSlice| {
            *b = GrpcSlice::from_static_slice(b"\xFF");
            Ok(())
        };
        let req_mar = Marshaller { ser, de: |_| Ok(()) };
        let resp_mar = Marshaller { ser: grpcio::pb_ser, de: grpcio::pb_de };
        let m = Method { ty: MethodType::Duplex, name, req_mar, resp_mar };
        let (mut tx, mut rx) =
            client.duplex_streaming::<(), netsim_proto::empty::Empty>(&m, Opt::default()).unwrap();
        let _ = tx.send(((), WriteFlags::default())).await;
        let _ = tx.close().await;
        let _ = rx.next().await;
    }

    pub(crate) fn check_isolated_error_stats<F: Future>(expected: Option<Code>, fut: F) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (table, _guard) = isolated_error_stats();
        rt.block_on(fut);
        drop(rt);
        let sub = |&(c, n): &(u32, u32)| n > 0 && (40_000..=49_999).contains(&c) && c % 1000 < 500;
        let got: Vec<_> = table.snapshot().into_iter().filter(sub).collect();
        let want: Vec<_> = expected.into_iter().map(|c| (c as u32, 1)).collect();
        assert_eq!(got, want);
    }

    // grpcio handler threads do not inherit scoped tracing subscribers; serialize global checks.
    pub(crate) async fn lock_global_error_stats() -> (MutexGuard<'static, ()>, BTreeMap<u32, u32>) {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let guard = LOCK.get_or_init(|| Mutex::new(())).lock().await;
        init_for_test();
        (guard, snapshot_error_stats().into_iter().collect())
    }

    pub(crate) async fn assert_locked_error_stats<F: Future + Send>(exp: Option<Code>, fut: F) {
        let (_guard, before) = lock_global_error_stats().await;
        fut.await;
        assert_error_delta(exp, &before);
    }

    pub(crate) fn assert_error_delta(expected: Option<Code>, before: &BTreeMap<u32, u32>) {
        let target = expected.map(|c| c as u32);
        let after: BTreeMap<u32, u32> = snapshot_error_stats().into_iter().collect();
        for c in after.keys().chain(target.iter()).copied() {
            if (40_000..=49_999).contains(&c) && c % 1000 < 500 {
                let want = before.get(&c).copied().unwrap_or(0) + u32::from(Some(c) == target);
                assert_eq!(after.get(&c).copied().unwrap_or(0), want, "code {c}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use common::util::netsim_logger::isolated_error_stats;
    use grpcio::{Error as E, RpcStatus as St, RpcStatusCode as C};
    use netsim_model::{ChipError as Ce, ChipId, ClientError};

    use super::{Code, Code::*};

    #[test]
    fn test_codes_in_grpc_server_subband() {
        let groups: &[&[Code]] = &[
            &[CasimirRfDecode, CasimirRfEncode, PacketStreamEncode],
            #[cfg(unix)]
            &[UdsBind, UdsSetPermissions],
            &[TcpBind, BleScanStream, BleSniffStream, ReflectionSink, ReflectionStream],
            &[PacketStreamInitialInfoRead, FrontendGetCaptureSend, FrontendGetCaptureClose],
            &[BleCreateScanner, BleCreateSniffer, WifiGetStatusList, FrontendGetRadioStats],
            &[FrontendRollbackDelete, CellList, NfcGetStatusList, CellExecute, NfcSetPower],
            &[WifiGetStatusRead, WifiSetPower, CellGet, NfcGetStatusRead, CasimirRfWrite],
        ];
        let mut seen = std::collections::BTreeSet::new();
        for &code in groups.iter().copied().flatten() {
            let val = code as u32;
            // Exhaustive (no wildcard): adding a Code variant fails to compile here.
            let band = match code {
                CasimirRfDecode | CasimirRfEncode | PacketStreamEncode => 40_001..=41_999,
                #[cfg(unix)]
                UdsBind | UdsSetPermissions => 42_000..=43_999,
                TcpBind => 42_000..=43_999,
                BleScanStream
                | BleSniffStream
                | ReflectionSink
                | ReflectionStream
                | PacketStreamInitialInfoRead
                | FrontendGetCaptureSend
                | FrontendGetCaptureClose => 44_000..=45_999,
                BleCreateScanner
                | BleCreateSniffer
                | WifiGetStatusList
                | FrontendGetRadioStats
                | FrontendRollbackDelete
                | CellList
                | NfcGetStatusList
                | CellExecute
                | NfcSetPower
                | WifiGetStatusRead
                | WifiSetPower
                | CellGet
                | NfcGetStatusRead => 46_000..=47_999,
                CasimirRfWrite => 48_000..=49_999,
            };
            assert!(seen.insert(val), "duplicate code {val}");
            assert!(val % 1000 < 500, "{code:?} ({val}) outside +000..=+499 sub-band");
            assert!(band.contains(&val), "{code:?} ({val}) outside category band");
        }
        assert_eq!(seen.len(), if cfg!(unix) { 27 } else { 25 });
    }

    #[test]
    fn test_warn_unless_client_disconnect_demotes_expected_disconnects() {
        for e in [
            E::QueueShutdown,
            E::RemoteStopped,
            E::RpcFinished(None),
            E::RpcFinished(Some(St::ok())),
            E::RpcFinished(Some(St::new(C::CANCELLED))),
            E::RpcFailure(St::new(C::CANCELLED)),
        ] {
            let (table, _guard) = isolated_error_stats();
            super::warn_unless_client_disconnect(&e, ReflectionSink, "test");
            assert!(table.snapshot().is_empty(), "case {e:?}");
        }
    }

    #[test]
    fn test_warn_unless_client_disconnect_records_unexpected_errors() {
        for (error, code) in [
            (E::RpcFailure(St::new(C::INTERNAL)), ReflectionSink),
            (E::RpcFinished(Some(St::new(C::UNAVAILABLE))), FrontendGetCaptureClose),
        ] {
            let (table, _guard) = isolated_error_stats();
            super::warn_unless_client_disconnect(&error, code, "test");
            assert_eq!(table.snapshot(), vec![(code as u32, 1)]);
        }
    }

    #[test]
    fn test_log_actor_error_skips_caller_and_shutdown_errors() {
        for (err, down) in [
            (ClientError::Chip(Ce::ChipNotFound(ChipId(1))), false),
            (ClientError::Framework(Box::new(Ce::InvalidArguments("bad".into()))), false),
            (ClientError::Send("closed".into()), true),
        ] {
            let (table, _guard) = isolated_error_stats();
            super::log_actor_error(&err, down, CellExecute, "test");
            assert!(table.snapshot().is_empty(), "case {err:?} down={down}");
        }
    }

    #[test]
    fn test_log_actor_error_records_internal_errors() {
        for (error, code) in [
            (ClientError::Chip(Ce::Unsupported), CellExecute),
            (ClientError::Send("closed".into()), CellList),
        ] {
            let (table, _guard) = isolated_error_stats();
            super::log_actor_error(&error, false, code, "test");
            assert_eq!(table.snapshot(), vec![(code as u32, 1)]);
        }
    }
}
