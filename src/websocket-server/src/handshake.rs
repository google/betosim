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

use std::fmt::Write as _;

use common::util::websocket::{
    HandshakeError, WEBSOCKET_VERSION, accept_key, validate_upgrade_request,
};
use http::{
    Response, StatusCode,
    header::{CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_VERSION, UPGRADE},
};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::error::ServerError;

pub fn handle_websocket_handshake(
    req: &httparse::Request,
) -> Result<Response<Vec<u8>>, ServerError> {
    let key = validate_upgrade_request(req.headers.iter().map(|h| (h.name, h.value)))?;
    let websocket_accept = accept_key(key);

    Ok(Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_ACCEPT, websocket_accept)
        .header(CONNECTION, "Upgrade")
        .body(Vec::new())?)
}

/// Builds an empty HTTP response with `Connection: close` for the given status code.
pub fn close_response(status: StatusCode) -> Result<Response<Vec<u8>>, ServerError> {
    Ok(Response::builder().status(status).header(CONNECTION, "close").body(Vec::new())?)
}

/// Builds an HTTP error response corresponding to a WebSocket handshake failure.
pub fn handshake_error_response(err: &HandshakeError) -> Result<Response<Vec<u8>>, ServerError> {
    match err {
        HandshakeError::UnsupportedVersion => {
            let mut resp = close_response(StatusCode::UPGRADE_REQUIRED)?;
            resp.headers_mut().insert(
                SEC_WEBSOCKET_VERSION,
                http::header::HeaderValue::from_static(WEBSOCKET_VERSION),
            );
            Ok(resp)
        }
        HandshakeError::MissingUpgrade
        | HandshakeError::MissingConnection
        | HandshakeError::MissingKey
        | HandshakeError::InvalidKey
        | HandshakeError::DuplicateHeader => close_response(StatusCode::BAD_REQUEST),
    }
}

/// Helper to write an http::Response to a tokio TcpStream.
pub async fn write_http_response(
    stream: &mut (impl AsyncWrite + Unpin),
    response: Response<Vec<u8>>,
) -> Result<(), ServerError> {
    let status = response.status();
    let status_code = status.as_str();
    let reason = status.canonical_reason().unwrap_or("");
    let headers_len: usize = response
        .headers()
        .iter()
        .map(|(name, value)| name.as_str().len() + ": ".len() + value.len() + "\r\n".len())
        .sum();
    let status_and_blank_len =
        "HTTP/1.1 ".len() + status_code.len() + " ".len() + reason.len() + "\r\n\r\n".len();
    let mut header_buf = String::with_capacity(status_and_blank_len + headers_len);
    let _ = write!(header_buf, "HTTP/1.1 {status_code} {reason}\r\n");
    for (name, value) in response.headers() {
        let _ = write!(header_buf, "{}: {}\r\n", name, value.to_str()?);
    }
    header_buf.push_str("\r\n");
    stream.write_all(header_buf.as_bytes()).await?;
    stream.write_all(response.body()).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_and_handle(raw_request: &[u8]) -> Result<Response<Vec<u8>>, ServerError> {
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut req = httparse::Request::new(&mut headers);
        assert!(matches!(req.parse(raw_request), Ok(httparse::Status::Complete(_))));
        handle_websocket_handshake(&req)
    }

    #[test]
    fn handle_websocket_handshake_accepts_valid_request() {
        let raw = b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost:8080\r\n\
Upgrade: websocket\r\n\
Connection: keep-alive, Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n";

        let resp = parse_and_handle(raw).unwrap();
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(resp.headers().get(UPGRADE).unwrap(), "websocket");
        assert_eq!(resp.headers().get(CONNECTION).unwrap(), "Upgrade");
        assert_eq!(
            resp.headers().get(SEC_WEBSOCKET_ACCEPT).unwrap(),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn handle_websocket_handshake_rejects_bad_requests_with_400() {
        let cases = [
            // Missing Upgrade header
            b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n"
                .as_slice(),
            // Missing Connection Upgrade token
            b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost\r\n\
Upgrade: websocket\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n"
                .as_slice(),
            // Missing Sec-WebSocket-Key
            b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Version: 13\r\n\r\n"
                .as_slice(),
            // Invalid Sec-WebSocket-Key (not a base64 16-byte nonce)
            b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: c2hvcnQ=\r\n\
Sec-WebSocket-Version: 13\r\n\r\n"
                .as_slice(),
            // Duplicate Sec-WebSocket-Key
            b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n"
                .as_slice(),
            // Duplicate Sec-WebSocket-Version
            b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Version: 13\r\n\r\n"
                .as_slice(),
        ];

        for raw in cases {
            let Err(ServerError::Handshake(err)) = parse_and_handle(raw) else {
                panic!("expected HandshakeError for request");
            };
            let resp = handshake_error_response(&err).unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert_eq!(resp.headers().get(CONNECTION).unwrap(), "close");
        }
    }

    #[test]
    fn handle_websocket_handshake_rejects_unsupported_version_with_426() {
        for raw in [
            b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 8\r\n\r\n"
                .as_slice(),
            b"GET /v1/websocket/bt HTTP/1.1\r\n\
Host: localhost\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                .as_slice(),
        ] {
            let Err(ServerError::Handshake(err)) = parse_and_handle(raw) else {
                panic!("expected UnsupportedVersion");
            };
            assert_eq!(err, HandshakeError::UnsupportedVersion);
            let resp = handshake_error_response(&err).unwrap();
            assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
            assert_eq!(resp.headers().get(SEC_WEBSOCKET_VERSION).unwrap(), WEBSOCKET_VERSION);
            assert_eq!(resp.headers().get(CONNECTION).unwrap(), "close");
        }
    }
}
