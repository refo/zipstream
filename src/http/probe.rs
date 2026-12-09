use reqwest::header::{CONTENT_DISPOSITION, CONTENT_RANGE, RANGE};
use reqwest::{Client, Response, StatusCode};
use tokio::sync::watch;

use crate::error::ZipstreamError;
use crate::http::format_reqwest_error;
use crate::http::range::wait_cancelled;

#[derive(Debug)]
pub enum ProbeOutcome {
    /// Server supports byte Ranges and returned total archive size.
    RangeSupported {
        final_url: String,
        total_size: u64,
        content_disposition: Option<String>,
    },
    /// Server does not support Ranges (or jobs == 1); contains an already-open 200 OK body stream.
    StreamingOnly {
        final_url: String,
        content_length: Option<u64>,
        content_disposition: Option<String>,
        response: Response,
    },
}

/// Auto-detect whether the URL supports Range requests using a zero-waste `GET` probe:
/// - If `allow_range` is false (`-j 1`), issues a plain `GET`.
/// - Otherwise issues `GET` with `Range: bytes=0-0`:
///   - `206` with numeric total in `Content-Range` -> `RangeSupported`
///   - `200` -> reuses that exact live response body for `StreamingOnly` (no wasted round-trip)
///   - `400` / `416` / `501` -> retries once with plain `GET` -> `StreamingOnly`
pub async fn probe_url(
    client: &Client,
    url: &str,
    allow_range: bool,
    cancel: &watch::Receiver<bool>,
) -> Result<ProbeOutcome, ZipstreamError> {
    if !allow_range {
        return open_plain_stream(client, url, cancel).await;
    }

    let resp = tokio::select! {
        r = client.get(url).header(RANGE, "bytes=0-0").send() => {
            r.map_err(|e| ZipstreamError::Network(format_reqwest_error(&e)))?
        }
        _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
    };

    let status = resp.status();
    let final_url = resp.url().to_string();
    let content_disposition = extract_header_str(&resp, CONTENT_DISPOSITION);

    match status {
        StatusCode::PARTIAL_CONTENT => {
            if let Some(cr) = extract_header_str(&resp, CONTENT_RANGE)
                && let Some(total_size) = parse_content_range_total(&cr)
                && total_size >= 22
            {
                // Drain/drop tiny 1-byte probe body so connection can be reused cleanly
                let _ = tokio::select! {
                    b = resp.bytes() => b.ok(),
                    _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
                };
                return Ok(ProbeOutcome::RangeSupported {
                    final_url,
                    total_size,
                    content_disposition,
                });
            }
            // Unknown total length (`/*`) or tiny archive -> fall back to plain GET
            drop(resp);
            open_plain_stream(client, &final_url, cancel).await
        }
        StatusCode::OK => {
            // Server ignored Range header and sent the full stream — reuse it immediately!
            let content_length = resp.content_length();
            Ok(ProbeOutcome::StreamingOnly {
                final_url,
                content_length,
                content_disposition,
                response: resp,
            })
        }
        StatusCode::BAD_REQUEST
        | StatusCode::RANGE_NOT_SATISFIABLE
        | StatusCode::NOT_IMPLEMENTED => {
            drop(resp);
            open_plain_stream(client, url, cancel).await
        }
        other => Err(ZipstreamError::HttpStatus {
            status: other.as_u16(),
            reason: other.canonical_reason().unwrap_or("HTTP error").to_string(),
            retry_after_secs: None,
        }),
    }
}

async fn open_plain_stream(
    client: &Client,
    url: &str,
    cancel: &watch::Receiver<bool>,
) -> Result<ProbeOutcome, ZipstreamError> {
    let resp = tokio::select! {
        r = client.get(url).send() => r.map_err(|e| ZipstreamError::Network(format_reqwest_error(&e)))?,
        _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
    };

    let status = resp.status();
    if status != StatusCode::OK {
        return Err(ZipstreamError::HttpStatus {
            status: status.as_u16(),
            reason: status.canonical_reason().unwrap_or("HTTP error").to_string(),
            retry_after_secs: None,
        });
    }

    let final_url = resp.url().to_string();
    let content_length = resp.content_length();
    let content_disposition = extract_header_str(&resp, CONTENT_DISPOSITION);

    Ok(ProbeOutcome::StreamingOnly {
        final_url,
        content_length,
        content_disposition,
        response: resp,
    })
}

fn extract_header_str(resp: &Response, name: reqwest::header::HeaderName) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// Parse total size from `Content-Range: bytes 0-0/123456`.
pub fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_part) = header.trim().rsplit_once('/')?;
    if total_part == "*" {
        return None;
    }
    total_part.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_range_total() {
        assert_eq!(parse_content_range_total("bytes 0-0/123456"), Some(123456));
        assert_eq!(parse_content_range_total("bytes 0-15/16"), Some(16));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(parse_content_range_total("invalid"), None);
    }
}
