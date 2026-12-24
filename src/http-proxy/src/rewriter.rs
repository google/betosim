// Copyright 2025 The Android Open Source Project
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

//! Rewrites origin-form HTTP/1.x requests to absolute-form for port-80 proxies
//! using `httparse` instead of ad-hoc line splitting.

use std::{io, net::SocketAddr, time::Duration};

use http::{header::HOST, uri::Authority};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tracing::warn;
use url::Host;

use crate::{Error, Result};

// Matches Squid's default request_header_max_size and `connector.rs`'s CONNECT limit.
const MAX_REQUEST_HEADER_BYTES: usize = 64 * 1024;
// Matches `hyper`'s HTTP/1 header limit and `connector.rs`'s `MAX_CONNECT_HEADERS`.
const MAX_REQUEST_HEADERS: usize = 100;
const MAX_ERROR_PREVIEW_BYTES: usize = 256;

fn first_line_lossy(buf: &[u8]) -> String {
    let first = buf.split(|&b| b == b'\n').next().unwrap_or_default();
    let preview = first.get(..first.len().min(MAX_ERROR_PREVIEW_BYTES)).unwrap_or(first);
    String::from_utf8_lossy(preview).trim_end_matches('\r').to_owned()
}

impl Error {
    fn invalid_host(msg: &str) -> Self {
        Self::InvalidHost(Box::new(io::Error::new(io::ErrorKind::InvalidData, msg)))
    }
}

fn split_host_port(raw: &str) -> Option<(&str, Option<&str>)> {
    if let Some(rest_after_open) = raw.strip_prefix('[') {
        let close = rest_after_open.find(']')?;
        let (host, rest) = raw.split_at_checked(close + 2)?;
        return if rest.is_empty() {
            Some((host, None))
        } else {
            Some((host, Some(rest.strip_prefix(':')?)))
        };
    }
    Some(match raw.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (raw, None),
    })
}

fn parse_host_header<'a>(headers: &[httparse::Header<'a>]) -> Result<Option<&'a str>> {
    let mut hosts = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(HOST.as_str()));
    let Some(header) = hosts.next() else {
        return Ok(None);
    };
    if hosts.next().is_some() {
        return Err(Error::invalid_host("Duplicate Host header"));
    }
    // RFC 9110 §5.6.3: HTTP optional whitespace is strictly SP and HTAB.
    let raw = std::str::from_utf8(header.value)
        .map_err(|err| Error::InvalidHost(Box::new(err)))?
        .trim_matches([' ', '\t']);
    if raw.is_empty() {
        return Ok(None);
    }
    if !raw.is_ascii() {
        return Err(Error::invalid_host("Host header must be ASCII"));
    }
    // `Authority` alone admits empty hosts/ports, userinfo, and malformed brackets,
    // while `Host::parse` alone admits non-RFC-3986 chars like `{}` and `"`.
    raw.parse::<Authority>().map_err(|err| Error::InvalidHost(Box::new(err)))?;
    let (host, port) =
        split_host_port(raw).ok_or_else(|| Error::invalid_host("Malformed Host authority"))?;
    Host::parse(host).map_err(|err| Error::InvalidHost(Box::new(err)))?;
    if let Some(port) = port
        && (!port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err())
    {
        return Err(Error::invalid_host("Invalid Host port"));
    }
    Ok(Some(raw))
}

fn has_only_crlf_line_endings(head: &[u8]) -> bool {
    head.split_inclusive(|&b| b == b'\n').all(|line| line.ends_with(b"\r\n"))
}

/// Reads an HTTP/1.x request head using `httparse`, rewrites origin-form targets
/// to absolute-form when a non-empty `Host` header is present, and returns
/// `(rewritten_head, trailing_body_bytes)`.
async fn rewrite_request_head<R: AsyncRead + Unpin>(
    reader: &mut R,
    auth_header: Option<&str>,
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];

    let (head_len, rewritten_line) = loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_REQUEST_HEADERS];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf) {
            Ok(httparse::Status::Complete(len)) => {
                let host = parse_host_header(req.headers)?;
                let rewritten = match (host, req.method, req.path, req.version) {
                    (Some(host), Some(method), Some(path), Some(ver)) if path.starts_with('/') => {
                        Some(format!("{method} http://{host}{path} HTTP/1.{ver}\r\n"))
                    }
                    (None, _, _, _) => {
                        warn!(
                            "No valid Host header found; passing HTTP request through without rewrite."
                        );
                        None
                    }
                    _ => None,
                };
                break (len, rewritten);
            }
            Ok(httparse::Status::Partial) => {
                let to_read = MAX_REQUEST_HEADER_BYTES.saturating_sub(buf.len()).min(chunk.len());
                let slot_opt = if to_read > 0 { chunk.get_mut(..to_read) } else { None };
                let Some(slot) = slot_opt else {
                    return Err(Error::HeaderTooLarge { max: MAX_REQUEST_HEADER_BYTES });
                };
                let n = reader.read(slot).await?;
                if n == 0 {
                    if buf.is_empty() {
                        return Ok(None);
                    }
                    return Err(Error::MalformedRequestLine(first_line_lossy(&buf)));
                }
                if let Some(slice) = chunk.get(..n) {
                    buf.extend_from_slice(slice);
                }
            }
            Err(err) => {
                return Err(Error::MalformedRequestLine(format!(
                    "{err}: {}",
                    first_line_lossy(&buf)
                )));
            }
        }
    };

    let head_bytes = buf.get(..head_len).unwrap_or_default();
    let trailing = buf.get(head_len..).unwrap_or_default().to_vec();

    let head_parts = if has_only_crlf_line_endings(head_bytes) && !head_bytes.starts_with(b"\r\n") {
        head_bytes.iter().position(|&b| b == b'\n').and_then(|first_lf| {
            let (line, rest) = head_bytes.split_at_checked(first_lf + 1)?;
            Some((line, rest.strip_suffix(b"\r\n")?))
        })
    } else {
        None
    };
    let Some((request_line, raw_headers_without_end)) = head_parts else {
        return Err(Error::MalformedRequestLine(first_line_lossy(head_bytes)));
    };

    let first_line = rewritten_line.as_deref().map_or(request_line, str::as_bytes);
    let out =
        [first_line, raw_headers_without_end, auth_header.unwrap_or_default().as_bytes(), b"\r\n"]
            .concat();

    Ok(Some((out, trailing)))
}

/// Aborts the port-80 header-rewriting bridge task when dropped so closing a
/// proxied flow cannot leave the bridge pinned open by a silent proxy.
#[must_use]
#[derive(Debug)]
pub struct ProxyBridgeGuard(Option<JoinHandle<()>>);

impl ProxyBridgeGuard {
    pub(super) fn detach(mut self) {
        let _ = self.0.take();
    }

    /// Waits up to `max_wait` for the bridge task to finish draining; dropping
    /// the guard aborts the task if the deadline expires or this future is
    /// canceled.
    pub async fn finish_or_abort(mut self, max_wait: Duration) {
        let Some(handle) = self.0.as_mut() else {
            return;
        };
        let _ = tokio::time::timeout(max_wait, handle).await;
    }
}

impl Drop for ProxyBridgeGuard {
    fn drop(&mut self) {
        let handle = self.0.take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

fn spawn_rewrite_bridge(
    mut destination_stream: TcpStream,
    listener: TcpListener,
    auth_header: Option<String>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let task_logic = async {
            let (mut pipe_server_stream, _client_addr) = listener.accept().await?;
            let Some((new_header, trailing)) =
                rewrite_request_head(&mut pipe_server_stream, auth_header.as_deref()).await?
            else {
                return Ok::<_, Error>(());
            };
            destination_stream.write_all(&new_header).await?;
            if !trailing.is_empty() {
                destination_stream.write_all(&trailing).await?;
            }
            tokio::io::copy_bidirectional(&mut pipe_server_stream, &mut destination_stream).await?;
            Ok::<_, Error>(())
        };

        if let Err(error) = task_logic.await {
            warn!(%error, "Proxy bridge task failed");
        }
    })
}

pub async fn connect_with_header_rewrite_guarded(
    proxy_addr: SocketAddr,
    auth_header: Option<String>,
) -> Result<(TcpStream, ProxyBridgeGuard)> {
    let destination_stream = TcpStream::connect(proxy_addr).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let pipe_addr = listener.local_addr()?;

    let guard =
        ProxyBridgeGuard(Some(spawn_rewrite_bridge(destination_stream, listener, auth_header)));
    let pipe_client_stream = TcpStream::connect(pipe_addr).await?;
    Ok((pipe_client_stream, guard))
}

#[cfg(test)]
async fn connect_with_header_rewrite(
    proxy_addr: SocketAddr,
    auth_header: Option<String>,
) -> Result<TcpStream> {
    let (stream, guard) = connect_with_header_rewrite_guarded(proxy_addr, auth_header).await?;
    guard.detach();
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use base64::{Engine as _, engine::general_purpose};
    use netsim_testing::ReservedClosedPort;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        sync::oneshot,
        time::timeout,
    };

    use super::*;
    use crate::Connector;

    fn basic_auth_header(credentials: &str) -> String {
        let encoded = general_purpose::STANDARD.encode(credentials);
        format!("Proxy-Authorization: Basic {encoded}\r\n")
    }

    async fn rewrite_str(raw: &[u8], auth: Option<&str>) -> Result<String> {
        let mut cursor = raw;
        let (head, trailing) =
            rewrite_request_head(&mut cursor, auth).await?.expect("non-empty request");
        let combined = [head, trailing].concat();
        Ok(String::from_utf8(combined).expect("utf8"))
    }

    #[tokio::test]
    async fn test_rewrite_origin_form_with_host() {
        assert_eq!(
            rewrite_str(
                b"GET /path/to/page.html HTTP/1.1\r\nHost: example.com\r\nUser-Agent: test\r\n\r\n",
                None
            )
            .await
            .expect("ok"),
            "GET http://example.com/path/to/page.html HTTP/1.1\r\nHost: example.com\r\nUser-Agent: test\r\n\r\n"
        );
    }

    #[tokio::test]
    async fn test_rewrite_case_insensitive_host_header() {
        assert_eq!(
            rewrite_str(b"GET / HTTP/1.1\r\nhOsT:  case-matters-not.com  \r\n\r\n", None)
                .await
                .expect("ok"),
            "GET http://case-matters-not.com/ HTTP/1.1\r\nhOsT:  case-matters-not.com  \r\n\r\n"
        );
    }

    #[tokio::test]
    async fn test_rewrite_passes_through_without_host() {
        assert_eq!(
            rewrite_str(b"GET /test HTTP/1.1\r\n\r\n", None).await.expect("ok"),
            "GET /test HTTP/1.1\r\n\r\n"
        );
    }

    #[tokio::test]
    async fn test_rewrite_passes_through_empty_host() {
        assert_eq!(
            rewrite_str(b"GET /path HTTP/1.1\r\nHost: \r\n\r\n", None).await.expect("ok"),
            "GET /path HTTP/1.1\r\nHost: \r\n\r\n"
        );
    }

    #[tokio::test]
    async fn test_rewrite_passes_through_non_origin_form() {
        let cases: [(&str, &str); 2] = [
            ("absolute form", "GET http://example.com/x HTTP/1.1\r\nHost: example.com\r\n\r\n"),
            ("asterisk form", "OPTIONS * HTTP/1.1\r\nHost: example.com\r\n\r\n"),
        ];
        for (label, raw) in cases {
            assert_eq!(rewrite_str(raw.as_bytes(), None).await.expect(label), raw, "{label}");
        }
    }

    #[tokio::test]
    async fn test_rewrite_malformed_request_line_errors() {
        let err = rewrite_str(b"GET /path\r\nHost: example.com\r\n\r\n", None)
            .await
            .expect_err("malformed");
        assert!(
            matches!(err, Error::MalformedRequestLine(ref line) if line.ends_with(": GET /path")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_rewrite_rejects_malformed_framing() {
        let auth = basic_auth_header("user:pass");
        let cases: [(&str, &[u8]); 6] = [
            ("bare lf terminator", b"GET / HTTP/1.1\r\nHost: a\r\n\n"),
            ("mixed lf request line", b"GET / HTTP/1.1\nHost: example.com\r\n\r\n"),
            ("all bare lf", b"GET / HTTP/1.1\nHost: example.com\n\n"),
            ("single leading crlf", b"\r\nGET / HTTP/1.1\r\nHost: example.com\r\n\r\n"),
            ("double leading crlf", b"\r\n\r\nGET / HTTP/1.1\r\nHost: example.com\r\n\r\n"),
            ("truncated eof", b"GET / HTTP/1.1\r\nHost: a\r\n"),
        ];
        for (label, raw) in cases {
            let err = rewrite_str(raw, Some(auth.as_str())).await.expect_err(label);
            assert!(matches!(err, Error::MalformedRequestLine(_)), "{label}: {err:?}");
        }
    }

    #[tokio::test]
    async fn test_rewrite_rejects_invalid_host_header() {
        let cases: [(&str, &[u8]); 18] = [
            ("whitespace", b"GET / HTTP/1.1\r\nHost: evil.com/x HTTP/1.1\r\n\r\n"),
            ("tab", b"GET / HTTP/1.1\r\nHost: evil.com\tx\r\n\r\n"),
            ("path", b"GET / HTTP/1.1\r\nHost: evil.com/path\r\n\r\n"),
            ("userinfo", b"GET / HTTP/1.1\r\nHost: user@evil.com\r\n\r\n"),
            ("non-utf8", b"GET / HTTP/1.1\r\nHost: \xff\r\n\r\n"),
            ("nbsp only", b"GET / HTTP/1.1\r\nHost: \xc2\xa0\r\n\r\n"),
            ("leading nbsp", b"GET / HTTP/1.1\r\nHost: \xc2\xa0example.com\r\n\r\n"),
            ("duplicate host", b"GET / HTTP/1.1\r\nHost: allowed.com\r\nHost: evil.com\r\n\r\n"),
            ("empty then host", b"GET / HTTP/1.1\r\nHost: \r\nHost: evil.com\r\n\r\n"),
            ("empty host with port", b"GET / HTTP/1.1\r\nHost: :80\r\n\r\n"),
            ("bare colon", b"GET / HTTP/1.1\r\nHost: :\r\n\r\n"),
            ("empty port", b"GET / HTTP/1.1\r\nHost: example.com:\r\n\r\n"),
            ("non-numeric port", b"GET / HTTP/1.1\r\nHost: example.com:notaport\r\n\r\n"),
            ("overflow port", b"GET / HTTP/1.1\r\nHost: example.com:99999\r\n\r\n"),
            ("signed port", b"GET / HTTP/1.1\r\nHost: example.com:+80\r\n\r\n"),
            ("empty brackets", b"GET / HTTP/1.1\r\nHost: []\r\n\r\n"),
            ("trailing bracket junk", b"GET / HTTP/1.1\r\nHost: [::1]junk\r\n\r\n"),
            ("mid-host brackets", b"GET / HTTP/1.1\r\nHost: foo[bar]baz\r\n\r\n"),
        ];
        for (label, raw) in cases {
            let err = rewrite_str(raw, None).await.expect_err(label);
            assert!(matches!(err, Error::InvalidHost(_)), "{label}: {err:?}");
        }
    }

    #[tokio::test]
    async fn test_rewrite_accepts_valid_host_authorities() {
        let cases: [(&str, &[u8], &str); 4] = [
            ("ipv6 without port", b"GET / HTTP/1.1\r\nHost: [::1]\r\n\r\n", "[::1]"),
            ("ipv6 with port", b"GET / HTTP/1.1\r\nHost: [::1]:8080\r\n\r\n", "[::1]:8080"),
            ("ipv4 with port", b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n\r\n", "127.0.0.1:8080"),
            ("htab trimmed", b"GET / HTTP/1.1\r\nHost:\texample.com\t\r\n\r\n", "example.com"),
        ];
        for (label, raw, host) in cases {
            let got = rewrite_str(raw, None).await.expect(label);
            assert!(got.starts_with(&format!("GET http://{host}/ HTTP/1.1\r\n")), "{label}: {got}");
        }
    }

    fn padded_request(total_len: usize) -> Vec<u8> {
        let prefix = b"GET / HTTP/1.1\r\nHost: a\r\nX-Pad: ";
        let suffix = b"\r\n\r\n";
        let pad = vec![b'a'; total_len - prefix.len() - suffix.len()];
        [prefix.as_slice(), &pad, suffix.as_slice()].concat()
    }

    #[tokio::test]
    async fn test_rewrite_accepts_exact_header_limit_across_unaligned_reads() {
        let exact = padded_request(MAX_REQUEST_HEADER_BYTES);
        let (first, rest) = exact.split_at(1023);
        let mut reader = first.chain(rest);
        let (head, trailing) =
            rewrite_request_head(&mut reader, None).await.expect("exact limit").expect("req");
        assert_eq!(head.len(), MAX_REQUEST_HEADER_BYTES + "http://a".len());
        assert!(trailing.is_empty());
    }

    #[tokio::test]
    async fn test_rewrite_rejects_oversized_header_across_unaligned_reads() {
        let over = padded_request(MAX_REQUEST_HEADER_BYTES + 1);
        let (first, rest) = over.split_at(1023);
        let mut reader = first.chain(rest);
        let err = rewrite_request_head(&mut reader, None).await.expect_err("over limit");
        assert!(matches!(err, Error::HeaderTooLarge { max: MAX_REQUEST_HEADER_BYTES }));
    }

    #[tokio::test]
    async fn test_rewrite_with_proxy_auth_header() {
        let connector = Connector::new(
            "127.0.0.1:8080".parse().expect("addr"),
            Some("user".into()),
            Some("password".into()),
        );
        let result = rewrite_str(
            b"GET /path/to/page.html HTTP/1.1\r\nHost: example.com\r\nUser-Agent: test\r\n\r\n",
            connector.auth_header().as_deref(),
        )
        .await
        .expect("ok");
        let expected_auth = basic_auth_header("user:password");
        let expected = [
            "GET http://example.com/path/to/page.html HTTP/1.1\r\n",
            "Host: example.com\r\n",
            "User-Agent: test\r\n",
            &expected_auth,
            "\r\n",
        ]
        .concat();
        assert_eq!(result, expected);
    }

    async fn read_http_request(socket: &mut TcpStream) -> (String, Vec<u8>) {
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.expect("read_line") == 0 {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse().unwrap_or(0);
            }
            headers.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).await.expect("body");
        (headers, body)
    }

    #[tokio::test]
    async fn test_proxy_request_with_body() {
        let (tx, rx) = oneshot::channel::<SocketAddr>();
        let server_task = tokio::spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            tx.send(listener.local_addr().expect("addr")).expect("send");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let (headers, body) = read_http_request(&mut socket).await;
            socket.write_all(b"pong").await.expect("pong");
            format!("{headers}{}", String::from_utf8_lossy(&body))
        });

        let server_addr = rx.await.expect("addr");
        let mut proxy_stream = connect_with_header_rewrite(server_addr, None).await.expect("conn");
        proxy_stream
            .write_all(
                b"POST /resource HTTP/1.1\r\nHost: my-server.com\r\nContent-Length: 4\r\n\r\nbody",
            )
            .await
            .expect("write");

        let mut resp = [0u8; 4];
        proxy_stream.read_exact(&mut resp).await.expect("read resp");
        assert_eq!(&resp, b"pong");
        assert_eq!(
            server_task.await.expect("join"),
            "POST http://my-server.com/resource HTTP/1.1\r\nHost: my-server.com\r\nContent-Length: 4\r\n\r\nbody"
        );
    }

    #[tokio::test]
    async fn test_proxy_large_body() {
        let payload = vec![0x5a; 128 * 1024];
        let expected_len = payload.len();
        let (tx, rx) = oneshot::channel::<SocketAddr>();
        let server_task = tokio::spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            tx.send(listener.local_addr().expect("addr")).expect("send");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let (headers, body) = read_http_request(&mut socket).await;
            socket.write_all(b"ok").await.expect("ok");
            (headers, body)
        });

        let server_addr = rx.await.expect("addr");
        let mut proxy_stream = connect_with_header_rewrite(server_addr, None).await.expect("conn");
        let head = format!(
            "POST /upload HTTP/1.1\r\nHost: upload.example\r\nContent-Length: {expected_len}\r\n\r\n"
        );
        proxy_stream.write_all(head.as_bytes()).await.expect("write head");
        proxy_stream.write_all(&payload).await.expect("write body");

        let mut resp = [0u8; 2];
        proxy_stream.read_exact(&mut resp).await.expect("resp");
        assert_eq!(&resp, b"ok");
        let (headers, received_body) = server_task.await.expect("join");
        assert!(headers.starts_with("POST http://upload.example/upload HTTP/1.1\r\n"));
        assert_eq!(received_body, payload);
    }

    #[tokio::test]
    async fn test_client_sends_no_data() {
        let (tx, rx) = oneshot::channel::<SocketAddr>();
        let server_task = tokio::spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            tx.send(listener.local_addr().expect("addr")).expect("send");
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            socket.read_to_end(&mut buf).await.expect("read");
            buf
        });

        let server_addr = rx.await.expect("addr");
        let proxy_stream = connect_with_header_rewrite(server_addr, None).await.expect("conn");
        drop(proxy_stream);

        let received =
            timeout(Duration::from_secs(2), server_task).await.expect("timeout").expect("join");
        assert!(received.is_empty());
    }

    struct SilentProxyFixture {
        guard: ProxyBridgeGuard,
        abort_handle: tokio::task::AbortHandle,
        release_tx: oneshot::Sender<()>,
        proxy_task: JoinHandle<Vec<u8>>,
    }

    async fn spawn_silent_proxy_bridge(host: &str) -> SilentProxyFixture {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy_addr = listener.local_addr().expect("addr");
        let (eof_tx, eof_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let proxy_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req = Vec::new();
            socket.read_to_end(&mut req).await.expect("read until client FIN");
            let _ = eof_tx.send(());
            let _ = release_rx.await;
            req
        });
        let (mut client, guard) =
            connect_with_header_rewrite_guarded(proxy_addr, None).await.expect("conn");
        let abort_handle = guard.0.as_ref().expect("handle").abort_handle();
        let req = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
        client.write_all(req.as_bytes()).await.expect("write");
        drop(client);
        timeout(Duration::from_secs(2), eof_rx).await.expect("proxy eof").expect("sent");
        SilentProxyFixture { guard, abort_handle, release_tx, proxy_task }
    }

    #[tokio::test]
    async fn test_dropping_bridge_guard_aborts_bridge_on_silent_proxy() {
        let fixture = spawn_silent_proxy_bridge("silent.example").await;
        assert!(
            !fixture.abort_handle.is_finished(),
            "bridge remains open while proxy holds write side"
        );

        drop(fixture.guard);
        timeout(Duration::from_secs(2), async {
            while !fixture.abort_handle.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("bridge task aborted on guard drop");

        drop(fixture.release_tx);
        let req = timeout(Duration::from_secs(2), fixture.proxy_task)
            .await
            .expect("proxy")
            .expect("join");
        assert!(req.starts_with(b"GET http://silent.example/ HTTP/1.1\r\n"));
    }

    #[tokio::test]
    async fn test_finish_or_abort_cancels_silent_proxy_after_deadline() {
        let fixture = spawn_silent_proxy_bridge("stalled.example").await;

        let mut finish = std::pin::pin!(fixture.guard.finish_or_abort(Duration::from_millis(50)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(finish.as_mut(), &mut cx).is_pending());
        assert!(
            !fixture.abort_handle.is_finished(),
            "bridge aborted before drain deadline elapsed"
        );

        timeout(Duration::from_secs(2), finish).await.expect("finish_or_abort returned");
        timeout(Duration::from_secs(2), async {
            while !fixture.abort_handle.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("bridge aborted after deadline");
        drop(fixture.release_tx);
        timeout(Duration::from_secs(2), fixture.proxy_task).await.expect("proxy").expect("join");
    }

    #[tokio::test]
    async fn test_error_on_unreachable_proxy() {
        let reserved_port = ReservedClosedPort::try_new().expect("closed port");
        let err = timeout(
            Duration::from_secs(5),
            connect_with_header_rewrite(reserved_port.addr(), None),
        )
        .await
        .expect("timeout")
        .expect_err("expected refusal");
        assert!(
            matches!(err, Error::IoError(e) if e.kind() == std::io::ErrorKind::ConnectionRefused)
        );
    }
}
