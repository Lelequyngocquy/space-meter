use crate::i18n::strings;
use spacemeter_core::AppLanguage;

const KIB: f64 = 1024.0;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Formats an unsigned byte magnitude into concise human-readable storage units (`64.2 GB`, `12.4 MB`).
pub fn format_bytes(bytes: u64) -> String {
    let val = bytes as f64;
    if val >= TIB {
        format!("{:.1} TB", val / TIB)
    } else if val >= GIB {
        format!("{:.1} GB", val / GIB)
    } else if val >= MIB {
        format!("{:.1} MB", val / MIB)
    } else if val >= KIB {
        format!("{:.1} KB", val / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a signed byte delta with explicit `+` or `-` prefix (`+14.2 GB`, `-1.8 GB`).
pub fn format_signed_bytes(delta: i64) -> String {
    if delta == 0 {
        return "0 GB".to_string();
    }
    let sign = if delta > 0 { "+" } else { "-" };
    format!("{sign}{}", format_bytes(delta.unsigned_abs()))
}

/// Formats an integer counter with thousands commas (`142,850`).
pub fn format_count_commas(n: u64) -> String {
    let digits = n.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats a Unix timestamp as a concise localized relative age against `now_ts`.
pub fn format_relative_ts(ts: i64, now_ts: i64, lang: AppLanguage) -> String {
    let s = strings(lang);
    if ts <= 0 {
        return s.label_never.to_string();
    }
    let diff = (now_ts - ts).max(0);
    if diff < 60 {
        s.label_just_now.to_string()
    } else if diff < 3600 {
        format!("{} {}", diff / 60, s.label_mins_ago)
    } else if diff < 86_400 {
        format!("{} {}", diff / 3600, s.label_hours_ago)
    } else {
        format!("{} {}", diff / 86_400, s.label_days_ago)
    }
}

/// Formats a Unix timestamp as local 24-hour `HH:MM`.
pub fn format_clock_hm(ts: i64) -> String {
    let (_, _, _, hours, mins) = split_unix_local(ts);
    format!("{hours:02}:{mins:02}")
}

/// Formats a Unix timestamp in local time as `"Nov 12, 14:00"`.
pub fn format_short_datetime(ts: i64) -> String {
    format_short_parts(split_unix_local(ts))
}

/// Formats a Unix timestamp with 2-digit year as `"Nov 12 '25"` for multi-month and 1-year chart axes.
pub fn format_short_date_year(ts: i64) -> String {
    format_short_date_year_parts(split_unix_local(ts))
}

/// Formats a Unix timestamp in local time as `"Nov 12, 09:00 AM"`.
pub fn format_12h_datetime(ts: i64) -> String {
    let (_, month, day, hour, min) = split_unix_local(ts);
    let mon = MONTHS[(month.saturating_sub(1) as usize).min(11)];
    let (h12, ampm) = match hour {
        0 => (12, "AM"),
        1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        _ => (hour - 12, "PM"),
    };
    format!("{mon} {day:02}, {h12:02}:{min:02} {ampm}")
}

fn format_short_parts((_year, month, day, hour, min): (i64, u32, u32, u32, u32)) -> String {
    let mon = MONTHS[(month.saturating_sub(1) as usize).min(11)];
    format!("{mon} {day:02}, {hour:02}:{min:02}")
}

fn format_short_date_year_parts((year, month, day, _hour, _min): (i64, u32, u32, u32, u32)) -> String {
    let mon = MONTHS[(month.saturating_sub(1) as usize).min(11)];
    format!("{mon} {day:02} '{:02}", year.rem_euclid(100))
}

/// Formats a duration in seconds as concise `"7h 30m"`, `"24h"`, or `"15m"`.
pub fn format_duration_human(secs: i64) -> String {
    let total_mins = (secs.max(0) + 30) / 60;
    let days = total_mins / (24 * 60);
    let hours = (total_mins % (24 * 60)) / 60;
    let mins = total_mins % 60;
    if days > 0 {
        if hours > 0 { format!("{days}d {hours}h") } else { format!("{days}d") }
    } else if hours > 0 {
        if mins > 0 { format!("{hours}h {mins}m") } else { format!("{hours}h") }
    } else {
        format!("{}m", mins.max(1))
    }
}

/// Formats a Unix timestamp in local time as `"2026-12-06 14:05:00"`.
pub fn format_iso_local_datetime(ts: i64) -> String {
    let (year, month, day, hour, min) = split_unix_local(ts);
    let sec = ts.rem_euclid(60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

/// Formats a Unix timestamp in local time as compact filename stamp `"20261206-1405"`.
pub fn format_filename_stamp(ts: i64) -> String {
    let (year, month, day, hour, min) = split_unix_local(ts);
    format!("{year:04}{month:02}{day:02}-{hour:02}{min:02}")
}

/// Formats an interval range for the Top Bar header (`"Nov 12, 09:00 AM -> Nov 13, 09:00 AM (24h)"`).
pub fn format_interval_header(start_ts: i64, end_ts: i64) -> String {
    let dur = format_duration_human((end_ts - start_ts).max(60));
    format!("{} -> {} ({dur})", format_12h_datetime(start_ts), format_12h_datetime(end_ts))
}

/// Converts Unix UTC seconds into local civil `(year, month, day, hour, min)` using OS timezone rules.
fn split_unix_local(ts: i64) -> (i64, u32, u32, u32, u32) {
    let (y, m, d, h, min) = split_unix_utc(ts);
    #[cfg(windows)]
    if let Some(local) = utc_parts_to_windows_local(y, m, d, h, min, ts.rem_euclid(60) as u16) {
        return local;
    }
    (y, m, d, h, min)
}

#[cfg(windows)]
fn utc_parts_to_windows_local(year: i64, month: u32, day: u32, hour: u32, min: u32, sec: u16) -> Option<(i64, u32, u32, u32, u32)> {
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime;
    if !(1601..=30827).contains(&year) {
        return None;
    }
    let utc = SYSTEMTIME { wYear: year as u16, wMonth: month as u16, wDayOfWeek: 0, wDay: day as u16, wHour: hour as u16, wMinute: min as u16, wSecond: sec, wMilliseconds: 0 };
    let mut local = SYSTEMTIME::default();
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok() };
    if ok {
        Some((local.wYear as i64, local.wMonth as u32, local.wDay as u32, local.wHour as u32, local.wMinute as u32))
    } else {
        None
    }
}

/// Pure civil date/time split from Unix seconds (Howard Hinnant algorithm, zero external crates).
fn split_unix_utc(ts: i64) -> (i64, u32, u32, u32, u32) {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = y + i64::from(m <= 2);
    let hour = (secs / 3600) as u32;
    let min = ((secs % 3600) / 60) as u32;
    (year, m, d, hour, min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_signed_deltas_counts_durations_and_dates() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2 * 1_048_576), "2.0 MB");
        assert_eq!(format_signed_bytes(1_073_741_824), "+1.0 GB");
        assert_eq!(format_signed_bytes(-512 * 1_048_576), "-512.0 MB");
        assert_eq!(format_signed_bytes(0), "0 GB");
        assert_eq!(format_count_commas(142_850), "142,850");
        assert_eq!(format_count_commas(999), "999");
        assert_eq!(format_duration_human(7 * 3600 + 30 * 60), "7h 30m");
        assert_eq!(format_short_parts(split_unix_utc(1_700_000_000)), "Nov 14, 22:13");
        assert_eq!(format_short_date_year_parts(split_unix_utc(1_700_000_000)), "Nov 14 '23");
        assert_eq!(format_short_date_year(1_700_000_000), format_short_date_year_parts(split_unix_local(1_700_000_000)));
        assert_eq!(format_short_parts(split_unix_utc(1_700_000_000 + 7 * 3600)), "Nov 15, 05:13");
        assert_eq!(format_short_datetime(1_700_000_000), format_short_parts(split_unix_local(1_700_000_000)));
        assert_eq!(format_clock_hm(1_700_000_000), {
            let (_, _, _, h, m) = split_unix_local(1_700_000_000);
            format!("{h:02}:{m:02}")
        });
        assert!(format_12h_datetime(1_700_000_000).starts_with("Nov "));
        assert_eq!(format_relative_ts(0, 1000, AppLanguage::En), "never");
        assert_eq!(format_relative_ts(970, 1000, AppLanguage::Vi), "vừa xong");
    }
}
