//! `datetime.fromisoformat` as CPython's C `_datetime` module implements it
//! (it differs from the pure-Python `_pydatetime` on malformed input), reduced
//! to what recall's freshness needs: the instant of an AWARE result, in
//! microseconds since the Unix epoch. A naive result is `None`, because
//! subtracting it from an aware `now` raises and freshness falls back to 0.5,
//! exactly like a parse error.
//!
//! The C parser reads past the end of a component into the rest of the
//! NUL-terminated buffer; `at()` models that by returning 0 past the end.

fn at(b: &[u8], i: usize) -> u8 {
    b.get(i).copied().unwrap_or(0)
}

#[expect(
    clippy::many_single_char_names,
    reason = "keeps the names of the CPython C code it ports"
)]
fn digits(b: &[u8], p: usize, n: usize) -> Option<(usize, i64)> {
    let mut v = 0i64;
    for k in 0..n {
        let c = at(b, p + k);
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + i64::from(c - b'0');
    }
    Some((p + n, v))
}

fn separator(b: &[u8]) -> Option<usize> {
    let len = b.len();
    if len == 7 {
        return Some(7);
    }
    if at(b, 4) == b'-' {
        if at(b, 5) == b'W' {
            if len < 8 {
                return None;
            }
            if len > 8 && at(b, 8) == b'-' {
                if len == 9 {
                    return None;
                }
                if len > 10 && at(b, 10).is_ascii_digit() {
                    return Some(8);
                }
                return Some(10);
            }
            return Some(8);
        }
        return Some(10);
    }
    if at(b, 4) == b'W' {
        let mut idx = 7;
        while idx < len && at(b, idx).is_ascii_digit() {
            idx += 1;
        }
        if idx < 9 {
            return Some(idx);
        }
        return Some(if idx % 2 == 0 { 7 } else { 8 });
    }
    Some(8)
}

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Proleptic Gregorian ordinal, 0001-01-01 is 1.
fn ymd_to_ord(y: i64, m: i64, d: i64) -> i64 {
    let py = y - 1;
    let before_year = py * 365 + py / 4 - py / 100 + py / 400;
    let before_month: i64 = (1..m).map(|mm| days_in_month(y, mm)).sum();
    before_year + before_month + d
}

/// Date part: `Some(ordinal)` or `None` when C returns an error.
fn parse_date(b: &[u8], len: usize) -> Option<(i64, i64, i64, Option<i64>)> {
    let (mut p, year) = digits(b, 0, 4)?;
    let uses_sep = at(b, p) == b'-';
    if uses_sep {
        p += 1;
    }
    if at(b, p) == b'W' {
        p += 1;
        let (np, week) = digits(b, p, 2)?;
        p = np;
        let day = if p < len {
            if uses_sep {
                if at(b, p) != b'-' {
                    return None;
                }
                p += 1;
            }
            digits(b, p, 1)?.1
        } else {
            1
        };
        if !(1..=9999).contains(&year) {
            return None;
        }
        if !(1..53).contains(&week) {
            let first_weekday = ymd_to_ord(year, 1, 1) % 7;
            let long_year = first_weekday == 4 || (first_weekday == 3 && is_leap(year));
            if !(week == 53 && long_year) {
                return None;
            }
        }
        if !(1..8).contains(&day) {
            return None;
        }
        let first_day = ymd_to_ord(year, 1, 1);
        let first_weekday = (first_day + 6) % 7;
        let mut monday = first_day - first_weekday;
        if first_weekday > 3 {
            monday += 7;
        }
        let ord = monday + (week - 1) * 7 + day - 1;
        // Month and day only matter for the hour-24 rule, which needs them
        // valid; an ISO week date always is.
        return Some((year, 1, 1, Some(ord)));
    }
    let (np, month) = digits(b, p, 2)?;
    p = np;
    if uses_sep {
        if at(b, p) != b'-' {
            return None;
        }
        p += 1;
    }
    let (_, day) = digits(b, p, 2)?;
    Some((year, month, day, None))
}

/// `parse_hh_mm_ss_ff`: `Err` for a negative C return code, else
/// `(h, m, s, us, rv)` with rv 1 when the text does not end here.
#[expect(
    clippy::many_single_char_names,
    reason = "keeps the names of the CPython C code it ports"
)]
fn hh_mm_ss_ff(b: &[u8], start: usize, end: usize) -> Result<(i64, i64, i64, i64, bool), ()> {
    let mut vals = [0i64; 3];
    let mut p = start;
    let mut has_sep = true;
    let mut i = 0;
    while i < 3 {
        let (np, v) = digits(b, p, 2).ok_or(())?;
        vals[i] = v;
        p = np;
        let c = at(b, p);
        p += 1;
        if i == 0 {
            has_sep = c == b':';
        }
        if p >= end {
            return Ok((vals[0], vals[1], vals[2], 0, c != 0));
        } else if has_sep && c == b':' {
            if i == 2 {
                return Err(());
            }
            i += 1;
            continue;
        } else if c == b'.' || c == b',' {
            if i < 2 {
                return Err(());
            }
            break;
        } else if !has_sep {
            p -= 1;
        } else {
            return Err(());
        }
        i += 1;
    }
    let to_parse = end.saturating_sub(p).min(6);
    let (np, mut us) = digits(b, p, to_parse).ok_or(())?;
    p = np;
    if to_parse < 6 {
        us *= [0, 100_000, 10_000, 1000, 100, 10][to_parse];
    }
    while at(b, p).is_ascii_digit() {
        p += 1;
    }
    Ok((vals[0], vals[1], vals[2], us, at(b, p) != 0))
}

/// Instant of an aware `datetime.fromisoformat(s)`, else `None`.
pub fn aware_epoch_micros(s: &str) -> Option<i128> {
    let b = s.as_bytes();
    let len = b.len();
    let sep = separator(b)?;
    let (mut year, mut month, mut day, week_ord) = parse_date(b, sep)?;
    let (mut hour, mut minute, mut second, mut us) = (0, 0, 0, 0);
    let mut offset_us: Option<i128> = None;
    if len > sep {
        let start = sep + 1;
        let end = len;
        let mut tz = start;
        loop {
            if matches!(at(b, tz), b'Z' | b'+' | b'-') {
                break;
            }
            tz += 1;
            if tz >= end {
                break;
            }
        }
        let (h, m, sec, micro, rv) = hh_mm_ss_ff(b, start, tz).ok()?;
        (hour, minute, second, us) = (h, m, sec, micro);
        if tz == end {
            if rv {
                return None;
            }
        } else if at(b, tz) == b'Z' {
            if at(b, tz + 1) != 0 {
                return None;
            }
            offset_us = Some(0);
        } else {
            let sign: i128 = if at(b, tz) == b'-' { -1 } else { 1 };
            match hh_mm_ss_ff(b, tz + 1, end) {
                Ok((th, tm, ts, tus, false)) => {
                    // C builds UTC whenever the whole seconds are 0,
                    // dropping the offset's microseconds.
                    let secs = i128::from(th * 3600 + tm * 60 + ts);
                    let micros = if secs == 0 { 0 } else { i128::from(tus) };
                    offset_us = Some(sign * (secs * 1_000_000 + micros));
                }
                _ => return None,
            }
        }
    }
    let offset = offset_us?;
    if offset.abs() >= 86_400_000_000 {
        return None;
    }
    let mut ord = if let Some(o) = week_ord {
        o
    } else {
        if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
            return None;
        }
        if day < 1 || day > days_in_month(year, month) {
            return None;
        }
        ymd_to_ord(year, month, day)
    };
    if hour == 24 {
        if minute != 0 || second != 0 || us != 0 {
            return None;
        }
        hour = 0;
        ord += 1;
        if ord > ymd_to_ord(9999, 12, 31) {
            return None;
        }
        (year, month, day) = (0, 0, 0);
    }
    let _ = (year, month, day);
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second) {
        return None;
    }
    let days = i128::from(ord - ymd_to_ord(1970, 1, 1));
    let local = ((days * 86400 + i128::from(hour * 3600 + minute * 60 + second)) * 1_000_000)
        + i128::from(us);
    Some(local - offset)
}

#[cfg(test)]
mod tests {
    use super::aware_epoch_micros as p;

    #[test]
    fn matches_cpython_fromisoformat() {
        // Expected values: CPython 3.14 (C _datetime) on the same strings,
        // after recall.py's replace("Z", "+00:00"); None = naive or error.
        let base = 1_786_960_800_000_000i128; // 2026-08-17T10:00:00+00:00
        assert_eq!(p("2026-08-17T10:00:00.123+00:00"), Some(base + 123_000));
        assert_eq!(p("2026-08-17T10:00:00+00:00"), Some(base));
        assert_eq!(p("2026-08-17 10:00:00"), None);
        assert_eq!(p("2026-08-17"), None);
        assert_eq!(p("2026-08-17T10:00:00.1234567+00:00"), Some(base + 123_456));
        assert_eq!(p("2026-08-17T10+00:00"), Some(base));
        assert_eq!(p("20260817T100000+00:00"), Some(base));
        assert_eq!(p("2026-08-17T10:00:00+0200"), Some(base - 7_200_000_000));
        assert_eq!(
            p("2026-08-17T24:00:00+00:00"),
            Some(base + 14 * 3_600_000_000)
        );
        assert_eq!(p("2026-02-30T10:00:00+00:00"), None);
        assert_eq!(p("2026-W33-1T10:00+00:00"), Some(base - 7 * 86_400_000_000));
        assert_eq!(p("2026-08-17T10:00:00 +00:00"), Some(base));
        assert_eq!(p("2026-08-17T10:00:00.+00:00"), Some(base));
        assert_eq!(p("2026-08-17T"), None);
        assert_eq!(p("not-a-date"), None);
        assert_eq!(p("2026-08-17T10:00:00+24:00"), None);
        assert_eq!(p("2026-08-17T10:00+00:00:00.1237"), Some(base));
    }
}
