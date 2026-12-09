use crate::error::ZipstreamError;
use crate::zip::{
    CDFH_SIG, CompressionMethod, EOCD_SIG, EXTRA_ZIP64_ID, LFH_SIG, ZIP64_EOCD_SIG,
    ZIP64_LOCATOR_SIG, dos_datetime_to_unix, read_u16_le, read_u32_le, read_u64_le,
};

#[derive(Debug, Clone)]
pub struct CentralDirEntry {
    pub filename: String,
    pub compression_method: CompressionMethod,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
    pub is_dir: bool,
    pub is_encrypted: bool,
    pub unix_mode: Option<u32>,
    pub mtime_unix: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EocdLookup {
    /// Central Directory location is completely known.
    Ready {
        cd_offset: u64,
        cd_size: u64,
        total_entries: u64,
    },
    /// Zip64 EOCD record lies before the tail buffer we fetched; caller must fetch 56 bytes at `offset`.
    NeedZip64Eocd { offset: u64 },
}

/// Locate the End of Central Directory (and Zip64 EOCD if present) inside `tail`,
/// where `tail` starts at `tail_start_offset` within the archive.
pub fn locate_eocd(tail: &[u8], tail_start_offset: u64) -> Result<EocdLookup, ZipstreamError> {
    if tail.len() < 22 {
        return Err(ZipstreamError::BadZip("archive smaller than EOCD".into()));
    }

    let mut eocd_pos = None;
    let max_pos = tail.len() - 22;
    for pos in (0..=max_pos).rev() {
        if tail[pos..pos + 4] == EOCD_SIG {
            let comment_len = read_u16_le(&tail[pos + 20..pos + 22]) as usize;
            if pos + 22 + comment_len == tail.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }

    let pos = eocd_pos.ok_or_else(|| {
        ZipstreamError::BadZip("End of Central Directory signature not found".into())
    })?;

    let disk_num = read_u16_le(&tail[pos + 4..pos + 6]);
    let cd_disk = read_u16_le(&tail[pos + 6..pos + 8]);
    let entries_total_16 = read_u16_le(&tail[pos + 10..pos + 12]);
    let cd_size_32 = read_u32_le(&tail[pos + 12..pos + 16]);
    let cd_offset_32 = read_u32_le(&tail[pos + 16..pos + 20]);

    let needs_zip64 = disk_num == 0xFFFF
        || cd_disk == 0xFFFF
        || entries_total_16 == 0xFFFF
        || cd_size_32 == 0xFFFF_FFFF
        || cd_offset_32 == 0xFFFF_FFFF;

    if !needs_zip64 {
        if disk_num != 0 || cd_disk != 0 {
            return Err(ZipstreamError::BadZip(
                "multi-disk ZIP archives are not supported".into(),
            ));
        }
        return Ok(EocdLookup::Ready {
            cd_offset: cd_offset_32 as u64,
            cd_size: cd_size_32 as u64,
            total_entries: entries_total_16 as u64,
        });
    }

    // Look for Zip64 EOCD Locator immediately before EOCD (20 bytes)
    if pos < 20 || tail[pos - 20..pos - 16] != ZIP64_LOCATOR_SIG {
        return Err(ZipstreamError::BadZip(
            "Zip64 EOCD locator missing before EOCD".into(),
        ));
    }

    let loc = &tail[pos - 20..pos];
    let zip64_eocd_disk = read_u32_le(&loc[4..8]);
    let zip64_eocd_offset = read_u64_le(&loc[8..16]);
    let total_disks = read_u32_le(&loc[16..20]);
    if zip64_eocd_disk != 0 || total_disks > 1 {
        return Err(ZipstreamError::BadZip(
            "multi-disk Zip64 archives are not supported".into(),
        ));
    }

    if zip64_eocd_offset >= tail_start_offset {
        let rel = (zip64_eocd_offset - tail_start_offset) as usize;
        if rel + 56 <= tail.len() {
            return parse_zip64_eocd(&tail[rel..rel + 56]);
        }
    }

    Ok(EocdLookup::NeedZip64Eocd {
        offset: zip64_eocd_offset,
    })
}

pub fn parse_zip64_eocd(record: &[u8]) -> Result<EocdLookup, ZipstreamError> {
    if record.len() < 56 || record[0..4] != ZIP64_EOCD_SIG {
        return Err(ZipstreamError::BadZip("invalid Zip64 EOCD record".into()));
    }
    let disk_num = read_u32_le(&record[16..20]);
    let cd_disk = read_u32_le(&record[20..24]);
    if disk_num != 0 || cd_disk != 0 {
        return Err(ZipstreamError::BadZip(
            "multi-disk Zip64 archives are not supported".into(),
        ));
    }
    let total_entries = read_u64_le(&record[32..40]);
    let cd_size = read_u64_le(&record[40..48]);
    let cd_offset = read_u64_le(&record[48..56]);

    Ok(EocdLookup::Ready {
        cd_offset,
        cd_size,
        total_entries,
    })
}

/// Parse all Central Directory File Headers from the raw Central Directory byte slice.
pub fn parse_central_directory(
    cd: &[u8],
    expected_entries: u64,
) -> Result<Vec<CentralDirEntry>, ZipstreamError> {
    let mut entries = Vec::with_capacity(expected_entries.min(65_536) as usize);
    let mut pos = 0usize;

    while pos + 46 <= cd.len() {
        if cd[pos..pos + 4] != CDFH_SIG {
            break;
        }
        let version_made_by = read_u16_le(&cd[pos + 4..pos + 6]);
        let flags = read_u16_le(&cd[pos + 8..pos + 10]);
        let compression_raw = read_u16_le(&cd[pos + 10..pos + 12]);
        let mod_time = read_u16_le(&cd[pos + 12..pos + 14]);
        let mod_date = read_u16_le(&cd[pos + 14..pos + 16]);
        let crc32 = read_u32_le(&cd[pos + 16..pos + 20]);
        let comp_32 = read_u32_le(&cd[pos + 20..pos + 24]);
        let uncomp_32 = read_u32_le(&cd[pos + 24..pos + 28]);
        let name_len = read_u16_le(&cd[pos + 28..pos + 30]) as usize;
        let extra_len = read_u16_le(&cd[pos + 30..pos + 32]) as usize;
        let comment_len = read_u16_le(&cd[pos + 32..pos + 34]) as usize;
        let ext_attrs = read_u32_le(&cd[pos + 38..pos + 42]);
        let lfh_offset_32 = read_u32_le(&cd[pos + 42..pos + 46]);

        let header_end = pos + 46 + name_len + extra_len + comment_len;
        if header_end > cd.len() {
            return Err(ZipstreamError::BadZip(
                "truncated Central Directory entry".into(),
            ));
        }

        let name_bytes = &cd[pos + 46..pos + 46 + name_len];
        let extra_bytes = &cd[pos + 46 + name_len..pos + 46 + name_len + extra_len];

        let filename = String::from_utf8_lossy(name_bytes).into_owned();
        let is_dir = filename.ends_with('/');

        let mut compressed_size = comp_32 as u64;
        let mut uncompressed_size = uncomp_32 as u64;
        let mut local_header_offset = lfh_offset_32 as u64;

        // Parse Zip64 extra fields in strict spec order
        let mut epos = 0usize;
        while epos + 4 <= extra_bytes.len() {
            let id = read_u16_le(&extra_bytes[epos..epos + 2]);
            let dsize = read_u16_le(&extra_bytes[epos + 2..epos + 4]) as usize;
            epos += 4;
            if epos + dsize > extra_bytes.len() {
                break;
            }
            if id == EXTRA_ZIP64_ID {
                let data = &extra_bytes[epos..epos + dsize];
                let mut zpos = 0usize;
                if uncomp_32 == 0xFFFF_FFFF && zpos + 8 <= data.len() {
                    uncompressed_size = read_u64_le(&data[zpos..zpos + 8]);
                    zpos += 8;
                }
                if comp_32 == 0xFFFF_FFFF && zpos + 8 <= data.len() {
                    compressed_size = read_u64_le(&data[zpos..zpos + 8]);
                    zpos += 8;
                }
                if lfh_offset_32 == 0xFFFF_FFFF && zpos + 8 <= data.len() {
                    local_header_offset = read_u64_le(&data[zpos..zpos + 8]);
                }
            }
            epos += dsize;
        }

        let unix_mode = if (version_made_by >> 8) == 3 {
            let mode = (ext_attrs >> 16) & 0o777;
            if mode != 0 { Some(mode) } else { None }
        } else {
            None
        };

        entries.push(CentralDirEntry {
            filename,
            compression_method: CompressionMethod::from_u16(compression_raw),
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
            is_dir,
            is_encrypted: (flags & 1) != 0,
            unix_mode,
            mtime_unix: dos_datetime_to_unix(mod_date, mod_time),
        });

        pos = header_end;
    }

    if entries.len() as u64 != expected_entries && expected_entries > 0 && entries.is_empty() {
        return Err(ZipstreamError::BadZip(
            "failed to parse any entries from Central Directory".into(),
        ));
    }

    Ok(entries)
}

/// Parse the 30-byte fixed Local File Header prefix to compute exact payload byte offset
/// relative to the start of the Local File Header.
pub fn parse_lfh_header_len(lfh_prefix: &[u8]) -> Result<usize, ZipstreamError> {
    if lfh_prefix.len() < 30 || lfh_prefix[0..4] != LFH_SIG {
        return Err(ZipstreamError::BadZip(
            "invalid Local File Header signature at entry offset".into(),
        ));
    }
    let name_len = read_u16_le(&lfh_prefix[26..28]) as usize;
    let extra_len = read_u16_le(&lfh_prefix[28..30]) as usize;
    Ok(30 + name_len + extra_len)
}
