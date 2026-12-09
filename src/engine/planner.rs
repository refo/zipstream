use std::path::PathBuf;

use crate::zip::CompressionMethod;

/// Default chunk size for splitting large entries and coalescing adjacent small entries (4 MB).
pub const CHUNK_SIZE: u64 = 4 * 1024 * 1024;

/// Entries with compressed_size >= this threshold are split across parallel chunk workers.
pub const LARGE_FILE_THRESHOLD: u64 = 8 * 1024 * 1024;

/// Max allowed byte gap between two adjacent small entries to coalesce into one Range batch.
pub const MAX_COALESCE_GAP: u64 = 64 * 1024;

/// Max total Range span of a single coalesced batch of small entries.
pub const MAX_COALESCE_SPAN: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PlannedFile {
    pub archive_path: String,
    pub display_rel_path: String,
    pub dest_path: PathBuf,
    pub compression_method: CompressionMethod,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
    /// Upper-bound byte offset (exclusive) where this entry's record ends in the archive
    /// (the next Central Directory entry's local_header_offset, or cd_offset).
    pub next_entry_offset: u64,
    pub unix_mode: Option<u32>,
    pub mtime_unix: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum WorkItem {
    /// One or more adjacent small/medium files fetched in a single coalesced Range request.
    CoalescedBatch {
        range_start: u64,
        range_end_inclusive: u64,
        files: Vec<PlannedFile>,
    },
    /// A large entry whose payload is split into parallel `CHUNK_SIZE` Range requests.
    ChunkedLargeFile(PlannedFile),
}

/// Partition planned files into coalesced batches (for small/medium files) and
/// chunked large-file jobs (for entries >= `LARGE_FILE_THRESHOLD`).
pub fn build_work_plan(mut files: Vec<PlannedFile>) -> Vec<WorkItem> {
    // Sort by physical archive offset so adjacent entries can be coalesced cleanly.
    files.sort_by_key(|f| f.local_header_offset);

    let mut items = Vec::new();
    let mut batch_files: Vec<PlannedFile> = Vec::new();
    let mut batch_start: u64 = 0;
    let mut batch_end_excl: u64 = 0;

    let flush_batch = |items: &mut Vec<WorkItem>,
                       batch_files: &mut Vec<PlannedFile>,
                       batch_start: u64,
                       batch_end_excl: u64| {
        if !batch_files.is_empty() && batch_end_excl > batch_start {
            items.push(WorkItem::CoalescedBatch {
                range_start: batch_start,
                range_end_inclusive: batch_end_excl - 1,
                files: std::mem::take(batch_files),
            });
        }
    };

    for file in files {
        let valid_span = file.next_entry_offset > file.local_header_offset
            && (file.next_entry_offset - file.local_header_offset)
                >= 30 + file.compressed_size;

        if file.compressed_size >= LARGE_FILE_THRESHOLD || !valid_span {
            flush_batch(&mut items, &mut batch_files, batch_start, batch_end_excl);
            items.push(WorkItem::ChunkedLargeFile(file));
            continue;
        }

        let entry_start = file.local_header_offset;
        let entry_end_excl = file.next_entry_offset;
        let entry_span = entry_end_excl - entry_start;

        if entry_span > MAX_COALESCE_SPAN {
            // Standalone medium file (still 1 single Range request if span is reasonable,
            // or chunked if span is unexpectedly huge)
            flush_batch(&mut items, &mut batch_files, batch_start, batch_end_excl);
            if entry_span <= LARGE_FILE_THRESHOLD + 65_600 {
                items.push(WorkItem::CoalescedBatch {
                    range_start: entry_start,
                    range_end_inclusive: entry_end_excl - 1,
                    files: vec![file],
                });
            } else {
                items.push(WorkItem::ChunkedLargeFile(file));
            }
            continue;
        }

        if batch_files.is_empty() {
            batch_start = entry_start;
            batch_end_excl = entry_end_excl;
            batch_files.push(file);
        } else {
            let gap = entry_start.saturating_sub(batch_end_excl);
            let new_span = entry_end_excl.saturating_sub(batch_start);
            if gap <= MAX_COALESCE_GAP && new_span <= MAX_COALESCE_SPAN {
                batch_end_excl = batch_end_excl.max(entry_end_excl);
                batch_files.push(file);
            } else {
                flush_batch(&mut items, &mut batch_files, batch_start, batch_end_excl);
                batch_start = entry_start;
                batch_end_excl = entry_end_excl;
                batch_files.push(file);
            }
        }
    }

    flush_batch(&mut items, &mut batch_files, batch_start, batch_end_excl);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_file(name: &str, offset: u64, next_offset: u64, comp_size: u64) -> PlannedFile {
        PlannedFile {
            archive_path: name.into(),
            display_rel_path: name.into(),
            dest_path: PathBuf::from(name),
            compression_method: CompressionMethod::Deflate,
            crc32: 0,
            compressed_size: comp_size,
            uncompressed_size: comp_size,
            local_header_offset: offset,
            next_entry_offset: next_offset,
            unix_mode: None,
            mtime_unix: None,
        }
    }

    #[test]
    fn coalesces_adjacent_small_files_and_splits_large() {
        let files = vec![
            mk_file("a.txt", 0, 500, 400),
            mk_file("b.txt", 500, 1200, 600),
            mk_file("huge.mkv", 1200, 1200 + 20_000_000, 19_999_000),
            mk_file("c.txt", 20_001_200, 20_002_000, 700),
        ];
        let plan = build_work_plan(files);
        assert_eq!(plan.len(), 3);
        match &plan[0] {
            WorkItem::CoalescedBatch {
                range_start,
                range_end_inclusive,
                files,
            } => {
                assert_eq!(*range_start, 0);
                assert_eq!(*range_end_inclusive, 1199);
                assert_eq!(files.len(), 2);
            }
            _ => panic!("expected coalesced batch"),
        }
        assert!(matches!(&plan[1], WorkItem::ChunkedLargeFile(f) if f.archive_path == "huge.mkv"));
        assert!(matches!(&plan[2], WorkItem::CoalescedBatch { files, .. } if files.len() == 1));
    }
}
