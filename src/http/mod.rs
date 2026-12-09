pub mod probe;
pub mod range;

use std::time::Duration;

use reqwest::Client;
use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue, USER_AGENT};

use crate::error::ZipstreamError;

const DEFAULT_USER_AGENT: &str = concat!("zipstream/", env!("CARGO_PKG_VERSION"));
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Client for parallel Range requests: uses HTTP/1.1 connection pooling so `jobs`
/// concurrent Range requests open separate TCP connections instead of multiplexing
/// over a single HTTP/2 socket.
pub fn build_range_client(extra_headers: &HeaderMap, jobs: usize) -> Result<Client, ZipstreamError> {
    Client::builder()
        .default_headers(base_headers(extra_headers))
        .http1_only()
        .pool_max_idle_per_host(jobs.max(2))
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(15))
        .build()
        .map_err(|e| ZipstreamError::Network(format!("failed to initialize Range HTTP client: {e}")))
}
