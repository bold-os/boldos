//! UTC time text without a clock crate: one reader of the system clock, pure formatters and one parser.

/// Milliseconds since the Unix epoch. A clock before 1970 reads as 0.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Wall seconds since the epoch (0 before it).
pub fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Days since 1970-01-01 to (year, month, day) in the proleptic Gregorian calendar.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar (the inverse of `civil`).
pub fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// A time stamp to milliseconds since the Unix epoch: `2026-12-08T22:02:37.118Z`, with `T` or a space, a fraction or
/// none, and `Z`, `+hhmm`, `+hh:mm` or no zone (UTC). None for another shape or a field out of range.
pub fn parse(t: &str) -> Option<i64> {
    let b = t.as_bytes();
    let marks = [(4, b'-'), (7, b'-'), (13, b':'), (16, b':')];
    if b.len() < 19 || marks.iter().any(|(i, c)| b[*i] != *c) || !matches!(b[10], b'T' | b' ') {
        return None;
    }
    let num = |a: usize, z: usize| t.get(a..z)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, s) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let mut zone = &t[19..];
    let mut ms = 0;
    if let Some(f) = zone.strip_prefix('.') {
        let digits = f.bytes().take_while(u8::is_ascii_digit).count();
        ms = format!("{:0<3}", &f[..digits])[..3].parse().ok()?;
        zone = &f[digits..];
    }
    let two = |a: u8, b: u8| {
        (a.is_ascii_digit() && b.is_ascii_digit()).then(|| i64::from((a - b'0') * 10 + (b - b'0')))
    };
    let offset = match *zone.as_bytes() {
        [] | [b'Z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, m1, m2] | [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let east = two(h1, h2)? * 3600 + two(m1, m2)? * 60;
            if sign == b'-' {
                -east
            } else {
                east
            }
        }
        _ => return None,
    };
    let secs = days(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s - offset;
    Some(secs * 1000 + ms)
}

fn parts(ms: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
    let secs = ms.div_euclid(1000);
    let (y, mo, d) = civil(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    (
        y,
        mo,
        d,
        t / 3600,
        t % 3600 / 60,
        t % 60,
        ms.rem_euclid(1000),
    )
}

/// `2026-12-08T22:02:37.118Z`: the event timestamp (`docs/contract.md`).
pub fn fmt_ts(ms: i64) -> String {
    let (y, mo, d, h, mi, s, f) = parts(ms);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{f:03}Z")
}

/// `20261208t220237z`: lowercase, so it is a valid id segment and a file name part.
pub fn fmt_stamp(ms: i64) -> String {
    let (y, mo, d, h, mi, s, _) = parts(ms);
    format!("{y:04}{mo:02}{d:02}t{h:02}{mi:02}{s:02}z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_instants() {
        assert_eq!(fmt_ts(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(fmt_ts(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(fmt_ts(1_000_000_000_123), "2001-09-09T01:46:40.123Z");
        assert_eq!(fmt_stamp(1_000_000_000_123), "20010909t014640z");
        assert!(crate::event::ts_ok(&fmt_ts(now_ms())));
    }

    #[test]
    fn parse_reads_what_fmt_ts_writes_and_the_offset_forms() {
        // Ten years and a bit: leap days, year ends and every month, at changing times of day.
        for day in 10_900..14_700 {
            let ms = day * 86_400_000 + day * 7_919 % 86_400_000;
            assert_eq!(parse(&fmt_ts(ms)), Some(ms), "{}", fmt_ts(ms));
        }
        assert_eq!(parse("1970-01-02T00:00:00.001Z"), Some(86_400_001));
        assert_eq!(parse("1970-01-01 00:00:01.5-0000"), Some(1500));
        assert_eq!(parse("2001-09-09T01:46:40Z"), Some(1_000_000_000_000));
        assert_eq!(parse("2001-09-09 01:46:40"), Some(1_000_000_000_000));
        assert_eq!(parse("2001-09-09T03:46:40+02:00"), Some(1_000_000_000_000));
        assert_eq!(
            parse("2001-09-08T20:46:40.000000-0500"),
            Some(1_000_000_000_000)
        );
        for bad in [
            "yesterday",
            "2001-13-09T01:46:40Z",
            "2001-09-09T24:46:40Z",
            "2001-09-09T01:46:40+2",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
