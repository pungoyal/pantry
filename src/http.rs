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

/// Transport-level HTTP client.
/// Non-2xx HTTP status codes MUST be returned as `Ok(HttpResponse)`, NOT `Err(HttpError)`.
pub trait HttpClient: Send + Sync {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError>;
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
}

impl HttpClient for UreqHttpClient {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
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

        // Allow up to 64 MiB (e.g. long Telegram voice/audio downloads).
        let mut body = Vec::new();
        response
            .into_body()
            .into_reader()
            .take(64 * 1024 * 1024)
            .read_to_end(&mut body)
            .map_err(|e| HttpError::transport("IoError", e.to_string()))?;

        Ok(HttpResponse {
            status,
            headers,
            body,
        })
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
}
