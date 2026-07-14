// RFC3339 <-> unix-millis conversion, dependency-free (no chrono).
// Vikunja represents "unset" datetimes as "0001-01-01T00:00:00Z";
// both directions treat 0 millis as unset and map it to that value.

/// The RFC3339 string Vikunja uses for an unset datetime.
pub const UNSET: &str = "0001-01-01T00:00:00Z";

/// Parse an RFC3339 timestamp to unix millis. Vikunja's unset value
/// (year 0001), the empty string, and garbage all map to 0. Fractional
/// seconds and numeric offsets ("+02:00") are honored.
pub fn parse_rfc3339_millis(s: &str) -> i64 {
    let bytes = s.as_bytes();
    if bytes.len() < 19 || s.starts_with("0001-") {
        return 0;
    }
    let num = |start: usize, end: usize| -> Option<i64> {
        std::str::from_utf8(bytes.get(start..end)?).ok()?.parse().ok()
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(min), Some(sec)) = (
        num(0, 4),
        num(5, 7),
        num(8, 10),
        num(11, 13),
        num(14, 16),
        num(17, 19),
    ) else {
        return 0;
    };
    let mut millis = days_from_civil(year, month, day) * 86_400_000
        + (hour * 3600 + min * 60 + sec) * 1000;

    // Fractional seconds + timezone offset.
    let rest = &s[19..];
    let mut chars = rest.char_indices().peekable();
    if let Some((i, '.')) = chars.peek().copied() {
        let frac: String = rest[i + 1..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let ms: i64 = format!("{:0<3}", frac.chars().take(3).collect::<String>())
            .parse()
            .unwrap_or(0);
        millis += ms;
    }
    if let Some(pos) = rest.find(['+', '-']) {
        let sign = if rest.as_bytes()[pos] == b'+' { -1 } else { 1 };
        let tz = &rest[pos + 1..];
        if tz.len() >= 5 {
            let h: i64 = tz[0..2].parse().unwrap_or(0);
            let m: i64 = tz[3..5].parse().unwrap_or(0);
            millis += sign * (h * 3600 + m * 60) * 1000;
        }
    }
    millis
}

/// Format unix millis as RFC3339 UTC ("2026-07-21T09:00:00Z");
/// 0 becomes Vikunja's unset value.
pub fn format_rfc3339_millis(millis: i64) -> String {
    if millis == 0 {
        return UNSET.to_string();
    }
    let days = millis.div_euclid(86_400_000);
    let rem = millis.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let secs = rem / 1000;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

// Howard Hinnant's civil-date algorithms.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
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
    use super::*;

    #[test]
    fn roundtrips_and_unset() {
        for (s, ms) in [
            ("1970-01-01T00:00:00Z", 0i64), // epoch IS 0; formats as UNSET — see below
            ("2026-07-21T09:00:00Z", 1_784_624_400_000),
            ("2000-02-29T23:59:59Z", 951_868_799_000),
        ] {
            assert_eq!(parse_rfc3339_millis(s), ms, "{s}");
        }
        // Format side: every nonzero value round-trips.
        for ms in [1_784_624_400_000i64, 951_868_799_000, 1000, 86_400_000] {
            assert_eq!(parse_rfc3339_millis(&format_rfc3339_millis(ms)), ms);
        }
        // Unset both ways. (The 0-collision with the literal epoch is
        // deliberate: Vikunja itself uses year-0001 for "no date", so a
        // real 1970-01-01T00:00:00Z due date does not occur in practice.)
        assert_eq!(parse_rfc3339_millis(UNSET), 0);
        assert_eq!(format_rfc3339_millis(0), UNSET);
        assert_eq!(parse_rfc3339_millis(""), 0);
        assert_eq!(parse_rfc3339_millis("garbage"), 0);
    }

    #[test]
    fn fractional_seconds_and_offsets() {
        assert_eq!(
            parse_rfc3339_millis("2026-07-14T05:12:57.799177056Z"),
            parse_rfc3339_millis("2026-07-14T05:12:57Z") + 799
        );
        // +02:00 is two hours EARLIER in UTC.
        assert_eq!(
            parse_rfc3339_millis("2026-07-14T12:00:00+02:00"),
            parse_rfc3339_millis("2026-07-14T10:00:00Z")
        );
        assert_eq!(
            parse_rfc3339_millis("2026-07-14T10:00:00-03:30"),
            parse_rfc3339_millis("2026-07-14T13:30:00Z")
        );
    }
}
