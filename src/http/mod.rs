pub mod probe;
pub mod range;

use std::time::Duration;

use reqwest::Client;
use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue, USER_AGENT};

use crate::error::ZipstreamError;

const DEFAULT_USER_AGENT: &str = concat!("zipstream/", env!("CARGO_PKG_VERSION"));
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(20);

fn base_headers(extra: &HeaderMap) -> HeaderMap {
    let mut headers = extra.clone();
    if !headers.contains_key(USER_AGENT) {
        headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_USER_AGENT));
    }
    // Always request raw bytes without transport-level gzip/deflate wrapping
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers
}

/// Client for probing and single-stream downloads (allows HTTP/2 and HTTP/1.1).
pub fn build_stream_client(extra_headers: &HeaderMap) -> Result<Client, ZipstreamError> {
    Client::builder()
        .default_headers(base_headers(extra_headers))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .map_err(|e| ZipstreamError::Network(format!("failed to initialize HTTP client: {e}")))
}

/// Client for parallel Range requests: uses HTTP/1.1 with fresh connections per Range
/// request (`pool_max_idle_per_host(0)`). Because Range requests are large (4–96 MB),
/// a fresh TLS handshake is negligible (~50ms) and avoids silent 20s keep-alive stalls
/// on CDN edge proxies after `206 Partial Content` responses.
pub fn build_range_client(extra_headers: &HeaderMap, _jobs: usize) -> Result<Client, ZipstreamError> {
    Client::builder()
        .default_headers(base_headers(extra_headers))
        .http1_only()
        .pool_max_idle_per_host(0)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(15))
        .build()
        .map_err(|e| ZipstreamError::Network(format!("failed to initialize Range HTTP client: {e}")))
}

/// Format a `reqwest::Error` with its root cause chain while stripping query strings
/// so tokens/secrets in URLs are never printed to stderr.
pub fn format_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error;
    let mut causes = Vec::new();
    let mut cur: Option<&dyn Error> = err.source();
    while let Some(src) = cur {
        let msg = src.to_string();
        if !msg.is_empty() {
            causes.push(msg);
        }
        cur = src.source();
    }
    if causes.is_empty() {
        if err.is_timeout() {
            "request timed out".to_string()
        } else if err.is_connect() {
            "connection failed".to_string()
        } else {
            "request failed".to_string()
        }
    } else {
        causes.join(": ")
    }
}

/// Returns true when `reqwest::Error` looks like a stale/closed pooled keep-alive socket
/// encountered while sending a request (safe to retry immediately on a fresh connection).
pub fn is_stale_connection_error(err: &reqwest::Error) -> bool {
    if !err.is_request() && !err.is_connect() {
        return false;
    }
    let detail = format_reqwest_error(err).to_ascii_lowercase();
    detail.contains("closed before message completed")
        || detail.contains("connection reset")
        || detail.contains("broken pipe")
        || detail.contains("incomplete message")
        || detail.contains("unexpected eof")
        || detail.contains("channel closed")
}
