//! Small helpers: time formats without a date crate.

/// Days since 1970-01-01 to (year, month, day). Howard Hinnant's algorithm.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn parts(epoch: i64) -> (i64, u32, u32, i64, i64, i64) {
    let days = epoch.div_euclid(86_400);
    let secs = epoch.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (y, m, d, secs / 3600, (secs % 3600) / 60, secs % 60)
}

/// `2026-12-04T21:08:00Z`, the form of transcript timestamps (to the second).
pub fn iso(epoch: i64) -> String {
    let (y, m, d, hh, mm, ss) = parts(epoch);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// `20261204T210800Z`, the form of Taskwarrior dates.
pub fn compact(epoch: i64) -> String {
    let (y, m, d, hh, mm, ss) = parts(epoch);
    format!("{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}Z")
}

/// Parse the start of an ISO timestamp (`YYYY-MM-DDTHH:MM:SS`) to epoch seconds.
pub fn parse_iso(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm, ss) = (n(11..13)?, n(14..16)?, n(17..19)?);
    // days_from_civil
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

pub fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(1_796_436_516), "2026-12-05T02:08:36Z");
        assert_eq!(compact(1_796_436_516), "20261205T020836Z");
        assert_eq!(iso(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso(-86_400), "1969-12-31T00:00:00Z");
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn parse_round_trip() {
        for e in [0, 951_782_400, 1_796_436_516, 1_709_164_800, 1_735_689_599] {
            assert_eq!(parse_iso(&iso(e)), Some(e), "{e}");
        }
        assert_eq!(parse_iso("2026-12-05T00:11:54.931Z"), Some(1_796_429_514));
        assert_eq!(parse_iso("2026-01-15T10:00:00Z"), Some(1_768_471_200));
        assert_eq!(parse_iso("1969-12-31T23:59:59Z"), Some(-1));
        assert_eq!(parse_iso("nope"), None);
        assert_eq!(parse_iso("2026/12/05T00:11:54"), None);
        assert_eq!(parse_iso("2026-12/05T00:11:54"), None);
        assert_eq!(parse_iso("2026-12-05 00:11:54"), None);
        assert_eq!(parse_iso("2026-12-0xT00:11:54"), None);
    }

    #[test]
    fn now_is_recent() {
        assert!(now_epoch() > 1_700_000_000);
    }
}
