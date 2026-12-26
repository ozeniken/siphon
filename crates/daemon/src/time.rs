//! Calendar math for GQL timestamps and log/update times, without a date crate.

use siphon_shared::time::civil_from_days;
pub use siphon_shared::time::now_ms;

/// RFC 3339 UTC timestamp with millisecond precision.
pub fn now_iso() -> String {
    format_iso_ms(now_ms())
}

/// Millis-since-epoch to `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_iso_ms(millis: i64) -> String {
    let secs = millis.div_euclid(1000);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let time = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60,
        millis.rem_euclid(1000),
    )
}

/// Parses an ISO-8601 timestamp such as Twitch's `2026-11-08T06:37:32.191Z`
/// into milliseconds since the Unix epoch.
///
/// Twitch only emits UTC (`Z`), but an explicit numeric offset is accepted too.
/// Returns `None` for malformed or out-of-range input.
pub fn parse_iso_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text.split_once('T')?;

    let mut fields = date.split('-');
    let year: i64 = fields.next()?.parse().ok()?;
    let month: u32 = fields.next()?.parse().ok()?;
    let day: u32 = fields.next()?.parse().ok()?;
    if fields.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (time, offset_minutes) = if let Some(time) = rest.strip_suffix('Z') {
        (time, 0)
    } else if let Some(position) = rest.rfind(['+', '-']) {
        let (time, offset) = rest.split_at(position);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = offset[1..].split_once(':')?;
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        (time, sign * (hours * 60 + minutes))
    } else {
        (rest, 0)
    };

    let mut fields = time.split(':');
    let hour: i64 = fields.next()?.parse().ok()?;
    let minute: i64 = fields.next()?.parse().ok()?;
    let seconds = fields.next()?;
    if fields.next().is_some() || hour > 23 || minute > 59 {
        return None;
    }

    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let second: i64 = seconds.parse().ok()?;
    if second > 60 {
        return None;
    }

    let mut millis = 0i64;
    for (index, byte) in fraction.bytes().take(3).enumerate() {
        if !byte.is_ascii_digit() {
            return None;
        }
        millis += i64::from(byte - b'0') * [100, 10, 1][index];
    }

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    seconds
        .checked_mul(1_000)?
        .checked_add(millis)?
        .checked_sub(offset_minutes * 60_000)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = i64::from((month + 9) % 12);
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_without_a_date_crate() {
        assert_eq!(format_iso_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso_ms(1_000_000_000_000), "2001-09-09T01:46:40.000Z");
        assert_eq!(format_iso_ms(1_709_208_000_000), "2024-02-29T12:00:00.000Z");
        assert_eq!(format_iso_ms(1_788_237_802_868), "2026-09-01T04:43:22.868Z");
    }

    #[test]
    fn parses_iso8601_timestamps() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso_ms("2026-11-08T06:37:32.191Z"),
            Some(1_794_119_852_191)
        );
        assert_eq!(
            parse_iso_ms("2024-02-29T12:34:56Z"),
            Some(1_709_210_096_000)
        );
        assert_eq!(
            parse_iso_ms("2000-01-01T01:00:00+01:00"),
            Some(946_684_800_000)
        );
        assert_eq!(parse_iso_ms("not a date"), None);
        assert_eq!(parse_iso_ms("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_iso_ms("1970-01-01T00:00:01.123456789Z"), Some(1_123));
    }
}
