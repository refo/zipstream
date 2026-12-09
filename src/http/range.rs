use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use reqwest::header::{RANGE, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode};
use tokio::sync::{Notify, watch};

use crate::error::ZipstreamError;
use crate::http::{format_reqwest_error, is_stale_connection_error};
use crate::progress::Progress;

const STEPDOWN_DEBOUNCE: Duration = Duration::from_secs(1);

struct GateState {
    cooldown_until: Option<Instant>,
    last_stepdown: Option<Instant>,
    limit: usize,
    in_flight: usize,
}

/// Shared rate-limit & adaptive-concurrency gate across all Range workers.
///
/// - Enforces at most `limit` concurrent Range requests in flight at a time.
/// - On HTTP 429, pauses all workers together (honoring `Retry-After` when present)
///   and multiplicatively reduces `limit` (`8 -> 4 -> 2 -> 1`, debounced so a simultaneous
///   burst of 429s only steps down once).
pub struct RateLimitGate {
    state: Mutex<GateState>,
    notify: Notify,
}

pub struct RateSlotGuard {
    gate: Arc<RateLimitGate>,
}

impl Drop for RateSlotGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = self.gate.state.lock() {
            st.in_flight = st.in_flight.saturating_sub(1);
        }
        self.gate.notify.notify_waiters();
    }
}

impl RateLimitGate {
    pub fn new(initial_limit: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState {
                cooldown_until: None,
                last_stepdown: None,
                limit: initial_limit.max(1),
                in_flight: 0,
            }),
            notify: Notify::new(),
        })
    }

    pub fn current_limit(&self) -> usize {
        self.state.lock().map(|s| s.limit).unwrap_or(1)
    }

    /// Wait for any active cooldown AND acquire one concurrency slot (released on drop).
    pub async fn acquire_slot(
        self: &Arc<Self>,
        cancel: &watch::Receiver<bool>,
    ) -> Result<RateSlotGuard, ZipstreamError> {
        loop {
            if *cancel.borrow() {
                return Err(ZipstreamError::Interrupted);
            }

            let wait_action = {
                let mut st = self.state.lock().unwrap();
                let now = Instant::now();
                if let Some(deadline) = st.cooldown_until {
                    if deadline > now {
                        Err(Some(deadline - now))
                    } else {
                        st.cooldown_until = None;
                        if st.in_flight < st.limit {
                            st.in_flight += 1;
                            Ok(())
                        } else {
                            Err(None)
                        }
                    }
                } else if st.in_flight < st.limit {
                    st.in_flight += 1;
                    Ok(())
                } else {
                    Err(None)
                }
            };

            match wait_action {
                Ok(()) => return Ok(RateSlotGuard { gate: self.clone() }),
                Err(Some(sleep_dur)) => {
                    tokio::select! {
                        _ = tokio::time::sleep(sleep_dur) => {}
                        _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
                    }
                }
                Err(None) => {
                    let notified = self.notify.notified();
                    tokio::select! {
                        _ = notified => {}
                        _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
                    }
                }
            }
        }
    }

    /// Record an HTTP 429 rate-limit response: push shared cooldown forward and
    /// step down concurrency (debounced so parallel workers don't collapse 8->1 at once).
    pub fn on_rate_limited(&self, delay: Duration, progress: Option<&Arc<Progress>>) {
        let now = Instant::now();
        let target = now + delay;
        let stepped = {
            let mut st = self.state.lock().unwrap();
            match st.cooldown_until {
                Some(existing) if existing >= target => {}
                _ => st.cooldown_until = Some(target),
            }

            let can_step = st
                .last_stepdown
                .map(|t| now.duration_since(t) >= STEPDOWN_DEBOUNCE)
                .unwrap_or(true);

            if can_step && st.limit > 1 {
                let prev = st.limit;
                let next = (prev / 2).max(1);
                st.limit = next;
                st.last_stepdown = Some(now);
                Some((prev, next))
            } else {
                None
            }
        };

        if let Some((prev, next)) = stepped
            && let Some(p) = progress
        {
            p.set_mode_label(format!("parallel {next}x"));
            p.print_warning(&format!(
                "rate-limited (HTTP 429) — cooling down {:.1}s and stepping down concurrency {prev}x -> {next}x",
                delay.as_secs_f64()
            ));
        }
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

/// Effective max attempts: give HTTP 429 extra headroom when retries are enabled
/// so adaptive concurrency step-down has room to converge and recover.
pub fn effective_max_retries(err: &ZipstreamError, configured: u32) -> u32 {
    if configured == 0 {
        return 0;
    }
    match err {
        ZipstreamError::HttpStatus { status: 429, .. } => configured.max(6),
        _ => configured,
    }
}

/// Fetch an inclusive byte range `[start, end_inclusive]` as a `Bytes` buffer,
/// retrying on transient network/5xx/429 errors with adaptive rate-limit recovery.
pub async fn fetch_range_bytes(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    max_retries: u32,
    rate_gate: &Arc<RateLimitGate>,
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
    rate_gate: &Arc<RateLimitGate>,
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
    rate_gate: &Arc<RateLimitGate>,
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

        let res = {
            let _slot = rate_gate.acquire_slot(cancel).await?;
            let byte_progress = if count_bytes { progress } else { None };
            try_fetch_once(client, url, &range_header, expected_len, byte_progress, cancel).await
        };

        match res {
            Ok(bytes) => return Ok(bytes),
            Err(err)
                if is_retryable(&err) && attempt < effective_max_retries(&err, max_retries) =>
            {
                attempt += 1;
                let max_for_err = effective_max_retries(&err, max_retries);
                let delay = retry_delay(&err, attempt);
                if matches!(err, ZipstreamError::HttpStatus { status: 429, .. }) {
                    rate_gate.on_rate_limited(delay, progress);
                } else if let Some(p) = progress {
                    p.print_warning(&format!(
                        "range {range_header} failed ({err}), retrying in {:.1}s ({attempt}/{max_for_err})",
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

/// Send a GET Range request, transparently retrying once immediately (0ms) if the HTTP/1.1
/// connection pool handed us a stale/closed keep-alive socket.
async fn send_range_fresh(
    client: &Client,
    url: &str,
    range_header: &str,
    cancel: &watch::Receiver<bool>,
) -> Result<Response, ZipstreamError> {
    for retry_stale in 0..2 {
        let res = tokio::select! {
            r = client.get(url).header(RANGE, range_header).send() => r,
            _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
        };
        match res {
            Ok(resp) => return Ok(resp),
            Err(e) if retry_stale == 0 && is_stale_connection_error(&e) => continue,
            Err(e) => return Err(ZipstreamError::Network(format_reqwest_error(&e))),
        }
    }
    unreachable!()
}

/// Open a single streaming `206 Partial Content` response for `[start, end_inclusive]`
/// while holding a `RateSlotGuard` (returned alongside the response so the slot stays
/// held for the duration of the stream!).
pub async fn open_range_stream_once(
    client: &Client,
    url: &str,
    start: u64,
    end_inclusive: u64,
    rate_gate: &Arc<RateLimitGate>,
    cancel: &watch::Receiver<bool>,
) -> Result<(Response, RateSlotGuard), ZipstreamError> {
    if *cancel.borrow() {
        return Err(ZipstreamError::Interrupted);
    }
    let slot = rate_gate.acquire_slot(cancel).await?;

    let range_header = format!("bytes={start}-{end_inclusive}");
    let resp = send_range_fresh(client, url, &range_header, cancel).await?;
    let resp = validate_range_response(resp)?;
    Ok((resp, slot))
}

async fn try_fetch_once(
    client: &Client,
    url: &str,
    range_header: &str,
    expected_len: usize,
    progress: Option<&Arc<Progress>>,
    cancel: &watch::Receiver<bool>,
) -> Result<Bytes, ZipstreamError> {
    let resp = send_range_fresh(client, url, range_header, cancel).await?;
    let mut resp = validate_range_response(resp)?;
    let mut buf = BytesMut::with_capacity(expected_len);

    while let Some(piece) = tokio::select! {
        c = resp.chunk() => c.map_err(|e| ZipstreamError::Network(format!("range body read failed: {}", format_reqwest_error(&e))))?,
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
