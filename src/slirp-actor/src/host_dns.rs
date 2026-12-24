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
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use netsim_packets::{DnsFlags, DnsHeader};
use slirp::MAX_DNS_UDP_BYTES;
use tokio::{
    net::UdpSocket,
    time::{Instant, timeout},
};
use tracing::info;

/// Fallback upstream DNS server (Google Public DNS) when host DNS discovery returns none.
pub const DEFAULT_DNS_SERVER: IpAddr = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
// Stays below glibc/Android Bionic's 5 s stub timeout so a dead primary can
// fail over to a secondary server before the guest stub retries.
pub const UPSTREAM_DNS_TIMEOUT: Duration = Duration::from_secs(3);
const DNS_FLAG_RESPONSE_HI: u8 = DnsFlags::RESPONSE.to_be_bytes()[0];

fn is_matching_dns_reply(buf: &[u8], expected_id: [u8; 2]) -> bool {
    let Some(&[id0, id1, flags_hi]) = buf.first_chunk::<3>() else {
        return false;
    };
    [id0, id1] == expected_id && (flags_hi & DNS_FLAG_RESPONSE_HI) != 0
}

async fn recv_matching_dns_reply(socket: &UdpSocket, expected_id: [u8; 2]) -> Option<Vec<u8>> {
    // Read MAX_DNS_UDP_BYTES + 1 so oversized POSIX datagrams are dropped
    // instead of forwarded silently truncated.
    let mut buf = vec![0u8; MAX_DNS_UDP_BYTES + 1];
    let deadline = Instant::now() + UPSTREAM_DNS_TIMEOUT;
    while let Some(remaining) =
        deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
    {
        match timeout(remaining, socket.recv(&mut buf)).await {
            Ok(Ok(n)) => {
                let matching = n >= DnsHeader::LEN
                    && buf.get(..n).is_some_and(|raw| is_matching_dns_reply(raw, expected_id));
                if !matching {
                    continue;
                }
                if n <= MAX_DNS_UDP_BYTES {
                    buf.truncate(n);
                    return Some(buf);
                }
                return None;
            }
            Ok(Err(ref err)) if err.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
    None
}

async fn query_single_dns_server(
    server: SocketAddr,
    query: &[u8],
    expected_id: [u8; 2],
) -> Option<Vec<u8>> {
    let bind_addr = match server {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let socket = UdpSocket::bind(bind_addr).await.ok()?;
    socket.connect(server).await.ok()?;
    socket.send(query).await.ok()?;
    recv_matching_dns_reply(&socket, expected_id).await
}

/// Forwards a raw UDP DNS query sequentially across `servers` in host
/// preference order (respecting primary/split-horizon resolvers per
/// `resolv.conf(5)`), failing over on send/receive errors or timeout.
pub async fn forward_udp_dns(servers: &[SocketAddr], query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < DnsHeader::LEN {
        return None;
    }
    let &expected_id = query.first_chunk::<2>()?;
    for &server in servers {
        if let Some(reply) = query_single_dns_server(server, query, expected_id).await {
            return Some(reply);
        }
    }
    None
}

#[cfg(unix)]
pub async fn discover_host_dns_servers() -> Vec<IpAddr> {
    let paths = ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"];
    let mut servers = Vec::new();

    for path in paths {
        if let Ok(content) = tokio::fs::read_to_string(path).await {
            servers = parse_resolv_conf_content(&content);
            if !servers.is_empty() {
                break;
            }
        }
    }

    if servers.is_empty() {
        info!("No valid DNS servers found in resolv.conf; falling back to localhost");
        servers.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    } else {
        info!("Discovered host DNS servers: {servers:?}");
    }
    servers
}

#[cfg(windows)]
pub async fn discover_host_dns_servers() -> Vec<IpAddr> {
    tokio::task::spawn_blocking(discover_host_dns_servers_windows).await.unwrap_or_default()
}

#[cfg(windows)]
#[expect(unsafe_code, reason = "queries Windows host DNS via Win32 GetAdaptersAddresses FFI")]
fn discover_host_dns_servers_windows() -> Vec<IpAddr> {
    use core::mem::{MaybeUninit, offset_of};

    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
        NetworkManagement::{
            IpHelper::{
                GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
                IP_ADAPTER_ADDRESSES_LH,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6},
    };

    // 15 KB starting buffer and 3 attempts match Microsoft's GetAdaptersAddresses recommendation.
    const INITIAL_BUF_BYTES: usize = 15_000;
    // Caps the OS-reported `u32` size (enough for thousands of adapter records) so
    // `Vec::resize_with` cannot abort on a bogus multi-GiB allocation request.
    const MAX_BUF_BYTES: usize = 4 * 1024 * 1024;
    const MAX_ATTEMPTS: usize = 3;
    const FLAGS: u32 = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
    let entry_size = size_of::<IP_ADAPTER_ADDRESSES_LH>();

    let mut buf = vec![
        MaybeUninit::<IP_ADAPTER_ADDRESSES_LH>::uninit();
        INITIAL_BUF_BYTES.div_ceil(entry_size)
    ];
    let Some(mut buf_len) = buf.len().checked_mul(entry_size).and_then(|n| u32::try_from(n).ok())
    else {
        return Vec::new();
    };

    let mut ret = ERROR_BUFFER_OVERFLOW;
    for attempt in 0..MAX_ATTEMPTS {
        // SAFETY: `buf` is a valid, contiguous, `IP_ADAPTER_ADDRESSES_LH`-aligned
        // allocation of at least `buf_len` bytes. `GetAdaptersAddresses` writes at
        // most `buf_len` bytes and stores the required byte count in `buf_len` on
        // `ERROR_BUFFER_OVERFLOW`.
        ret = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                FLAGS,
                core::ptr::null(),
                buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                core::ptr::from_mut(&mut buf_len),
            )
        };
        if ret != ERROR_BUFFER_OVERFLOW || attempt + 1 == MAX_ATTEMPTS {
            break;
        }
        if buf_len == 0 || (buf_len as usize) > MAX_BUF_BYTES {
            return Vec::new();
        }
        buf.resize_with((buf_len as usize).div_ceil(entry_size), MaybeUninit::uninit);
        let Some(resized_len) =
            buf.len().checked_mul(entry_size).and_then(|n| u32::try_from(n).ok())
        else {
            return Vec::new();
        };
        buf_len = resized_len;
    }

    if ret != ERROR_SUCCESS || (buf_len as usize) < entry_size {
        if ret != ERROR_SUCCESS {
            tracing::warn!("GetAdaptersAddresses failed with error code {ret}");
        }
        return Vec::new();
    }

    let mut servers = Vec::new();
    let mut adapter = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !adapter.is_null() {
        // SAFETY: `ret == ERROR_SUCCESS`, `buf_len >= size_of::<IP_ADAPTER_ADDRESSES_LH>()`,
        // and `buf` is `IP_ADAPTER_ADDRESSES_LH`-aligned, so `adapter` points
        // to an OS-initialized, properly aligned node in the null-terminated
        // linked list.
        let (oper_status, mut dns_server, next_adapter) =
            unsafe { ((*adapter).OperStatus, (*adapter).FirstDnsServerAddress, (*adapter).Next) };

        if oper_status == IfOperStatusUp {
            while !dns_server.is_null() {
                // SAFETY: `dns_server` is checked non-null and points to an
                // OS-initialized `IP_ADAPTER_DNS_SERVER_ADDRESS_XP` inside `buf`.
                let (sockaddr, sockaddr_len, next_dns) = unsafe {
                    (
                        (*dns_server).Address.lpSockaddr,
                        (*dns_server).Address.iSockaddrLength,
                        (*dns_server).Next,
                    )
                };

                if !sockaddr.is_null()
                    && let Ok(len) = usize::try_from(sockaddr_len)
                    && len >= size_of::<SOCKADDR>()
                {
                    // SAFETY: Under `GetAdaptersAddresses`'s `ERROR_SUCCESS` contract,
                    // `sockaddr` is non-null and points into the live, unmutated `buf`
                    // allocation for `len` bytes (`>= size_of::<SOCKADDR>()`), with
                    // `sa_family` initialized by the OS; `read_unaligned` avoids alignment
                    // assumptions.
                    let family =
                        unsafe { core::ptr::read_unaligned(&raw const (*sockaddr).sa_family) };

                    let ip = if family == AF_INET && len >= size_of::<SOCKADDR_IN>() {
                        const {
                            assert!(
                                offset_of!(SOCKADDR_IN, sin_addr) + 4 <= size_of::<SOCKADDR_IN>()
                            );
                        }
                        // SAFETY: Under `ERROR_SUCCESS` with `family == AF_INET`, `sockaddr`
                        // points into `buf` for `len >= size_of::<SOCKADDR_IN>()` bytes (within
                        // `isize::MAX`) and the OS initializes the padding-free `#[repr(C)]`
                        // 4-byte `sin_addr`, so `ptr::add` stays in bounds and `read_unaligned`
                        // reads initialized bytes.
                        let ip_bytes = unsafe {
                            sockaddr
                                .cast::<u8>()
                                .add(offset_of!(SOCKADDR_IN, sin_addr))
                                .cast::<[u8; 4]>()
                                .read_unaligned()
                        };
                        Some(IpAddr::V4(Ipv4Addr::from(ip_bytes)))
                    } else if family == AF_INET6 && len >= size_of::<SOCKADDR_IN6>() {
                        const {
                            assert!(
                                offset_of!(SOCKADDR_IN6, sin6_addr) + 16
                                    <= size_of::<SOCKADDR_IN6>()
                            );
                        }
                        // SAFETY: Under `ERROR_SUCCESS` with `family == AF_INET6`, `sockaddr`
                        // points into `buf` for `len >= size_of::<SOCKADDR_IN6>()` bytes (within
                        // `isize::MAX`) and the OS initializes the padding-free `#[repr(C)]`
                        // 16-byte `sin6_addr`, so `ptr::add` stays in bounds and `read_unaligned`
                        // reads initialized bytes.
                        let ip_bytes = unsafe {
                            sockaddr
                                .cast::<u8>()
                                .add(offset_of!(SOCKADDR_IN6, sin6_addr))
                                .cast::<[u8; 16]>()
                                .read_unaligned()
                        };
                        Some(IpAddr::V6(Ipv6Addr::from(ip_bytes)))
                    } else {
                        None
                    };

                    if let Some(ip) = ip
                        && is_usable_windows_dns_ip(ip)
                        && !servers.contains(&ip)
                    {
                        servers.push(ip);
                    }
                }
                dns_server = next_dns;
            }
        }
        adapter = next_adapter;
    }

    if servers.is_empty() {
        info!(
            "No DNS servers discovered on Windows via GetAdaptersAddresses; using default fallback"
        );
    } else {
        info!("Discovered Windows host DNS servers: {servers:?}");
    }
    servers
}

#[cfg(any(windows, test))]
fn is_usable_windows_dns_ip(ip: IpAddr) -> bool {
    let canon = ip.to_canonical();
    if canon.is_unspecified() || canon.is_loopback() {
        return false;
    }
    match canon {
        IpAddr::V4(_) => true,
        // Drop link-local addresses (unconnectable once `sin6_scope_id` is discarded) and
        // the deprecated `fec0:0:0:ffff::/64` Windows site-local DNS placeholder prefix
        // (including `::1..=3` reported on adapters with IPv6 enabled and no IPv6 DNS).
        IpAddr::V6(v6) => {
            !v6.is_unicast_link_local() && v6.segments()[..4] != [0xfec0, 0x0000, 0x0000, 0xffff]
        }
    }
}

#[cfg(any(unix, test))]
fn parse_dns_ip(token: &str) -> Option<IpAddr> {
    let ip = match token.split_once('%') {
        Some((addr, zone)) if !zone.is_empty() => IpAddr::V6(addr.parse::<Ipv6Addr>().ok()?),
        Some(_) => return None,
        None => token.parse::<IpAddr>().ok()?,
    };
    let canon = ip.to_canonical();
    if canon.is_unspecified() {
        return None;
    }
    // Link-local IPv6 servers cannot be connected once their zone ID is dropped into `IpAddr`.
    if matches!(canon, IpAddr::V6(v6) if v6.is_unicast_link_local()) {
        return None;
    }
    Some(ip)
}

/// Parses resolv.conf format text into valid non-unspecified IP addresses
/// (preserving container and stub-resolver loopback entries).
#[cfg(any(unix, test))]
fn parse_resolv_conf_content(content: &str) -> Vec<IpAddr> {
    let mut servers = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with(['#', ';']) {
            continue;
        }
        let mut words = line.split_whitespace();
        if let (Some("nameserver"), Some(ip_token)) = (words.next(), words.next())
            && let Some(ip) = parse_dns_ip(ip_token)
            && !servers.contains(&ip)
        {
            servers.push(ip);
        }
    }
    servers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_resolv_conf_standard() {
        let resolv_conf = "
# Dynamic resolv.conf file for glibc resolver
nameserver 8.8.8.8
nameserver 2001:4860:4860::8888
search corp.example.com example.com
options edns0 trust-ad
";
        assert_eq!(
            parse_resolv_conf_content(resolv_conf),
            vec![
                IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
                IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)),
            ]
        );
    }

    #[test]
    fn test_parse_resolv_conf_rejects_link_local_ipv6_addresses() {
        let resolv_conf = "
; Link-local IPv6 resolvers require a scope ID and must be skipped
nameserver fe80::1%eth0
nameserver fe80::2%wlan0
nameserver fe80::3
nameserver 2001:db8::53
";
        assert_eq!(
            parse_resolv_conf_content(resolv_conf),
            vec![IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0x53))]
        );
    }

    #[test]
    fn test_is_usable_windows_dns_ip_filters_placeholders_and_link_local() {
        for rejected in [
            "0.0.0.0",
            "127.0.0.1",
            "::",
            "::1",
            "::ffff:0.0.0.0",
            "::ffff:127.0.0.1",
            "fe80::1",
            "fec0:0:0:ffff::1",
            "fec0:0:0:ffff::2",
            "fec0:0:0:ffff::3",
            "fec0:0:0:ffff::4",
        ] {
            let ip: IpAddr = rejected.parse().expect("valid ip");
            assert!(!is_usable_windows_dns_ip(ip), "{rejected} must be rejected");
        }
        for accepted in [
            "8.8.8.8",
            "192.0.2.53",
            "2001:4860:4860::8888",
            "fd00::53",
            "fec0::1",
            "fec0:0:0:fffe::1",
        ] {
            let ip: IpAddr = accepted.parse().expect("valid ip");
            assert!(is_usable_windows_dns_ip(ip), "{accepted} must be accepted");
        }
    }

    #[test]
    fn test_parse_resolv_conf_preserves_loopback_and_skips_unspecified() {
        let resolv_conf = "
nameserver 127.0.0.53
nameserver 127.0.0.1
nameserver ::1
nameserver 0.0.0.0
nameserver ::
nameserver 1.1.1.1
";
        assert_eq!(
            parse_resolv_conf_content(resolv_conf),
            vec![
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 53)),
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
            ]
        );
    }

    #[test]
    fn test_parse_resolv_conf_container_and_stub_resolvers() {
        let resolv_conf = "
nameserver 127.0.0.11
nameserver 127.0.0.53
nameserver 8.8.8.8
nameserver 2001:4860:4860::8888
";
        assert_eq!(
            parse_resolv_conf_content(resolv_conf),
            vec![
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 11)),
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 53)),
                IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
                IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)),
            ]
        );
    }

    #[test]
    fn test_parse_resolv_conf_ipv6_loopback_zone_and_dedup() {
        let resolv_conf = "
nameserver ::1%lo
nameserver 127.0.0.11
nameserver 8.8.8.8
nameserver 127.0.0.11
nameserver 8.8.8.8
";
        assert_eq!(
            parse_resolv_conf_content(resolv_conf),
            vec![
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 11)),
                IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            ]
        );
    }

    #[test]
    fn test_parse_resolv_conf_deduplication() {
        let resolv_conf = "
nameserver 8.8.8.8
nameserver 8.8.4.4
nameserver 8.8.8.8
";
        assert_eq!(
            parse_resolv_conf_content(resolv_conf),
            vec![IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), IpAddr::V4(Ipv4Addr::new(8, 8, 4, 4))]
        );
    }

    #[test]
    fn test_parse_resolv_conf_rejects_mapped_unspecified_and_invalid_zones() {
        let resolv_conf = "
nameserver ::ffff:0.0.0.0
nameserver ::ffff:0.0.0.0%eth0
nameserver ::%eth0
nameserver 8.8.8.8%eth0
nameserver 2001:db8::1%
nameserver 1.1.1.1
";
        assert_eq!(
            parse_resolv_conf_content(resolv_conf),
            vec![IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))]
        );
    }

    #[tokio::test]
    async fn test_discover_host_dns_servers_async() {
        let servers = discover_host_dns_servers().await;
        assert!(!servers.is_empty());
        assert!(servers.iter().all(|s| !s.is_unspecified()));
    }

    #[tokio::test]
    async fn forward_udp_dns_skips_mismatched_and_query_packets_until_matching_reply() {
        let server =
            UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("bind");
        let addr = server.local_addr().expect("addr");
        let matching_reply = vec![0xab, 0xcd, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        let expected = matching_reply.clone();
        let responder = tokio::spawn(async move {
            let mut req = [0u8; 64];
            let (_, peer) = server.recv_from(&mut req).await.expect("recv");
            let wrong_id_reply = [0x11, 0x22, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
            let query_bit_clear = [0xab, 0xcd, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
            server.send_to(&wrong_id_reply, peer).await.expect("send wrong id");
            server.send_to(&query_bit_clear, peer).await.expect("send qr=0");
            server.send_to(&matching_reply, peer).await.expect("send matching");
        });

        let query = [0xab, 0xcd, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        assert_eq!(forward_udp_dns(&[addr], &query).await, Some(expected));
        responder.await.expect("responder");
    }

    #[tokio::test]
    async fn forward_udp_dns_fails_over_from_oversized_primary_to_secondary() {
        let primary = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("p");
        let secondary =
            UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.expect("s");
        let primary_addr = primary.local_addr().expect("p addr");
        let secondary_addr = secondary.local_addr().expect("s addr");
        let ok_reply = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        let expected = ok_reply.clone();
        let p_task = tokio::spawn(async move {
            let mut req = [0u8; 64];
            let (_, peer) = primary.recv_from(&mut req).await.expect("p recv");
            let mut big = vec![0u8; MAX_DNS_UDP_BYTES + 64];
            big[..3].copy_from_slice(&[0x12, 0x34, 0x81]);
            primary.send_to(&big, peer).await.expect("p send");
        });
        let s_task = tokio::spawn(async move {
            let mut req = [0u8; 64];
            let (_, peer) = secondary.recv_from(&mut req).await.expect("s recv");
            secondary.send_to(&ok_reply, peer).await.expect("s send");
        });

        let query = [0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        assert_eq!(forward_udp_dns(&[primary_addr, secondary_addr], &query).await, Some(expected));
        p_task.await.expect("primary");
        s_task.await.expect("secondary");
    }
}
