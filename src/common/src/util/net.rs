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
    _client_stream: tokio::net::TcpStream,
    _server_stream: tokio::net::TcpStream,
}

// Stays below the 128-entry backlog in `create_listener` so polling probes
// cannot fill the queue and stall `connect()`, while allowing up to 5s for
// slow sandboxed subprocess spawns on macOS to release a duplicated fd.
#[cfg(any(test, all(feature = "testing", target_os = "macos")))]
const LISTENER_CLOSE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
#[cfg(any(test, all(feature = "testing", target_os = "macos")))]
const LISTENER_CLOSE_MAX_ATTEMPTS: usize = 100;

#[cfg(any(test, all(feature = "testing", target_os = "macos")))]
async fn wait_until_listener_closed(addr: SocketAddr) -> std::io::Result<()> {
    for _ in 0..LISTENER_CLOSE_MAX_ATTEMPTS {
        match tokio::net::TcpStream::connect(addr).await {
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
        tokio::task::spawn_blocking(|| std::thread::sleep(LISTENER_CLOSE_POLL_INTERVAL))
            .await
            .map_err(std::io::Error::other)?;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("loopback listener on {addr} remained open after dropping"),
    ))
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
/// guard connection, or (on Linux) shutting down the listener fails. On macOS,
/// also returns [`std::io::ErrorKind::TimedOut`] if a duplicated listener
/// descriptor keeps the port open past the 5-second polling window, or
/// propagates unexpected probe `connect` or blocking-task join errors.
#[cfg(all(not(windows), any(test, feature = "testing")))]
pub async fn release_loopback_listener(
    listener: TcpListener,
) -> std::io::Result<(SocketAddr, LoopbackPortGuard)> {
    let addr = listener.local_addr()?;
    let (client_stream, (server_stream, _)) =
        tokio::try_join!(tokio::net::TcpStream::connect(addr), listener.accept())?;
    // Non-Linux platforms return `ENOTCONN` on `shutdown` for unconnected listeners.
    #[cfg(target_os = "linux")]
    socket2::SockRef::from(&listener).shutdown(std::net::Shutdown::Both)?;
    drop(listener);
    #[cfg(target_os = "macos")]
    wait_until_listener_closed(addr).await?;
    Ok((addr, LoopbackPortGuard { _client_stream: client_stream, _server_stream: server_stream }))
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
}
