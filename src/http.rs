//! Minimal injectable HTTP client abstraction backed by synchronous `ureq 3` (`rustls` + `ring`).

use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::OnceLock;
use std::time::Duration;

use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    /// Lowercased response header names -> values.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .or_else(|| {
                self.headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v)
            })
            .map(String::as_str)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{kind}: {detail}")]
pub struct HttpError {
    pub kind: String,
    pub detail: String,
}

impl HttpError {
    pub fn transport(kind: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            detail: detail.into(),
        }
    }
}

const DEFAULT_MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;
/// Tight body cap (4 MiB) for Telegram/Zepto JSON API responses under `mem_limit: 256m`.
pub const MAX_API_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Transport-level HTTP client.
/// Non-2xx HTTP status codes MUST be returned as `Ok(HttpResponse)`, NOT `Err(HttpError)`.
pub trait HttpClient: Send + Sync {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError>;

    /// Like [`send`](Self::send), bounding the response read so callers can cap memory on
    /// untrusted/large responses. Reads at most `max_bytes + 1` bytes so callers can reject
    /// oversized bodies without buffering the full stream.
    fn send_limited(&self, req: &HttpRequest, max_bytes: usize) -> Result<HttpResponse, HttpError> {
        let _ = max_bytes;
        self.send(req)
    }
}

static CRYPTO_INIT: OnceLock<()> = OnceLock::new();

fn ensure_rustls_ring() {
    CRYPTO_INIT.get_or_init(|| {
        // Use ring so dev builds do not require cmake/aws-lc-sys; rustls deprecates it for lacking PQ.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ipv4(v4);
            }
            let s = v6.segments();
            if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0; 4] {
                let v4 = Ipv4Addr::from(((s[6] as u32) << 16) | s[7] as u32);
                return is_public_ipv4(v4);
            }
            // Only Global Unicast (2000::/3) is globally routable; excludes ::, ::1, ::/96,
            // 100::/64, ULA fc00::/7, link-local fe80::/10, site-local fec0::/10, multicast ff00::/8.
            if (s[0] & 0xe000) != 0x2000 {
                return false;
            }
            let is_reserved_2001 = s[0] == 0x2001
                && (s[1] == 0x0000
                    || (s[1] == 0x0002 && s[2] == 0x0000)
                    || (s[1] & 0xfff0) == 0x0010
                    || (s[1] & 0xfff0) == 0x0020
                    || s[1] == 0x0db8);
            !is_reserved_2001 && s[0] != 0x2002
        }
    }
}

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    !(a == 0
        || v4.is_loopback()
        || v4.is_private()
        || (a == 100 && (b & 0xc0) == 64)
        || v4.is_link_local()
        || (a == 192 && b == 0 && c == 0)
        || v4.is_documentation()
        || (a == 198 && (b & 0xfe) == 18)
        || v4.is_multicast()
        || a >= 240)
}

#[derive(Debug, Default)]
struct PublicIpResolver(DefaultResolver);

impl Resolver for PublicIpResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let resolved = self.0.resolve(uri, config, timeout)?;
        let mut allowed = self.empty();
        for &addr in &resolved {
            if is_public_ip(addr.ip()) {
                allowed.push(addr);
            }
        }
        if allowed.is_empty() {
            return Err(ureq::Error::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "non-public IP address blocked",
            )));
        }
        Ok(allowed)
    }
}

#[derive(Debug, Clone)]
pub struct UreqHttpClient {
    agent: ureq::Agent,
}

impl Default for UreqHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqHttpClient {
    pub fn new() -> Self {
        Self::build(true, true)
    }

    fn build(https_only: bool, public_ips_only: bool) -> Self {
        ensure_rustls_ring();
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .https_only(https_only)
            .max_redirects(0)
            .build();
        let agent = if public_ips_only {
            ureq::Agent::with_parts(
                config,
                DefaultConnector::default(),
                PublicIpResolver::default(),
            )
        } else {
            config.into()
        };
        Self { agent }
    }

    fn send_with_cap(
        &self,
        req: &HttpRequest,
        max_read: u64,
        reject_content_length_over: Option<u64>,
    ) -> Result<HttpResponse, HttpError> {
        let response = match req.method {
            HttpMethod::Get => {
                let mut builder = self
                    .agent
                    .get(&req.url)
                    .config()
                    .timeout_global(Some(req.timeout))
                    .build();
                for (k, v) in &req.headers {
                    builder = builder.header(k.as_str(), v.as_str());
                }
                builder.call()
            }
            HttpMethod::Post => {
                let mut builder = self
                    .agent
                    .post(&req.url)
                    .config()
                    .timeout_global(Some(req.timeout))
                    .build();
                for (k, v) in &req.headers {
                    builder = builder.header(k.as_str(), v.as_str());
                }
                match req.body.as_deref() {
                    Some(bytes) => builder.send(bytes),
                    None => builder.send_empty(),
                }
            }
        }
        .map_err(|e| HttpError::transport(ureq_error_kind(&e), e.to_string()))?;

        let status = response.status().as_u16();
        let mut headers = HashMap::new();
        for (k, v) in response.headers() {
            if let Ok(val) = v.to_str() {
                headers.insert(k.as_str().to_ascii_lowercase(), val.to_string());
            }
        }

        if let Some(limit) = reject_content_length_over
            && let Some(len) = headers
                .get("content-length")
                .and_then(|v| v.trim().parse::<u64>().ok())
            && len > limit
        {
            return Err(HttpError::transport(
                "ResponseTooLarge",
                format!("content-length {len} exceeds {limit}"),
            ));
        }

        let mut body = Vec::new();
        response
            .into_body()
            .into_reader()
            .take(max_read)
            .read_to_end(&mut body)
            .map_err(|e| HttpError::transport("IoError", e.to_string()))?;

        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

impl HttpClient for UreqHttpClient {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.send_with_cap(req, DEFAULT_MAX_BODY_BYTES, Some(DEFAULT_MAX_BODY_BYTES))
    }

    fn send_limited(&self, req: &HttpRequest, max_bytes: usize) -> Result<HttpResponse, HttpError> {
        self.send_with_cap(
            req,
            (max_bytes as u64).saturating_add(1),
            Some(max_bytes as u64),
        )
    }
}

fn ureq_error_kind(err: &ureq::Error) -> &'static str {
    match err {
        ureq::Error::Timeout(_) => "Timeout",
        ureq::Error::HostNotFound => "HostNotFound",
        ureq::Error::ConnectionFailed => "ConnectionFailed",
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "TlsError",
        ureq::Error::Io(e) if e.kind() == io::ErrorKind::PermissionDenied => "BlockedAddress",
        ureq::Error::Io(_) => "IoError",
        ureq::Error::Protocol(_) => "ProtocolError",
        ureq::Error::RequireHttpsOnly(_) => "RequireHttpsOnly",
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => "RedirectBlocked",
        _ => "HttpError",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_header_lookup_is_case_insensitive() {
        let mut headers = HashMap::new();
        headers.insert("mcp-session-id".to_string(), "s1".to_string());
        headers.insert("X-Mixed-Case".to_string(), "v2".to_string());
        let resp = HttpResponse {
            status: 200,
            headers,
            body: Vec::new(),
        };
        assert_eq!(resp.header("MCP-Session-Id"), Some("s1"));
        assert_eq!(resp.header("x-mixed-case"), Some("v2"));
        assert_eq!(resp.header("missing"), None);
    }

    #[test]
    fn client_initializes_ring_provider() {
        let _ = UreqHttpClient::new();
    }

    #[test]
    fn send_limited_rejects_large_content_length_and_caps_streaming_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let serve_once = |raw_response: Vec<u8>| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(&raw_response);
            });
            (format!("http://{addr}/img"), handle)
        };

        let client = UreqHttpClient::build(false, false);

        // 1. Oversized Content-Length is rejected before buffering the body.
        let (url1, h1) =
            serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhello".to_vec());
        let err = client
            .send_limited(
                &HttpRequest {
                    method: HttpMethod::Get,
                    url: url1,
                    headers: Vec::new(),
                    body: None,
                    timeout: Duration::from_secs(5),
                },
                10,
            )
            .unwrap_err();
        assert_eq!(err.kind, "ResponseTooLarge");
        h1.join().unwrap();

        // 2. Without Content-Length, streaming body is capped at max_bytes + 1.
        let mut raw = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        raw.extend_from_slice(&[b'x'; 50]);
        let (url2, h2) = serve_once(raw);
        let resp = client
            .send_limited(
                &HttpRequest {
                    method: HttpMethod::Get,
                    url: url2,
                    headers: Vec::new(),
                    body: None,
                    timeout: Duration::from_secs(5),
                },
                10,
            )
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.len(), 11);
        h2.join().unwrap();

        // 3. Exact max_bytes Content-Length succeeds without truncation.
        let (url3, h3) =
            serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789".to_vec());
        let resp3 = client
            .send_limited(
                &HttpRequest {
                    method: HttpMethod::Get,
                    url: url3,
                    headers: Vec::new(),
                    body: None,
                    timeout: Duration::from_secs(5),
                },
                10,
            )
            .unwrap();
        assert_eq!(resp3.status, 200);
        assert_eq!(resp3.body, b"0123456789");
        h3.join().unwrap();
    }

    #[test]
    fn ureq_client_enforces_https_only() {
        let client = UreqHttpClient::new();
        let err = client
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: "http://example.com/test".to_string(),
                headers: vec![("x-goog-api-key".to_string(), "secret".to_string())],
                body: None,
                timeout: Duration::from_secs(5),
            })
            .unwrap_err();
        assert_eq!(err.kind, "RequireHttpsOnly");
    }

    #[test]
    fn ureq_client_blocks_redirects() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        target_listener.set_nonblocking(true).unwrap();
        let target_hit = Arc::new(AtomicBool::new(false));
        let target_hit_bg = Arc::clone(&target_hit);

        let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = origin_listener.accept().unwrap();
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/leak\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let client = UreqHttpClient::build(false, false);
        for (method, body) in [
            (HttpMethod::Get, None),
            (HttpMethod::Post, Some(b"{}".to_vec())),
        ] {
            let resp = client
                .send(&HttpRequest {
                    method,
                    url: format!("http://{origin_addr}/api"),
                    headers: vec![
                        ("x-goog-api-key".to_string(), "secret-key".to_string()),
                        ("mcp-session-id".to_string(), "sess-123".to_string()),
                    ],
                    body,
                    timeout: Duration::from_secs(5),
                })
                .unwrap();
            assert_eq!(resp.status, 302);
        }
        origin_handle.join().unwrap();
        if target_listener.accept().is_ok() {
            target_hit_bg.store(true, Ordering::SeqCst);
        }
        assert!(
            !target_hit.load(Ordering::SeqCst),
            "redirect target must never be contacted"
        );
    }

    #[test]
    fn is_public_ip_rejects_non_global_ranges() {
        let blocked = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.17.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1.1.1.1",
            "100::1",
            "2001:db8::1",
            "2001::1",
            "2001:2::1",
            "2002:7f00:1::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ];
        for raw in blocked {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_public_ip(ip), "expected {raw} to be blocked");
        }

        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "149.154.167.220",
            "172.32.0.1",
            "2606:4700:4700::1111",
            "2001:67c:4e8::1",
            "::ffff:1.1.1.1",
            "64:ff9b::1.1.1.1",
        ];
        for raw in allowed {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_public_ip(ip), "expected {raw} to be allowed");
        }
    }

    #[test]
    fn public_ip_resolver_blocks_loopback_and_private_targets() {
        let client = UreqHttpClient::new();
        for url in [
            "https://127.0.0.1:443/secret",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/internal",
            "https://[::1]:443/secret",
        ] {
            let err = client
                .send(&HttpRequest {
                    method: HttpMethod::Get,
                    url: url.to_string(),
                    headers: Vec::new(),
                    body: None,
                    timeout: Duration::from_secs(5),
                })
                .unwrap_err();
            assert_eq!(err.kind, "BlockedAddress", "url={url}, err={err}");
        }
    }
}
