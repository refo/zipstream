use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tokio::sync::watch;

use zipstream::cli::CliArgs;
use zipstream::engine::execute;
use zipstream::error::ZipstreamError;
use zipstream::fs_util::PartialFileTracker;
use zipstream::http::range::wait_cancelled;
use zipstream::progress::{OutputMode, Progress};

fn main() -> ExitCode {
    let cli_args = match CliArgs::try_parse() {
        Ok(args) => args,
        Err(err) => {
            // Preserve `--help` / `--version` exit 0, and map usage errors to exit 1 (matching v1)
            let code = if err.exit_code() == 0 { 0 } else { 1 };
            let _ = err.print();
            return ExitCode::from(code as u8);
        }
    };

    let json_mode = cli_args.json;
    let config = match cli_args.into_config() {
        Ok(cfg) => cfg,
        Err(err) => {
            report_error(&err, json_mode);
            return ExitCode::from(err.exit_code() as u8);
        }
    };

    let worker_threads = std::thread::available_parallelism()
        .map(|n| n.get().min(4))
        .unwrap_or(2);

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let zerr = ZipstreamError::Io(err);
            report_error(&zerr, json_mode);
            return ExitCode::from(zerr.exit_code() as u8);
        }
    };

    let tracker = Arc::new(PartialFileTracker::new());
    let (cancel_tx, cancel_rx) = watch::channel(false);

    let result = rt.block_on(async {
        let cancel_tx_sig = cancel_tx.clone();
        let tracker_sig = tracker.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = cancel_tx_sig.send(true);
                tracker_sig.cleanup_all();
                // A second Ctrl+C immediately terminates the process
                if tokio::signal::ctrl_c().await.is_ok() {
                    tracker_sig.cleanup_all();
                    std::process::exit(130);
                }
            }
        });

        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx.clone()) => Err(ZipstreamError::Interrupted),
            res = execute(&config, tracker.clone(), cancel_rx) => res,
        }
    });

    // Shut down runtime with a short timeout so any lingering blocking I/O thread
    // cannot hang process exit after cancellation or error.
    rt.shutdown_timeout(Duration::from_millis(250));

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracker.cleanup_all();
            report_error(&err, json_mode);
            ExitCode::from(err.exit_code() as u8)
        }
    }
}

fn report_error(err: &ZipstreamError, json_mode: bool) {
    let mode = if json_mode {
        OutputMode::Json
    } else {
        OutputMode::Human
    };
    let progress = Progress::new(None, mode, "");
    progress.emit_error(&err.to_string());
}
