//! Pure-Rust timestamp and file-metadata utilities (zero external time crates).

use std::fs::Metadata;
use std::time::{SystemTime, UNIX_EPOCH};

/// Current wall-clock time in milliseconds since the Unix epoch.
#[must_use]
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// File identity (`"{dev}:{ino}"`) on Unix platforms.
#[cfg(unix)]
#[must_use]
pub fn file_identity(meta: &Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}:{}", meta.dev(), meta.ino())
}

/// File identity fallback on non-Unix platforms.
#[cfg(not(unix))]
#[must_use]
pub fn file_identity(meta: &Metadata) -> String {
    format!("0:{}", meta.len())
}

/// Device and inode pair for bound-file verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    /// Device identifier.
    pub dev: u64,
    /// Inode number.
    pub ino: u64,
}

impl FileIdentity {
    /// Extract device and inode from filesystem metadata.
    #[cfg(unix)]
    #[must_use]
    pub fn from_metadata(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    /// Extract fallback identity on non-Unix platforms.
    #[cfg(not(unix))]
    #[must_use]
    pub fn from_metadata(meta: &Metadata) -> Self {
        Self {
            dev: 0,
            ino: meta.len(),
        }
    }
}

/// Modification time in nanoseconds since epoch (for precise change detection).
#[cfg(unix)]
#[must_use]
pub fn mtime_nanos(meta: &Metadata) -> i128 {
    use std::os::unix::fs::MetadataExt;
    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
}

/// Change time (`ctime`) in nanoseconds since epoch.
#[cfg(unix)]
#[must_use]
pub fn ctime_nanos(meta: &Metadata) -> i128 {
    use std::os::unix::fs::MetadataExt;
    i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())
}

/// Modification time formatted like JS `stat.mtimeMs` (milliseconds as f64/string).
#[cfg(unix)]
#[must_use]
pub fn mtime_ms_f64(meta: &Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    (meta.mtime() as f64) * 1000.0 + (meta.mtime_nsec() as f64) / 1_000_000.0
}

/// Change time formatted like JS `stat.ctimeMs` (milliseconds as f64/string).
#[cfg(unix)]
#[must_use]
pub fn ctime_ms_f64(meta: &Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    (meta.ctime() as f64) * 1000.0 + (meta.ctime_nsec() as f64) / 1_000_000.0
}

/// Parses an ISO-8601 / RFC-3339 timestamp string into Unix epoch milliseconds,
/// matching ECMAScript `Date.parse` for standard ISO strings.
///
/// Supported forms:
/// - `YYYY-MM-DD`
/// - `YYYY-MM-DDTHH:MM(:SS(.sss...)?)?(Z|+HH:MM|-HH:MM)`
#[must_use]
pub fn parse_iso_timestamp_ms(input: &str) -> Option<i64> {
    let s = crate::js_blank::js_trim(input);
    if s.len() < 10 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    if s.len() == 10 {
        return days.checked_mul(86_400_000);
    }

    let sep = bytes[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let rest = s.get(11..)?;
    if rest.len() < 5 || rest.as_bytes()[2] != b':' {
        return None;
    }
    let hour: i64 = rest.get(0..2)?.parse().ok()?;
    let minute: i64 = rest.get(3..5)?.parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let mut pos = 5;
    let mut second: i64 = 0;
    let mut millis: i64 = 0;

    if rest.as_bytes().get(pos) == Some(&b':') {
        pos += 1;
        second = rest.get(pos..pos + 2)?.parse().ok()?;
        if !(0..=59).contains(&second) {
            return None;
        }
        pos += 2;
        if rest.as_bytes().get(pos) == Some(&b'.') {
            pos += 1;
            let frac_start = pos;
            while pos < rest.len() && rest.as_bytes()[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos == frac_start {
                return None;
            }
            let frac = rest.get(frac_start..pos)?;
            let mut m = 0_i64;
            for (idx, b) in frac.bytes().take(3).enumerate() {
                let digit = i64::from(b - b'0');
                let scale = match idx {
                    0 => 100,
                    1 => 10,
                    _ => 1,
                };
                m += digit * scale;
            }
            millis = m;
        }
    }

    let tz = rest.get(pos..)?;
    let tz_offset_ms: i64 = if tz.is_empty() || tz == "Z" || tz == "z" {
        0
    } else if tz.starts_with('+') || tz.starts_with('-') {
        let sign: i64 = if tz.starts_with('+') { 1 } else { -1 };
        let t = tz.get(1..)?;
        let (th, tm) = if t.len() == 5 && t.as_bytes()[2] == b':' {
            (
                t.get(0..2)?.parse::<i64>().ok()?,
                t.get(3..5)?.parse::<i64>().ok()?,
            )
        } else if t.len() == 4 {
            (
                t.get(0..2)?.parse::<i64>().ok()?,
                t.get(2..4)?.parse::<i64>().ok()?,
            )
        } else {
            return None;
        };
        if !(0..=23).contains(&th) || !(0..=59).contains(&tm) {
            return None;
        }
        sign * (th * 3_600_000 + tm * 60_000)
    } else {
        return None;
    };

    let day_ms = days.checked_mul(86_400_000)?;
    let time_ms = hour * 3_600_000 + minute * 60_000 + second * 1_000 + millis;
    day_ms.checked_add(time_ms)?.checked_sub(tz_offset_ms)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => return None,
    };
    if day > max_day {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// UTF-16 code-unit length of a string (matches JavaScript `String.prototype.length`).
#[must_use]
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Opens a file with `O_NONBLOCK` on Unix so a FIFO cannot block the reader thread.
#[cfg(unix)]
pub fn open_nonblock(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(target_os = "macos")]
    const O_NONBLOCK: i32 = 0x0004;
    #[cfg(not(target_os = "macos"))]
    const O_NONBLOCK: i32 = 0o4000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
pub fn open_nonblock(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}
