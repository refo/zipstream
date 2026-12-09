pub mod parallel;
pub mod planner;
pub mod streaming;

use std::sync::Arc;

use tokio::sync::watch;

use crate::cli::RunConfig;
use crate::error::ZipstreamError;
use crate::fs_util::PartialFileTracker;
use crate::http::probe::{ProbeOutcome, probe_url};
use crate::http::{build_range_client, build_stream_client};

/// Main execution entry point: auto-detects Range vs Streaming mode and runs the appropriate engine.
pub async fn execute(
    config: &RunConfig,
    tracker: Arc<PartialFileTracker>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ZipstreamError> {
    let stream_client = build_stream_client(&config.headers)?;

    // Allow Range probe when jobs > 1 OR when --list / --dry-run is requested
    // (Range mode lets --list / --dry-run inspect only the Central Directory without downloading payloads).
    let allow_range = config.jobs > 1 || config.list || config.dry_run;
    let outcome = probe_url(&stream_client, &config.url, allow_range, &cancel).await?;

    match outcome {
        ProbeOutcome::RangeSupported {
            final_url,
            total_size,
            content_disposition,
        } => {
            let range_client = build_range_client(&config.headers, config.jobs)?;
            parallel::run_parallel_range(
                &range_client,
                config,
                &final_url,
                total_size,
                content_disposition.as_deref(),
                tracker,
                cancel,
            )
            .await
        }
        ProbeOutcome::StreamingOnly {
            final_url,
            content_length,
            content_disposition,
            response,
        } => {
            streaming::run_pipelined_streaming(
                response,
                config,
                &final_url,
                content_length,
                content_disposition.as_deref(),
                tracker,
                cancel,
            )
            .await
        }
    }
}
