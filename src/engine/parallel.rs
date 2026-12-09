use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use crc32fast::Hasher;
use flate2::{Decompress, FlushDecompress, Status};
use reqwest::Client;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::cli::RunConfig;
use crate::engine::planner::{CHUNK_SIZE, PlannedFile, WorkItem, build_work_plan};
use crate::error::ZipstreamError;
use crate::fs_util::{
    PartialFileTracker, apply_metadata, matches_existing_size, preallocate_file, write_all_at,
};
use crate::http::format_reqwest_error;
use crate::http::range::{
    RateLimitGate, effective_max_retries, fetch_range_bytes, fetch_range_bytes_progress,
    fetch_range_bytes_with_options, is_retryable, open_range_stream_once, retry_delay,
    wait_cancelled,
};
use crate::path::{
    PathFilter, StripMode, WrapMode, allocate_wrapper_dir, compute_auto_strip_depth,
    has_multiple_roots, is_bad_filename, normalize_entry_path, now_unix_seconds,
    resolve_wrapper_name, strip_components,
};
use crate::progress::{OutputMode, Progress, format_bytes};
use crate::zip::CompressionMethod;
use crate::zip::central_dir::{
    CentralDirEntry, EocdLookup, locate_eocd, parse_central_directory, parse_lfh_header_len,
    parse_zip64_eocd,
};

const EOCD_TAIL_PROBE_BYTES: u64 = 65_557;
const FILE_BUF_SIZE: usize = 128 * 1024;
const INFLATE_OUT_BUF: usize = 64 * 1024;
/// Store streams directly to disk via pwrite (no reorder RAM), so larger segments
/// dramatically cut HTTP Range request count (avoiding CDN 429 rate limits).
const STORE_MIN_SEGMENT_SIZE: u64 = 8 * 1024 * 1024;
const STORE_MAX_SEGMENT_SIZE: u64 = 96 * 1024 * 1024;

pub async fn run_parallel_range(
    range_client: &Client,
    config: &RunConfig,
    final_url: &str,
    total_size: u64,
    content_disposition: Option<&str>,
    tracker: Arc<PartialFileTracker>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ZipstreamError> {
    let rate_gate = RateLimitGate::new(config.jobs);

    // 1. Fetch tail to locate EOCD / Zip64 EOCD
    let tail_len = total_size.min(EOCD_TAIL_PROBE_BYTES);
    let tail_start = total_size - tail_len;
    let tail_bytes = fetch_range_bytes(
        range_client,
        final_url,
        tail_start,
        total_size - 1,
        config.retries,
        &rate_gate,
        &cancel,
    )
    .await?;

    let (cd_offset, cd_size, total_entries) = match locate_eocd(&tail_bytes, tail_start)? {
        EocdLookup::Ready {
            cd_offset,
            cd_size,
            total_entries,
        } => (cd_offset, cd_size, total_entries),
        EocdLookup::NeedZip64Eocd { offset } => {
            let z64_end = (offset + 55).min(total_size - 1);
            let z64_bytes = fetch_range_bytes(
                range_client,
                final_url,
                offset,
                z64_end,
                config.retries,
                &rate_gate,
                &cancel,
            )
            .await?;
            match parse_zip64_eocd(&z64_bytes)? {
                EocdLookup::Ready {
                    cd_offset,
                    cd_size,
                    total_entries,
                } => (cd_offset, cd_size, total_entries),
                EocdLookup::NeedZip64Eocd { .. } => {
                    return Err(ZipstreamError::BadZip("recursive Zip64 EOCD".into()));
                }
            }
        }
    };

    // 2. Fetch Central Directory (may already live inside `tail_bytes` for small archives!)
    let cd_bytes: Bytes = if cd_size == 0 {
        Bytes::new()
    } else if cd_offset >= tail_start && (cd_offset - tail_start) + cd_size <= tail_bytes.len() as u64 {
        let rel = (cd_offset - tail_start) as usize;
        tail_bytes.slice(rel..rel + cd_size as usize)
    } else {
        if cd_offset + cd_size > total_size {
            return Err(ZipstreamError::BadZip(
                "Central Directory extends past end of archive".into(),
            ));
        }
        fetch_range_bytes(
            range_client,
            final_url,
            cd_offset,
            cd_offset + cd_size - 1,
            config.retries,
            &rate_gate,
            &cancel,
        )
        .await?
    };

    let all_entries = parse_central_directory(&cd_bytes, total_entries)?;

    // Handle --list early
    if config.list {
        let filter = PathFilter::new(&config.include, &config.exclude)?;
        let mut stdout = io::stdout().lock();
        for e in &all_entries {
            if is_bad_filename(&e.filename) {
                continue;
            }
            let norm = normalize_entry_path(&e.filename, e.is_dir);
            if !filter.matches(&norm) {
                continue;
            }
            let _ = writeln!(
                stdout,
                "{:>10}  {}",
                if e.is_dir {
                    "-".to_string()
                } else {
                    format_bytes(e.uncompressed_size)
                },
                norm
            );
        }
        return Ok(());
    }

    // Build sorted table of all LFH offsets so every entry knows its exact upper bound
    let mut all_offsets: Vec<u64> = all_entries.iter().map(|e| e.local_header_offset).collect();
    all_offsets.sort_unstable();
    all_offsets.dedup();

    let next_offset_for = |offset: u64| -> u64 {
        match all_offsets.binary_search(&offset) {
            Ok(idx) if idx + 1 < all_offsets.len() => all_offsets[idx + 1],
            _ => cd_offset,
        }
    };

    let output_mode = if config.json {
        OutputMode::Json
    } else {
        OutputMode::Human
    };
    let mode_label = format!("parallel {}x", config.jobs);

    // Filter bad filenames & compute auto-strip depth on all valid archive entries
    let mut valid_entries: Vec<(&CentralDirEntry, String)> = Vec::with_capacity(all_entries.len());
    let mut warnings: Vec<String> = Vec::new();
    for entry in &all_entries {
        if entry.is_encrypted {
            return Err(ZipstreamError::EncryptedZip);
        }
        if is_bad_filename(&entry.filename) {
            warnings.push(format!("skipping bad filename: {}", entry.filename));
            continue;
        }
        let norm = normalize_entry_path(&entry.filename, entry.is_dir);
        if norm.is_empty() {
            continue;
        }
        valid_entries.push((entry, norm));
    }

    let strip_n: u32 = match config.strip_mode {
        StripMode::None => 0,
        StripMode::Count(n) => n,
        StripMode::Auto => {
            let pairs: Vec<(String, bool)> = valid_entries
                .iter()
                .map(|(e, norm)| (norm.clone(), e.is_dir))
                .collect();
            compute_auto_strip_depth(&pairs)
        }
    };

    let filter = PathFilter::new(&config.include, &config.exclude)?;

    // Determine stripped paths and wrap mode
    let mut candidate_entries: Vec<(&CentralDirEntry, String)> = Vec::new();
    for (entry, norm) in &valid_entries {
        if !filter.matches(norm) {
            continue;
        }
        let Some(stripped) = strip_components(norm, strip_n) else {
            continue;
        };
        if !entry.is_dir && !entry.compression_method.is_supported() {
            warnings.push(format!(
                "skipping {}: unsupported compression method {}",
                entry.filename,
                entry.compression_method.raw_id()
            ));
            continue;
        }
        candidate_entries.push((*entry, stripped.to_string()));
    }

    // Decide wrapping (only meaningful when strip_mode is None)
    let is_cwd = config.output_dir.as_os_str() == ".";
    let stripped_list: Vec<String> = candidate_entries.iter().map(|(_, p)| p.clone()).collect();
    let should_wrap = if config.strip_mode != StripMode::None || candidate_entries.is_empty() {
        false
    } else {
        match config.wrap_mode {
            WrapMode::Always => true,
            WrapMode::Never => false,
            WrapMode::Auto => is_cwd && has_multiple_roots(&stripped_list),
        }
    };

    let wrapper_name: Option<String> = if should_wrap {
        let base = resolve_wrapper_name(final_url, content_disposition, now_unix_seconds());
        if config.dry_run {
            Some(base)
        } else {
            fs::create_dir_all(&config.output_dir)?;
            Some(allocate_wrapper_dir(&config.output_dir, &base)?)
        }
    } else {
        None
    };

    if !config.dry_run {
        fs::create_dir_all(&config.output_dir)?;
    }

    let base_out = match &wrapper_name {
        Some(w) => config.output_dir.join(w),
        None => config.output_dir.clone(),
    };

    let mut dirs_to_create: Vec<PathBuf> = Vec::new();
    let mut planned_files: Vec<PlannedFile> = Vec::new();

    for (entry, stripped) in candidate_entries {
        let rel = stripped.trim_end_matches('/');
        let display_rel = match &wrapper_name {
            Some(w) => format!("{w}/{rel}"),
            None => rel.to_string(),
        };
        let dest_path = base_out.join(rel);

        if entry.is_dir {
            dirs_to_create.push(dest_path);
            continue;
        }

        if config.skip_existing && matches_existing_size(&dest_path, entry.uncompressed_size) {
            continue;
        }

        planned_files.push(PlannedFile {
            archive_path: entry.filename.clone(),
            display_rel_path: display_rel,
            dest_path,
            compression_method: entry.compression_method,
            crc32: entry.crc32,
            compressed_size: entry.compressed_size,
            uncompressed_size: entry.uncompressed_size,
            local_header_offset: entry.local_header_offset,
            next_entry_offset: next_offset_for(entry.local_header_offset),
            unix_mode: entry.unix_mode,
            mtime_unix: entry.mtime_unix,
        });
    }

    // Handle --dry-run
    if config.dry_run {
        let mut stdout = io::stdout().lock();
        for f in &planned_files {
            let _ = writeln!(stdout, "{} -> {}", f.archive_path, f.dest_path.display());
        }
        return Ok(());
    }

    let planned_bytes: u64 = planned_files.iter().map(|f| f.compressed_size).sum();
    let progress = Arc::new(Progress::new(
        Some(planned_bytes),
        output_mode,
        mode_label,
    ));

    for w in &warnings {
        progress.print_warning(w);
    }

    // Create directories upfront
    for dir in &dirs_to_create {
        if let Err(e) = fs::create_dir_all(dir) {
            progress.print_warning(&format!(
                "failed to create directory {}: {e}",
                dir.display()
            ));
        }
    }

    // Build work plan (coalesced small batches + chunked large files)
    let work_items = build_work_plan(planned_files);
    let mut batches = Vec::new();
    let mut large_files = Vec::new();
    for item in work_items {
        match item {
            WorkItem::CoalescedBatch {
                range_start,
                range_end_inclusive,
                files,
            } => batches.push((range_start, range_end_inclusive, files)),
            WorkItem::ChunkedLargeFile(f) => large_files.push(f),
        }
    }

    let jobs_sem = Arc::new(Semaphore::new(config.jobs));

    // 3a. Execute coalesced batches concurrently (up to `jobs` in flight), fail-fast + cancellable
    if !batches.is_empty() {
        let mut set: JoinSet<Result<(), ZipstreamError>> = JoinSet::new();
        let mut batch_iter = batches.into_iter().peekable();

        loop {
            if batch_iter.peek().is_none() && set.is_empty() {
                break;
            }

            if batch_iter.peek().is_some() {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(cancel.clone()) => {
                        set.abort_all();
                        return Err(ZipstreamError::Interrupted);
                    }
                    Some(res) = set.join_next(), if !set.is_empty() => {
                        match res {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                set.abort_all();
                                return Err(err);
                            }
                            Err(join_err) => {
                                set.abort_all();
                                return Err(ZipstreamError::Io(io::Error::other(join_err.to_string())));
                            }
                        }
                    }
                    permit = jobs_sem.clone().acquire_owned() => {
                        let permit = permit.map_err(|_| ZipstreamError::Interrupted)?;
                        let (start, end_incl, files) = batch_iter.next().unwrap();
                        let client = range_client.clone();
                        let url = final_url.to_string();
                        let retries = config.retries;
                        let rate_gate = rate_gate.clone();
                        let progress = progress.clone();
                        let tracker = tracker.clone();
                        let cancel = cancel.clone();

                        set.spawn(async move {
                            let _permit = permit;
                            process_coalesced_batch(
                                &client,
                                &url,
                                start,
                                end_incl,
                                files,
                                retries,
                                &rate_gate,
                                progress,
                                tracker,
                                cancel,
                            )
                            .await
                        });
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(cancel.clone()) => {
                        set.abort_all();
                        return Err(ZipstreamError::Interrupted);
                    }
                    res = set.join_next() => {
                        match res {
                            Some(Ok(Ok(()))) => {}
                            Some(Ok(Err(err))) => {
                                set.abort_all();
                                return Err(err);
                            }
                            Some(Err(join_err)) => {
                                set.abort_all();
                                return Err(ZipstreamError::Io(io::Error::other(join_err.to_string())));
                            }
                            None => break,
                        }
                    }
                }
            }
        }
    }

    // 3b. Execute large chunk-split files (each saturates all `jobs` connections with bounded RAM)
    for file in large_files {
        if *cancel.borrow() {
            return Err(ZipstreamError::Interrupted);
        }
        if config.verbose {
            progress.log_verbose(&format!(
                "large file: '{}' offset={} comp={} uncomp={} method={:?}",
                file.display_rel_path,
                file.local_header_offset,
                file.compressed_size,
                file.uncompressed_size,
                file.compression_method
            ));
        }
        process_large_file(
            range_client,
            final_url,
            total_size,
            file,
            config.jobs,
            config.retries,
            config.verbose,
            rate_gate.clone(),
            progress.clone(),
            tracker.clone(),
            cancel.clone(),
        )
        .await?;
    }

    let output_label = config.output_dir.to_string_lossy();
    progress.finish(&output_label);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn process_coalesced_batch(
    client: &Client,
    url: &str,
    range_start: u64,
    range_end_inclusive: u64,
    files: Vec<PlannedFile>,
    retries: u32,
    rate_gate: &Arc<RateLimitGate>,
    progress: Arc<Progress>,
    tracker: Arc<PartialFileTracker>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ZipstreamError> {
    if let Some(first) = files.first() {
        progress.set_current_file(&first.display_rel_path);
    }

    let raw = fetch_range_bytes_with_options(
        client,
        url,
        range_start,
        range_end_inclusive,
        retries,
        rate_gate,
        Some(&progress),
        false,
        &cancel,
    )
    .await?;

    // Extract entries from the fetched batch on a blocking thread (SIMD inflate + disk I/O)
    tokio::task::spawn_blocking(move || -> Result<(), ZipstreamError> {
        for f in files {
            if *cancel.borrow() {
                return Err(ZipstreamError::Interrupted);
            }
            let rel_lfh = (f.local_header_offset - range_start) as usize;
            if rel_lfh + 30 > raw.len() {
                return Err(ZipstreamError::BadZip(format!(
                    "batch missing LFH for {}",
                    f.archive_path
                )));
            }
            let lfh_len = parse_lfh_header_len(&raw[rel_lfh..rel_lfh + 30])?;
            let data_start = rel_lfh + lfh_len;
            let data_end = data_start + f.compressed_size as usize;
            if data_end > raw.len() {
                return Err(ZipstreamError::BadZip(format!(
                    "batch truncated payload for {}",
                    f.archive_path
                )));
            }
            let payload = &raw[data_start..data_end];
            extract_in_memory_entry(&f, payload, &tracker)?;
            progress.add_bytes(f.compressed_size);
            progress.on_file_extracted(&f.display_rel_path);
        }
        Ok(())
    })
    .await
    .map_err(|e| ZipstreamError::Io(io::Error::other(e.to_string())))?
}

fn extract_in_memory_entry(
    f: &PlannedFile,
    payload: &[u8],
    tracker: &PartialFileTracker,
) -> Result<(), ZipstreamError> {
    if let Some(parent) = f.dest_path.parent() {
        fs::create_dir_all(parent)?;
    }
    tracker.register(f.dest_path.clone());
    let file = File::create(&f.dest_path)?;
    let mut writer = BufWriter::with_capacity(FILE_BUF_SIZE, file);
    let mut hasher = Hasher::new();

    match f.compression_method {
        CompressionMethod::Store => {
            hasher.update(payload);
            writer.write_all(payload)?;
        }
        CompressionMethod::Deflate => {
            let mut decomp = Decompress::new(false);
            let mut out_buf = vec![0u8; INFLATE_OUT_BUF];
            let mut in_pos = 0usize;

            loop {
                let before_in = decomp.total_in();
                let before_out = decomp.total_out();
                let status = decomp
                    .decompress(&payload[in_pos..], &mut out_buf, FlushDecompress::None)
                    .map_err(|e| ZipstreamError::Decompress {
                        file: f.archive_path.clone(),
                        detail: e.to_string(),
                    })?;
                let consumed = (decomp.total_in() - before_in) as usize;
                let produced = (decomp.total_out() - before_out) as usize;
                in_pos += consumed;
                if produced > 0 {
                    hasher.update(&out_buf[..produced]);
                    writer.write_all(&out_buf[..produced])?;
                }
                match status {
                    Status::StreamEnd => break,
                    Status::Ok | Status::BufError => {
                        if consumed == 0 && produced == 0 && in_pos >= payload.len() {
                            if payload.is_empty() && f.uncompressed_size == 0 {
                                break;
                            }
                            return Err(ZipstreamError::Decompress {
                                file: f.archive_path.clone(),
                                detail: "truncated deflate payload".into(),
                            });
                        }
                    }
                }
            }
        }
        CompressionMethod::Unsupported(_) => unreachable!(),
    }

    writer.flush()?;
    drop(writer);

    let actual_crc = hasher.finalize();
    if f.crc32 != 0 && actual_crc != f.crc32 {
        let _ = fs::remove_file(&f.dest_path);
        tracker.mark_complete(&f.dest_path);
        return Err(ZipstreamError::CrcMismatch {
            file: f.archive_path.clone(),
            expected: f.crc32,
            actual: actual_crc,
        });
    }

    tracker.mark_complete(&f.dest_path);
    apply_metadata(&f.dest_path, f.unix_mode, f.mtime_unix);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn process_large_file(
    client: &Client,
    url: &str,
    total_archive_size: u64,
    f: PlannedFile,
    jobs: usize,
    retries: u32,
    verbose: bool,
    rate_gate: Arc<RateLimitGate>,
    progress: Arc<Progress>,
    tracker: Arc<PartialFileTracker>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ZipstreamError> {
    progress.set_current_file(&f.display_rel_path);

    // Resolve exact payload start offset via a tiny 30-byte LFH Range read
    let lfh_end = (f.local_header_offset + 29).min(total_archive_size - 1);
    if verbose {
        progress.log_verbose(&format!(
            "reading LFH bytes={}-{lfh_end} for '{}'",
            f.local_header_offset, f.display_rel_path
        ));
    }
    let lfh_prefix = fetch_range_bytes_with_options(
        client,
        url,
        f.local_header_offset,
        lfh_end,
        retries,
        &rate_gate,
        Some(&progress),
        false,
        &cancel,
    )
    .await?;
    let lfh_len = parse_lfh_header_len(&lfh_prefix)? as u64;
    let data_offset = f.local_header_offset + lfh_len;
    if verbose {
        progress.log_verbose(&format!(
            "resolved LFH len={lfh_len}, data_offset={data_offset} for '{}'",
            f.display_rel_path
        ));
    }

    if data_offset + f.compressed_size > total_archive_size {
        return Err(ZipstreamError::BadZip(format!(
            "entry '{}' extends past archive end",
            f.archive_path
        )));
    }

    if let Some(parent) = f.dest_path.parent() {
        fs::create_dir_all(parent)?;
    }

    match f.compression_method {
        CompressionMethod::Store => {
            extract_large_store(
                client,
                url,
                &f,
                data_offset,
                jobs,
                retries,
                verbose,
                rate_gate,
                progress,
                tracker,
                cancel,
            )
            .await
        }
        CompressionMethod::Deflate => {
            extract_large_deflate(
                client,
                url,
                &f,
                data_offset,
                jobs,
                retries,
                rate_gate,
                progress,
                tracker,
                cancel,
            )
            .await
        }
        CompressionMethod::Unsupported(_) => unreachable!(),
    }
}

/// Parallel segmented Store extraction: preallocates output file, divides payload into
/// large segments (up to 64 MB, typically 1 segment per worker to minimize HTTP request count
/// and avoid CDN rate limits), streams directly via `pwrite`/`write_all_at` with resumable
/// retries, and merges CRCs with `Hasher::combine`.
#[allow(clippy::too_many_arguments)]
async fn extract_large_store(
    client: &Client,
    url: &str,
    f: &PlannedFile,
    data_offset: u64,
    jobs: usize,
    retries: u32,
    verbose: bool,
    rate_gate: Arc<RateLimitGate>,
    progress: Arc<Progress>,
    tracker: Arc<PartialFileTracker>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ZipstreamError> {
    tracker.register(f.dest_path.clone());
    let file = File::create(&f.dest_path)?;
    preallocate_file(&file, f.uncompressed_size)?;
    let shared_file = Arc::new(file);

    let total_len = f.compressed_size;
    let active_jobs = rate_gate.current_limit().min(jobs).max(1);
    let segment_size = total_len
        .div_ceil(active_jobs as u64)
        .clamp(STORE_MIN_SEGMENT_SIZE, STORE_MAX_SEGMENT_SIZE);
    let num_chunks = total_len.div_ceil(segment_size) as usize;
    if verbose {
        progress.log_verbose(&format!(
            "store plan: {num_chunks} segments x {} for '{}'",
            crate::progress::format_bytes(segment_size),
            f.display_rel_path
        ));
    }

    let sem = Arc::new(Semaphore::new(jobs.max(1)));
    let mut set: JoinSet<Result<(usize, u32, u64), ZipstreamError>> = JoinSet::new();
    let mut results: Vec<(usize, u32, u64)> = Vec::with_capacity(num_chunks);
    let mut next_idx = 0usize;

    loop {
        if next_idx >= num_chunks && set.is_empty() {
            break;
        }

        if next_idx < num_chunks {
            tokio::select! {
                biased;
                _ = wait_cancelled(cancel.clone()) => {
                    set.abort_all();
                    return Err(ZipstreamError::Interrupted);
                }
                Some(res) = set.join_next(), if !set.is_empty() => {
                    match res {
                        Ok(Ok(item)) => results.push(item),
                        Ok(Err(err)) => {
                            set.abort_all();
                            return Err(err);
                        }
                        Err(join_err) => {
                            set.abort_all();
                            return Err(ZipstreamError::Io(io::Error::other(join_err.to_string())));
                        }
                    }
                }
                permit = sem.clone().acquire_owned() => {
                    let permit = permit.map_err(|_| ZipstreamError::Interrupted)?;
                    let idx = next_idx;
                    next_idx += 1;

                    let rel_start = idx as u64 * segment_size;
                    let chunk_len = (total_len - rel_start).min(segment_size);
                    let abs_start = data_offset + rel_start;
                    let abs_end = abs_start + chunk_len - 1;

                    let client = client.clone();
                    let url = url.to_string();
                    let file = shared_file.clone();
                    let rate_gate = rate_gate.clone();
                    let progress = progress.clone();
                    let cancel = cancel.clone();

                    set.spawn(async move {
                        let _permit = permit;
                        download_store_segment(
                            &client,
                            &url,
                            abs_start,
                            abs_end,
                            rel_start,
                            chunk_len,
                            file,
                            retries,
                            rate_gate,
                            progress,
                            cancel,
                        )
                        .await
                        .map(|crc| (idx, crc, chunk_len))
                    });
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = wait_cancelled(cancel.clone()) => {
                    set.abort_all();
                    return Err(ZipstreamError::Interrupted);
                }
                res = set.join_next() => {
                    match res {
                        Some(Ok(Ok(item))) => results.push(item),
                        Some(Ok(Err(err))) => {
                            set.abort_all();
                            return Err(err);
                        }
                        Some(Err(join_err)) => {
                            set.abort_all();
                            return Err(ZipstreamError::Io(io::Error::other(join_err.to_string())));
                        }
                        None => break,
                    }
                }
            }
        }
    }

    drop(shared_file);

    results.sort_unstable_by_key(|(idx, _, _)| *idx);
    let mut combined = Hasher::new();
    for (_, crc, len) in results {
        combined.combine(&Hasher::new_with_initial_len(crc, len));
    }
    let actual_crc = combined.finalize();

    if f.crc32 != 0 && actual_crc != f.crc32 {
        let _ = fs::remove_file(&f.dest_path);
        tracker.mark_complete(&f.dest_path);
        return Err(ZipstreamError::CrcMismatch {
            file: f.archive_path.clone(),
            expected: f.crc32,
            actual: actual_crc,
        });
    }

    tracker.mark_complete(&f.dest_path);
    apply_metadata(&f.dest_path, f.unix_mode, f.mtime_unix);
    progress.on_file_extracted(&f.display_rel_path);
    Ok(())
}

/// Download a Store segment `[abs_start, abs_end]` directly to `file` at `file_offset`,
/// resuming from `abs_start + written` on transient network/429/5xx errors without
/// re-downloading already-written bytes.
#[allow(clippy::too_many_arguments)]
async fn download_store_segment(
    client: &Client,
    url: &str,
    abs_start: u64,
    abs_end: u64,
    file_offset: u64,
    expected_len: u64,
    file: Arc<File>,
    retries: u32,
    rate_gate: Arc<RateLimitGate>,
    progress: Arc<Progress>,
    cancel: watch::Receiver<bool>,
) -> Result<u32, ZipstreamError> {
    const WRITE_FLUSH_THRESHOLD: usize = 256 * 1024;

    let mut hasher = Hasher::new();
    let mut flushed_written: u64 = 0;
    let mut attempt: u32 = 0;

    while flushed_written < expected_len {
        if *cancel.borrow() {
            return Err(ZipstreamError::Interrupted);
        }

        let cur_start = abs_start + flushed_written;
        let step_res: Result<(), ZipstreamError> = async {
            let (mut resp, _slot) =
                open_range_stream_once(client, url, cur_start, abs_end, &rate_gate, &cancel)
                    .await?;
            let mut write_buf = Vec::with_capacity(WRITE_FLUSH_THRESHOLD);

            while let Some(piece) = tokio::select! {
                c = resp.chunk() => c.map_err(|e| ZipstreamError::Network(format_reqwest_error(&e)))?,
                _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
            } {
                if piece.is_empty() {
                    continue;
                }
                let pending_total = flushed_written + write_buf.len() as u64 + piece.len() as u64;
                if pending_total > expected_len {
                    return Err(ZipstreamError::Network(
                        "range stream exceeded expected segment length".into(),
                    ));
                }
                write_buf.extend_from_slice(&piece);

                if write_buf.len() >= WRITE_FLUSH_THRESHOLD {
                    let to_write =
                        std::mem::replace(&mut write_buf, Vec::with_capacity(WRITE_FLUSH_THRESHOLD));
                    let len = to_write.len() as u64;
                    let pos = file_offset + flushed_written;
                    let f = file.clone();
                    let buf_back = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
                        write_all_at(&f, pos, &to_write)?;
                        Ok(to_write)
                    })
                    .await
                    .map_err(|e| ZipstreamError::Io(io::Error::other(e.to_string())))??;
                    hasher.update(&buf_back);
                    flushed_written += len;
                    progress.add_bytes(len);
                }
            }

            if !write_buf.is_empty() {
                let len = write_buf.len() as u64;
                let pos = file_offset + flushed_written;
                let f = file.clone();
                let buf_back = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
                    write_all_at(&f, pos, &write_buf)?;
                    Ok(write_buf)
                })
                .await
                .map_err(|e| ZipstreamError::Io(io::Error::other(e.to_string())))??;
                hasher.update(&buf_back);
                flushed_written += len;
                progress.add_bytes(len);
            }

            if flushed_written < expected_len {
                return Err(ZipstreamError::Network(format!(
                    "truncated store segment: got {flushed_written}/{expected_len} bytes"
                )));
            }
            Ok(())
        }
        .await;

        match step_res {
            Ok(()) => break,
            Err(err) if is_retryable(&err) && attempt < effective_max_retries(&err, retries) => {
                attempt += 1;
                let max_for_err = effective_max_retries(&err, retries);
                let delay = retry_delay(&err, attempt);
                if matches!(err, ZipstreamError::HttpStatus { status: 429, .. }) {
                    rate_gate.on_rate_limited(delay, Some(&progress));
                } else {
                    progress.print_warning(&format!(
                        "segment bytes={cur_start}-{abs_end} failed ({err}), retrying in {:.1}s ({attempt}/{max_for_err})",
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

    Ok(hasher.finalize())
}

/// Parallel chunked Deflate extraction: downloads compressed chunks in parallel into a
/// semaphore-bounded reorder window (<= `jobs * CHUNK_SIZE` RAM) and feeds them in order
/// into SIMD `flate2::Decompress` + `crc32fast` + `BufWriter`.
#[allow(clippy::too_many_arguments)]
async fn extract_large_deflate(
    client: &Client,
    url: &str,
    f: &PlannedFile,
    data_offset: u64,
    jobs: usize,
    retries: u32,
    rate_gate: Arc<RateLimitGate>,
    progress: Arc<Progress>,
    tracker: Arc<PartialFileTracker>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ZipstreamError> {
    tracker.register(f.dest_path.clone());
    let out_path = f.dest_path.clone();
    let archive_path = f.archive_path.clone();
    let expected_crc = f.crc32;

    let total_len = f.compressed_size;
    let num_chunks = total_len.div_ceil(CHUNK_SIZE) as usize;
    let window_slots = jobs.max(2);
    let window_sem = Arc::new(Semaphore::new(window_slots));
    let (tx, mut rx) = mpsc::unbounded_channel::<(usize, Bytes, OwnedSemaphorePermit)>();

    // Consumer: reorders compressed chunks and inflates sequentially on a blocking thread
    let cancel_consumer = cancel.clone();
    let consumer_handle = tokio::task::spawn_blocking(move || -> Result<u32, ZipstreamError> {
        let file = File::create(&out_path)?;
        let mut writer = BufWriter::with_capacity(FILE_BUF_SIZE, file);
        let mut decomp = Decompress::new(false);
        let mut out_buf = vec![0u8; INFLATE_OUT_BUF];
        let mut hasher = Hasher::new();
        let mut reorder: BTreeMap<usize, (Bytes, OwnedSemaphorePermit)> = BTreeMap::new();
        let mut next_idx = 0usize;
        let mut finished_stream = false;

        while next_idx < num_chunks {
            if *cancel_consumer.borrow() {
                return Err(ZipstreamError::Interrupted);
            }
            let (chunk, _permit) = if let Some(ready) = reorder.remove(&next_idx) {
                ready
            } else {
                let Some((idx, data, permit)) = rx.blocking_recv() else {
                    if *cancel_consumer.borrow() {
                        return Err(ZipstreamError::Interrupted);
                    }
                    return Err(ZipstreamError::Network(
                        "compressed chunk producer closed prematurely".into(),
                    ));
                };
                if idx == next_idx {
                    (data, permit)
                } else {
                    reorder.insert(idx, (data, permit));
                    continue;
                }
            };

            let mut in_pos = 0usize;
            while in_pos < chunk.len() && !finished_stream {
                let before_in = decomp.total_in();
                let before_out = decomp.total_out();
                let status = decomp
                    .decompress(&chunk[in_pos..], &mut out_buf, FlushDecompress::None)
                    .map_err(|e| ZipstreamError::Decompress {
                        file: archive_path.clone(),
                        detail: e.to_string(),
                    })?;
                let consumed = (decomp.total_in() - before_in) as usize;
                let produced = (decomp.total_out() - before_out) as usize;
                in_pos += consumed;
                if produced > 0 {
                    hasher.update(&out_buf[..produced]);
                    writer.write_all(&out_buf[..produced])?;
                }
                match status {
                    Status::StreamEnd => {
                        finished_stream = true;
                        break;
                    }
                    Status::Ok | Status::BufError => {
                        if consumed == 0 && produced == 0 {
                            break;
                        }
                    }
                }
            }

            next_idx += 1;
            // `_permit` drops here, unblocking the next Range downloader!
        }

        // Flush any remaining buffered output bytes from decompressor
        if !finished_stream {
            loop {
                let before_out = decomp.total_out();
                let status = decomp
                    .decompress(&[], &mut out_buf, FlushDecompress::Finish)
                    .map_err(|e| ZipstreamError::Decompress {
                        file: archive_path.clone(),
                        detail: e.to_string(),
                    })?;
                let produced = (decomp.total_out() - before_out) as usize;
                if produced > 0 {
                    hasher.update(&out_buf[..produced]);
                    writer.write_all(&out_buf[..produced])?;
                }
                if matches!(status, Status::StreamEnd) || produced == 0 {
                    break;
                }
            }
        }

        writer.flush()?;
        Ok(hasher.finalize())
    });

    // Producers: deadlock-free coordinator that polls `producers.join_next()` concurrently
    // while acquiring `window_sem` permits, so any failed chunk aborts immediately instead
    // of deadlocking behind `reorder`.
    let mut producers: JoinSet<Result<(), ZipstreamError>> = JoinSet::new();
    let mut next_spawn = 0usize;

    loop {
        if (next_spawn >= num_chunks || tx.is_closed()) && producers.is_empty() {
            break;
        }

        if next_spawn < num_chunks && !tx.is_closed() {
            tokio::select! {
                biased;
                _ = wait_cancelled(cancel.clone()) => {
                    producers.abort_all();
                    drop(tx);
                    return Err(ZipstreamError::Interrupted);
                }
                Some(res) = producers.join_next(), if !producers.is_empty() => {
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            producers.abort_all();
                            drop(tx);
                            return Err(err);
                        }
                        Err(join_err) => {
                            producers.abort_all();
                            drop(tx);
                            return Err(ZipstreamError::Io(io::Error::other(join_err.to_string())));
                        }
                    }
                }
                permit = window_sem.clone().acquire_owned() => {
                    let permit = permit.map_err(|_| ZipstreamError::Interrupted)?;
                    if tx.is_closed() {
                        drop(permit);
                        break;
                    }
                    let idx = next_spawn;
                    next_spawn += 1;

                    let rel_start = idx as u64 * CHUNK_SIZE;
                    let chunk_len = (total_len - rel_start).min(CHUNK_SIZE);
                    let abs_start = data_offset + rel_start;
                    let abs_end = abs_start + chunk_len - 1;

                    let client = client.clone();
                    let url = url.to_string();
                    let tx = tx.clone();
                    let rate_gate = rate_gate.clone();
                    let progress = progress.clone();
                    let cancel = cancel.clone();

                    producers.spawn(async move {
                        let bytes = fetch_range_bytes_progress(
                            &client,
                            &url,
                            abs_start,
                            abs_end,
                            retries,
                            &rate_gate,
                            Some(&progress),
                            &cancel,
                        )
                        .await?;
                        // Transfer permit ownership to consumer so memory stays bounded until decompressed
                        let _ = tx.send((idx, bytes, permit));
                        Ok(())
                    });
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = wait_cancelled(cancel.clone()) => {
                    producers.abort_all();
                    drop(tx);
                    return Err(ZipstreamError::Interrupted);
                }
                res = producers.join_next() => {
                    match res {
                        Some(Ok(Ok(()))) => {}
                        Some(Ok(Err(err))) => {
                            producers.abort_all();
                            drop(tx);
                            return Err(err);
                        }
                        Some(Err(join_err)) => {
                            producers.abort_all();
                            drop(tx);
                            return Err(ZipstreamError::Io(io::Error::other(join_err.to_string())));
                        }
                        None => break,
                    }
                }
            }
        }
    }
    drop(tx);

    let actual_crc = tokio::select! {
        res = consumer_handle => res.map_err(|e| ZipstreamError::Io(io::Error::other(e.to_string())))??,
        _ = wait_cancelled(cancel.clone()) => return Err(ZipstreamError::Interrupted),
    };

    if expected_crc != 0 && actual_crc != expected_crc {
        let _ = fs::remove_file(&f.dest_path);
        tracker.mark_complete(&f.dest_path);
        return Err(ZipstreamError::CrcMismatch {
            file: f.archive_path.clone(),
            expected: expected_crc,
            actual: actual_crc,
        });
    }

    tracker.mark_complete(&f.dest_path);
    apply_metadata(&f.dest_path, f.unix_mode, f.mtime_unix);
    progress.on_file_extracted(&f.display_rel_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_combine_matches_sequential() {
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i.wrapping_mul(31) & 0xff) as u8).collect();
        let mut seq = Hasher::new();
        seq.update(&data);
        let expected = seq.finalize();

        let mut combined = Hasher::new();
        for chunk in data.chunks(123_457) {
            let mut h = Hasher::new();
            h.update(chunk);
            combined.combine(&Hasher::new_with_initial_len(h.finalize(), chunk.len() as u64));
        }
        assert_eq!(combined.finalize(), expected);
    }
}
