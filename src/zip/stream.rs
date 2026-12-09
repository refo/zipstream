use std::io::{Read, Write};

use crc32fast::Hasher;
use flate2::{Decompress, FlushDecompress, Status};

use crate::error::ZipstreamError;
use crate::zip::{
    CDFH_SIG, CompressionMethod, DATA_DESC_SIG, EOCD_SIG, EXTRA_ZIP64_ID, LFH_SIG,
    ZIP64_EOCD_SIG, ZIP64_LOCATOR_SIG, dos_datetime_to_unix, read_u16_le, read_u32_le,
    read_u64_le,
};

const STREAM_BUF_CAP: usize = 256 * 1024;
const INFLATE_OUT_BUF: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct StreamEntry {
    pub filename: String,
    pub compression_method: CompressionMethod,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub expected_crc32: u32,
    pub has_data_descriptor: bool,
    pub is_dir: bool,
    pub mtime_unix: Option<i64>,
}

/// Forward-only buffered ZIP stream parser with exact byte-level control.
/// Handles Store, Deflate (including bit-3 data descriptor with compressed_size == 0),
/// and both 32-bit and Zip64 data descriptors.
pub struct ZipStreamReader<R: Read> {
    reader: R,
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    eof: bool,
    done: bool,
}

impl<R: Read> ZipStreamReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: vec![0u8; STREAM_BUF_CAP],
            pos: 0,
            end: 0,
            eof: false,
            done: false,
        }
    }

    fn available(&self) -> usize {
        self.end - self.pos
    }

    fn fill_more(&mut self) -> Result<usize, ZipstreamError> {
        if self.eof {
            return Ok(0);
        }
        if self.pos > 0 {
            if self.pos < self.end {
                self.buf.copy_within(self.pos..self.end, 0);
                self.end -= self.pos;
            } else {
                self.end = 0;
            }
            self.pos = 0;
        }
        if self.end == self.buf.len() {
            return Ok(0);
        }
        loop {
            match self.reader.read(&mut self.buf[self.end..]) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(0);
                }
                Ok(n) => {
                    self.end += n;
                    return Ok(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ZipstreamError::Network(e.to_string())),
            }
        }
    }

    fn ensure_available(&mut self, needed: usize) -> Result<bool, ZipstreamError> {
        if needed > self.buf.len() {
            self.buf.resize(needed.max(STREAM_BUF_CAP), 0);
        }
        while self.available() < needed {
            if self.fill_more()? == 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn read_exact_vec(&mut self, n: usize) -> Result<Vec<u8>, ZipstreamError> {
        let mut out = Vec::with_capacity(n);
        let mut remaining = n;
        while remaining > 0 {
            if self.available() == 0 && self.fill_more()? == 0 {
                return Err(ZipstreamError::BadZip("unexpected end of ZIP stream".into()));
            }
            let take = remaining.min(self.available());
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            remaining -= take;
        }
        Ok(out)
    }

    fn discard_exact(&mut self, mut n: u64, mut on_bytes: impl FnMut(u64)) -> Result<(), ZipstreamError> {
        while n > 0 {
            if self.available() == 0 && self.fill_more()? == 0 {
                return Err(ZipstreamError::BadZip("unexpected end of ZIP stream".into()));
            }
            let take = (n as usize).min(self.available());
            self.pos += take;
            n -= take as u64;
            on_bytes(take as u64);
        }
        Ok(())
    }

    /// Read the next Local File Header, returning `None` upon Central Directory, EOCD, or clean EOF.
    pub fn next_entry(&mut self) -> Result<Option<StreamEntry>, ZipstreamError> {
        if self.done {
            return Ok(None);
        }

        if !self.ensure_available(4)? {
            self.done = true;
            return Ok(None);
        }

        let sig = [
            self.buf[self.pos],
            self.buf[self.pos + 1],
            self.buf[self.pos + 2],
            self.buf[self.pos + 3],
        ];
        self.pos += 4;

        if sig == CDFH_SIG || sig == EOCD_SIG || sig == ZIP64_EOCD_SIG || sig == ZIP64_LOCATOR_SIG {
            self.done = true;
            return Ok(None);
        }
        if sig != LFH_SIG {
            return Err(ZipstreamError::BadZip(format!(
                "unexpected ZIP signature {:02x}{:02x}{:02x}{:02x}",
                sig[0], sig[1], sig[2], sig[3]
            )));
        }

        let header = self.read_exact_vec(26)?;
        let flags = read_u16_le(&header[2..4]);
        let compression_raw = read_u16_le(&header[4..6]);
        let mod_time = read_u16_le(&header[6..8]);
        let mod_date = read_u16_le(&header[8..10]);
        let crc32 = read_u32_le(&header[10..14]);
        let comp_32 = read_u32_le(&header[14..18]);
        let uncomp_32 = read_u32_le(&header[18..22]);
        let name_len = read_u16_le(&header[22..24]) as usize;
        let extra_len = read_u16_le(&header[24..26]) as usize;

        if (flags & 1) != 0 {
            return Err(ZipstreamError::EncryptedZip);
        }

        let has_data_descriptor = (flags & (1 << 3)) != 0;

        let name_bytes = self.read_exact_vec(name_len)?;
        let filename = String::from_utf8_lossy(&name_bytes).into_owned();
        let extra_bytes = if extra_len > 0 {
            self.read_exact_vec(extra_len)?
        } else {
            Vec::new()
        };

        let mut compressed_size = comp_32 as u64;
        let mut uncompressed_size = uncomp_32 as u64;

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
                }
            }
            epos += dsize;
        }

        let is_dir = filename.ends_with('/');

        Ok(Some(StreamEntry {
            filename,
            compression_method: CompressionMethod::from_u16(compression_raw),
            compressed_size,
            uncompressed_size,
            expected_crc32: crc32,
            has_data_descriptor,
            is_dir,
            mtime_unix: dos_datetime_to_unix(mod_date, mod_time),
        }))
    }

    /// Extract a Store or Deflate entry into `writer`, verifying CRC32 and consuming any data descriptor.
    pub fn extract_entry<W: Write>(
        &mut self,
        entry: &StreamEntry,
        writer: &mut W,
        mut on_compressed_bytes: impl FnMut(u64),
    ) -> Result<(), ZipstreamError> {
        let mut hasher = Hasher::new();
        let (actual_compressed, actual_uncompressed) = match entry.compression_method {
            CompressionMethod::Store => {
                if entry.has_data_descriptor && entry.compressed_size == 0 {
                    // If next 4 bytes are already a data descriptor or next header, it's a 0-byte stored file.
                    if self.ensure_available(4)? && is_known_zip_sig(&self.buf[self.pos..self.pos + 4])
                    {
                        (0u64, 0u64)
                    } else {
                        return Err(ZipstreamError::StoredEntryNoSize(entry.filename.clone()));
                    }
                } else {
                    let mut remaining = entry.compressed_size;
                    while remaining > 0 {
                        if self.available() == 0 && self.fill_more()? == 0 {
                            return Err(ZipstreamError::BadZip(format!(
                                "unexpected EOF while reading stored entry '{}'",
                                entry.filename
                            )));
                        }
                        let take = (remaining as usize).min(self.available());
                        let chunk = &self.buf[self.pos..self.pos + take];
                        hasher.update(chunk);
                        writer.write_all(chunk)?;
                        self.pos += take;
                        remaining -= take as u64;
                        on_compressed_bytes(take as u64);
                    }
                    (entry.compressed_size, entry.compressed_size)
                }
            }
            CompressionMethod::Deflate => {
                let mut decomp = Decompress::new(false);
                let mut out_buf = vec![0u8; INFLATE_OUT_BUF];
                let known_size = entry.compressed_size;
                let bounded = known_size > 0 || !entry.has_data_descriptor;
                let mut total_in: u64 = 0;
                let mut total_out: u64 = 0;

                loop {
                    if self.available() == 0 {
                        if bounded && total_in >= known_size {
                            // Try one flush with empty input to complete stream
                        } else if self.fill_more()? == 0 && total_in == 0 && known_size == 0 && !entry.has_data_descriptor {
                            break;
                        }
                    }

                    let avail = self.available();
                    let input_len = if bounded {
                        let rem = known_size.saturating_sub(total_in) as usize;
                        avail.min(rem)
                    } else {
                        avail
                    };

                    let before_in = decomp.total_in();
                    let before_out = decomp.total_out();
                    let status = decomp
                        .decompress(
                            &self.buf[self.pos..self.pos + input_len],
                            &mut out_buf,
                            FlushDecompress::None,
                        )
                        .map_err(|e| ZipstreamError::Decompress {
                            file: entry.filename.clone(),
                            detail: e.to_string(),
                        })?;

                    let consumed = (decomp.total_in() - before_in) as usize;
                    let produced = (decomp.total_out() - before_out) as usize;

                    self.pos += consumed;
                    total_in += consumed as u64;

                    if consumed > 0 {
                        on_compressed_bytes(consumed as u64);
                    }
                    if produced > 0 {
                        hasher.update(&out_buf[..produced]);
                        writer.write_all(&out_buf[..produced])?;
                        total_out += produced as u64;
                    }

                    match status {
                        Status::StreamEnd => break,
                        Status::Ok | Status::BufError => {
                            if consumed == 0 && produced == 0 {
                                if self.eof || (bounded && total_in >= known_size) {
                                    return Err(ZipstreamError::Decompress {
                                        file: entry.filename.clone(),
                                        detail: "truncated deflate stream".into(),
                                    });
                                }
                                if self.fill_more()? == 0 {
                                    return Err(ZipstreamError::Decompress {
                                        file: entry.filename.clone(),
                                        detail: "unexpected EOF in deflate stream".into(),
                                    });
                                }
                            }
                        }
                    }
                }

                // Discard any trailing padding bytes if header declared a larger compressed_size
                if bounded && total_in < known_size {
                    self.discard_exact(known_size - total_in, &mut on_compressed_bytes)?;
                    total_in = known_size;
                }
                (total_in, total_out)
            }
            CompressionMethod::Unsupported(_) => {
                unreachable!("unsupported compression must be skipped before extract_entry")
            }
        };

        let actual_crc = hasher.finalize();

        let expected_crc = if entry.has_data_descriptor {
            let desc_crc = self.read_data_descriptor_crc(
                actual_compressed,
                actual_uncompressed,
                &mut on_compressed_bytes,
            )?;
            if entry.expected_crc32 == 0 {
                desc_crc
            } else {
                entry.expected_crc32
            }
        } else {
            entry.expected_crc32
        };

        if expected_crc != 0 && actual_crc != expected_crc {
            return Err(ZipstreamError::CrcMismatch {
                file: entry.filename.clone(),
                expected: expected_crc,
                actual: actual_crc,
            });
        }

        Ok(())
    }

    /// Skip an entry's payload and optional data descriptor.
    pub fn skip_entry(
        &mut self,
        entry: &StreamEntry,
        mut on_compressed_bytes: impl FnMut(u64),
    ) -> Result<(), ZipstreamError> {
        if entry.is_dir {
            if entry.has_data_descriptor {
                let _ = self.read_data_descriptor_crc(0, 0, &mut on_compressed_bytes)?;
            }
            return Ok(());
        }

        if entry.compressed_size > 0 {
            self.discard_exact(entry.compressed_size, &mut on_compressed_bytes)?;
            if entry.has_data_descriptor {
                let _ = self.read_data_descriptor_crc(
                    entry.compressed_size,
                    entry.uncompressed_size,
                    &mut on_compressed_bytes,
                )?;
            }
            return Ok(());
        }

        if entry.has_data_descriptor {
            match entry.compression_method {
                CompressionMethod::Deflate => {
                    // Must inflate to sink to find exact end of self-terminating deflate stream
                    let mut sink = std::io::sink();
                    self.extract_entry(entry, &mut sink, on_compressed_bytes)?;
                }
                CompressionMethod::Store => {
                    if self.ensure_available(4)? && is_known_zip_sig(&self.buf[self.pos..self.pos + 4])
                    {
                        let _ = self.read_data_descriptor_crc(0, 0, &mut on_compressed_bytes)?;
                    } else {
                        return Err(ZipstreamError::StoredEntryNoSize(entry.filename.clone()));
                    }
                }
                CompressionMethod::Unsupported(_) => {
                    return Err(ZipstreamError::BadZip(format!(
                        "cannot skip unsupported entry '{}' with unknown size",
                        entry.filename
                    )));
                }
            }
        }

        Ok(())
    }

    fn read_data_descriptor_crc(
        &mut self,
        actual_compressed: u64,
        actual_uncompressed: u64,
        on_compressed_bytes: &mut impl FnMut(u64),
    ) -> Result<u32, ZipstreamError> {
        if !self.ensure_available(4)? {
            return Err(ZipstreamError::BadZip("truncated data descriptor".into()));
        }

        let crc = if self.buf[self.pos..self.pos + 4] == DATA_DESC_SIG {
            self.pos += 4;
            on_compressed_bytes(4);
            let cbytes = self.read_exact_vec(4)?;
            on_compressed_bytes(4);
            read_u32_le(&cbytes)
        } else {
            let c = read_u32_le(&self.buf[self.pos..self.pos + 4]);
            self.pos += 4;
            on_compressed_bytes(4);
            c
        };

        // Distinguish 32-bit (8-byte sizes) vs Zip64 (16-byte sizes) descriptor
        let force_zip64 = actual_compressed > u32::MAX as u64 || actual_uncompressed > u32::MAX as u64;
        if force_zip64 {
            self.discard_exact(16, &mut *on_compressed_bytes)?;
            return Ok(crc);
        }

        // Peek up to 20 bytes (16 bytes sizes + 4 bytes next signature) to detect Zip64 descriptor
        let _ = self.ensure_available(20)?;
        let avail = self.available();

        let is_zip64 = if avail >= 16 {
            let comp32 = read_u32_le(&self.buf[self.pos..self.pos + 4]) as u64;
            let uncomp32 = read_u32_le(&self.buf[self.pos + 4..self.pos + 8]) as u64;
            let comp64 = read_u64_le(&self.buf[self.pos..self.pos + 8]);
            let uncomp64 = read_u64_le(&self.buf[self.pos + 8..self.pos + 16]);

            let sig_after_8 = avail >= 12 && is_next_header_sig(&self.buf[self.pos + 8..self.pos + 12]);
            let sig_after_16 = avail >= 20 && is_next_header_sig(&self.buf[self.pos + 16..self.pos + 20]);

            if sig_after_16 && !sig_after_8 && comp64 == actual_compressed && uncomp64 == actual_uncompressed {
                true
            } else if sig_after_8 && comp32 == actual_compressed && uncomp32 == actual_uncompressed {
                false
            } else {
                comp64 == actual_compressed
                    && uncomp64 == actual_uncompressed
                    && (comp32 != actual_compressed || uncomp32 != actual_uncompressed)
            }
        } else {
            false
        };

        let size_bytes = if is_zip64 { 16 } else { 8 };
        self.discard_exact(size_bytes, on_compressed_bytes)?;
        Ok(crc)
    }
}

fn is_next_header_sig(b: &[u8]) -> bool {
    b == LFH_SIG || b == CDFH_SIG || b == EOCD_SIG || b == ZIP64_EOCD_SIG || b == ZIP64_LOCATOR_SIG
}

fn is_known_zip_sig(b: &[u8]) -> bool {
    b == DATA_DESC_SIG || is_next_header_sig(b)
}
