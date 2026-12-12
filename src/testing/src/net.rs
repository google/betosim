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
    io,
    net::{Ipv4Addr, SocketAddr},
};

use tokio::net::TcpSocket;
#[cfg(target_os = "macos")]
use tokio::net::TcpStream;

/// Reserves an unlistening IPv4 loopback TCP address until dropped.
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
/// occupied, macOS briefly listens, accepts one loopback guard stream pair, and
/// drops the listener while holding that pair open.
#[derive(Debug)]
#[must_use]
pub struct ReservedClosedPort {
    addr: SocketAddr,
    #[cfg(not(target_os = "macos"))]
    _socket: TcpSocket,
    #[cfg(target_os = "macos")]
    _guard_client: TcpStream,
    #[cfg(target_os = "macos")]
    _guard_server: TcpStream,
}

impl ReservedClosedPort {
    /// Binds and reserves an ephemeral IPv4 loopback port with no listener.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if creating or binding the loopback socket fails,
    /// or (on macOS) if listening or establishing the internal guard connection
    /// fails.
    #[cfg_attr(not(target_os = "macos"), allow(clippy::unused_async))]
    pub async fn try_new() -> io::Result<Self> {
        let reserved = TcpSocket::new_v4()?;
        reserved.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        let addr = reserved.local_addr()?;

        #[cfg(target_os = "macos")]
        {
            let listener = reserved.listen(1)?;
            let (guard_client, (guard_server, _)) =
                tokio::try_join!(TcpStream::connect(addr), listener.accept())?;
            drop(listener);
            Ok(Self { addr, _guard_client: guard_client, _guard_server: guard_server })
        }

        #[cfg(not(target_os = "macos"))]
        Ok(Self { addr, _socket: reserved })
    }

    /// Returns the reserved unlistening loopback socket address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::{net::TcpStream, time::timeout};

    use super::*;

    #[tokio::test]
    async fn test_reserved_closed_port_refuses_connections() {
        const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
        let port = ReservedClosedPort::try_new().await.expect("reserve closed port");
        let err = timeout(CONNECT_TIMEOUT, TcpStream::connect(port.addr()))
            .await
            .expect("connect should fail promptly")
            .expect_err("reserved port must refuse connections");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[tokio::test]
    async fn test_reserved_closed_port_blocks_rebind_while_held() {
        let port = ReservedClosedPort::try_new().await.expect("reserve closed port");
        let rebind = TcpSocket::new_v4().expect("create rebind socket");
        let err = rebind.bind(port.addr()).expect_err("reserved port must block rebind");
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_reserved_closed_port_blocks_reuseaddr_rebind_on_linux() {
        let port = ReservedClosedPort::try_new().await.expect("reserve closed port");
        let reuse_rebind = TcpSocket::new_v4().expect("create reuseaddr rebind socket");
        reuse_rebind.set_reuseaddr(true).expect("enable SO_REUSEADDR");
        let err = reuse_rebind
            .bind(port.addr())
            .expect_err("reserved port must block SO_REUSEADDR rebind on Linux");
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }
}
