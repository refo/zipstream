use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use reqwest::header::RANGE;
use reqwest::{Client, Response, StatusCode};
use tokio::sync::watch;

use crate::error::ZipstreamError;
use crate::progress::Progress;

/// Fetch an inclusive byte range `[start, end_inclusive]` as a `Bytes` buffer,
/// retrying on transient network/5xx/429 errors with exponential backoff.
/// Optionally streams progress updates to `progress` as pieces arrive.
pub async fn fetch_range_bytes(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    max_retries: u32,
    cancel: &watch::Receiver<bool>,
) -> Result<Bytes, ZipstreamError> {
    fetch_range_bytes_with_options(
        client,
        url,
        start,
        end_inclusive,
        max_retries,
        None,
        false,
        cancel,
    )
    .await
}

pub async fn fetch_range_bytes_progress(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    max_retries: u32,
    progress: Option<&Arc<Progress>>,
    cancel: &watch::Receiver<bool>,
) -> Result<Bytes, ZipstreamError> {
    fetch_range_bytes_with_options(
        client,
        url,
        start,
        end_inclusive,
        max_retries,
        progress,
        true,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn fetch_range_bytes_with_options(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    max_retries: u32,
    progress: Option<&Arc<Progress>>,
    count_bytes: bool,
    cancel: &watch::Receiver<bool>,
) -> Result<Bytes, ZipstreamError> {
    let expected_len = (end_inclusive - start + 1) as usize;
    let range_header = format!("bytes={start}-{end_inclusive}");

    let mut attempt: u32 = 0;
    loop {
        if *cancel.borrow() {
            return Err(ZipstreamError::Interrupted);
        }

        let byte_progress = if count_bytes { progress } else { None };
        let res =
            try_fetch_once(client, url, &range_header, expected_len, byte_progress, cancel).await;
        match res {
            Ok(bytes) => return Ok(bytes),
            Err(err) if attempt < max_retries && is_retryable(&err) => {
                attempt += 1;
                if let Some(p) = progress {
                    p.print_warning(&format!(
                        "range {range_header} failed ({err}), retrying ({attempt}/{max_retries})..."
                    ));
                }
                let backoff_ms = 200u64.saturating_mul(1u64 << attempt.min(5));
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Open a streaming `206 Partial Content` response for `[start, end_inclusive]` with retries.
pub async fn open_range_stream(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    max_retries: u32,
    cancel: &watch::Receiver<bool>,
) -> Result<Response, ZipstreamError> {
    let range_header = format!("bytes={start}-{end_inclusive}");
    let mut attempt: u32 = 0;

    loop {
        if *cancel.borrow() {
            return Err(ZipstreamError::Interrupted);
        }

        let send_res = tokio::select! {
            r = client.get(url).header(RANGE, &range_header).send() => r,
            _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
        };
        let result = match send_res {
            Ok(resp) => validate_range_response(resp),
            Err(e) => Err(ZipstreamError::Network(e.to_string())),
        };

        match result {
            Ok(resp) => return Ok(resp),
            Err(err) if attempt < max_retries && is_retryable(&err) => {
                attempt += 1;
                let backoff_ms = 200u64.saturating_mul(1u64 << attempt.min(5));
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
                }
            }
            Err(err) => return Err(err),
        }
    }
}

async fn try_fetch_once(
    client: &Client,
    url: &str,
    range_header: &str,
    expected_len: usize,
    progress: Option<&Arc<Progress>>,
    cancel: &watch::Receiver<bool>,
) -> Result<Bytes, ZipstreamError> {
    let resp = tokio::select! {
        r = client.get(url).header(RANGE, range_header).send() => {
            r.map_err(|e| ZipstreamError::Network(e.to_string()))?
        }
        _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
    };

    let mut resp = validate_range_response(resp)?;
    let mut buf = BytesMut::with_capacity(expected_len);

    while let Some(piece) = tokio::select! {
        c = resp.chunk() => c.map_err(|e| ZipstreamError::Network(format!("range body read failed: {e}")))?,
        _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
    } {
        if piece.is_empty() {
            continue;
        }
        if buf.len() + piece.len() > expected_len {
            return Err(ZipstreamError::Network(format!(
                "range response exceeded expected {expected_len} bytes"
            )));
        }
        buf.extend_from_slice(&piece);
        if let Some(p) = progress {
            p.add_bytes(piece.len() as u64);
        }
    }

    if buf.len() != expected_len {
        return Err(ZipstreamError::Network(format!(
            "short range response: expected {expected_len} bytes, got {}",
            buf.len()
        )));
    }
    Ok(buf.freeze())
}

fn validate_range_response(resp: Response) -> Result<Response, ZipstreamError> {
    let status = resp.status();
    if status == StatusCode::PARTIAL_CONTENT {
        Ok(resp)
    } else {
        Err(ZipstreamError::HttpStatus {
            status: status.as_u16(),
            reason: status
                .canonical_reason()
                .unwrap_or("unexpected Range status")
                .to_string(),
        })
    }
}

pub fn is_retryable(err: &ZipstreamError) -> bool {
    match err {
        ZipstreamError::Network(_) => true,
        ZipstreamError::HttpStatus { status, .. } => {
            *status == 429 || *status == 408 || *status >= 500
        }
        _ => false,
    }
}

pub async fn wait_cancelled(mut cancel: watch::Receiver<bool>) {
    while !*cancel.borrow() {
        if cancel.changed().await.is_err() {
            // Sender dropped; stay pending
            std::future::pending::<()>().await;
        }
    }
}
