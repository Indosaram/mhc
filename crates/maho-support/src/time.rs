//! RFC 3339 UTC formatting for `jiff::Timestamp` matching `chrono::DateTime::<Utc>::to_rfc3339()`.
//!
//! `jiff::Timestamp`'s `Display` uses `"Z"` and trims trailing fractional zeroes.
//! Records written to disk or the wire that previously used `to_rfc3339()` expect `"+00:00"`
//! with automatic 0, 3, 6, or 9 fractional digits (`SecondsFormat::AutoSi`).

use std::fmt::Write as _;

use jiff::{Timestamp, tz::TimeZone};

/// Formats `ts` in UTC as `YYYY-MM-DDTHH:MM:SS[.mmm|.uuuuuu|.nnnnnnnnn]+00:00`,
/// matching `chrono::DateTime::<Utc>::to_rfc3339()` byte-for-byte.
pub fn format_rfc3339_utc(ts: Timestamp) -> String {
    let dt = ts.to_zoned(TimeZone::UTC).datetime();
    let ns = dt.subsec_nanosecond().unsigned_abs();
    let year = dt.year();
    let mut out = String::with_capacity(35);
    if year < 0 {
        let _ = write!(out, "-{:04}", year.unsigned_abs());
    } else {
        let _ = write!(out, "{year:04}");
    }
    let _ = write!(
        out,
        "-{:02}-{:02}T{:02}:{:02}:{:02}",
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    );
    if ns == 0 {
        out.push_str("+00:00");
    } else if ns.is_multiple_of(1_000_000) {
        let _ = write!(out, ".{:03}+00:00", ns / 1_000_000);
    } else if ns.is_multiple_of(1_000) {
        let _ = write!(out, ".{:06}+00:00", ns / 1_000);
    } else {
        let _ = write!(out, ".{ns:09}+00:00");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::format_rfc3339_utc;
    use jiff::Timestamp;

    #[test]
    fn format_rfc3339_utc_golden_cases() {
        let cases: &[(i64, i32, &str)] = &[
            (0, 0, "1970-01-01T00:00:00+00:00"),
            (0, 1_000_000, "1970-01-01T00:00:00.001+00:00"),
            (0, 500_000_000, "1970-01-01T00:00:00.500+00:00"),
            (0, 1_000, "1970-01-01T00:00:00.000001+00:00"),
            (0, 123_400_000, "1970-01-01T00:00:00.123400+00:00"),
            (0, 1, "1970-01-01T00:00:00.000000001+00:00"),
            (0, 123_456_700, "1970-01-01T00:00:00.123456700+00:00"),
            (0, 999_999_999, "1970-01-01T00:00:00.999999999+00:00"),
            (-1, 0, "1969-12-31T23:59:59+00:00"),
            (-1, 1, "1969-12-31T23:59:59.000000001+00:00"),
            (-1, 999_000_000, "1969-12-31T23:59:59.999+00:00"),
            (-1, 999_999_000, "1969-12-31T23:59:59.999999+00:00"),
            (-1, 999_999_999, "1969-12-31T23:59:59.999999999+00:00"),
            (1_798_761_599, 42_000_000, "2026-12-31T23:59:59.042+00:00"),
            (-62_167_219_200, 0, "0000-01-01T00:00:00+00:00"),
            (
                -62_167_219_201,
                500_000_000,
                "-0001-12-31T23:59:59.500+00:00",
            ),
            (
                253_402_207_200,
                999_999_999,
                "9999-12-30T22:00:00.999999999+00:00",
            ),
        ];
        for &(secs, nanos, expected) in cases {
            let ts = Timestamp::new(secs, nanos).expect("valid timestamp");
            assert_eq!(format_rfc3339_utc(ts), expected, "({secs}, {nanos})");
        }
    }

    #[test]
    fn millis_z_formatting_truncates_sub_millisecond_nanos() {
        let cases: &[(i64, i32, &str)] = &[
            (0, 999_999, "1970-01-01T00:00:00.000Z"),
            (0, 999_999_999, "1970-01-01T00:00:00.999Z"),
            (-1, 999_999, "1969-12-31T23:59:59.000Z"),
            (-1, 999_999_999, "1969-12-31T23:59:59.999Z"),
            (1_798_761_599, 123_999_999, "2026-12-31T23:59:59.123Z"),
        ];
        for &(secs, nanos, expected) in cases {
            let ts = Timestamp::new(secs, nanos).expect("valid timestamp");
            assert_eq!(format!("{ts:.3}"), expected, "display ({secs}, {nanos})");
            assert_eq!(
                ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                expected,
                "strftime ({secs}, {nanos})"
            );
        }
    }
}
