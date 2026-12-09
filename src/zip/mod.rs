pub mod central_dir;
pub mod stream;

pub const LFH_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
pub const DATA_DESC_SIG: [u8; 4] = [0x50, 0x4b, 0x07, 0x08];
pub const CDFH_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
pub const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
pub const ZIP64_EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x06];
pub const ZIP64_LOCATOR_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];

pub const EXTRA_ZIP64_ID: u16 = 0x0001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionMethod {
    Store,
    Deflate,
    Unsupported(u16),
}

impl CompressionMethod {
    pub fn from_u16(raw: u16) -> Self {
        match raw {
            0 => Self::Store,
            8 => Self::Deflate,
            other => Self::Unsupported(other),
        }
    }

    pub fn is_supported(self) -> bool {
        matches!(self, Self::Store | Self::Deflate)
    }

    pub fn raw_id(self) -> u16 {
        match self {
            Self::Store => 0,
            Self::Deflate => 8,
            Self::Unsupported(id) => id,
        }
    }
}

/// Convert MS-DOS date & time fields to UTC Unix seconds (best-effort).
pub fn dos_datetime_to_unix(dos_date: u16, dos_time: u16) -> Option<i64> {
    if dos_date == 0 && dos_time == 0 {
        return None;
    }
    let year = ((dos_date >> 9) & 0x7f) as i64 + 1980;
    let month = ((dos_date >> 5) & 0x0f) as i64;
    let day = (dos_date & 0x1f) as i64;
    let hour = ((dos_time >> 11) & 0x1f) as i64;
    let minute = ((dos_time >> 5) & 0x3f) as i64;
    let second = ((dos_time & 0x1f) as i64) * 2;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    // Howard Hinnant's days-from-civil algorithm
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

pub fn read_u16_le(slice: &[u8]) -> u16 {
    u16::from_le_bytes([slice[0], slice[1]])
}

pub fn read_u32_le(slice: &[u8]) -> u32 {
    u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
}

pub fn read_u64_le(slice: &[u8]) -> u64 {
    u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ])
}
