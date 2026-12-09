use thiserror::Error;

#[derive(Debug, Error)]
pub enum ZipstreamError {
    #[error("{0}")]
    Usage(String),

    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("HTTP {status}: {reason}")]
    HttpStatus {
        status: u16,
        reason: String,
        retry_after_secs: Option<u64>,
    },

    #[error("network error: {0}")]
    Network(String),

    #[error("invalid ZIP archive: {0}")]
    BadZip(String),

    #[error("encrypted ZIP archives are not supported")]
    EncryptedZip,

    #[error("CRC32 mismatch for {file}: expected 0x{expected:08x}, got 0x{actual:08x}")]
    CrcMismatch {
        file: String,
        expected: u32,
        actual: u32,
    },

    #[error("decompression error for {file}: {detail}")]
    Decompress { file: String, detail: String },

    #[error("stored entry '{0}' has unknown size (data descriptor without size)")]
    StoredEntryNoSize(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("interrupted")]
    Interrupted,
}

impl ZipstreamError {
    /// Exit codes match v1:
    /// 0 = success, 1 = usage, 2 = network/HTTP, 3 = ZIP/CRC/decompress, 4 = I/O, 130 = SIGINT
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) | Self::InvalidUrl(_) => 1,
            Self::HttpStatus { .. } | Self::Network(_) => 2,
            Self::BadZip(_)
            | Self::EncryptedZip
            | Self::CrcMismatch { .. }
            | Self::Decompress { .. }
            | Self::StoredEntryNoSize(_) => 3,
            Self::Io(_) => 4,
            Self::Interrupted => 130,
        }
    }
}
