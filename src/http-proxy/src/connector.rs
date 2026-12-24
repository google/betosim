// Copyright 2024 The Android Open Source Project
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

use std::{fmt, net::SocketAddr};

use base64::{Engine as _, engine::general_purpose};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

use crate::{Error, ProxyBridgeGuard, Result, rewriter};

const HTTP_PORT: u16 = 80;
const HTTP_VERSION: &str = "1.1";
const HTTP_STATUS_OK: u16 = 200;
// Matches Squid's default reply_header_max_size (64 KiB) to bound memory on
// misbehaving proxies without rejecting large proxy responses.
const MAX_CONNECT_RESPONSE_BYTES: usize = 64 * 1024;
// Matches hyper-util's CONNECT tunnel header limit.
const MAX_CONNECT_HEADERS: usize = 100;
// Stack chunk size per peek/read_exact call while draining response headers.
const PEEK_BUF_SIZE: usize = 1024;

/// Establishes a TCP connection to a target address through an HTTP proxy.
///
/// The `Connector` handles the CONNECT request handshake with the proxy,
/// including optional Basic authentication.
#[derive(Clone)]
pub struct Connector {
    proxy_addr: SocketAddr,
    username: Option<String>,
    password: Option<String>,
}

impl fmt::Debug for Connector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector")
            .field("proxy_addr", &self.proxy_addr)
            .field("username", &self.username.as_ref().map(|_| "<redacted>"))
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Connector {
    /// Creates a new `Connector` with proxy address and optional authentication
    /// details
    pub fn new(proxy_addr: SocketAddr, username: Option<String>, password: Option<String>) -> Self {
        Connector { proxy_addr, username, password }
    }

    /// Parses a proxy URL string and builds a [`Connector`] directly without
    /// spawning a background runtime.
    ///
    /// Must be called from within a Tokio runtime because hostname resolution
    /// runs via `tokio::task::spawn_blocking`.
    ///
    /// # Errors
    /// - [`Error::MalformedConfigString`] if the proxy string is not valid URL syntax.
    /// - [`Error::InvalidPortNumber`] if the port is invalid or missing for a scheme without a
    ///   known default port.
    /// - [`Error::InvalidHost`] if the host is invalid or fails hostname resolution.
    /// - [`Error::IoError`] if the blocking hostname-resolution task fails to join.
    pub async fn from_proxy_str(proxy: &str) -> Result<Self> {
        let proxy = proxy.to_owned();
        let config =
            tokio::task::spawn_blocking(move || crate::util::ProxyConfig::from_string(&proxy))
                .await
                .map_err(|err| Error::IoError(std::io::Error::other(err)))??;
        Ok(config.into_connector())
    }

    /// Returns the proxy address.
    pub fn proxy_addr(&self) -> SocketAddr {
        self.proxy_addr
    }

    /// Returns the proxy authorization header if username is provided.
    ///
    /// If no password is provided, it defaults to an empty password per RFC
    /// 7617.
    pub(crate) fn auth_header(&self) -> Option<String> {
        let username = self.username.as_deref()?;
        let password = self.password.as_deref().unwrap_or_default();
        let encoded_auth = base64_encode(format!("{username}:{password}"));
        Some(format!("Proxy-Authorization: Basic {encoded_auth}\r\n"))
    }

    /// Establishes a TCP connection to the given address.
    ///
    /// If the address is on port 80, it will be rewritten to an absolute-form
    /// request. Otherwise, it will connect directly.
    pub async fn connect(&self, addr: SocketAddr) -> Result<TcpStream> {
        let (stream, guard) = self.connect_guarded(addr).await?;
        if let Some(guard) = guard {
            guard.detach();
        }
        Ok(stream)
    }

    /// Establishes a TCP connection to the given address, returning a
    /// [`ProxyBridgeGuard`] that aborts the port-80 header-rewriting bridge task
    /// when dropped.
    pub async fn connect_guarded(
        &self,
        addr: SocketAddr,
    ) -> Result<(TcpStream, Option<ProxyBridgeGuard>)> {
        if addr.port() == HTTP_PORT {
            let (stream, guard) = rewriter::connect_with_header_rewrite_guarded(
                self.proxy_addr(),
                self.auth_header(),
            )
            .await?;
            Ok((stream, Some(guard)))
        } else {
            Ok((self.connect_with_tunnel(addr).await?, None))
        }
    }

    /// Establishes a TCP connection to the given address through the proxy.
    async fn connect_with_tunnel(&self, addr: SocketAddr) -> Result<TcpStream> {
        let mut stream = TcpStream::connect(self.proxy_addr).await?;

        // Construct the CONNECT request
        let mut request = format!("CONNECT {addr} HTTP/{HTTP_VERSION}\r\n");

        // Authentication
        if let Some(auth_header) = self.auth_header() {
            // Add the header to the request
            request.push_str(&auth_header);
        }

        // Add the final CRLF
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await?;

        // Peek before consuming so early tunnel bytes after the blank line
        // remain unread in the socket.
        drain_connect_response(&mut stream, addr).await?;
        Ok(stream)
    }
}

/// Parses a buffered HTTP CONNECT response with `httparse`, returning the
/// header byte length once complete with HTTP 200, or `None` while partial.
fn parse_connect_response(buf: &[u8], addr: SocketAddr) -> Result<Option<usize>> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_CONNECT_HEADERS];
    let mut parsed = httparse::Response::new(&mut headers);
    let header_len = match parsed.parse(buf) {
        Ok(httparse::Status::Complete(len)) => len,
        Ok(httparse::Status::Partial) => return Ok(None),
        Err(err) => {
            return Err(Error::ConnectionError(
                addr,
                format!("Invalid proxy CONNECT response: {err}"),
            ));
        }
    };

    if parsed.code == Some(HTTP_STATUS_OK) {
        return Ok(Some(header_len));
    }
    let version = parsed.version.unwrap_or(1);
    let code = parsed.code.unwrap_or(0);
    let reason = parsed.reason.unwrap_or_default();
    let status = if reason.is_empty() {
        format!("HTTP/1.{version} {code}")
    } else {
        format!("HTTP/1.{version} {code} {reason}")
    };
    Err(Error::ConnectionError(addr, status))
}

async fn drain_connect_response(stream: &mut TcpStream, addr: SocketAddr) -> Result<()> {
    let mut response = Vec::new();
    let mut chunk = [0u8; PEEK_BUF_SIZE];

    loop {
        let n = stream.peek(&mut chunk).await?;
        if n == 0 {
            return Err(Error::ConnectionError(
                addr,
                "Unexpected EOF while reading proxy CONNECT response".to_string(),
            ));
        }

        let old_len = response.len();
        let peeked = chunk
            .get(..n)
            .ok_or_else(|| Error::ConnectionError(addr, "Invalid peek length".to_string()))?;
        response.extend_from_slice(peeked);

        let header_len = parse_connect_response(&response, addr)?;
        let consume_end = header_len.unwrap_or(response.len());
        if consume_end > MAX_CONNECT_RESPONSE_BYTES {
            return Err(Error::ConnectionError(
                addr,
                "Proxy CONNECT response headers exceeded limit".to_string(),
            ));
        }

        let consume_buf = consume_end
            .checked_sub(old_len)
            .and_then(|len| chunk.get_mut(..len))
            .ok_or_else(|| Error::ConnectionError(addr, "Invalid read length".to_string()))?;
        stream.read_exact(consume_buf).await?;

        if header_len.is_some() {
            return Ok(());
        }
    }
}

fn base64_encode(src: impl AsRef<[u8]>) -> String {
    general_purpose::STANDARD.encode(src)
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, BufReader},
        net::{TcpListener, lookup_host},
    };

    use super::*;

    fn basic_auth_header(credentials: &str) -> String {
        let encoded = general_purpose::STANDARD.encode(credentials);
        format!("Proxy-Authorization: Basic {encoded}\r\n")
    }

    #[tokio::test]
    async fn test_connect() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();

        let addr: SocketAddr = lookup_host("localhost:8000").await.unwrap().next().unwrap();

        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // Server expects a client greeting with no auth methods
            let expected_greeting = format!("CONNECT {} HTTP/1.1\r\n", &addr);

            let mut reader = BufReader::new(stream);
            let mut line = String::new();

            reader.read_line(&mut line).await.unwrap();

            assert_eq!(line, expected_greeting);

            // Server sends a response with no auth method selected
            let response = "HTTP/1.1 200 Connection established\r\n\r\n";
            let mut stream = reader.into_inner();
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Connector::new(proxy_addr, None, None);

        client.connect(addr).await.unwrap();

        handle.await.unwrap(); // Wait for the task to complete

        Ok(())
    }

    #[tokio::test]
    async fn test_connect_with_auth() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();

        let addr: SocketAddr = lookup_host("localhost:8000").await.unwrap().next().unwrap();

        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();

            // Server expects a client greeting with auth header
            let expected_auth = basic_auth_header("user:password");
            let expected_greeting = format!("CONNECT {addr} HTTP/1.1\r\n{expected_auth}\r\n");

            let mut buf = [0; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            let actual_greeting = String::from_utf8_lossy(&buf[..n]);

            assert_eq!(actual_greeting, expected_greeting);

            // Server sends a response
            let response = "HTTP/1.1 200 Connection established\r\n\r\n";

            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Connector::new(proxy_addr, Some("user".into()), Some("password".into()));

        client.connect(addr).await.unwrap();

        handle.await.unwrap(); // Wait for the task to complete

        Ok(())
    }

    #[test]
    fn test_proxy_base64_encode_success() {
        let input = b"hello world";
        let encoded = base64_encode(input);
        assert_eq!(encoded, "aGVsbG8gd29ybGQ=");
    }

    #[test]
    fn test_proxy_base64_encode_empty_input() {
        let input = b"";
        let encoded = base64_encode(input);
        assert_eq!(encoded, "");
    }

    #[tokio::test]
    async fn test_connect_with_port_80() {
        let (tx, rx) = tokio::sync::oneshot::channel();

        // Mock server that receives the rewritten request
        let server_task = tokio::spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 1024];
            let n = stream.read(&mut buffer).await.unwrap();
            String::from_utf8_lossy(&buffer[..n]).to_string()
        });

        let proxy_addr = rx.await.unwrap();
        let connector = Connector::new(proxy_addr, None, None);

        // This is the address we want to connect to, which is on port 80.
        let target_addr: SocketAddr = "127.0.0.1:80".parse().unwrap();

        // The client stream that our test will write to.
        let mut client_stream = connector.connect(target_addr).await.unwrap();

        // The client writes a simple HTTP request to the stream.
        let request = "GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
        client_stream.write_all(request.as_bytes()).await.unwrap();

        // The mock server should receive the rewritten request.
        let received_request = server_task.await.unwrap();
        let expected_request = "GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n";
        assert_eq!(received_request, expected_request);
    }

    #[test]
    fn test_proxy_addr() {
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let connector = Connector::new(addr, None, None);
        assert_eq!(connector.proxy_addr(), addr);
    }

    #[test]
    fn test_auth_header_with_empty_password() {
        let connector = Connector::new(
            "127.0.0.1:8080".parse().unwrap(),
            Some("user".into()),
            Some(String::new()),
        );
        assert_eq!(connector.auth_header(), Some(basic_auth_header("user:")));
    }

    #[tokio::test]
    async fn test_connect_with_percent_encoded_auth() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let addr: SocketAddr = lookup_host("localhost:8000").await.unwrap().next().unwrap();

        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let expected_auth = basic_auth_header("user:pass/word");
            let expected_greeting = format!("CONNECT {addr} HTTP/1.1\r\n{expected_auth}\r\n");
            let mut buf = [0; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            let actual_greeting = String::from_utf8_lossy(&buf[..n]);
            assert_eq!(actual_greeting, expected_greeting);
            let response = "HTTP/1.1 200 Connection established\r\n\r\n";
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Connector::new(proxy_addr, Some("user".into()), Some("pass/word".into()));
        client.connect(addr).await.unwrap();
        handle.await.unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn test_connect_with_empty_password_auth() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let addr: SocketAddr = lookup_host("localhost:8000").await.unwrap().next().unwrap();

        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let expected_auth = basic_auth_header("user:");
            let expected_greeting = format!("CONNECT {addr} HTTP/1.1\r\n{expected_auth}\r\n");
            let mut buf = [0; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            let actual_greeting = String::from_utf8_lossy(&buf[..n]);
            assert_eq!(actual_greeting, expected_greeting);
            let response = "HTTP/1.1 200 Connection established\r\n\r\n";
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Connector::new(proxy_addr, Some("user".into()), Some("".into()));
        client.connect(addr).await.unwrap();
        handle.await.unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn test_connect_rejected_with_407() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let addr: SocketAddr = lookup_host("localhost:8000").await.unwrap().next().unwrap();

        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            let _ = stream.read(&mut buf).await.unwrap();
            let response = "HTTP/1.1 407 Proxy Authentication Required\r\n\r\n";
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Connector::new(proxy_addr, Some("user".into()), Some("wrongpass".into()));
        let res = client.connect(addr).await;
        assert!(res.is_err());
        handle.await.unwrap();
        Ok(())
    }

    #[test]
    fn test_auth_header_bare_username_defaults_to_empty_password() {
        let client = Connector::new("127.0.0.1:8080".parse().unwrap(), Some("user".into()), None);
        assert_eq!(client.auth_header(), Some(basic_auth_header("user:")));
    }

    #[tokio::test]
    async fn test_connect_with_bare_username() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let addr: SocketAddr = lookup_host("localhost:8000").await.unwrap().next().unwrap();

        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let expected_auth = basic_auth_header("user:");
            let expected_greeting = format!("CONNECT {addr} HTTP/1.1\r\n{expected_auth}\r\n");
            let mut buf = [0; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            let actual_greeting = String::from_utf8_lossy(&buf[..n]);
            assert_eq!(actual_greeting, expected_greeting);
            let response = "HTTP/1.1 200 Connection established\r\n\r\n";
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Connector::new(proxy_addr, Some("user".into()), None);
        client.connect(addr).await.unwrap();
        handle.await.unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn test_connect_with_percent_decoded_auth_end_to_end() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let addr: SocketAddr = lookup_host("localhost:8000").await.unwrap().next().unwrap();

        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let expected_auth = basic_auth_header("user:pass/word");
            let expected_greeting = format!("CONNECT {addr} HTTP/1.1\r\n{expected_auth}\r\n");
            let mut buf = [0; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            let actual_greeting = String::from_utf8_lossy(&buf[..n]);
            assert_eq!(actual_greeting, expected_greeting);
            let response = "HTTP/1.1 200 Connection established\r\n\r\n";
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let client =
            crate::util::ProxyConfig::from_string(&format!("http://user:pass%2fword@{proxy_addr}"))
                .unwrap()
                .into_connector();
        client.connect(addr).await.unwrap();
        handle.await.unwrap();
        Ok(())
    }

    async fn connect_via_mock_proxy(
        target_addr: SocketAddr,
        response: Vec<u8>,
    ) -> (Result<TcpStream>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = stream.read(&mut req_buf).await.unwrap();
            if !response.is_empty() {
                let _ = stream.write_all(&response).await;
            }
        });

        let client = Connector::new(proxy_addr, None, None);
        (client.connect(target_addr).await, server)
    }

    #[tokio::test]
    async fn test_connect_drains_headers_and_preserves_early_tunnel_bytes() {
        let target_addr: SocketAddr = "192.0.2.1:443".parse().unwrap();
        // Pad so "\r\n\r" ends at PEEK_BUF_SIZE and "\nSPLIT-PAYLOAD" starts
        // on the next peek, deterministically exercising multi-peek framing.
        let split_prefix = b"HTTP/1.0 200 OK\r\nX-Pad: ";
        let split_pad_len = PEEK_BUF_SIZE - split_prefix.len() - b"\r\n\r".len();
        let multi_peek_split =
            [split_prefix.as_slice(), &vec![b'a'; split_pad_len], b"\r\n\r\nSPLIT-PAYLOAD"]
                .concat();
        let cases: [(&str, Vec<u8>, &[u8]); 3] = [
            (
                "coalesced headers and early banner",
                b"HTTP/1.1 200 Connection established\r\nProxy-Agent: test\r\n\r\nEARLY-BANNER"
                    .to_vec(),
                b"EARLY-BANNER",
            ),
            (
                "multi-peek split crlfcrlf boundary and early bytes",
                multi_peek_split,
                b"SPLIT-PAYLOAD",
            ),
            (
                "bare lf and reasonless 200 with early bytes",
                b"HTTP/1.1 200\nProxy-Agent: bare-lf\n\nLF-PAYLOAD".to_vec(),
                b"LF-PAYLOAD",
            ),
        ];

        for (label, response, expected) in cases {
            let (res, server) = connect_via_mock_proxy(target_addr, response).await;
            let mut stream = res.unwrap_or_else(|e| panic!("{label}: connect failed: {e}"));
            let mut received = Vec::new();
            stream.read_to_end(&mut received).await.unwrap();
            server.await.unwrap();
            assert_eq!(received.as_slice(), expected, "case: {label}");
        }
    }

    #[tokio::test]
    async fn test_connect_rejects_malformed_truncated_and_oversized_responses() {
        let target_addr: SocketAddr = "192.0.2.1:443".parse().unwrap();
        let oversized = [
            b"HTTP/1.1 200 OK\r\nX-Pad: ".as_slice(),
            &vec![b'X'; MAX_CONNECT_RESPONSE_BYTES],
            b"\r\n\r\n",
        ]
        .concat();
        let too_many_headers = [
            b"HTTP/1.1 200 OK\r\n".as_slice(),
            &"X: 1\r\n".repeat(MAX_CONNECT_HEADERS + 1).into_bytes(),
            b"\r\n",
        ]
        .concat();
        let cases: [(&str, Vec<u8>, &str); 8] = [
            (
                "non-200 with reason",
                b"HTTP/1.1 403 Forbidden\r\n\r\n".to_vec(),
                "HTTP/1.1 403 Forbidden",
            ),
            ("non-200 reasonless", b"HTTP/1.1 502\r\n\r\n".to_vec(), "HTTP/1.1 502"),
            (
                "non-200 prefix 2000",
                b"HTTP/1.1 2000 Weird\r\n\r\n".to_vec(),
                "Invalid proxy CONNECT response",
            ),
            (
                "non-http/1.x protocol",
                b"HTTP/2 200 OK\r\n\r\n".to_vec(),
                "Invalid proxy CONNECT response",
            ),
            (
                "truncated before blank line",
                b"HTTP/1.1 200 OK\r\nProxy-Agent: x\r\n".to_vec(),
                "Unexpected EOF",
            ),
            ("empty eof", Vec::new(), "Unexpected EOF"),
            ("oversized response headers", oversized, "exceeded limit"),
            ("too many headers", too_many_headers, "too many headers"),
        ];

        for (label, response, expected_detail) in cases {
            let (res, server) = connect_via_mock_proxy(target_addr, response).await;
            let err = res.expect_err(&format!("expected error for case: {label}"));
            server.await.unwrap();
            match err {
                Error::ConnectionError(err_addr, detail) => {
                    assert_eq!(err_addr, target_addr, "case: {label}");
                    assert!(
                        detail.contains(expected_detail),
                        "case {label}: expected '{expected_detail}' in '{detail}'"
                    );
                }
                other => panic!("case {label}: expected ConnectionError, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn test_from_proxy_str_parses_valid_url() {
        let connector = Connector::from_proxy_str("http://127.0.0.1:8080").await.expect("valid");
        assert_eq!(connector.proxy_addr(), "127.0.0.1:8080".parse().expect("addr"));
    }

    #[tokio::test]
    async fn test_from_proxy_str_rejects_invalid_url() {
        let cases: [(&str, &str, fn(&Error) -> bool); 3] = [
            ("malformed syntax", "http://", |err| matches!(err, Error::MalformedConfigString)),
            ("invalid port", "http://127.0.0.1:bad", |err| {
                matches!(err, Error::InvalidPortNumber(_))
            }),
            ("invalid host", "http://256.0.0.1:8080", |err| matches!(err, Error::InvalidHost(_))),
        ];
        for (label, input, matches_err) in cases {
            let err = Connector::from_proxy_str(input).await.expect_err(label);
            assert!(matches_err(&err), "{label}: {err:?}");
        }
    }

    #[test]
    fn test_connector_debug_redacts_credentials() {
        let connector = Connector::new(
            "127.0.0.1:8080".parse().unwrap(),
            Some("alice".into()),
            Some("s3cr3tPass".into()),
        );
        let debug_output = format!("{connector:?}");
        assert!(debug_output.contains("127.0.0.1:8080"), "debug output: {debug_output}");
        assert!(!debug_output.contains("alice"), "username leaked: {debug_output}");
        assert!(!debug_output.contains("s3cr3tPass"), "password leaked: {debug_output}");
    }
}
