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
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, ToSocketAddrs},
    sync::{Arc, OnceLock},
};

use device_actor::DeviceClient;
use grpcio::{
    ChannelBuilder, Environment, ResourceQuota, Server, ServerBuilder, ServerCredentials,
};
use netsim_proto::{
    access_point_grpc::create_access_point_service, ble_service_grpc::create_ble_service,
    casimir_control_grpc::create_casimir_control_service, cell_grpc::create_cell_service,
    frontend_grpc::create_frontend_service, nfc_service_grpc::create_nfc_service,
    packet_streamer_grpc::create_packet_streamer, wifi_service_grpc::create_wifi_service,
};
#[cfg(unix)]
use tracing::warn;
use tracing::{debug, error, info};

use crate::{
    access_point::AccessPointServiceImpl, ble_service::BleServiceImpl, cell::CellServiceImpl,
    err::Code, frontend::FrontendClient, nfc::NfcServiceImpl,
    packet_streamer::PacketStreamerService, wifi::WifiServiceImpl,
};

// Share a single gRPC Environment across all server instances within the same
// process (namely during parallel test execution) to prevent Abseil lock
// contention.
static SHARED_ENV: OnceLock<Arc<Environment>> = OnceLock::new();

const MAX_EPHEMERAL_PORT_RETRIES: usize = 32;

fn bind_fail(message: &str) -> grpcio::Error {
    let reason = std::ffi::CString::new(message).unwrap_or_else(|err| {
        debug!(%err, "Invalid CString in gRPC BindFail message");
        std::ffi::CString::default()
    });
    grpcio::Error::BindFail(reason)
}

fn is_loopback_family_supported(ip: IpAddr) -> bool {
    !TcpListener::bind(SocketAddr::new(ip, 0))
        .err()
        .as_ref()
        .is_some_and(common::util::net::is_addr_family_unsupported)
}

fn filter_supported_loopback_addrs<I, F4, F6>(
    resolved: I,
    mut is_v4_supported: F4,
    mut is_v6_supported: F6,
) -> Vec<SocketAddr>
where
    I: IntoIterator<Item = SocketAddr>,
    F4: FnMut() -> bool,
    F6: FnMut() -> bool,
{
    let mut v4_supported: Option<bool> = None;
    let mut v6_supported: Option<bool> = None;
    let mut resolved_port: Option<u16> = None;
    let mut addrs = Vec::new();
    for addr in resolved {
        resolved_port.get_or_insert(addr.port());
        let supported = match addr {
            SocketAddr::V4(_) => *v4_supported.get_or_insert_with(&mut is_v4_supported),
            SocketAddr::V6(_) => *v6_supported.get_or_insert_with(&mut is_v6_supported),
        };
        if supported && addrs.iter().all(|existing: &SocketAddr| existing.ip() != addr.ip()) {
            addrs.push(addr);
        }
    }
    // gRPC C-core (c-ares) may synthesize [::1] for "localhost" even when OS
    // hostname lookup returns only IPv4. Bind [::1] whenever the kernel
    // supports IPv6 loopback so localhost clients cannot hit another process.
    let ipv6_loopback = IpAddr::V6(Ipv6Addr::LOCALHOST);
    if let Some(port) = resolved_port
        && addrs.iter().all(|existing| existing.ip() != ipv6_loopback)
        && *v6_supported.get_or_insert_with(&mut is_v6_supported)
    {
        addrs.push(SocketAddr::new(ipv6_loopback, port));
    }
    addrs
}

fn resolve_loopback_addrs(port: u16) -> Result<Vec<SocketAddr>, grpcio::Error> {
    let resolved = ("localhost", port).to_socket_addrs().map_err(|error| {
        debug!(%error, port, "Failed to resolve localhost loopback addresses");
        bind_fail("Failed to resolve localhost loopback addresses.")
    })?;
    let addrs = filter_supported_loopback_addrs(
        resolved,
        || is_loopback_family_supported(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        || is_loopback_family_supported(IpAddr::V6(Ipv6Addr::LOCALHOST)),
    );
    if addrs.is_empty() {
        debug!(port, "No supported loopback addresses resolved for localhost");
        return Err(bind_fail("No supported loopback addresses resolved for localhost."));
    }
    Ok(addrs)
}

fn pick_free_port_for_addrs<G, F>(addrs: &[SocketAddr], mut try_bind: F) -> std::io::Result<u16>
where
    F: FnMut(SocketAddr) -> std::io::Result<(u16, G)>,
{
    let Some((first_addr, rest_addrs)) = addrs.split_first() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "No loopback addresses provided for ephemeral port selection",
        ));
    };

    // Bounded TOCTOU window: grpcio 0.13.0 exposes no unbind/rollback API on
    // Server, so we release held probe guards right before add_listening_port;
    // any concurrent bind collision fails fast rather than partial-binding so
    // ephemeral callers such as start() can discard the Server and retry.
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..MAX_EPHEMERAL_PORT_RETRIES {
        let mut probe0_addr = *first_addr;
        probe0_addr.set_port(0);
        let (candidate, guard0) = match try_bind(probe0_addr) {
            Ok((0, _)) => {
                last_err = Some(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "Ephemeral port probe returned port 0",
                ));
                continue;
            }
            Ok(bound) => bound,
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err),
        };

        let mut guards = Vec::with_capacity(addrs.len());
        guards.push(guard0);
        let mut collision = false;
        for addr in rest_addrs {
            let mut check_addr = *addr;
            check_addr.set_port(candidate);
            match try_bind(check_addr) {
                Ok((bound_port, guard)) if bound_port == candidate => guards.push(guard),
                Ok((bound_port, _)) => {
                    last_err = Some(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        format!("Expected probe port {candidate}, got {bound_port}"),
                    ));
                    collision = true;
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                    last_err = Some(err);
                    collision = true;
                    break;
                }
                Err(err) => return Err(err),
            }
        }
        drop(guards);
        if !collision {
            return Ok(candidate);
        }
    }

    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "Failed to find an ephemeral port free across all loopback addresses",
        )
    }))
}

fn bind_addrs_with<F>(
    addrs: &[SocketAddr],
    port: u16,
    mut add_port: F,
) -> Result<u16, grpcio::Error>
where
    F: FnMut(&str) -> grpcio::Result<u16>,
{
    if addrs.is_empty() || (port == 0 && addrs.len() != 1) {
        debug!(port, addr_count = addrs.len(), "Invalid loopback bind request");
        return Err(bind_fail("Failed to bind Rust gRPC server to any loopback interface."));
    }
    let mut final_port = port;
    for &addr in addrs {
        let mut bind_addr = addr;
        bind_addr.set_port(port);
        let addr_str = bind_addr.to_string();
        match add_port(&addr_str) {
            Ok(bound_port) if port == 0 && bound_port > 0 => {
                info!("Rust gRPC listening on {addr_str} (ephemeral port {bound_port})");
                final_port = bound_port;
            }
            Ok(bound_port) if port != 0 && bound_port == port => {
                info!("Rust gRPC listening on {addr_str}");
            }
            Ok(bound_port) => {
                debug!(%bound_port, %addr_str, expected_port = port, "Unexpected gRPC bind port");
                return Err(bind_fail("Failed to bind Rust gRPC server to any interface."));
            }
            Err(error) => {
                debug!(%error, %addr_str, expected_port = port, "Failed to bind Rust gRPC");
                return Err(bind_fail("Failed to bind Rust gRPC server to any interface."));
            }
        }
    }
    Ok(final_port)
}

fn bind_resolved_loopback_ports(
    server: &mut Server,
    addrs: &[SocketAddr],
    requested_port: u16,
) -> Result<u16, grpcio::Error> {
    let target_port = if requested_port == 0 {
        if addrs.len() == 1 {
            0
        } else {
            pick_free_port_for_addrs(addrs, |addr| {
                TcpListener::bind(addr).and_then(|listener| {
                    listener.local_addr().map(|bound| (bound.port(), listener))
                })
            })
            .map_err(|error| {
                debug!(%error, "Failed to reserve ephemeral loopback port");
                bind_fail("Failed to bind Rust gRPC server to any loopback interface.")
            })?
        }
    } else {
        requested_port
    };
    bind_addrs_with(addrs, target_port, |addr| {
        server.add_listening_port(addr, ServerCredentials::insecure())
    })
}

fn bind_ephemeral_loopback_with_retry<S, B, L>(
    mut build_server: B,
    mut bind_loopback: L,
) -> Result<(S, u16), grpcio::Error>
where
    B: FnMut() -> Result<S, grpcio::Error>,
    L: FnMut(&mut S) -> Result<u16, grpcio::Error>,
{
    let mut last_err: Option<grpcio::Error> = None;
    for _ in 0..MAX_EPHEMERAL_PORT_RETRIES {
        let mut server = build_server()?;
        match bind_loopback(&mut server) {
            Ok(bound_port) => return Ok((server, bound_port)),
            Err(err @ grpcio::Error::BindFail(_)) => {
                drop(server);
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err
        .unwrap_or_else(|| bind_fail("Failed to bind Rust gRPC server to any loopback interface.")))
}

fn bind_loopback_ports(server: &mut Server, port: u32) -> Result<u16, grpcio::Error> {
    let requested_port = u16::try_from(port).map_err(|error| {
        debug!(%port, %error, "Invalid gRPC port for loopback bind");
        bind_fail("Invalid gRPC loopback port.")
    })?;
    let addrs = resolve_loopback_addrs(requested_port)?;
    bind_resolved_loopback_ports(server, &addrs, requested_port)
}

/// Builds and starts a gRPC server bound to an ephemeral port across all
/// supported `localhost` loopback addresses with `SO_REUSEPORT` disabled,
/// retrying across dual-stack TOCTOU bind collisions.
///
/// # Errors
/// Returns `grpcio::Error` if `"localhost"` cannot be resolved, server
/// construction fails, or ephemeral loopback port binding exhausts retries.
pub fn start_ephemeral_loopback_server<F>(
    env: Arc<Environment>,
    mut configure: F,
) -> Result<(Server, u16), grpcio::Error>
where
    F: FnMut(ServerBuilder) -> ServerBuilder,
{
    let addrs = resolve_loopback_addrs(0)?;
    let (mut server, port) = bind_ephemeral_loopback_with_retry(
        || {
            let ch_args = ChannelBuilder::new(env.clone()).reuse_port(false).build_args();
            configure(ServerBuilder::new(env.clone()).channel_args(ch_args)).build()
        },
        |srv| bind_resolved_loopback_ports(srv, &addrs, 0),
    )?;
    server.start();
    Ok((server, port))
}

#[allow(clippy::too_many_arguments)]
fn build_server(
    enable_cli_ui: bool,
    device_client: DeviceClient,
    link_client: link_actor::LinkClient,
    ap_client: ap_actor::ApClient,
    cell_client: cell_actor::CellClient,
    nfc_client: nfc_actor::NfcClient,
    wifi_client: wifi_actor::WifiClient,
    capture_client: capture_actor::CaptureClient,
    packet_streamer_service: PacketStreamerService,
    version: String,
    frontend_stats: Arc<netsim_model::FrontendStats>,
) -> Result<Server, grpcio::Error> {
    let env = SHARED_ENV.get_or_init(|| Arc::new(Environment::new(1))).clone();
    let backend_service = create_packet_streamer(packet_streamer_service);
    let access_point_service =
        create_access_point_service(AccessPointServiceImpl::new(ap_client.clone()));
    let cell_service =
        create_cell_service(CellServiceImpl::new(cell_client, device_client.clone()));
    let casimir_service = create_casimir_control_service(
        crate::casimir::CasimirControlServiceImpl::new(nfc_client.clone()),
    );
    let nfc_service =
        create_nfc_service(NfcServiceImpl::with_device_client(nfc_client, device_client.clone()));
    let wifi_service =
        create_wifi_service(WifiServiceImpl::new(wifi_client, device_client.clone()));

    let ble_service = create_ble_service(BleServiceImpl::new(device_client.clone()));
    let reflection_service = netsim_proto::reflection_grpc::create_server_reflection(
        crate::reflection::ServerReflectionImpl::from_descriptors(&[
            netsim_proto::casimir_control::file_descriptor(),
            netsim_proto::nfc_service::file_descriptor(),
            netsim_proto::ble_service::file_descriptor(),
            netsim_proto::access_point::file_descriptor(),
            netsim_proto::cell::file_descriptor(),
            netsim_proto::wifi_service::file_descriptor(),
            netsim_proto::frontend::file_descriptor(),
            netsim_proto::packet_streamer::file_descriptor(),
            netsim_proto::reflection::file_descriptor(),
        ]),
    );
    let quota = ResourceQuota::new(Some("NetsimGrpcServerQuota")).resize_memory(1024 * 1024);
    let ch_builder = ChannelBuilder::new(env.clone()).set_resource_quota(quota).reuse_port(false);
    let mut server_builder = ServerBuilder::new(env)
        .register_service(backend_service)
        .register_service(ble_service)
        .register_service(cell_service)
        .register_service(casimir_service)
        .register_service(nfc_service)
        .register_service(wifi_service)
        .register_service(reflection_service);

    server_builder = server_builder.register_service(access_point_service);

    if enable_cli_ui {
        let frontend_service = create_frontend_service(FrontendClient::new(
            device_client.clone(),
            Arc::new(link_client),
            ap_client,
            capture_client,
            version,
            frontend_stats,
        ));
        server_builder = server_builder.register_service(frontend_service);
    }

    server_builder.channel_args(ch_builder.build_args()).build()
}

#[allow(clippy::too_many_arguments)]
pub fn start(
    host: &str,
    port: u32,
    #[cfg(unix)] grpc_uds_path: Option<String>,
    enable_cli_ui: bool,
    device_client: DeviceClient,
    link_client: link_actor::LinkClient,
    ap_client: ap_actor::ApClient,
    cell_client: cell_actor::CellClient,
    nfc_client: nfc_actor::NfcClient,
    wifi_client: wifi_actor::WifiClient,
    capture_client: capture_actor::CaptureClient,
    packet_streamer_service: PacketStreamerService,
    version: String,
    frontend_stats: Arc<netsim_model::FrontendStats>,
) -> Result<(Server, u16), grpcio::Error> {
    let make_server = || {
        build_server(
            enable_cli_ui,
            device_client.clone(),
            link_client.clone(),
            ap_client.clone(),
            cell_client.clone(),
            nfc_client.clone(),
            wifi_client.clone(),
            capture_client.clone(),
            packet_streamer_service.clone(),
            version.clone(),
            frontend_stats.clone(),
        )
    };
    let bind_result = if host == "localhost" && port == 0 {
        resolve_loopback_addrs(0).and_then(|addrs| {
            bind_ephemeral_loopback_with_retry(make_server, |srv| {
                bind_resolved_loopback_ports(srv, &addrs, 0)
            })
        })
    } else {
        let mut server = make_server()?;
        let bound_port = if host == "localhost" {
            bind_loopback_ports(&mut server, port)
        } else {
            let addr = format!("{host}:{port}");
            match server.add_listening_port(&addr, ServerCredentials::insecure()) {
                Ok(p) if p > 0 => {
                    info!("Rust gRPC listening on {addr}");
                    Ok(p)
                }
                error => {
                    debug!(?error, %addr, "Failed to bind Rust gRPC");
                    Err(bind_fail("Failed to bind Rust gRPC server to any interface."))
                }
            }
        };
        bound_port.map(|bound_port| (server, bound_port))
    };
    let (mut server, port) = bind_result.inspect_err(|error| {
        if matches!(error, grpcio::Error::BindFail(_)) {
            error!(code = Code::TcpBind as u32, ?error, %host, port, "Failed to bind Rust gRPC");
        }
    })?;

    #[cfg(unix)]
    if let Some(ref uds_path) = grpc_uds_path {
        let unix_addr = format!("unix:{uds_path}");
        match server.add_listening_port(&unix_addr, ServerCredentials::insecure()) {
            Ok(p) if p > 0 => {
                info!("Rust gRPC listening on UDS {unix_addr}");
                let perms = std::os::unix::fs::PermissionsExt::from_mode(0o777);
                if let Err(e) = std::fs::set_permissions(uds_path, perms) {
                    warn!(code = Code::UdsSetPermissions as u32, %e, %unix_addr, "UDS chmod");
                }
            }
            _ => warn!(code = Code::UdsBind as u32, %unix_addr, "Failed to bind UDS"),
        }
    }

    server.start();
    Ok((server, port))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Error, ErrorKind},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::Arc,
    };

    use cell_actor::{CellAction, CellActionResult};
    use futures::StreamExt;
    use grpcio::{ChannelBuilder, Environment, RpcStatusCode};
    use netsim_proto::{
        cell::{ExecuteCellRequest, GetCellRequest, ListCellsRequest},
        cell_grpc::CellServiceClient,
        nfc_service::{GetStatusRequest, PollRequest, SendApduRequest, SetPowerRequest},
        nfc_service_grpc::NfcServiceClient,
    };
    use tokio::sync::mpsc;

    use super::*;
    use crate::err::{closed_resource_client as rc, *};

    type TestServerSetup = (
        grpcio::Server,
        u16,
        mpsc::Receiver<actor_framework::ResourceRequest<cell_actor::CellActor>>,
        mpsc::Receiver<actor_framework::ResourceRequest<nfc_actor::NfcActor>>,
    );

    fn try_setup_test_server_with_uds(
        port: u32,
        #[cfg(unix)] grpc_uds_path: Option<String>,
    ) -> Result<TestServerSetup, grpcio::Error> {
        let (ap_tx, _ap_rx) = mpsc::channel(10);
        let ap_client = ap_actor::ApClient::new(actor_framework::ResourceClient::new(ap_tx));
        let (device_tx, _device_rx) = mpsc::channel(10);
        let device_client = device_actor::DeviceClient::new(Box::new(
            actor_framework::ResourceClient::new(device_tx),
        ));
        let link_client =
            link_actor::LinkClient::new(actor_framework::ResourceClient::new(mpsc::channel(10).0));

        let (cell_tx, cell_rx) = mpsc::channel(100);
        let cell_client = cell_actor::CellClient(actor_framework::ResourceClient::new(cell_tx));

        let (nfc_tx, nfc_rx) = mpsc::channel(100);
        let nfc_client = nfc_actor::NfcClient::new(actor_framework::ResourceClient::new(nfc_tx));

        let (wifi_tx, _wifi_rx) = mpsc::channel(10);
        let wifi_client =
            wifi_actor::WifiClient::new(actor_framework::ResourceClient::new(wifi_tx));

        let (capture_tx, _capture_rx) = mpsc::channel(10);
        let capture_client =
            capture_actor::CaptureClient::new(actor_framework::ResourceClient::new(capture_tx));

        let (new_connection_tx, _new_connection_rx) = mpsc::channel(10);
        let packet_streamer_service =
            crate::packet_streamer::PacketStreamerService::new(new_connection_tx);

        let (server, addr) = super::start(
            "localhost",
            port,
            #[cfg(unix)]
            grpc_uds_path,
            false, // cli_ui
            device_client,
            link_client,
            ap_client,
            cell_client,
            nfc_client,
            wifi_client,
            capture_client,
            packet_streamer_service,
            "test_version".to_string(),
            Arc::new(netsim_model::FrontendStats::default()),
        )?;

        Ok((server, addr, cell_rx, nfc_rx))
    }

    fn try_setup_test_server(port: u32) -> Result<TestServerSetup, grpcio::Error> {
        #[cfg(unix)]
        return try_setup_test_server_with_uds(port, None);
        #[cfg(not(unix))]
        try_setup_test_server_with_uds(port)
    }

    async fn setup_test_server() -> TestServerSetup {
        try_setup_test_server(0).unwrap()
    }

    const TEST_PORT: u16 = 8554;
    const ALT_TEST_PORT: u16 = 8555;
    const EPHEMERAL_CANDIDATE_PORT_1: u16 = 41001;
    const EPHEMERAL_CANDIDATE_PORT_2: u16 = 41002;
    const V6_LOOPBACK_0: SocketAddr = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0);
    const V4_LOOPBACK_0: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    const DUAL_STACK_LOOPBACK_0: [SocketAddr; 2] = [V6_LOOPBACK_0, V4_LOOPBACK_0];
    const V6_LOOPBACK_TEST: SocketAddr =
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), TEST_PORT);
    const V4_LOOPBACK_TEST: SocketAddr =
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), TEST_PORT);
    const DUAL_STACK_LOOPBACK_TEST: [SocketAddr; 2] = [V6_LOOPBACK_TEST, V4_LOOPBACK_TEST];

    struct DropGuard(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn count_true(n: &mut usize) -> impl FnMut() -> bool + '_ {
        move || {
            *n += 1;
            true
        }
    }

    #[test]
    fn test_filter_supported_loopback_addrs_ipv6_only_hosts_skips_ipv4_fallback() {
        let mut v4_probes = 0usize;
        let mut v6_probes = 0usize;
        let addrs = filter_supported_loopback_addrs(
            [V6_LOOPBACK_TEST],
            count_true(&mut v4_probes),
            count_true(&mut v6_probes),
        );
        assert_eq!(addrs, vec![V6_LOOPBACK_TEST]);
        assert_eq!(v4_probes, 0);
        assert_eq!(v6_probes, 1);
    }

    #[test]
    fn test_filter_supported_loopback_addrs_dual_stack_preserves_order() {
        let addrs = filter_supported_loopback_addrs(DUAL_STACK_LOOPBACK_TEST, || true, || true);
        assert_eq!(addrs, DUAL_STACK_LOOPBACK_TEST);
    }

    const fn v6_meta(port: u16, flowinfo: u32, scope_id: u32) -> SocketAddr {
        SocketAddr::V6(std::net::SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, flowinfo, scope_id))
    }

    #[test]
    fn test_filter_supported_loopback_addrs_dedups_by_ip_preserving_v6_metadata() {
        const FIRST_V6_META: SocketAddr = v6_meta(TEST_PORT, 7, 3);
        const DUP_V6_META: SocketAddr = v6_meta(ALT_TEST_PORT, 9, 5);
        let mut v4_probes = 0usize;
        let mut v6_probes = 0usize;
        let addrs = filter_supported_loopback_addrs(
            [FIRST_V6_META, DUP_V6_META, V4_LOOPBACK_TEST],
            count_true(&mut v4_probes),
            count_true(&mut v6_probes),
        );
        assert_eq!(addrs, vec![FIRST_V6_META, V4_LOOPBACK_TEST]);
        assert_eq!(v4_probes, 1);
        assert_eq!(v6_probes, 1);
    }

    #[test]
    fn test_filter_supported_loopback_addrs_drops_unsupported_ipv6() {
        let addrs = filter_supported_loopback_addrs(DUAL_STACK_LOOPBACK_TEST, || true, || false);
        assert_eq!(addrs, vec![V4_LOOPBACK_TEST]);
    }

    #[test]
    fn test_filter_supported_loopback_addrs_drops_unsupported_ipv4() {
        let addrs = filter_supported_loopback_addrs(DUAL_STACK_LOOPBACK_TEST, || false, || true);
        assert_eq!(addrs, vec![V6_LOOPBACK_TEST]);
    }

    #[test]
    fn test_filter_supported_loopback_addrs_empty_input() {
        let addrs = filter_supported_loopback_addrs([], || true, || true);
        assert!(addrs.is_empty());
    }

    #[test]
    fn test_filter_supported_loopback_addrs_returns_empty_when_all_unsupported() {
        let addrs = filter_supported_loopback_addrs(DUAL_STACK_LOOPBACK_TEST, || false, || false);
        assert!(addrs.is_empty());
    }

    #[test]
    fn test_filter_supported_loopback_addrs_adds_ipv6_when_lookup_returns_ipv4_only() {
        let mut v4_probes = 0usize;
        let mut v6_probes = 0usize;
        let addrs = filter_supported_loopback_addrs(
            [V4_LOOPBACK_TEST],
            count_true(&mut v4_probes),
            count_true(&mut v6_probes),
        );
        assert_eq!(addrs, vec![V4_LOOPBACK_TEST, V6_LOOPBACK_TEST]);
        assert_eq!(v4_probes, 1);
        assert_eq!(v6_probes, 1);
    }

    #[test]
    fn test_filter_supported_loopback_addrs_ipv4_only_host_omits_unsupported_ipv6() {
        let mut v4_probes = 0usize;
        let mut v6_probes = 0usize;
        let addrs =
            filter_supported_loopback_addrs([V4_LOOPBACK_TEST], count_true(&mut v4_probes), || {
                v6_probes += 1;
                false
            });
        assert_eq!(addrs, vec![V4_LOOPBACK_TEST]);
        assert_eq!(v4_probes, 1);
        assert_eq!(v6_probes, 1);
    }

    #[test]
    fn test_filter_supported_loopback_addrs_ipv6_fallback_when_ipv4_unsupported() {
        let mut v4_probes = 0usize;
        let mut v6_probes = 0usize;
        let addrs = filter_supported_loopback_addrs(
            [V4_LOOPBACK_TEST],
            || {
                v4_probes += 1;
                false
            },
            count_true(&mut v6_probes),
        );
        assert_eq!(addrs, vec![V6_LOOPBACK_TEST]);
        assert_eq!(v4_probes, 1);
        assert_eq!(v6_probes, 1);
    }

    #[test]
    fn test_pick_free_port_for_addrs_single_ip_succeeds() {
        let mut attempts = 0usize;
        let port = pick_free_port_for_addrs(&[V4_LOOPBACK_0], |addr| {
            attempts += 1;
            assert_eq!(addr, V4_LOOPBACK_0);
            Ok((EPHEMERAL_CANDIDATE_PORT_1, ()))
        })
        .unwrap();
        assert_eq!(port, EPHEMERAL_CANDIDATE_PORT_1);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn test_pick_free_port_for_addrs_retries_on_secondary_addr_in_use() {
        let active_guards = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut seen_probes = Vec::new();
        let mut guard_counts_on_entry = Vec::new();
        let port = pick_free_port_for_addrs(&DUAL_STACK_LOOPBACK_0, |addr| {
            let call_idx = seen_probes.len();
            seen_probes.push(addr);
            guard_counts_on_entry.push(active_guards.load(std::sync::atomic::Ordering::Relaxed));
            match call_idx {
                0 => {
                    active_guards.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok((EPHEMERAL_CANDIDATE_PORT_1, DropGuard(active_guards.clone())))
                }
                1 => Err(Error::new(ErrorKind::AddrInUse, "secondary occupied")),
                2 | 3 => {
                    active_guards.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok((EPHEMERAL_CANDIDATE_PORT_2, DropGuard(active_guards.clone())))
                }
                _ => Err(Error::other("unexpected probe attempt")),
            }
        })
        .unwrap();
        assert_eq!(port, EPHEMERAL_CANDIDATE_PORT_2);
        assert_eq!(
            seen_probes,
            vec![
                V6_LOOPBACK_0,
                SocketAddr::from((Ipv4Addr::LOCALHOST, EPHEMERAL_CANDIDATE_PORT_1)),
                V6_LOOPBACK_0,
                SocketAddr::from((Ipv4Addr::LOCALHOST, EPHEMERAL_CANDIDATE_PORT_2)),
            ]
        );
        assert_eq!(guard_counts_on_entry, vec![0, 1, 0, 1]);
        assert_eq!(active_guards.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn test_pick_free_port_for_addrs_retries_initial_probe_addr_in_use() {
        let mut attempts = 0usize;
        let port = pick_free_port_for_addrs(&DUAL_STACK_LOOPBACK_0, |_| {
            attempts += 1;
            match attempts {
                1 => Err(Error::new(ErrorKind::AddrInUse, "transient busy")),
                2 | 3 => Ok((EPHEMERAL_CANDIDATE_PORT_2, ())),
                _ => Err(Error::other("unexpected probe attempt")),
            }
        })
        .unwrap();
        assert_eq!(port, EPHEMERAL_CANDIDATE_PORT_2);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn test_pick_free_port_for_addrs_retries_when_initial_probe_returns_port_zero() {
        let mut attempts = 0usize;
        let port = pick_free_port_for_addrs(&DUAL_STACK_LOOPBACK_0, |_| {
            attempts += 1;
            match attempts {
                1 => Ok((0, ())),
                2 | 3 => Ok((EPHEMERAL_CANDIDATE_PORT_1, ())),
                _ => Err(Error::other("unexpected probe attempt")),
            }
        })
        .unwrap();
        assert_eq!(port, EPHEMERAL_CANDIDATE_PORT_1);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn test_pick_free_port_for_addrs_fails_fast_on_initial_hard_error() {
        let mut attempts = 0usize;
        let err = pick_free_port_for_addrs::<(), _>(&DUAL_STACK_LOOPBACK_0, |_| {
            attempts += 1;
            Err(Error::new(ErrorKind::PermissionDenied, "denied"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn test_pick_free_port_for_addrs_fails_fast_on_secondary_hard_error() {
        let mut attempts = 0usize;
        let err = pick_free_port_for_addrs(&DUAL_STACK_LOOPBACK_0, |_| {
            attempts += 1;
            if attempts == 1 {
                Ok((EPHEMERAL_CANDIDATE_PORT_1, ()))
            } else {
                Err(Error::new(ErrorKind::PermissionDenied, "denied"))
            }
        })
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(attempts, 2);
    }

    #[test]
    fn test_pick_free_port_for_addrs_exhausts_retries_preserving_addr_in_use() {
        let mut attempts = 0usize;
        let err = pick_free_port_for_addrs(&DUAL_STACK_LOOPBACK_0, |addr| {
            attempts += 1;
            if addr.is_ipv6() {
                Ok((EPHEMERAL_CANDIDATE_PORT_1, ()))
            } else {
                Err(Error::new(ErrorKind::AddrInUse, "occupied"))
            }
        })
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
        assert_eq!(attempts, MAX_EPHEMERAL_PORT_RETRIES * 2);
    }

    #[test]
    fn test_pick_free_port_for_addrs_empty_slice_returns_addr_not_available() {
        let err =
            pick_free_port_for_addrs::<(), _>(&[], |_| panic!("unexpected bind call")).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrNotAvailable);
    }

    #[test]
    fn test_pick_free_port_for_addrs_real_sockets_smoke() {
        let addrs = resolve_loopback_addrs(0).unwrap();
        let mut attempts = 0;
        let (port, listeners) = loop {
            attempts += 1;
            let port = pick_free_port_for_addrs(&addrs, |addr| {
                TcpListener::bind(addr).and_then(|listener| {
                    listener.local_addr().map(|bound| (bound.port(), listener))
                })
            })
            .unwrap();

            assert!(port > 0);
            let mut listeners = Vec::with_capacity(addrs.len());
            let mut collision = false;
            for addr in &addrs {
                let mut bind_addr = *addr;
                bind_addr.set_port(port);
                match TcpListener::bind(bind_addr) {
                    Ok(listener) => listeners.push(listener),
                    Err(err) if err.kind() == ErrorKind::AddrInUse && attempts < 5 => {
                        collision = true;
                        break;
                    }
                    Err(err) => panic!("Failed to bind: {err}"),
                }
            }
            if !collision {
                break (port, listeners);
            }
        };
        assert_eq!(listeners.len(), addrs.len());
        for listener in listeners {
            assert_eq!(listener.local_addr().unwrap().port(), port);
        }
    }

    #[test]
    fn test_bind_addrs_with_single_address_port_zero_fast_path() {
        let mut attempts = 0;
        let port = super::bind_addrs_with(&[V4_LOOPBACK_0], 0, |_| {
            attempts += 1;
            Ok(EPHEMERAL_CANDIDATE_PORT_1)
        })
        .unwrap();
        assert_eq!(port, EPHEMERAL_CANDIDATE_PORT_1);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn test_bind_addrs_with_single_address_port_zero_rejects_zero_bound() {
        let mut attempts = 0;
        let err = super::bind_addrs_with(&[V4_LOOPBACK_0], 0, |_| {
            attempts += 1;
            Ok(0)
        })
        .unwrap_err();
        assert!(matches!(err, grpcio::Error::BindFail(_)), "{err:?}");
        assert_eq!(attempts, 1);
    }

    #[test]
    fn test_bind_addrs_with_ipv6_only() {
        let mut bound = Vec::new();
        let port = bind_addrs_with(&[V6_LOOPBACK_0], TEST_PORT, |addr| {
            bound.push(addr.to_owned());
            Ok(TEST_PORT)
        })
        .unwrap();
        assert_eq!(port, TEST_PORT);
        assert_eq!(bound, vec![format!("[::1]:{TEST_PORT}")]);
    }

    #[test]
    fn test_bind_addrs_with_dual_stack() {
        let mut bound = Vec::new();
        let port = bind_addrs_with(&DUAL_STACK_LOOPBACK_0, TEST_PORT, |addr| {
            bound.push(addr.to_owned());
            Ok(TEST_PORT)
        })
        .unwrap();
        assert_eq!(port, TEST_PORT);
        assert_eq!(bound, vec![format!("[::1]:{TEST_PORT}"), format!("127.0.0.1:{TEST_PORT}")]);
    }

    #[test]
    fn test_bind_addrs_with_fails_fast_when_second_addr_returns_err() {
        let mut attempts = Vec::new();
        let result = bind_addrs_with(&DUAL_STACK_LOOPBACK_0, TEST_PORT, |addr| {
            attempts.push(addr.to_owned());
            if attempts.len() == 1 { Ok(TEST_PORT) } else { Err(bind_fail("occupied")) }
        });
        assert!(matches!(result, Err(grpcio::Error::BindFail(..))));
        assert_eq!(attempts, vec![format!("[::1]:{TEST_PORT}"), format!("127.0.0.1:{TEST_PORT}")]);
    }

    #[test]
    fn test_bind_addrs_with_fails_fast_when_addr_returns_zero_port() {
        let mut attempts = Vec::new();
        let result = bind_addrs_with(&DUAL_STACK_LOOPBACK_0, TEST_PORT, |addr| {
            attempts.push(addr.to_owned());
            Ok(0)
        });
        assert!(matches!(result, Err(grpcio::Error::BindFail(..))));
        assert_eq!(attempts, vec![format!("[::1]:{TEST_PORT}")]);
    }

    #[test]
    fn test_bind_addrs_with_fails_fast_when_addr_returns_mismatched_port() {
        let mut attempts = Vec::new();
        let result = bind_addrs_with(&DUAL_STACK_LOOPBACK_0, TEST_PORT, |addr| {
            attempts.push(addr.to_owned());
            Ok(ALT_TEST_PORT)
        });
        assert!(matches!(result, Err(grpcio::Error::BindFail(..))));
        assert_eq!(attempts, vec![format!("[::1]:{TEST_PORT}")]);
    }

    #[test]
    fn test_bind_addrs_with_rejects_empty_addrs() {
        let result = bind_addrs_with(&[], TEST_PORT, |_| panic!("unexpected bind call"));
        assert!(matches!(result, Err(grpcio::Error::BindFail(..))));
    }

    #[test]
    fn test_bind_addrs_with_rejects_port_zero() {
        let result = bind_addrs_with(&DUAL_STACK_LOOPBACK_0, 0, |_| panic!("unexpected bind call"));
        assert!(matches!(result, Err(grpcio::Error::BindFail(..))));
    }

    #[test]
    fn test_bind_loopback_ports_rejects_port_above_u16_max() {
        let env = SHARED_ENV.get_or_init(|| Arc::new(Environment::new(1))).clone();
        let mut server = ServerBuilder::new(env).build().unwrap();
        let invalid_port = u32::from(u16::MAX) + 1;
        let result = bind_loopback_ports(&mut server, invalid_port);
        assert!(matches!(result, Err(grpcio::Error::BindFail(..))));
    }

    #[test]
    fn test_bind_resolved_loopback_ports_rejects_ipv6_occupied_port_on_ipv4_only_lookup() {
        let occupied_v6 = match TcpListener::bind(V6_LOOPBACK_0) {
            Ok(listener) => listener,
            Err(err) if common::util::net::is_addr_family_unsupported(&err) => return,
            Err(err) => panic!("Failed to bind [::1]:0: {err}"),
        };
        let occupied_port = occupied_v6.local_addr().unwrap().port();
        let addrs = filter_supported_loopback_addrs(
            [SocketAddr::from((Ipv4Addr::LOCALHOST, occupied_port))],
            || is_loopback_family_supported(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            || is_loopback_family_supported(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        );
        let env = SHARED_ENV.get_or_init(|| Arc::new(Environment::new(1))).clone();
        let ch_args = ChannelBuilder::new(env.clone()).reuse_port(false).build_args();
        let mut server = ServerBuilder::new(env).channel_args(ch_args).build().unwrap();
        let result = bind_resolved_loopback_ports(&mut server, &addrs, occupied_port);
        assert!(
            matches!(result, Err(grpcio::Error::BindFail(..))),
            "Expected BindFail when [::1]:{occupied_port} is occupied"
        );
    }

    #[test]
    fn test_bind_ephemeral_loopback_with_retry_drops_partial_server_and_succeeds() {
        let live_servers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut build_counts_on_entry = Vec::new();
        let mut bind_attempts = 0usize;
        let (_server, port) = bind_ephemeral_loopback_with_retry(
            || {
                build_counts_on_entry.push(live_servers.load(std::sync::atomic::Ordering::Relaxed));
                live_servers.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(DropGuard(live_servers.clone()))
            },
            |_| {
                bind_attempts += 1;
                if bind_attempts == 1 {
                    Err(bind_fail("toctou collision"))
                } else {
                    Ok(EPHEMERAL_CANDIDATE_PORT_2)
                }
            },
        )
        .unwrap();
        assert_eq!(port, EPHEMERAL_CANDIDATE_PORT_2);
        assert_eq!(bind_attempts, 2);
        assert_eq!(build_counts_on_entry, vec![0, 0]);
        assert_eq!(live_servers.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn test_bind_ephemeral_loopback_with_retry_exhausts_retries_on_repeated_bind_fail() {
        let mut attempts = 0usize;
        let result = bind_ephemeral_loopback_with_retry(
            || Ok(()),
            |()| {
                attempts += 1;
                Err(bind_fail("occupied"))
            },
        );
        assert!(matches!(result, Err(grpcio::Error::BindFail(..))));
        assert_eq!(attempts, MAX_EPHEMERAL_PORT_RETRIES);
    }

    #[test]
    fn test_bind_ephemeral_loopback_with_retry_propagates_non_bind_error_without_retrying() {
        let mut attempts = 0usize;
        let result = bind_ephemeral_loopback_with_retry(
            || Ok(()),
            |()| {
                attempts += 1;
                Err(grpcio::Error::QueueShutdown)
            },
        );
        assert!(matches!(result, Err(grpcio::Error::QueueShutdown)));
        assert_eq!(attempts, 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_start_skips_uds_bind_when_loopback_bind_fails() {
        use std::os::unix::{fs::MetadataExt, net::UnixListener};
        let resolved = resolve_loopback_addrs(0).unwrap();
        let occupied = TcpListener::bind(resolved[0]).unwrap();
        let occupied_port = u32::from(occupied.local_addr().unwrap().port());
        let temp_dir = tempfile::tempdir().unwrap();
        let uds_file = temp_dir.path().join("netsim-grpc.sock");
        let _prebound_uds = UnixListener::bind(&uds_file).unwrap();
        let expected_ino = std::fs::metadata(&uds_file).unwrap().ino();
        let (table, _iso) = common::util::netsim_logger::isolated_error_stats();
        let uds = uds_file.to_str().unwrap().to_owned();
        let result = try_setup_test_server_with_uds(occupied_port, Some(uds));
        assert!(matches!(result, Err(grpcio::Error::BindFail(..))));
        assert_eq!(std::fs::metadata(&uds_file).unwrap().ino(), expected_ino);
        assert_eq!(table.snapshot(), vec![(Code::TcpBind as u32, 1)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_start_fails_when_any_loopback_port_is_occupied() {
        let resolved = resolve_loopback_addrs(0).unwrap();
        assert!(!resolved.is_empty());
        for addr in resolved {
            let occupied = TcpListener::bind(addr).unwrap();
            let occupied_port = u32::from(occupied.local_addr().unwrap().port());
            let (table, _iso) = common::util::netsim_logger::isolated_error_stats();
            let result = try_setup_test_server(occupied_port);
            assert!(
                matches!(result, Err(grpcio::Error::BindFail(..))),
                "Expected BindFail when {addr} occupied port {occupied_port}"
            );
            assert_eq!(table.snapshot(), vec![(Code::TcpBind as u32, 1)]);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_start_binds_all_resolved_loopback_addrs() {
        let (_server, port, _, _) = setup_test_server().await;
        let resolved = resolve_loopback_addrs(port).unwrap();
        assert!(!resolved.is_empty());
        for addr in resolved {
            let stream = TcpStream::connect(addr);
            assert!(stream.is_ok(), "Failed to connect to resolved loopback addr {addr}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_server_start_stop() {
        let (server, addr, _, _) = setup_test_server().await;
        assert!(addr > 0);
        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_get_success() {
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        // Spawn mock actor response
        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                cell_rx.recv().await
            {
                assert_eq!(id.0, 1);
                let chip = netsim_model::Chip {
                    id: 1,
                    name: "cell_chip".to_string(),
                    kind: netsim_model::ChipKind::CELLULAR,
                    variant: Some(netsim_model::ChipVariant::Cell(netsim_model::Cell {
                        state: netsim_model::MODEM_STATE_IDLE.to_string(),
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                let _ = respond_to.send(Ok(Some(chip)));
            }
        });

        let mut req = GetCellRequest::new();
        req.id = 1;
        let response = client.get(&req);
        assert!(response.is_ok());
        let cell = response.unwrap();
        assert_eq!(cell.id, 1);
        assert_eq!(cell.state, netsim_model::MODEM_STATE_IDLE);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_get_fail() {
        let (_guard, before) = lock_global_error_stats().await;
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        // Spawn mock actor response returning error
        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                cell_rx.recv().await
            {
                assert_eq!(id.0, 99);
                let _ = respond_to.send(Err(cell_actor::CellError::IoError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not found",
                ))));
            }
        });

        let mut req = GetCellRequest::new();
        req.id = 99;
        let response = client.get(&req);
        assert!(response.is_err());
        match response.unwrap_err() {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::NOT_FOUND);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }
        assert_error_delta(Some(Code::CellGet), &before);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_list_success() {
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::List { respond_to }) =
                cell_rx.recv().await
            {
                let chip = netsim_model::Chip {
                    id: 2,
                    name: "cell_chip_2".to_string(),
                    kind: netsim_model::ChipKind::CELLULAR,
                    variant: Some(netsim_model::ChipVariant::Cell(netsim_model::Cell {
                        state: netsim_model::MODEM_STATE_IDLE.to_string(),
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                let _ = respond_to.send(Ok(vec![chip]));
            }
        });

        let req = ListCellsRequest::new();
        let response = client.list(&req);
        assert!(response.is_ok());
        let list_res = response.unwrap();
        assert_eq!(list_res.cells.len(), 1);
        assert_eq!(list_res.cells[0].id, 2);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_get_status_success() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 1);
                let chip = netsim_model::Chip {
                    id: 1,
                    name: "nfc_chip".to_string(),
                    kind: netsim_model::ChipKind::NFC,
                    variant: Some(netsim_model::ChipVariant::Nfc(netsim_model::Nfc {
                        radio: netsim_model::Radio { state: Some(true), ..Default::default() },
                    })),
                    ..Default::default()
                };
                let _ = respond_to.send(Ok(Some(chip)));
            }
        });

        let mut req = GetStatusRequest::new();
        req.chip_id = 1;
        let response = client.get_status(&req);
        assert!(response.is_ok());
        let status = response.unwrap();
        assert_eq!(status.chips.len(), 1);
        assert_eq!(status.chips[0].id, 1);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_execute_success() {
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Action { id, action, respond_to }) =
                cell_rx.recv().await
            {
                assert_eq!(id.unwrap().0, 1);
                match action {
                    CellAction::EndCall => {
                        let _ = respond_to.send(Ok(CellActionResult::Success));
                    }
                    _ => panic!("Unexpected action"),
                }
            }
        });

        let mut req = ExecuteCellRequest::new();
        req.id = 1;
        req.set_end_call(netsim_proto::cell::EndCall::new());
        let response = client.execute(&req);
        assert!(response.is_ok());

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_execute_pdu_success() {
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Action { id, action, respond_to }) =
                cell_rx.recv().await
            {
                assert_eq!(id.unwrap().0, 1);
                match action {
                    CellAction::ReceivePdu { pdu } => {
                        assert_eq!(pdu, "00010203");
                        let _ = respond_to.send(Ok(CellActionResult::Success));
                    }
                    _ => panic!("Unexpected action: {:?}", action),
                }
            }
        });

        let mut req = ExecuteCellRequest::new();
        req.id = 1;
        let mut pdu_action = netsim_proto::cell::ReceivePdu::new();
        pdu_action.pdu = "00010203".to_string();
        req.set_receive_pdu(pdu_action);
        let response = client.execute(&req);
        assert!(response.is_ok());

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_execute_fail() {
        let (_guard, before) = lock_global_error_stats().await;
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Action { id, action, respond_to }) =
                cell_rx.recv().await
            {
                assert_eq!(id.unwrap().0, 99);
                match action {
                    CellAction::EndCall => {
                        let _ = respond_to.send(Err(cell_actor::CellError::IoError(
                            std::io::Error::new(std::io::ErrorKind::NotFound, "not found"),
                        )));
                    }
                    _ => panic!("Unexpected action"),
                }
            }
        });

        let mut req = ExecuteCellRequest::new();
        req.id = 99;
        req.set_end_call(netsim_proto::cell::EndCall::new());
        let response = client.execute(&req);
        assert!(response.is_err());
        match response.unwrap_err() {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::INTERNAL);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }
        assert_error_delta(Some(Code::CellExecute), &before);

        drop(server);
    }

    fn incoming_call_request(chip_id: u32, number: &str) -> ExecuteCellRequest {
        let mut req = ExecuteCellRequest::new();
        req.id = chip_id;
        let mut incoming_call = netsim_proto::cell::IncomingCall::new();
        incoming_call.number = number.to_string();
        req.set_incoming_call(incoming_call);
        req
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_execute_invalid_number_returns_invalid_argument() {
        let (_guard, before) = lock_global_error_stats().await;
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Action { respond_to, .. }) =
                cell_rx.recv().await
            {
                let _ = respond_to.send(Err(cell_actor::CellError::Chip(
                    netsim_model::ChipError::InvalidArguments(
                        "Invalid phone number: 123abc".into(),
                    ),
                )));
            }
        });

        let response = client.execute(&incoming_call_request(1, "123abc"));
        match response.unwrap_err() {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::INVALID_ARGUMENT);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }
        assert_error_delta(None, &before);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_execute_formatted_incoming_call_success() {
        const FORMATTED_NUMBERS: [&str; 2] = ["+1 (650) 555-1234", "650.555.1234"];
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        tokio::spawn(async move {
            for expected in FORMATTED_NUMBERS {
                if let Some(actor_framework::ResourceRequest::Action {
                    action, respond_to, ..
                }) = cell_rx.recv().await
                {
                    match action {
                        CellAction::IncomingCall { number } => {
                            assert_eq!(number, expected);
                            let _ = respond_to.send(Ok(CellActionResult::Success));
                        }
                        _ => panic!("Unexpected action: {:?}", action),
                    }
                }
            }
        });

        for number in FORMATTED_NUMBERS {
            assert!(client.execute(&incoming_call_request(1, number)).is_ok());
        }

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_execute_chip_not_found() {
        let (_guard, before) = lock_global_error_stats().await;
        let (server, addr, mut cell_rx, _) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = CellServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Action { id, action, respond_to }) =
                cell_rx.recv().await
            {
                assert_eq!(id.unwrap().0, 99);
                match action {
                    CellAction::EndCall => {
                        let _ = respond_to.send(Err(cell_actor::CellError::Chip(
                            netsim_model::ChipError::ChipNotFound(netsim_model::ChipId(99)),
                        )));
                    }
                    _ => panic!("Unexpected action"),
                }
            }
        });

        let mut req = ExecuteCellRequest::new();
        req.id = 99;
        req.set_end_call(netsim_proto::cell::EndCall::new());
        let response = client.execute(&req);
        assert!(response.is_err());
        match response.unwrap_err() {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::NOT_FOUND);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }
        assert_error_delta(None, &before);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cell_service_execute_set_phone_number_forwards_action() {
        let (server, addr, mut cell_rx, _) = setup_test_server().await;
        let ch = ChannelBuilder::new(Arc::new(Environment::new(1)))
            .connect(&format!("localhost:{addr}"));
        let client = CellServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Action { id, action, respond_to }) =
                cell_rx.recv().await
            {
                assert_eq!(id.unwrap().0, 1);
                match action {
                    CellAction::SetPhoneNumber { number } => {
                        assert_eq!(number, "+1 (650) 555-1234");
                        let _ = respond_to.send(Ok(CellActionResult::Success));
                    }
                    _ => panic!("Unexpected action: {action:?}"),
                }
            }
        });

        let mut req = ExecuteCellRequest::new();
        req.id = 1;
        let mut set_num = netsim_proto::cell::SetPhoneNumber::new();
        set_num.number = "+1 (650) 555-1234".to_string();
        req.set_set_phone_number(set_num);
        assert!(client.execute(&req).is_ok());

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_get_status_list_success() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::List { respond_to }) = nfc_rx.recv().await
            {
                let chip = netsim_model::Chip {
                    id: 2,
                    name: "nfc_chip_2".to_string(),
                    kind: netsim_model::ChipKind::NFC,
                    variant: Some(netsim_model::ChipVariant::Nfc(netsim_model::Nfc {
                        radio: netsim_model::Radio { state: Some(true), ..Default::default() },
                    })),
                    ..Default::default()
                };
                let _ = respond_to.send(Ok(vec![chip]));
            }
        });

        let mut req = GetStatusRequest::new();
        req.chip_id = 0; // list
        let response = client.get_status(&req);
        assert!(response.is_ok());
        let status = response.unwrap();
        assert_eq!(status.chips.len(), 1);
        assert_eq!(status.chips[0].id, 2);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_get_status_list_fail() {
        let (_guard, before) = lock_global_error_stats().await;
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::List { respond_to }) = nfc_rx.recv().await
            {
                let _ = respond_to.send(Err(nfc_actor::NfcError::IoError(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "other error",
                ))));
            }
        });

        let mut req = GetStatusRequest::new();
        req.chip_id = 0; // list
        let response = client.get_status(&req);
        assert!(response.is_err());
        match response.unwrap_err() {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::INTERNAL);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }
        assert_error_delta(Some(Code::NfcGetStatusList), &before);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_get_status_read_fail() {
        let (_guard, before) = lock_global_error_stats().await;
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 99);
                let _ = respond_to.send(Err(nfc_actor::NfcError::IoError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not found",
                ))));
            }
        });

        let mut req = GetStatusRequest::new();
        req.chip_id = 99;
        let response = client.get_status(&req);
        assert!(response.is_err());
        match response.unwrap_err() {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::NOT_FOUND);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }
        assert_error_delta(Some(Code::NfcGetStatusRead), &before);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_set_power_success() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Update { id, update, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 1);
                assert_eq!(update.enabled, Some(true));
                let chip = netsim_model::Chip {
                    id: 1,
                    name: "nfc_chip".to_string(),
                    kind: netsim_model::ChipKind::NFC,
                    variant: Some(netsim_model::ChipVariant::Nfc(netsim_model::Nfc {
                        radio: netsim_model::Radio { state: Some(true), ..Default::default() },
                    })),
                    ..Default::default()
                };
                let _ = respond_to.send(Ok(chip));
            }
        });

        let mut req = SetPowerRequest::new();
        req.chip_id = 1;
        req.power_on = true;
        let response = client.set_power(&req);
        assert!(response.is_ok());
        let power_res = response.unwrap();
        assert!(power_res.chip.is_some());
        assert_eq!(power_res.chip.unwrap().id, 1);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_set_power_mock_success() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Update { id, respond_to, .. }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 0);
                // Fail to trigger the fallback logic in set_power
                let _ = respond_to.send(Err(nfc_actor::NfcError::IoError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not found",
                ))));
            }
        });

        let mut req = SetPowerRequest::new();
        req.chip_id = 0;
        req.power_on = true;
        let response = client.set_power(&req);
        assert!(response.is_ok());
        let power_res = response.unwrap();
        assert!(power_res.chip.is_some());
        let chip = power_res.chip.unwrap();
        assert_eq!(chip.id, 0);
        assert_eq!(chip.name, "nfc-default");

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_set_power_fail() {
        let (_guard, before) = lock_global_error_stats().await;
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Update { id, respond_to, .. }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 99);
                let _ = respond_to.send(Err(nfc_actor::NfcError::IoError(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "other error",
                ))));
            }
        });

        let mut req = SetPowerRequest::new();
        req.chip_id = 99;
        req.power_on = true;
        let response = client.set_power(&req);
        assert!(response.is_err());
        match response.unwrap_err() {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::INTERNAL);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }
        assert_error_delta(Some(Code::NfcSetPower), &before);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_poll_success() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 1);
                let chip = netsim_model::Chip {
                    id: 1,
                    name: "nfc_chip".to_string(),
                    kind: netsim_model::ChipKind::NFC,
                    ..Default::default()
                };
                let _ = respond_to.send(Ok(Some(chip)));
            }
        });

        let mut req = PollRequest::new();
        req.chip_id = 1;
        let mut stream = client.poll(&req).unwrap();
        let first_resp = stream.next().await;
        assert!(first_resp.is_some());
        let resp = first_resp.unwrap().unwrap();
        assert_eq!(resp.target_id, 1);
        assert_eq!(resp.tag_data, vec![0x04, 0x00]);

        // Stream should close
        assert!(stream.next().await.is_none());

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_poll_mock_success() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 0);
                // Return not found to simulate fallback
                let _ = respond_to.send(Err(nfc_actor::NfcError::IoError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not found",
                ))));
            }
        });

        let mut req = PollRequest::new();
        req.chip_id = 0;
        let mut stream = client.poll(&req).unwrap();
        let first_resp = stream.next().await;
        assert!(first_resp.is_some());
        let resp = first_resp.unwrap().unwrap();
        assert_eq!(resp.target_id, 1);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_poll_fail() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 99);
                let _ = respond_to.send(Err(nfc_actor::NfcError::IoError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not found",
                ))));
            }
        });

        let mut req = PollRequest::new();
        req.chip_id = 99;
        let mut stream = client.poll(&req).unwrap();
        let first_resp = stream.next().await;
        assert!(first_resp.is_some());
        let err = first_resp.unwrap().unwrap_err();
        match err {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::NOT_FOUND);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_send_apdu_success() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 1);
                let chip = netsim_model::Chip {
                    id: 1,
                    name: "nfc_chip".to_string(),
                    kind: netsim_model::ChipKind::NFC,
                    ..Default::default()
                };
                let _ = respond_to.send(Ok(Some(chip)));
            }
        });

        let mut req = SendApduRequest::new();
        req.chip_id = 1;
        req.apdu = vec![0x00, 0xA4, 0x04, 0x00, 0x00];
        let response = client.send_apdu(&req);
        assert!(response.is_ok());
        let apdu_res = response.unwrap();
        assert_eq!(apdu_res.response, vec![0x90, 0x00]);

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_send_apdu_mock_success() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 0);
                let _ = respond_to.send(Err(nfc_actor::NfcError::IoError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not found",
                ))));
            }
        });

        let mut req = SendApduRequest::new();
        req.chip_id = 0;
        let response = client.send_apdu(&req);
        assert!(response.is_ok());

        drop(server);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_service_send_apdu_fail() {
        let (server, addr, _, mut nfc_rx) = setup_test_server().await;

        let env = Arc::new(Environment::new(1));
        let ch = ChannelBuilder::new(env).connect(&format!("localhost:{}", addr));
        let client = NfcServiceClient::new(ch);

        tokio::spawn(async move {
            if let Some(actor_framework::ResourceRequest::Get { id, respond_to }) =
                nfc_rx.recv().await
            {
                assert_eq!(id.0, 99);
                let _ = respond_to.send(Err(nfc_actor::NfcError::IoError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not found",
                ))));
            }
        });

        let mut req = SendApduRequest::new();
        req.chip_id = 99;
        let response = client.send_apdu(&req);
        assert!(response.is_err());
        match response.unwrap_err() {
            grpcio::Error::RpcFailure(status) => {
                assert_eq!(status.code(), RpcStatusCode::NOT_FOUND);
            }
            err => panic!("Expected RpcFailure, got {:?}", err),
        }

        drop(server);
    }

    fn start_dummy(port: u32, uds: Option<String>) -> grpcio::Result<(super::Server, u16)> {
        let _ = &uds;
        super::start(
            "127.0.0.1",
            port,
            #[cfg(unix)]
            uds,
            false,
            dummy_device_client(),
            link_actor::LinkClient::new(rc()),
            ap_actor::ApClient::new(rc()),
            cell_actor::CellClient(rc()),
            nfc_actor::NfcClient::new(rc()),
            wifi_actor::WifiClient::new(rc()),
            capture_actor::CaptureClient::new(rc()),
            crate::packet_streamer::PacketStreamerService::new(mpsc::channel(1).0),
            "test".into(),
            Arc::new(netsim_model::FrontendStats::default()),
        )
    }

    #[cfg(unix)]
    #[test]
    fn test_start_uds_bind_failure_records_error_stats() {
        let dir = tempfile::tempdir().unwrap();
        let uds = dir.path().join("missing/grpc.sock").to_string_lossy().into_owned();
        check_isolated_error_stats(Some(Code::UdsBind), async {
            assert!(start_dummy(0, Some(uds)).is_ok());
        });
    }

    #[test]
    fn test_start_tcp_bind_failure_records_error_stats() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = u32::from(occupied.local_addr().unwrap().port());
        check_isolated_error_stats(Some(Code::TcpBind), async {
            assert!(matches!(start_dummy(port, None), Err(grpcio::Error::BindFail(_))));
        });
    }

    fn one_shot_nfc(
        f: impl FnOnce(actor_framework::ResourceRequest<nfc_actor::NfcActor>) + Send + 'static,
    ) -> (super::Server, NfcServiceClient) {
        let svc = super::NfcServiceImpl::new(nfc_actor::NfcClient::new(one_shot_client(f)));
        let (s, ch) = start_grpc_service(super::create_nfc_service(svc));
        (s, NfcServiceClient::new(ch))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_get_status_not_found_records_no_error_stats() {
        assert_locked_error_stats(None, async {
            let (_s, c) = one_shot_nfc(|r| {
                if let actor_framework::ResourceRequest::Get { respond_to, .. } = r {
                    let _ = respond_to.send(Ok(None));
                }
            });
            assert!(c.get_status(&GetStatusRequest { chip_id: 99, ..Default::default() }).is_err());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_nfc_set_power_not_found_records_no_error_stats() {
        assert_locked_error_stats(None, async {
            let (_s, c) = one_shot_nfc(|r| {
                if let actor_framework::ResourceRequest::Update { id, respond_to, .. } = r {
                    let e = nfc_actor::NfcError::Chip(netsim_model::ChipError::ChipNotFound(id));
                    let _ = respond_to.send(Err(e));
                }
            });
            let req = SetPowerRequest { chip_id: 99, power_on: true, ..Default::default() };
            assert!(c.set_power(&req).is_err());
        })
        .await;
    }
}
