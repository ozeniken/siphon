//! Small UTC and size formatters for the UI, without a formatting crate.

/// Milliseconds since the unix epoch, for the relative labels.
#[must_use]
pub fn now_ms() -> i64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

/// Milliseconds as `h:mm:ss`, for a recording's position.
#[must_use]
pub fn format_duration_ms(millis: u64) -> String {
    let secs = millis / 1000;
    let hours = secs / 3600;
    if hours == 0 {
        format!("{:02}:{:02}", secs % 3600 / 60, secs % 60)
    } else {
        format!("{hours}:{:02}:{:02}", secs % 3600 / 60, secs % 60)
    }
}

/// A byte count with one decimal place once it leaves the kilobytes.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "a display-only approximation; exact bytes are never needed"
)]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let bytes = bytes as f64;
    if bytes < KIB {
        return format!("{bytes:.0} B");
    }
    if bytes < KIB * KIB {
        return format!("{:.1} KiB", bytes / KIB);
    }
    if bytes < KIB * KIB * KIB {
        return format!("{:.1} MiB", bytes / (KIB * KIB));
    }
    format!("{:.2} GiB", bytes / (KIB * KIB * KIB))
}

/// A viewer count as `12.3k`, so a growing number does not move the column.
#[must_use]
pub fn format_count(count: u32) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    if count < 1_000_000 {
        return format!("{:.1}k", f64::from(count) / 1_000.0);
    }
    format!("{:.1}M", f64::from(count) / 1_000_000.0)
}

/// Millis-since-epoch to a bare `YYYY-MM-DD` date.
#[must_use]
pub fn format_date_ms(millis: i64) -> String {
    let (year, month, day) = civil_from_days(millis.div_euclid(1000).div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

/// How long a live stream has been running, coarsely.
///
/// The clock behind the column ticks every 30 seconds, so seconds would be a
/// lie; minutes are the finest thing it can honestly show. Coarse on purpose,
/// like [`format_ago`], and the same at both ends of a stream.
#[must_use]
pub fn format_uptime(millis: i64) -> String {
    const MINUTE: i64 = 60_000;
    let minutes = millis.max(0) / MINUTE;
    if minutes < 1 {
        return "<1m".to_owned();
    }
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h {}m", minutes % 60);
    }
    format!("{}d {}h", hours / 24, hours % 24)
}

/// How long ago an instant was, coarsely.
///
/// The buckets are deliberately wider than the timestamps behind them: the
/// end of a broadcast arrives twice, once from `stream-down` (the moment the
/// event landed) and once from Twitch's `lastBroadcast.startedAt` (the
/// server's idea of the end). They disagree by seconds, and minute-granular
/// text never shows it. A future instant, which is clock skew rather than
/// information, reads as `now`.
#[must_use]
pub fn format_ago(at_ms: i64, now_ms: i64) -> String {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    let delta = now_ms.saturating_sub(at_ms);
    if delta < 2 * MINUTE {
        return "now".to_owned();
    }
    if delta < HOUR {
        return format!("{}m ago", delta / MINUTE);
    }
    if delta < DAY {
        return format!("{}h ago", delta / HOUR);
    }
    if delta < 7 * DAY {
        return format!("{}d ago", delta / DAY);
    }
    format_date_ms(at_ms)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the civil-date algorithm keeps month, day and year in range"
)]
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The time of day of a ms-epoch timestamp, without seconds, in the system's
/// time zone and clock format (12 or 24 hour). Empty if the system cannot
/// convert it.
#[cfg(windows)]
#[must_use]
pub fn clock(ms: i64) -> String {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::Globalization::GetTimeFormatEx;
    use windows_sys::Win32::Globalization::TIME_NOSECONDS;
    use windows_sys::Win32::System::Time::FileTimeToSystemTime;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    /// 100 ns ticks from 1601, where `FILETIME` starts, to the unix epoch.
    const EPOCH_TICKS: i64 = 116_444_736_000_000_000;

    let ticks = ms.saturating_mul(10_000).saturating_add(EPOCH_TICKS);
    let Ok(ticks) = u64::try_from(ticks) else {
        return String::new();
    };
    let file = FILETIME {
        dwLowDateTime: (ticks & u64::from(u32::MAX)) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    let mut text = [0u16; 32];
    // SAFETY: every pointer is to a live local; a null zone and locale name
    // the user's own.
    let written = unsafe {
        if FileTimeToSystemTime(&raw const file, &raw mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(core::ptr::null(), &raw const utc, &raw mut local)
                == 0
        {
            return String::new();
        }
        GetTimeFormatEx(
            core::ptr::null(),
            TIME_NOSECONDS,
            &raw const local,
            core::ptr::null(),
            text.as_mut_ptr(),
            32,
        )
    };
    // The count includes the terminator.
    let length = usize::try_from(written).unwrap_or(0).saturating_sub(1);
    String::from_utf16_lossy(&text[..length.min(text.len())])
}

/// As above. The clock is 12 hour when the locale's own time format is.
#[cfg(not(windows))]
#[must_use]
pub fn clock(ms: i64) -> String {
    static TWELVE_HOUR: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        // SAFETY: called once, before anything else reads `LC_TIME`.
        unsafe { libc::setlocale(libc::LC_TIME, c"".as_ptr()) };
        // SAFETY: `T_FMT` is a valid item.
        let format = unsafe { libc::nl_langinfo(libc::T_FMT) };
        // SAFETY: `nl_langinfo` returns a NUL-terminated string, and nothing
        // changes the locale while it is read.
        let format = unsafe { core::ffi::CStr::from_ptr(format) };
        let format = format.to_bytes();
        [b"%I", b"%l", b"%r"]
            .iter()
            .any(|code| format.windows(2).any(|pair| pair == code.as_slice()))
    });

    let seconds = ms.div_euclid(1000) as libc::time_t;
    // SAFETY: `tm` is plain data that `localtime_r` fills.
    let mut local: libc::tm = unsafe { core::mem::zeroed() };
    // SAFETY: both pointers are to live locals.
    if unsafe { libc::localtime_r(&raw const seconds, &raw mut local) }.is_null() {
        return String::new();
    }
    if *TWELVE_HOUR {
        let hour = (local.tm_hour + 11) % 12 + 1;
        let half = if local.tm_hour < 12 { "AM" } else { "PM" };
        format!("{hour}:{:02} {half}", local.tm_min)
    } else {
        format!("{:02}:{:02}", local.tm_hour, local.tm_min)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_clock_reads_in_the_systems_format() {
        let text = clock(1_797_954_858_000);
        assert!(text.contains(':'), "{text}");
        println!("clock: {text}");
    }

    use super::*;

    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;

    /// The two sources of a broadcast's end disagree by seconds, so the
    /// buckets must not: anything under two minutes is simply "now".
    #[test]
    fn the_fresh_end_of_a_broadcast_is_now_not_a_minute_ago() {
        let now = 1_700_000_000_000;
        assert_eq!(format_ago(now, now), "now");
        assert_eq!(format_ago(now - 119_000, now), "now");
        assert_eq!(format_ago(now - 2 * MINUTE, now), "2m ago");
        assert_eq!(format_ago(now - 59 * MINUTE, now), "59m ago");
        assert_eq!(format_ago(now - HOUR, now), "1h ago");
        assert_eq!(format_ago(now - 23 * HOUR, now), "23h ago");
        assert_eq!(format_ago(now - DAY, now), "1d ago");
        assert_eq!(format_ago(now - 6 * DAY, now), "6d ago");
    }

    #[test]
    fn older_than_a_week_is_a_date_and_a_future_instant_is_now() {
        let now = 1_700_000_000_000;
        assert_eq!(format_ago(now + MINUTE, now), "now");
        assert_eq!(
            format_ago(now - 7 * DAY, now),
            format_date_ms(now - 7 * DAY)
        );
        assert_eq!(format_date_ms(0), "1970-01-01");
        assert_eq!(format_date_ms(951_782_400_000), "2000-02-29");
    }

    /// Uptime is read on the same minute clock as the offline labels, so it
    /// never claims a precision the tick cannot keep.
    #[test]
    fn uptime_rounds_down_to_the_minute() {
        assert_eq!(format_uptime(0), "<1m");
        assert_eq!(format_uptime(59_999), "<1m");
        assert_eq!(format_uptime(MINUTE), "1m");
        assert_eq!(format_uptime(59 * MINUTE), "59m");
        assert_eq!(format_uptime(HOUR), "1h 0m");
        assert_eq!(format_uptime(HOUR + 14 * MINUTE), "1h 14m");
        assert_eq!(format_uptime(23 * HOUR + 59 * MINUTE), "23h 59m");
        assert_eq!(format_uptime(DAY + 2 * HOUR), "1d 2h");
    }
}
