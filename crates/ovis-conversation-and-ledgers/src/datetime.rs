//! Pure-Rust ISO-8601 date parsing and formatting matching ECMAScript `Date.parse`
//! and `Date.prototype.toISOString` semantics with millisecond precision.

use crate::js_blank::js_trim;

/// Maximum magnitude of a valid ECMAScript Date timestamp in milliseconds (±8.64e15).
pub const MAX_JS_DATE_MS: i64 = 8_640_000_000_000_000;

const MS_PER_SECOND: i64 = 1_000;
const MS_PER_MINUTE: i64 = 60_000;
const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;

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

/// Howard Hinnant's `days_from_civil`: converts proleptic Gregorian `(y, m, d)` to days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's `civil_from_days`: converts days since 1970-01-01 to proleptic Gregorian `(y, m, d)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = mp + if mp < 10 { 3 } else { -9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

/// Formats epoch milliseconds as ECMAScript `new Date(ms).toISOString()`.
/// Returns `None` if `ms` is outside the valid JS Date range `[-8.64e15, 8.64e15]`.
#[must_use]
pub fn format_iso_ms(ms: i64) -> Option<String> {
    if !(-MAX_JS_DATE_MS..=MAX_JS_DATE_MS).contains(&ms) {
        return None;
    }
    let days = ms.div_euclid(MS_PER_DAY);
    let rem = ms.rem_euclid(MS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / MS_PER_HOUR;
    let rem = rem % MS_PER_HOUR;
    let minute = rem / MS_PER_MINUTE;
    let rem = rem % MS_PER_MINUTE;
    let second = rem / MS_PER_SECOND;
    let millis = rem % MS_PER_SECOND;

    if (0..=9999).contains(&year) {
        Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
        ))
    } else if year < 0 {
        let abs_year = year.unsigned_abs();
        Some(format!(
            "-{abs_year:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
        ))
    } else {
        Some(format!(
            "+{year:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
        ))
    }
}

fn parse_u32_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<u32>().ok()
}

/// Parses an ISO-8601 date-time string into epoch milliseconds, matching JS `Date.parse`.
/// Supports `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM(:SS(.sss...)?)?(Z|[+-]HH:MM|[+-]HHMM)`,
/// as well as extended 6-digit signed years (`±YYYYYY-...`).
#[must_use]
pub fn parse_iso_date_ms(input: &str) -> Option<i64> {
    let s = js_trim(input);
    let bytes = s.as_bytes();
    if bytes.len() < 4 {
        return None;
    }

    let (year, mut pos) = if bytes[0] == b'+' || bytes[0] == b'-' {
        if bytes.len() < 7 {
            return None;
        }
        let sign = if bytes[0] == b'-' { -1i64 } else { 1i64 };
        let y = i64::from(parse_u32_digits(&bytes[1..7])?);
        if sign < 0 && y == 0 {
            return None; // JS rejects -000000
        }
        (sign * y, 7)
    } else {
        let y = i64::from(parse_u32_digits(&bytes[0..4])?);
        (y, 4)
    };

    let mut month: u32 = 1;
    let mut day: u32 = 1;

    if pos < bytes.len() && bytes[pos] == b'-' {
        if pos + 3 > bytes.len() {
            return None;
        }
        month = parse_u32_digits(&bytes[pos + 1..pos + 3])?;
        if !(1..=12).contains(&month) {
            return None;
        }
        pos += 3;

        if pos < bytes.len() && bytes[pos] == b'-' {
            if pos + 3 > bytes.len() {
                return None;
            }
            day = parse_u32_digits(&bytes[pos + 1..pos + 3])?;
            let max_day = days_in_month(year, month);
            if day < 1 || day > max_day {
                return None;
            }
            pos += 3;
        }
    }

    let mut hour: u32 = 0;
    let mut minute: u32 = 0;
    let mut second: u32 = 0;
    let mut millis: u32 = 0;
    let mut tz_offset_ms: i64 = 0;

    if pos < bytes.len() {
        let sep = bytes[pos];
        if sep != b'T' && sep != b't' && sep != b' ' {
            return None;
        }
        pos += 1;
        // HH:MM
        if pos + 5 > bytes.len() || bytes[pos + 2] != b':' {
            return None;
        }
        hour = parse_u32_digits(&bytes[pos..pos + 2])?;
        minute = parse_u32_digits(&bytes[pos + 3..pos + 5])?;
        pos += 5;

        // Optional :SS
        if pos < bytes.len() && bytes[pos] == b':' {
            if pos + 3 > bytes.len() {
                return None;
            }
            second = parse_u32_digits(&bytes[pos + 1..pos + 3])?;
            pos += 3;

            // Optional .sss...
            if pos < bytes.len() && bytes[pos] == b'.' {
                pos += 1;
                let frac_start = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos == frac_start {
                    return None;
                }
                let frac = &bytes[frac_start..pos];
                let d0 = u32::from(frac[0] - b'0');
                let d1 = if frac.len() > 1 {
                    u32::from(frac[1] - b'0')
                } else {
                    0
                };
                let d2 = if frac.len() > 2 {
                    u32::from(frac[2] - b'0')
                } else {
                    0
                };
                millis = d0 * 100 + d1 * 10 + d2;
            }
        }

        // Validate time fields (allow 24:00:00.000 per ISO 8601 / ES spec)
        if hour == 24 {
            if minute != 0 || second != 0 || millis != 0 {
                return None;
            }
        } else if hour > 23 || minute > 59 || second > 59 {
            return None;
        }

        // Timezone: Z / z / +HH:MM / -HH:MM / +HHMM / -HHMM
        if pos < bytes.len() {
            match bytes[pos] {
                b'Z' | b'z' => {
                    pos += 1;
                }
                b'+' | b'-' => {
                    let sign = if bytes[pos] == b'-' { -1i64 } else { 1i64 };
                    pos += 1;
                    if pos + 2 > bytes.len() {
                        return None;
                    }
                    let tz_h = parse_u32_digits(&bytes[pos..pos + 2])?;
                    pos += 2;
                    let tz_m = if pos < bytes.len() && bytes[pos] == b':' {
                        if pos + 3 > bytes.len() {
                            return None;
                        }
                        let m = parse_u32_digits(&bytes[pos + 1..pos + 3])?;
                        pos += 3;
                        m
                    } else if pos + 2 <= bytes.len() && bytes[pos].is_ascii_digit() {
                        let m = parse_u32_digits(&bytes[pos..pos + 2])?;
                        pos += 2;
                        m
                    } else {
                        0
                    };
                    if tz_h > 23 || tz_m > 59 {
                        return None;
                    }
                    tz_offset_ms =
                        sign * (i64::from(tz_h) * MS_PER_HOUR + i64::from(tz_m) * MS_PER_MINUTE);
                }
                _ => return None,
            }
        }
    }

    if pos != bytes.len() {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let total = days
        .checked_mul(MS_PER_DAY)?
        .checked_add(i64::from(hour) * MS_PER_HOUR)?
        .checked_add(i64::from(minute) * MS_PER_MINUTE)?
        .checked_add(i64::from(second) * MS_PER_SECOND)?
        .checked_add(i64::from(millis))?
        .checked_sub(tz_offset_ms)?;

    if !(-MAX_JS_DATE_MS..=MAX_JS_DATE_MS).contains(&total) {
        return None;
    }
    Some(total)
}

/// Parses a `serde_json::Value` the same way JS `Date.parse(String(v))` does for
/// string ISO timestamps (returning `None` for non-strings or unparseable strings).
#[must_use]
pub fn parse_json_date_ms(value: Option<&serde_json::Value>) -> Option<i64> {
    match value? {
        serde_json::Value::String(s) => parse_iso_date_ms(s),
        _ => None,
    }
}
