//! Minimal injectable HTTP client abstraction backed by synchronous `ureq 3` (`rustls` + `ring`).

use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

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

const DEFAULT_MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

/// Transport-level HTTP client.
/// Non-2xx HTTP status codes MUST be returned as `Ok(HttpResponse)`, NOT `Err(HttpError)`.
pub trait HttpClient: Send + Sync {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError>;

    /// Like [`send`](Self::send), bounding the response read so callers can cap memory on
    /// untrusted/large responses. Reads at most `max_bytes + 1` bytes so callers can reject
    /// oversized bodies without buffering the full stream.
    fn send_limited(&self, req: HttpRequest, max_bytes: usize) -> Result<HttpResponse, HttpError> {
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
        ensure_rustls_ring();
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build();
        Self {
            agent: config.into(),
        }
    }

    fn send_with_cap(
        &self,
        req: HttpRequest,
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
                match req.body {
                    Some(bytes) => builder.send(&bytes[..]),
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
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.send_with_cap(req, DEFAULT_MAX_BODY_BYTES, None)
    }

    fn send_limited(&self, req: HttpRequest, max_bytes: usize) -> Result<HttpResponse, HttpError> {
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
        ureq::Error::Tls(_) => "TlsError",
        ureq::Error::Io(_) => "IoError",
        ureq::Error::Protocol(_) => "ProtocolError",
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

        let client = UreqHttpClient::new();

        // 1. Oversized Content-Length is rejected before buffering the body.
        let (url1, h1) =
            serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhello".to_vec());
        let err = client
            .send_limited(
                HttpRequest {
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
                HttpRequest {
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
                HttpRequest {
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
}
