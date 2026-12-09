use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use reqwest::header::{RANGE, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode};
use tokio::sync::watch;

use crate::error::ZipstreamError;
use crate::progress::Progress;

/// Shared cooldown gate across all Range workers so an HTTP 429 pauses everyone
/// together instead of letting N workers hammer the server simultaneously.
#[derive(Debug, Default)]
pub struct RateLimitGate {
    until: Mutex<Option<Instant>>,
}

impl RateLimitGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push the shared cooldown deadline forward by `delay`.
    pub fn backoff(&self, delay: Duration) {
        let target = Instant::now() + delay;
        if let Ok(mut guard) = self.until.lock() {
            match *guard {
                Some(existing) if existing >= target => {}
                _ => *guard = Some(target),
            }
        }
    }

    /// Wait until any active cooldown has elapsed (or cancellation fires).
    pub async fn wait(&self, cancel: &watch::Receiver<bool>) -> Result<(), ZipstreamError> {
        let sleep_dur = {
            let guard = self.until.lock().ok();
            guard
                .and_then(|g| *g)
                .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
        };
        if let Some(dur) = sleep_dur {
            tokio::select! {
                _ = tokio::time::sleep(dur) => {}
                _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
            }
        }
        Ok(())
    }
}

/// Compute appropriate retry delay, honoring `Retry-After` and using gentler backoff on HTTP 429.
pub fn retry_delay(err: &ZipstreamError, attempt: u32) -> Duration {
    match err {
        ZipstreamError::HttpStatus {
            status: 429,
            retry_after_secs,
            ..
        } => {
            if let Some(secs) = retry_after_secs {
                Duration::from_secs((*secs).clamp(1, 60))
            } else {
                // Escalating cooldown for rate limits: 2s, 4s, 8s, 15s, 20s
                let secs = match attempt {
                    1 => 2,
                    2 => 4,
                    3 => 8,
                    4 => 15,
                    _ => 20,
                };
                Duration::from_secs(secs)
            }
        }
        ZipstreamError::HttpStatus {
            retry_after_secs: Some(secs),
            ..
        } => Duration::from_secs((*secs).clamp(1, 30)),
        _ => Duration::from_millis(250u64.saturating_mul(1u64 << attempt.min(5))),
    }
}

/// Effective max attempts: give HTTP 429 a little extra headroom (at least 5 retries)
/// when retries are enabled so CDN rate-limit windows can recover cleanly.
pub fn effective_max_retries(err: &ZipstreamError, configured: u32) -> u32 {
    if configured == 0 {
        return 0;
    }
    match err {
        ZipstreamError::HttpStatus { status: 429, .. } => configured.max(5),
        _ => configured,
    }
}

/// Fetch an inclusive byte range `[start, end_inclusive]` as a `Bytes` buffer,
/// retrying on transient network/5xx/429 errors with exponential backoff.
pub async fn fetch_range_bytes(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    max_retries: u32,
    rate_gate: &RateLimitGate,
    cancel: &watch::Receiver<bool>,
) -> Result<Bytes, ZipstreamError> {
    fetch_range_bytes_with_options(
        client,
        url,
        start,
        end_inclusive,
        max_retries,
        rate_gate,
        None,
        false,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn fetch_range_bytes_progress(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    max_retries: u32,
    rate_gate: &RateLimitGate,
    progress: Option<&Arc<Progress>>,
    cancel: &watch::Receiver<bool>,
) -> Result<Bytes, ZipstreamError> {
    fetch_range_bytes_with_options(
        client,
        url,
        start,
        end_inclusive,
        max_retries,
        rate_gate,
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
    rate_gate: &RateLimitGate,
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
        rate_gate.wait(cancel).await?;

        let byte_progress = if count_bytes { progress } else { None };
        let res =
            try_fetch_once(client, url, &range_header, expected_len, byte_progress, cancel).await;
        match res {
            Ok(bytes) => return Ok(bytes),
            Err(err)
                if is_retryable(&err) && attempt < effective_max_retries(&err, max_retries) =>
            {
                attempt += 1;
                let max_for_err = effective_max_retries(&err, max_retries);
                let delay = retry_delay(&err, attempt);
                if matches!(err, ZipstreamError::HttpStatus { status: 429, .. }) {
                    rate_gate.backoff(delay);
                }
                if let Some(p) = progress {
                    p.print_warning(&format!(
                        "range {range_header} failed ({err}), waiting {:.1}s ({attempt}/{max_for_err})",
                        delay.as_secs_f64()
                    ));
                }
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Open a single streaming `206 Partial Content` response for `[start, end_inclusive]`
/// (caller owns the retry/resume loop).
pub async fn open_range_stream_once(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    rate_gate: &RateLimitGate,
    cancel: &watch::Receiver<bool>,
) -> Result<Response, ZipstreamError> {
    if *cancel.borrow() {
        return Err(ZipstreamError::Interrupted);
    }
    rate_gate.wait(cancel).await?;

    let range_header = format!("bytes={start}-{end_inclusive}");
    let resp = tokio::select! {
        r = client.get(url).header(RANGE, &range_header).send() => {
            r.map_err(|e| ZipstreamError::Network(e.to_string()))?
        }
        _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
    };
    validate_range_response(resp)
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
        let retry_after_secs = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        Err(ZipstreamError::HttpStatus {
            status: status.as_u16(),
            reason: status
                .canonical_reason()
                .unwrap_or("unexpected Range status")
                .to_string(),
            retry_after_secs,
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
