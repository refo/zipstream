use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use reqwest::Response;
use tokio::sync::{mpsc, watch};

use crate::cli::RunConfig;
use crate::error::ZipstreamError;
use crate::fs_util::{
    PartialFileTracker, apply_metadata, hoist_single_dirs, matches_existing_size,
};
use crate::http::format_reqwest_error;
use crate::http::range::wait_cancelled;
use crate::path::{
    PathFilter, StripMode, WrapMode, allocate_wrapper_dir, first_component, is_bad_filename,
    normalize_entry_path, now_unix_seconds, resolve_wrapper_name, strip_components,
};
use crate::progress::{OutputMode, Progress, format_bytes};
use crate::zip::stream::ZipStreamReader;

const STREAM_CHANNEL_CAPACITY: usize = 32;
const FILE_BUF_SIZE: usize = 128 * 1024;

/// Bridges an async `tokio::sync::mpsc::Receiver<Result<Bytes, ZipstreamError>>`
/// into a synchronous `std::io::Read` for the blocking extraction stage.
struct ChannelReader {
    rx: mpsc::Receiver<Result<Bytes, ZipstreamError>>,
    cancel: watch::Receiver<bool>,
    current: Bytes,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: mpsc::Receiver<Result<Bytes, ZipstreamError>>, cancel: watch::Receiver<bool>) -> Self {
        Self {
            rx,
            cancel,
            current: Bytes::new(),
            pos: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if *self.cancel.borrow() {
            return Err(io::Error::other("interrupted"));
        }
        while self.pos >= self.current.len() {
            match self.rx.blocking_recv() {
                Some(Ok(bytes)) => {
                    if *self.cancel.borrow() {
                        return Err(io::Error::other("interrupted"));
                    }
                    if bytes.is_empty() {
                        continue;
                    }
                    self.current = bytes;
                    self.pos = 0;
                }
                Some(Err(err)) => {
                    return Err(io::Error::other(err.to_string()));
                }
                None => return Ok(0),
            }
        }
        let avail = self.current.len() - self.pos;
        let n = avail.min(buf.len());
        buf[..n].copy_from_slice(&self.current[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Mode B: 3-stage pipelined single-stream extraction.
/// Stage 1 (async): reads HTTP response chunks into bounded channel (~2-4 MB read-ahead).
/// Stage 2+3 (blocking thread): parses Local File Headers, SIMD inflates + CRC32, writes via 128 KB BufWriter.
pub async fn run_pipelined_streaming(
    mut response: Response,
    config: &RunConfig,
    final_url: &str,
    content_length: Option<u64>,
    content_disposition: Option<&str>,
    tracker: Arc<PartialFileTracker>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ZipstreamError> {
    let (tx, rx) = mpsc::channel::<Result<Bytes, ZipstreamError>>(STREAM_CHANNEL_CAPACITY);

    let cancel_prod = cancel.clone();
    let producer = tokio::spawn(async move {
        loop {
            let chunk_res = tokio::select! {
                c = response.chunk() => c,
                _ = wait_cancelled(cancel_prod.clone()) => {
                    let _ = tx.send(Err(ZipstreamError::Interrupted)).await;
                    return;
                }
            };
            match chunk_res {
                Ok(Some(bytes)) => {
                    let sent = tokio::select! {
                        r = tx.send(Ok(bytes)) => r.is_ok(),
                        _ = wait_cancelled(cancel_prod.clone()) => {
                            let _ = tx.try_send(Err(ZipstreamError::Interrupted));
                            return;
                        }
                    };
                    if !sent {
                        return;
                    }
                }
                Ok(None) => return,
                Err(e) => {
                    let _ = tx
                        .send(Err(ZipstreamError::Network(format_reqwest_error(&e))))
                        .await;
                    return;
                }
            }
        }
    });

    let cfg = config.clone();
    let url = final_url.to_string();
    let cd = content_disposition.map(|s| s.to_string());
    let cancel_reader = cancel.clone();
    let cancel_cons = cancel.clone();

    let extract_handle = tokio::task::spawn_blocking(move || {
        extract_from_reader(
            ChannelReader::new(rx, cancel_reader),
            &cfg,
            &url,
            content_length,
            cd.as_deref(),
            tracker,
            cancel_cons,
        )
    });

    let extract_res = tokio::select! {
        res = extract_handle => res.map_err(|e| ZipstreamError::Io(io::Error::other(e.to_string())))?,
        _ = wait_cancelled(cancel.clone()) => {
            producer.abort();
            return Err(ZipstreamError::Interrupted);
        }
    };

    producer.abort();
    extract_res
}

fn extract_from_reader<R: Read>(
    reader: R,
    config: &RunConfig,
    url: &str,
    content_length: Option<u64>,
    content_disposition: Option<&str>,
    tracker: Arc<PartialFileTracker>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ZipstreamError> {
    let filter = PathFilter::new(&config.include, &config.exclude)?;
    let output_mode = if config.json {
        OutputMode::Json
    } else {
        OutputMode::Human
    };
    let progress = Progress::new(content_length, output_mode, "streaming");
    let mut zs = ZipStreamReader::new(reader);

    // For `--unwrap` / `--strip-components auto` in streaming mode:
    // If output_dir already has files, extract into a hidden staging dir inside output_dir
    // so hoisting single-child folders never interferes with pre-existing files.
    let use_auto_hoist = config.strip_mode == StripMode::Auto && !config.list && !config.dry_run;
    let strip_n = match config.strip_mode {
        StripMode::Count(n) => n,
        StripMode::None | StripMode::Auto => 0,
    };

    if !config.list && !config.dry_run {
        fs::create_dir_all(&config.output_dir)?;
    }

    let (work_root, staging_dir): (PathBuf, Option<PathBuf>) = if use_auto_hoist {
        let has_existing = fs::read_dir(&config.output_dir)
            .map(|mut it| it.next().is_some())
            .unwrap_or(false);
        if has_existing {
            let stage = config
                .output_dir
                .join(format!(".zipstream-stage-{}", std::process::id()));
            fs::create_dir_all(&stage)?;
            (stage.clone(), Some(stage))
        } else {
            (config.output_dir.clone(), None)
        }
    } else {
        (config.output_dir.clone(), None)
    };

    let is_cwd = config.output_dir.as_os_str() == ".";
    let mut first_root: Option<String> = None;
    let mut wrapper_name: Option<String> = None;

    while let Some(entry) = zs.next_entry()? {
        if *cancel.borrow() {
            cleanup_staging(&staging_dir);
            return Err(ZipstreamError::Interrupted);
        }

        if is_bad_filename(&entry.filename) {
            progress.print_warning(&format!("skipping bad filename: {}", entry.filename));
            zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
            continue;
        }

        let norm = normalize_entry_path(&entry.filename, entry.is_dir);
        if norm.is_empty() {
            zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
            continue;
        }

        if !filter.matches(&norm) {
            zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
            continue;
        }

        if config.list {
            let _ = writeln!(
                io::stdout(),
                "{:>10}  {}",
                if entry.is_dir {
                    "-".to_string()
                } else if entry.uncompressed_size > 0 || !entry.has_data_descriptor {
                    format_bytes(entry.uncompressed_size)
                } else {
                    "?".to_string()
                },
                norm
            );
            zs.skip_entry(&entry, |_| {})?;
            continue;
        }

        if !entry.is_dir && !entry.compression_method.is_supported() {
            progress.print_warning(&format!(
                "skipping {}: unsupported compression method {}",
                entry.filename,
                entry.compression_method.raw_id()
            ));
            zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
            continue;
        }

        let Some(stripped) = strip_components(&norm, strip_n) else {
            zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
            continue;
        };

        // Wrap-mode bookkeeping (only when strip_mode == None)
        if config.strip_mode == StripMode::None {
            let root = first_component(stripped.trim_end_matches('/'));
            if first_root.is_none() {
                first_root = Some(root.to_string());
                if config.wrap_mode == WrapMode::Always && wrapper_name.is_none() {
                    let base = resolve_wrapper_name(url, content_disposition, now_unix_seconds());
                    wrapper_name = if config.dry_run {
                        Some(base)
                    } else {
                        Some(allocate_wrapper_dir(&work_root, &base)?)
                    };
                }
            } else if wrapper_name.is_none() {
                let differs = first_root.as_deref() != Some(root);
                if config.wrap_mode == WrapMode::Auto && is_cwd && differs {
                    let base = resolve_wrapper_name(url, content_disposition, now_unix_seconds());
                    if config.dry_run {
                        wrapper_name = Some(base);
                    } else if let Ok(w) = allocate_wrapper_dir(&work_root, &base)
                        && let Some(prev) = &first_root
                    {
                        let src = work_root.join(prev);
                        let dst = work_root.join(&w).join(prev);
                        if fs::rename(&src, &dst).is_ok() {
                            wrapper_name = Some(w);
                        }
                    }
                }
            }
        }

        let rel = stripped.trim_end_matches('/');
        let display_rel = match &wrapper_name {
            Some(w) => format!("{w}/{rel}"),
            None => rel.to_string(),
        };
        let dest_path = match &wrapper_name {
            Some(w) => work_root.join(w).join(rel),
            None => work_root.join(rel),
        };

        if config.dry_run {
            if !entry.is_dir {
                let _ = writeln!(io::stdout(), "{} -> {}", entry.filename, dest_path.display());
            }
            zs.skip_entry(&entry, |_| {})?;
            continue;
        }

        if entry.is_dir {
            if let Err(e) = fs::create_dir_all(&dest_path) {
                progress.print_warning(&format!(
                    "failed to create directory {}: {e}",
                    dest_path.display()
                ));
            }
            zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
            continue;
        }

        if config.skip_existing
            && entry.uncompressed_size > 0
            && matches_existing_size(&dest_path, entry.uncompressed_size)
        {
            zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
            continue;
        }

        if let Some(parent) = dest_path.parent()
            && let Err(e) = fs::create_dir_all(parent)
        {
            progress.print_warning(&format!(
                "failed to create directory {}: {e}",
                parent.display()
            ));
            zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
            continue;
        }

        progress.set_current_file(&display_rel);
        tracker.register(dest_path.clone());

        let file = match File::create(&dest_path) {
            Ok(f) => f,
            Err(e) => {
                tracker.mark_complete(&dest_path);
                progress.print_warning(&format!(
                    "failed to create file {}: {e}",
                    dest_path.display()
                ));
                zs.skip_entry(&entry, |n| progress.add_bytes(n))?;
                continue;
            }
        };

        let mut writer = BufWriter::with_capacity(FILE_BUF_SIZE, file);
        let res = zs.extract_entry(&entry, &mut writer, |n| progress.add_bytes(n));
        if let Err(err) = res {
            drop(writer);
            let _ = fs::remove_file(&dest_path);
            tracker.mark_complete(&dest_path);
            cleanup_staging(&staging_dir);
            if *cancel.borrow() {
                return Err(ZipstreamError::Interrupted);
            }
            return Err(err);
        }
        writer.flush()?;
        drop(writer);

        tracker.mark_complete(&dest_path);
        apply_metadata(&dest_path, None, entry.mtime_unix);
        progress.on_file_extracted(&display_rel);
    }

    if config.list || config.dry_run {
        return Ok(());
    }

    // Complete streaming auto-unwrap hoisting
    if use_auto_hoist {
        hoist_single_dirs(&work_root)?;
        if let Some(stage) = staging_dir {
            for entry in fs::read_dir(&stage)? {
                let entry = entry?;
                let dst = config.output_dir.join(entry.file_name());
                move_into_destination(&entry.path(), &dst)?;
            }
            let _ = fs::remove_dir_all(&stage);
        }
    }

    let output_label = config.output_dir.to_string_lossy();
    progress.finish(&output_label);
    Ok(())
}

fn cleanup_staging(staging_dir: &Option<PathBuf>) {
    if let Some(stage) = staging_dir {
        let _ = fs::remove_dir_all(stage);
    }
}

fn move_into_destination(src: &std::path::Path, dst: &std::path::Path) -> io::Result<()> {
    if !dst.exists() {
        return fs::rename(src, dst);
    }
    if src.is_dir() && dst.is_dir() {
        for child in fs::read_dir(src)? {
            let child = child?;
            move_into_destination(&child.path(), &dst.join(child.file_name()))?;
        }
        fs::remove_dir(src)?;
        Ok(())
    } else {
        if dst.is_file() {
            let _ = fs::remove_file(dst);
        }
        fs::rename(src, dst)
    }
}
