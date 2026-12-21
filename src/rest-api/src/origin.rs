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

//! Loopback `Origin` validation for the REST and WebSocket HTTP server.

use hyper::header::{HeaderMap, ORIGIN};
use url::{Host, Url};

/// Returns `true` when the request carries no `Origin` header (such as a
/// non-browser client or browser `GET`/`HEAD`) or a single `http`/`https`
/// loopback `Origin` (`localhost`, `127.0.0.0/8`, or `[::1]`).
pub fn is_allowed_origin(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    let Some(raw) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    raw.to_str().is_ok_and(is_loopback_origin)
}

fn is_loopback_origin(origin: &str) -> bool {
    // `url::Url::parse` trims ASCII whitespace, strips embedded tabs/CR/LF,
    // accepts `http:` without `//` under special-scheme rules, and normalizes
    // trailing slashes, empty ports, and empty userinfo. Validate the
    // `<scheme>://<host>[:<port>]` shape upfront before calling `Url::parse`.
    if origin.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
        return false;
    }
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    if authority.contains(['/', '\\', '?', '#', '@']) || authority.ends_with(':') {
        return false;
    }

    let Ok(url) = Url::parse(origin) else {
        return false;
    };
    if url.port() == Some(0) {
        return false;
    }

    match url.host() {
        Some(Host::Domain(host)) => host == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use hyper::header::{HeaderMap, HeaderValue, ORIGIN};

    use super::{is_allowed_origin, is_loopback_origin};

    #[test]
    fn test_absent_origin_allowed() {
        let headers = HeaderMap::new();
        assert!(is_allowed_origin(&headers));
    }

    #[test]
    fn test_loopback_origins_allowed() {
        for origin in [
            "http://localhost",
            "https://localhost:8443",
            "HTTP://LOCALHOST:8080",
            "http://127.0.0.1",
            "http://127.0.0.1:7681",
            "http://127.0.0.1:80",
            "https://127.0.0.2:443",
            "http://[::1]",
            "http://[::1]:8080",
            "https://[0:0:0:0:0:0:0:1]:8443",
        ] {
            assert!(is_loopback_origin(origin), "expected allowed origin: {origin}");

            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_str(origin).unwrap());
            assert!(is_allowed_origin(&headers), "expected header allowed: {origin}");
        }
    }

    #[test]
    fn test_disallowed_and_malformed_origins_rejected() {
        for origin in [
            "",
            "null",
            "file:///tmp/index.html",
            "ws://localhost:8080",
            "ftp://localhost",
            "javascript://localhost",
            "https://evil.example",
            "http://evil.example:8080",
            "http://192.168.1.10:8080",
            "http://0.0.0.0:8080",
            "http://localhost.evil.com",
            "http://sub.localhost",
            "http://localhost.",
            "http://evil-localhost.com",
            "http://127.0.0.1.evil.com",
            "http://[::ffff:127.0.0.1]:8080",
            "http://[::2]:8080",
            "http://localhost/",
            "http://localhost/path",
            "http://localhost?a=1",
            "http://localhost#frag",
            "http://localhost\\foo",
            "http:localhost://evil.example",
            "http:user@localhost/path?a=1#frag://x",
            "http:\\\\localhost/foo://bar",
            "http://user@localhost",
            "http://@localhost",
            "http://user:pass@localhost:8080",
            "http://localhost:",
            "http://[::1]:",
            "http://localhost:0",
            "http://localhost:99999",
            "http://localhost:abc",
            " http://localhost",
            "http://localhost ",
            "http://local\thost",
            "http://localhost, https://evil.example",
        ] {
            assert!(!is_loopback_origin(origin), "expected rejected origin: {origin}");
        }
    }

    #[test]
    fn test_duplicate_origin_headers_rejected() {
        let mut headers = HeaderMap::new();
        headers.append(ORIGIN, HeaderValue::from_static("http://localhost:8080"));
        headers.append(ORIGIN, HeaderValue::from_static("http://127.0.0.1:8080"));
        assert!(!is_allowed_origin(&headers));
    }

    #[test]
    fn test_non_utf8_origin_header_rejected() {
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_bytes(b"http://localhost\xff").unwrap());
        assert!(!is_allowed_origin(&headers));
    }
}
