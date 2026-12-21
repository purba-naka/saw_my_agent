/// Formats unix seconds as `YYYY-MM-DD HH:MM:SSZ` (UTC) without extra crates.
///
/// Defined for every `u64`. The year is zero-padded to at least four digits;
/// years past 9999 simply print wider (never truncated). `secs / 86_400` fits
/// in `i64`, and the day arithmetic stays far from overflow even at `u64::MAX`.
pub fn utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::utc;

    #[test]
    fn formats_known_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00:00Z");
        assert_eq!(utc(1_000_000_000), "2001-09-09 01:46:40Z");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00:00Z");
    }

    #[test]
    fn formats_far_future_years_without_truncation() {
        assert_eq!(utc(4_102_444_800), "2100-01-01 00:00:00Z");
        assert_eq!(utc(13_574_563_200), "2400-02-29 00:00:00Z");
        assert_eq!(utc(253_402_300_799), "9999-12-31 23:59:59Z");
        assert_eq!(utc(253_402_300_800), "10000-01-01 00:00:00Z");
        let max = utc(u64::MAX);
        assert!(max.ends_with("Z"), "{max}");
        assert!(max.split('-').next().unwrap().len() > 4, "{max}");
    }
}
