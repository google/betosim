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

//! # Network utilities for netsim TCP listeners.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tracing::{info, warn};

#[cfg(windows)]
const WSAEAFNOSUPPORT: i32 = 10047;
#[cfg(windows)]
const WSAEPROTONOSUPPORT: i32 = 10043;

/// Checks if an error indicates that an address family is unsupported on the
/// host environment.
pub fn is_addr_family_unsupported(err: &std::io::Error) -> bool {
    if matches!(err.kind(), std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::Unsupported)
    {
        return true;
    }
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT)) {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(WSAEAFNOSUPPORT | WSAEPROTONOSUPPORT)) {
        return true;
    }
    false
}

fn create_listener(domain: Domain, addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    if domain == Domain::IPV6 {
        let _ = socket.set_only_v6(true);
    }
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    let std_listener: std::net::TcpListener = socket.into();
    TcpListener::from_std(std_listener)
}

/// Binds a Tokio TCP listener to localhost on the given port in non-blocking
/// mode with `SO_REUSEADDR` enabled on non-Windows platforms.
///
/// Tries IPv4 loopback (`127.0.0.1:<port>`) first. If and only if IPv4 is
/// unsupported on the host (e.g. IPv6-only container environments), falls back
/// to IPv6 loopback (`[::1]:<port>`).
///
/// Fails fast on port conflicts (`ErrorKind::AddrInUse`).
pub fn bind_tcp_loopback(port: u16) -> std::io::Result<TcpListener> {
    bind_tcp_loopback_with_fn(port, create_listener)
}

fn bind_tcp_loopback_with_fn<F>(port: u16, mut bind_fn: F) -> std::io::Result<TcpListener>
where
    F: FnMut(Domain, SocketAddr) -> std::io::Result<TcpListener>,
{
    match bind_fn(Domain::IPV4, SocketAddr::from((Ipv4Addr::LOCALHOST, port))) {
        Ok(l) => Ok(l),
        Err(e) if is_addr_family_unsupported(&e) => {
            info!(error = %e, "IPv4 loopback unavailable on host, trying [::1]:{port}");
            bind_fn(Domain::IPV6, SocketAddr::from((Ipv6Addr::LOCALHOST, port)))
        }
        Err(e) => Err(e),
    }
}

/// Binds a TCP loopback listener on `requested_port`, falling back to an
/// OS-assigned ephemeral port (`0`) when `!is_explicit` and `requested_port`
/// fails with [`std::io::ErrorKind::AddrInUse`].
///
/// Returns `Ok(Some(listener))` on success, `Ok(None)` when `!is_explicit` and
/// binding fails (logging at info on `PermissionDenied` or warning otherwise),
/// or `Err(error)` when `is_explicit` and binding `requested_port` fails.
pub fn bind_tcp_loopback_with_ephemeral_fallback(
    requested_port: u16,
    is_explicit: bool,
    server_name: &str,
) -> std::io::Result<Option<TcpListener>> {
    bind_tcp_loopback_with_fallback_fn(requested_port, is_explicit, server_name, bind_tcp_loopback)
}

fn bind_tcp_loopback_with_fallback_fn<F>(
    requested_port: u16,
    is_explicit: bool,
    server_name: &str,
    mut bind_fn: F,
) -> std::io::Result<Option<TcpListener>>
where
    F: FnMut(u16) -> std::io::Result<TcpListener>,
{
    match bind_fn(requested_port) {
        Ok(listener) => Ok(Some(listener)),
        Err(error) if !is_explicit && error.kind() == std::io::ErrorKind::AddrInUse => {
            warn!(
                code = crate::err::Code::LoopbackPortInUseFallback as u32,
                %error,
                requested_port,
                "{server_name} port {requested_port} in use; falling back to ephemeral port 0"
            );
            match bind_fn(0) {
                Ok(listener) => Ok(Some(listener)),
                Err(fallback_error) => {
                    warn!(
                        code = crate::err::Code::LoopbackEphemeralBindFailed as u32,
                        %fallback_error,
                        "Failed to bind {server_name} on ephemeral port"
                    );
                    Ok(None)
                }
            }
        }
        Err(error) if is_explicit => Err(error),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            info!(
                %error,
                requested_port,
                "Skipping optional {server_name} on port {requested_port}: bind not permitted"
            );
            Ok(None)
        }
        Err(error) => {
            warn!(
                code = crate::err::Code::LoopbackServerBindFailed as u32,
                %error,
                "Failed to start {server_name}"
            );
            Ok(None)
        }
    }
}

/// Keeps an accepted loopback TCP connection open on non-Windows platforms so
/// the released listener port stays reserved against non-`SO_REUSEADDR` binds
/// until dropped.
#[cfg(all(not(windows), any(test, feature = "testing")))]
#[must_use = "Dropping the guard releases the reserved loopback port."]
#[derive(Debug)]
pub struct LoopbackPortGuard {
    _client_stream: std::net::TcpStream,
    _server_stream: std::net::TcpStream,
}

// Stays below the 128-entry backlog in `create_listener` and
// `CLOSED_PORT_LISTENER_BACKLOG` so polling probes cannot fill the queue and
// stall `connect()`, while allowing up to 5s for slow sandboxed subprocess
// spawns on macOS to release a duplicated fd.
#[cfg(any(test, all(feature = "testing", target_os = "macos")))]
const LISTENER_CLOSE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
#[cfg(any(test, all(feature = "testing", target_os = "macos")))]
const LISTENER_CLOSE_MAX_ATTEMPTS: usize = 100;
// Exceeds Windows' ~2s loopback RST delay so refused probes return
// `ConnectionRefused` instead of timing out.
#[cfg(any(test, all(feature = "testing", target_os = "macos")))]
const LOOPBACK_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(all(target_os = "macos", any(test, feature = "testing")))]
const CLOSED_PORT_LISTENER_BACKLOG: i32 = 128;

#[cfg(any(test, all(feature = "testing", target_os = "macos")))]
fn wait_until_listener_closed_sync(addr: SocketAddr) -> std::io::Result<()> {
    for _ in 0..LISTENER_CLOSE_MAX_ATTEMPTS {
        match std::net::TcpStream::connect_timeout(&addr, LOOPBACK_CONNECT_TIMEOUT) {
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => return Ok(()),
            Ok(_) => {}
            // Treat reset/aborted mid-handshake probes as still closing:
            // tearing down the last listener fd sends RST to queued children.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) => {}
            Err(err) => return Err(err),
        }
        std::thread::sleep(LISTENER_CLOSE_POLL_INTERVAL);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("loopback listener on {addr} remained open after dropping"),
    ))
}

#[cfg(any(test, all(feature = "testing", target_os = "macos")))]
async fn wait_until_listener_closed(addr: SocketAddr) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || wait_until_listener_closed_sync(addr))
        .await
        .map_err(std::io::Error::other)?
}

/// Releases a loopback TCP `listener` on non-Windows platforms while holding an
/// accepted connection open so its port stays reserved against
/// non-`SO_REUSEADDR` binds until the returned guard is dropped.
///
/// Pass a listener with an accept backlog larger than 100 (for example, one
/// returned by [`bind_tcp_loopback`], which listens with backlog 128). On
/// macOS, close polling issues up to 100 loopback `connect` probes, which can
/// fill a small backlog such as `listen(1)` and stall `connect()` on SYN
/// retransmits.
///
/// On Linux, shuts the listener down before dropping it so a sibling thread's
/// concurrent subprocess spawn cannot keep it in `TCP_LISTEN` until `execve`.
/// On macOS, where `shutdown` returns `ENOTCONN` for unconnected listeners and
/// `socket2` cannot pass `SOCK_CLOEXEC` atomically, polls `connect` until it
/// fails with [`std::io::ErrorKind::ConnectionRefused`] so any transient spawn
/// copy has closed.
///
/// On Windows, holding only an accepted stream pair does not block another
/// socket from binding the same port, so this helper is omitted there.
///
/// # Errors
///
/// Returns an `io::Error` if reading `local_addr`, establishing the loopback
/// guard connection, converting the guard streams into standard sockets, or (on
/// Linux) shutting down the listener fails. On macOS, also returns
/// [`std::io::ErrorKind::TimedOut`] if a duplicated listener descriptor keeps
/// the port open past the 5-second polling window, or propagates unexpected
/// probe `connect` or blocking-task join errors.
#[cfg(all(not(windows), any(test, feature = "testing")))]
pub async fn release_loopback_listener(
    listener: TcpListener,
) -> std::io::Result<(SocketAddr, LoopbackPortGuard)> {
    let addr = listener.local_addr()?;
    let (client_stream, (server_stream, _)) =
        tokio::try_join!(tokio::net::TcpStream::connect(addr), listener.accept())?;
    let guard = LoopbackPortGuard {
        _client_stream: client_stream.into_std()?,
        _server_stream: server_stream.into_std()?,
    };
    // Non-Linux platforms return `ENOTCONN` on `shutdown` for unconnected listeners.
    #[cfg(target_os = "linux")]
    socket2::SockRef::from(&listener).shutdown(std::net::Shutdown::Both)?;
    drop(listener);
    #[cfg(target_os = "macos")]
    wait_until_listener_closed(addr).await?;
    Ok((addr, guard))
}

// Allows ample retries if another parallel test already occupies the matching
// IPv6 loopback port chosen for an ephemeral IPv4 bind.
#[cfg(any(test, feature = "testing"))]
const DUAL_STACK_BIND_MAX_ATTEMPTS: usize = 32;

#[cfg(any(test, feature = "testing"))]
#[derive(Debug)]
struct ReservedLoopbackSocket {
    addr: SocketAddr,
    #[cfg(not(target_os = "macos"))]
    _socket: Socket,
    #[cfg(target_os = "macos")]
    _guard: LoopbackPortGuard,
}

#[cfg(any(test, feature = "testing"))]
impl ReservedLoopbackSocket {
    fn try_new(socket: Socket, addr: SocketAddr) -> std::io::Result<Self> {
        #[cfg(target_os = "macos")]
        {
            socket.listen(CLOSED_PORT_LISTENER_BACKLOG)?;
            let listener: std::net::TcpListener = socket.into();
            let client_stream =
                std::net::TcpStream::connect_timeout(&addr, LOOPBACK_CONNECT_TIMEOUT)?;
            let (server_stream, _) = listener.accept()?;
            let guard =
                LoopbackPortGuard { _client_stream: client_stream, _server_stream: server_stream };
            drop(listener);
            wait_until_listener_closed_sync(addr)?;
            Ok(Self { addr, _guard: guard })
        }

        #[cfg(not(target_os = "macos"))]
        Ok(Self { addr, _socket: socket })
    }
}

#[cfg(any(test, feature = "testing"))]
fn bind_unlistening(domain: Domain, addr: SocketAddr) -> std::io::Result<(Socket, SocketAddr)> {
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    if domain == Domain::IPV6 {
        let _ = socket.set_only_v6(true);
    }
    socket.set_reuse_address(false)?;
    socket.bind(&addr.into())?;
    let bound_addr = socket
        .local_addr()?
        .as_socket()
        .ok_or_else(|| std::io::Error::other("bound loopback socket has no IP address"))?;
    Ok((socket, bound_addr))
}

/// Reserves an unlistening loopback TCP port until dropped.
///
/// On non-macOS platforms (Linux and Windows), keeping the socket bound without
/// `SO_REUSEADDR` and without calling `listen` blocks parallel rebinds while
/// incoming connections fail with connection refused. (On Windows Winsock,
/// dropping the listener and holding only an accepted 4-tuple still allows
/// another socket without `SO_REUSEADDR` to bind the same address.)
///
/// On macOS, binding without calling `listen` leaves the socket in
/// `TCPS_CLOSED`, where XNU silently drops incoming `SYN` packets instead of
/// sending `RST`. To get an immediate `RST` while keeping the ephemeral port
/// occupied, macOS briefly listens with a 128-entry backlog, accepts one
/// loopback guard stream pair, drops the listener, and waits until `connect`
/// returns `ConnectionRefused` so any concurrent subprocess fd copy has closed.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug)]
#[must_use = "Dropping the guard releases the reserved loopback port."]
pub struct ReservedClosedPort {
    primary: ReservedLoopbackSocket,
    _secondary: Option<ReservedLoopbackSocket>,
}

#[cfg(any(test, feature = "testing"))]
impl ReservedClosedPort {
    /// Binds and reserves an ephemeral IPv4 loopback port with no listener.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if creating or binding the loopback socket fails,
    /// or (on macOS) if listening, establishing the guard connection, or
    /// waiting for listener teardown fails.
    pub fn try_new() -> std::io::Result<Self> {
        let (socket, addr) =
            bind_unlistening(Domain::IPV4, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        let primary = ReservedLoopbackSocket::try_new(socket, addr)?;
        Ok(Self { primary, _secondary: None })
    }

    /// Binds and reserves the same ephemeral loopback port on both `127.0.0.1`
    /// and `[::1]` with no listener.
    ///
    /// Use this when the code under test resolves `localhost` or probes both
    /// loopback address families. Falls back gracefully to a single family when
    /// IPv6 or IPv4 loopback is unsupported on the host.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if binding fails on the supported address families,
    /// if matching IPv4 and IPv6 ports collide with `AddrInUse` across all
    /// retry attempts, or (on macOS) if listening, establishing the guard
    /// connection, or waiting for listener teardown fails.
    pub fn try_new_dual_stack() -> std::io::Result<Self> {
        Self::try_new_dual_stack_with_bind_fn(bind_unlistening)
    }

    fn try_new_dual_stack_with_bind_fn<F>(mut bind_fn: F) -> std::io::Result<Self>
    where
        F: FnMut(Domain, SocketAddr) -> std::io::Result<(Socket, SocketAddr)>,
    {
        let mut last_addr_in_use = None;
        for _ in 0..DUAL_STACK_BIND_MAX_ATTEMPTS {
            let (v4_socket, v4_addr) =
                match bind_fn(Domain::IPV4, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))) {
                    Ok(bound) => bound,
                    Err(err) if is_addr_family_unsupported(&err) => {
                        let (v6_socket, v6_addr) =
                            bind_fn(Domain::IPV6, SocketAddr::from((Ipv6Addr::LOCALHOST, 0)))?;
                        let primary = ReservedLoopbackSocket::try_new(v6_socket, v6_addr)?;
                        return Ok(Self { primary, _secondary: None });
                    }
                    Err(err) => return Err(err),
                };
            let v6_target = SocketAddr::from((Ipv6Addr::LOCALHOST, v4_addr.port()));
            match bind_fn(Domain::IPV6, v6_target) {
                Ok((v6_socket, v6_addr)) => {
                    let primary = ReservedLoopbackSocket::try_new(v4_socket, v4_addr)?;
                    let secondary = ReservedLoopbackSocket::try_new(v6_socket, v6_addr)?;
                    return Ok(Self { primary, _secondary: Some(secondary) });
                }
                Err(err) if is_addr_family_unsupported(&err) => {
                    let primary = ReservedLoopbackSocket::try_new(v4_socket, v4_addr)?;
                    return Ok(Self { primary, _secondary: None });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                    last_addr_in_use = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_addr_in_use.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "failed to reserve matching IPv4 and IPv6 loopback ports",
            )
        }))
    }

    /// Returns the primary reserved unlistening loopback socket address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.primary.addr
    }

    /// Returns the reserved unlistening loopback TCP port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.primary.addr.port()
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn test_is_addr_family_unsupported_classification() {
        assert!(is_addr_family_unsupported(&std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "test"
        )));
        assert!(is_addr_family_unsupported(&std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "test"
        )));

        #[cfg(unix)]
        {
            assert!(is_addr_family_unsupported(&std::io::Error::from_raw_os_error(
                libc::EAFNOSUPPORT
            )));
            assert!(is_addr_family_unsupported(&std::io::Error::from_raw_os_error(
                libc::EPROTONOSUPPORT
            )));
            assert!(!is_addr_family_unsupported(&std::io::Error::from_raw_os_error(
                libc::EADDRINUSE
            )));
            assert!(!is_addr_family_unsupported(&std::io::Error::from_raw_os_error(
                libc::ECONNREFUSED
            )));
            assert!(!is_addr_family_unsupported(&std::io::Error::from_raw_os_error(libc::EMFILE)));
        }

        #[cfg(windows)]
        {
            assert!(is_addr_family_unsupported(&std::io::Error::from_raw_os_error(
                WSAEAFNOSUPPORT
            )));
            assert!(is_addr_family_unsupported(&std::io::Error::from_raw_os_error(
                WSAEPROTONOSUPPORT
            )));
            assert!(!is_addr_family_unsupported(&std::io::Error::from_raw_os_error(10048)));
            assert!(!is_addr_family_unsupported(&std::io::Error::from_raw_os_error(10061)));
        }

        // Ensure non-fallback errors return false
        assert!(!is_addr_family_unsupported(&std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "test"
        )));
        assert!(!is_addr_family_unsupported(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "test"
        )));
        assert!(!is_addr_family_unsupported(&std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "test"
        )));
    }

    #[tokio::test]
    async fn test_bind_tcp_loopback_ephemeral() {
        let listener = bind_tcp_loopback(0).expect("Failed to bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        assert!(port > 0);
    }

    #[tokio::test]
    async fn test_bind_tcp_loopback_conflict() {
        let _listener = bind_tcp_loopback(0).expect("Failed to bind ephemeral port");
        let port = _listener.local_addr().unwrap().port();
        // Second bind to the same fixed port should fail fast on AddrInUse
        let conflict = bind_tcp_loopback(port);
        assert!(conflict.is_err());
        assert_eq!(conflict.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn test_bind_tcp_loopback_reuseaddr() {
        let listener = bind_tcp_loopback(0).expect("Failed to bind ephemeral port");
        let (addr, _guard) =
            release_loopback_listener(listener).await.expect("Failed to release loopback listener");

        let rebound = bind_tcp_loopback(addr.port()).expect("Rebind with SO_REUSEADDR failed");
        assert_eq!(rebound.local_addr().unwrap().port(), addr.port());
        assert!(socket2::SockRef::from(&rebound).reuse_address().unwrap());
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn test_release_loopback_listener_refuses_new_connections() {
        let listener = bind_tcp_loopback(0).expect("Failed to bind ephemeral port");
        let (addr, _guard) =
            release_loopback_listener(listener).await.expect("Failed to release loopback listener");

        let err = tokio::net::TcpStream::connect(addr).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn test_release_loopback_listener_blocks_bind_without_reuseaddr() {
        let listener = bind_tcp_loopback(0).expect("Failed to bind ephemeral port");
        let (addr, _guard) =
            release_loopback_listener(listener).await.expect("Failed to release loopback listener");

        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
            .expect("Failed to create TCP socket");
        socket.set_reuse_address(false).expect("Failed to disable SO_REUSEADDR");
        let err = socket.bind(&addr.into()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    #[tokio::test]
    async fn test_wait_until_listener_closed_waits_for_duplicate_fd() {
        let listener = bind_tcp_loopback(0).expect("Failed to bind ephemeral port");
        let addr = listener.local_addr().unwrap();
        let std_listener = listener.into_std().unwrap();
        let duplicate = std_listener.try_clone().unwrap();
        let (probed_tx, probed_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            duplicate.set_nonblocking(false).unwrap();
            let _probe = duplicate.accept().unwrap();
            probed_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        drop(std_listener);

        let mut wait_task = tokio::spawn(wait_until_listener_closed(addr));
        tokio::select! {
            res = probed_rx => res.unwrap(),
            res = &mut wait_task => panic!("wait_until_listener_closed exited before probe: {res:?}"),
        }
        assert!(!wait_task.is_finished());

        release_tx.send(()).unwrap();
        tokio::task::spawn_blocking(move || holder.join().unwrap()).await.unwrap();
        wait_task.await.unwrap().expect("wait_until_listener_closed failed");
    }

    #[tokio::test]
    async fn test_bind_tcp_loopback_stream_roundtrip() {
        let listener = bind_tcp_loopback(0).expect("Failed to bind ephemeral port");
        let addr = listener.local_addr().unwrap();

        let client_task = tokio::spawn(async move {
            tokio::net::TcpStream::connect(addr).await.expect("Client failed to connect")
        });

        let (mut server_stream, _) = listener.accept().await.expect("Server failed to accept");
        let mut client_stream = client_task.await.expect("Client task panicked");

        client_stream.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        server_stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_bind_tcp_loopback_ephemeral_fallback_success() {
        let occupied = bind_tcp_loopback(0).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();

        let (table, _guard) = crate::util::netsim_logger::isolated_error_stats();
        let fallback =
            bind_tcp_loopback_with_ephemeral_fallback(occupied_port, false, "HCI socket server")
                .unwrap()
                .expect("Expected ephemeral fallback listener");
        let fallback_port = fallback.local_addr().unwrap().port();
        assert_ne!(fallback_port, 0);
        assert_ne!(fallback_port, occupied_port);
        assert_eq!(table.snapshot(), vec![(crate::err::Code::LoopbackPortInUseFallback as u32, 1)]);
    }

    #[tokio::test]
    async fn test_bind_tcp_loopback_explicit_port_in_use_error() {
        let occupied = bind_tcp_loopback(0).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();

        let explicit_err =
            bind_tcp_loopback_with_ephemeral_fallback(occupied_port, true, "HCI socket server")
                .unwrap_err();
        assert_eq!(explicit_err.kind(), std::io::ErrorKind::AddrInUse);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_bind_tcp_loopback_ipv6_fallback_skips_error_stats() {
        let fallback_listener = bind_tcp_loopback(0).unwrap();
        let expected_addr = fallback_listener.local_addr().unwrap();
        let mut fallback_listener = Some(fallback_listener);
        let mut attempted_v6_addr = None;

        let (table, _guard) = crate::util::netsim_logger::isolated_error_stats();
        let listener = bind_tcp_loopback_with_fn(6402, |domain, addr| match domain {
            Domain::IPV4 => {
                Err(std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "ipv4 unavailable"))
            }
            Domain::IPV6 => {
                attempted_v6_addr = Some(addr);
                Ok(fallback_listener.take().unwrap())
            }
            _ => Err(std::io::Error::other("unexpected domain")),
        })
        .unwrap();

        assert_eq!(attempted_v6_addr, Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 6402))));
        assert_eq!(listener.local_addr().unwrap(), expected_addr);
        let stats = table.snapshot();
        assert!(stats.is_empty(), "expected no error stats on IPv6 fallback, got {stats:?}");
    }

    #[test]
    fn test_bind_tcp_loopback_non_addr_in_use_records_server_bind_failed() {
        let (table, _guard) = crate::util::netsim_logger::isolated_error_stats();
        let result = bind_tcp_loopback_with_fallback_fn(6402, false, "HCI socket server", |_| {
            Err(std::io::Error::other("unexpected bind failure"))
        })
        .unwrap();
        assert!(result.is_none());
        assert_eq!(table.snapshot(), vec![(crate::err::Code::LoopbackServerBindFailed as u32, 1)]);
    }

    #[test]
    fn test_bind_tcp_loopback_permission_denied_optional_skips_error_stats() {
        let (table, _guard) = crate::util::netsim_logger::isolated_error_stats();
        let result = bind_tcp_loopback_with_fallback_fn(6402, false, "HCI socket server", |_| {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))
        })
        .unwrap();
        assert!(result.is_none());
        let stats = table.snapshot();
        assert!(
            stats.is_empty(),
            "expected no error stats on optional PermissionDenied, got {stats:?}"
        );
    }

    #[test]
    fn test_bind_tcp_loopback_explicit_permission_denied_returns_error() {
        let (table, _guard) = crate::util::netsim_logger::isolated_error_stats();
        let err = bind_tcp_loopback_with_fallback_fn(6402, true, "HCI socket server", |_| {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        let stats = table.snapshot();
        assert!(
            stats.is_empty(),
            "expected no error stats on explicit PermissionDenied, got {stats:?}"
        );
    }

    #[test]
    fn test_bind_tcp_loopback_ephemeral_retry_failure_records_ephemeral_bind_failed() {
        let (table, _guard) = crate::util::netsim_logger::isolated_error_stats();
        let result = bind_tcp_loopback_with_fallback_fn(6402, false, "HCI socket server", |port| {
            if port == 0 {
                Err(std::io::Error::other("ephemeral exhausted"))
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "in use"))
            }
        })
        .unwrap();
        assert!(result.is_none());
        assert_eq!(
            table.snapshot(),
            vec![
                (crate::err::Code::LoopbackEphemeralBindFailed as u32, 1),
                (crate::err::Code::LoopbackPortInUseFallback as u32, 1),
            ]
        );
    }

    #[test]
    fn test_reserved_closed_port_refuses_connections() {
        let port = ReservedClosedPort::try_new().expect("reserve closed port");
        let err = std::net::TcpStream::connect_timeout(&port.addr(), LOOPBACK_CONNECT_TIMEOUT)
            .expect_err("reserved port must refuse connections");
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn test_reserved_closed_port_blocks_rebind_while_held() {
        let port = ReservedClosedPort::try_new().expect("reserve closed port");
        let rebind = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))
            .expect("create rebind socket");
        let err = rebind.bind(&port.addr().into()).expect_err("reserved port must block rebind");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_reserved_closed_port_blocks_reuseaddr_rebind_on_linux() {
        let port = ReservedClosedPort::try_new().expect("reserve closed port");
        let reuse_rebind = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))
            .expect("create reuseaddr rebind socket");
        reuse_rebind.set_reuse_address(true).expect("enable SO_REUSEADDR");
        let err = reuse_rebind
            .bind(&port.addr().into())
            .expect_err("reserved port must block SO_REUSEADDR rebind on Linux");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    fn expected_secondary_loopback_addr(primary: SocketAddr) -> Option<SocketAddr> {
        let (other_domain, other_probe, other_addr) = if primary.is_ipv4() {
            (
                Domain::IPV6,
                SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, primary.port())),
            )
        } else {
            (
                Domain::IPV4,
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                SocketAddr::from((Ipv4Addr::LOCALHOST, primary.port())),
            )
        };
        match bind_unlistening(other_domain, other_probe) {
            Ok(_) => {
                assert!(
                    primary.is_ipv4(),
                    "dual-stack reservation must prefer IPv4 primary when IPv4 is supported"
                );
                Some(other_addr)
            }
            Err(err) => {
                assert!(
                    is_addr_family_unsupported(&err),
                    "unexpected error probing {other_probe}: {err}"
                );
                None
            }
        }
    }

    #[test]
    fn test_reserved_closed_port_dual_stack_refuses_bound_families() {
        let reserved =
            ReservedClosedPort::try_new_dual_stack().expect("reserve dual-stack closed port");
        let primary_err =
            std::net::TcpStream::connect_timeout(&reserved.addr(), LOOPBACK_CONNECT_TIMEOUT)
                .expect_err("primary loopback address must refuse connections");
        assert_eq!(primary_err.kind(), std::io::ErrorKind::ConnectionRefused);

        if let Some(secondary_addr) = expected_secondary_loopback_addr(reserved.addr()) {
            let secondary_err =
                std::net::TcpStream::connect_timeout(&secondary_addr, LOOPBACK_CONNECT_TIMEOUT)
                    .expect_err("secondary loopback address must refuse connections");
            assert_eq!(secondary_err.kind(), std::io::ErrorKind::ConnectionRefused);
        }
    }

    #[test]
    fn test_reserved_closed_port_dual_stack_blocks_rebind_on_bound_families() {
        let reserved =
            ReservedClosedPort::try_new_dual_stack().expect("reserve dual-stack closed port");
        let primary_err = bind_unlistening(Domain::for_address(reserved.addr()), reserved.addr())
            .expect_err("primary loopback address must block rebind");
        assert_eq!(primary_err.kind(), std::io::ErrorKind::AddrInUse);

        if let Some(secondary_addr) = expected_secondary_loopback_addr(reserved.addr()) {
            let secondary_err =
                bind_unlistening(Domain::for_address(secondary_addr), secondary_addr)
                    .expect_err("secondary loopback address must block rebind");
            assert_eq!(secondary_err.kind(), std::io::ErrorKind::AddrInUse);
        }
    }

    #[test]
    fn test_reserved_closed_port_dual_stack_retries_on_ipv6_addr_in_use() {
        let mut v4_ports = Vec::new();
        let mut v6_requested_ports = Vec::new();
        let mut secondary_addr = None;
        let reserved = ReservedClosedPort::try_new_dual_stack_with_bind_fn(|domain, addr| {
            if domain == Domain::IPV4 {
                let (socket, bound_addr) = bind_unlistening(domain, addr)?;
                v4_ports.push(bound_addr.port());
                return Ok((socket, bound_addr));
            }
            assert!(addr.is_ipv6(), "expected IPv6 probe address, got {addr}");
            v6_requested_ports.push(addr.port());
            if v6_requested_ports.len() == 1 {
                return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy"));
            }
            // Bind an IPv4 loopback socket so this test still runs on IPv4-only hosts.
            let (socket, bound_addr) =
                bind_unlistening(Domain::IPV4, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
            secondary_addr = Some(bound_addr);
            Ok((socket, bound_addr))
        })
        .expect("retry after IPv6 AddrInUse");
        assert_eq!(v6_requested_ports.len(), 2);
        assert_eq!(v6_requested_ports, v4_ports);
        assert_eq!(Some(&reserved.port()), v4_ports.last());
        let secondary_addr = secondary_addr.expect("second IPv6 attempt should bind");
        let secondary_err = bind_unlistening(Domain::IPV4, secondary_addr)
            .expect_err("reserved dual-stack guard must keep secondary socket bound");
        assert_eq!(secondary_err.kind(), std::io::ErrorKind::AddrInUse);
    }

    #[test]
    fn test_reserved_closed_port_dual_stack_falls_back_when_ipv6_unsupported() {
        let mut v6_attempts = 0;
        let reserved = ReservedClosedPort::try_new_dual_stack_with_bind_fn(|domain, addr| {
            if domain == Domain::IPV6 {
                v6_attempts += 1;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "ipv6 disabled",
                ));
            }
            bind_unlistening(domain, addr)
        })
        .expect("fall back to IPv4 when IPv6 is unsupported");
        assert_eq!(v6_attempts, 1);
        assert!(reserved.addr().is_ipv4());
        let primary_err = bind_unlistening(Domain::IPV4, reserved.addr())
            .expect_err("fallback IPv4 address must stay bound");
        assert_eq!(primary_err.kind(), std::io::ErrorKind::AddrInUse);
    }

    #[test]
    fn test_reserved_closed_port_dual_stack_falls_back_when_ipv4_unsupported() {
        let mut attempted_v6 = None;
        let mut fallback_addr = None;
        let reserved = ReservedClosedPort::try_new_dual_stack_with_bind_fn(|domain, addr| {
            if domain == Domain::IPV4 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "ipv4 disabled",
                ));
            }
            attempted_v6 = Some(addr);
            // Bind an IPv4 loopback socket so this test still runs on IPv4-only hosts.
            let (socket, bound_addr) =
                bind_unlistening(Domain::IPV4, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
            fallback_addr = Some(bound_addr);
            Ok((socket, bound_addr))
        })
        .expect("fall back to IPv6 when IPv4 is unsupported");
        assert_eq!(attempted_v6, Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))));
        assert_eq!(Some(reserved.addr()), fallback_addr);
    }
}
