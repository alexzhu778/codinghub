//! Pure-Rust ISO-8601 date parsing and formatting matching JavaScript `Date.parse`
//! and `Date.prototype.toISOString` without accessing the system clock or timezone.

/// Convert days since Unix epoch (1970-01-01) to `(year, month, day)` in the
/// proleptic Gregorian calendar (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Convert `(year, month, day)` in the proleptic Gregorian calendar to days since
/// Unix epoch (1970-01-01) (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64; // [0, 399]
    let m_i = m as i64;
    let doy = (153 * (m_i + if m > 2 { -3 } else { 9 }) + 2) / 5 + (d as i64) - 1; // [0, 365]
    let doe = yoe as i64 * 365 + (yoe / 4) as i64 - (yoe / 100) as i64 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Format milliseconds since Unix epoch as an ISO-8601 UTC string matching
/// `new Date(ms).toISOString()` (exact `.sssZ` millisecond format).
pub fn format_iso_date(ms: i64) -> String {
    let total_secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000) as u32;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400) as u32;

    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    if (0..=9999).contains(&year) {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    } else if year < 0 {
        let abs_year = year.unsigned_abs();
        format!("-{abs_year:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    } else {
        format!("+{year:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    }
}

fn parse_digits(bytes: &[u8], start: usize, len: usize) -> Option<u32> {
    let slice = bytes.get(start..start + len)?;
    let mut val: u32 = 0;
    for &b in slice {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(val)
}

/// Parse an ISO-8601 date/time string into milliseconds since Unix epoch,
/// matching JavaScript `Date.parse(...)` for ISO-8601 inputs.
pub fn parse_iso_date(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    // Year: YYYY or ±YYYYYY
    let (year, mut pos): (i64, usize) = if bytes[0] == b'+' || bytes[0] == b'-' {
        let neg = bytes[0] == b'-';
        let y = parse_digits(bytes, 1, 6)? as i64;
        if neg {
            if y == 0 {
                return None; // JS rejects -000000
            }
            (-y, 7)
        } else {
            (y, 7)
        }
    } else {
        let y = parse_digits(bytes, 0, 4)? as i64;
        (y, 4)
    };

    let mut month: u32 = 1;
    let mut day: u32 = 1;

    if pos < bytes.len() && bytes[pos] == b'-' {
        pos += 1;
        month = parse_digits(bytes, pos, 2)?;
        if !(1..=12).contains(&month) {
            return None;
        }
        pos += 2;
        if pos < bytes.len() && bytes[pos] == b'-' {
            pos += 1;
            day = parse_digits(bytes, pos, 2)?;
            if day < 1 || day > days_in_month(year, month) {
                return None;
            }
            pos += 2;
        }
    }

    let mut hour: u32 = 0;
    let mut minute: u32 = 0;
    let mut second: u32 = 0;
    let mut millis: u32 = 0;
    let mut tz_offset_ms: i64 = 0;

    if pos < bytes.len() {
        if bytes[pos] != b'T' && bytes[pos] != b't' && bytes[pos] != b' ' {
            return None;
        }
        pos += 1;
        hour = parse_digits(bytes, pos, 2)?;
        pos += 2;
        if bytes.get(pos) != Some(&b':') {
            return None;
        }
        pos += 1;
        minute = parse_digits(bytes, pos, 2)?;
        pos += 2;

        if bytes.get(pos) == Some(&b':') {
            pos += 1;
            second = parse_digits(bytes, pos, 2)?;
            pos += 2;
            if bytes.get(pos) == Some(&b'.') {
                pos += 1;
                let frac_start = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                let frac_len = pos - frac_start;
                if frac_len == 0 {
                    return None;
                }
                let d0 = (bytes[frac_start] - b'0') as u32;
                let d1 = if frac_len >= 2 {
                    (bytes[frac_start + 1] - b'0') as u32
                } else {
                    0
                };
                let d2 = if frac_len >= 3 {
                    (bytes[frac_start + 2] - b'0') as u32
                } else {
                    0
                };
                millis = d0 * 100 + d1 * 10 + d2;
            }
        }

        // Validate time components (JS allows 24:00:00.000)
        if hour == 24 {
            if minute != 0 || second != 0 || millis != 0 {
                return None;
            }
        } else if hour > 23 || minute > 59 || second > 59 {
            return None;
        }

        // Optional timezone designator
        if pos < bytes.len() {
            match bytes[pos] {
                b'Z' | b'z' => {
                    pos += 1;
                }
                b'+' | b'-' => {
                    let sign: i64 = if bytes[pos] == b'-' { -1 } else { 1 };
                    pos += 1;
                    let tz_h = parse_digits(bytes, pos, 2)?;
                    pos += 2;
                    if bytes.get(pos) == Some(&b':') {
                        pos += 1;
                    }
                    let tz_m = parse_digits(bytes, pos, 2)?;
                    pos += 2;
                    if tz_h > 23 || tz_m > 59 {
                        return None;
                    }
                    tz_offset_ms = sign * ((tz_h as i64) * 3600 + (tz_m as i64) * 60) * 1000;
                }
                _ => return None,
            }
        }
    }

    if pos != bytes.len() {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let day_ms = days.checked_mul(86_400_000)?;
    let time_ms = ((hour as i64) * 3_600_000)
        + ((minute as i64) * 60_000)
        + ((second as i64) * 1_000)
        + (millis as i64);
    let total = day_ms.checked_add(time_ms)?.checked_sub(tz_offset_ms)?;

    // ECMAScript max Date range is ±8.64e15 ms
    if total.unsigned_abs() > 8_640_000_000_000_000 {
        return None;
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_iso_dates() {
        let ms = parse_iso_date("2026-10-20T00:00:00Z").unwrap();
        assert_eq!(format_iso_date(ms), "2026-10-20T00:00:00.000Z");

        let ms2 = parse_iso_date("2026-10-20T00:00:00.123Z").unwrap();
        assert_eq!(ms2 - ms, 123);
        assert_eq!(format_iso_date(ms2), "2026-10-20T00:00:00.123Z");

        let ms_tz = parse_iso_date("2026-10-20T02:00:00+02:00").unwrap();
        assert_eq!(ms_tz, ms);

        let ms_frac = parse_iso_date("2026-10-20T00:00:00.5Z").unwrap();
        assert_eq!(ms_frac - ms, 500);

        assert_eq!(format_iso_date(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso_date(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(parse_iso_date("not-a-date"), None);
        assert_eq!(parse_iso_date("2026-02-29T00:00:00Z"), None);
        assert!(parse_iso_date("2024-02-29T00:00:00Z").is_some());
    }
}
