use crate::i18n::strings;
use spacemeter_core::AppLanguage;

const KIB: f64 = 1024.0;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

/// Formats an unsigned byte magnitude into human-readable binary units.
pub fn format_bytes(bytes: u64) -> String {
    let val = bytes as f64;
    if val >= TIB {
        format!("{:.2} TiB", val / TIB)
    } else if val >= GIB {
        format!("{:.2} GiB", val / GIB)
    } else if val >= MIB {
        format!("{:.1} MiB", val / MIB)
    } else if val >= KIB {
        format!("{:.1} KiB", val / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a signed byte delta with explicit `+` or `-` prefix.
pub fn format_signed_bytes(delta: i64) -> String {
    if delta == 0 {
        return "0 B".to_string();
    }
    let sign = if delta > 0 { "+" } else { "-" };
    format!("{sign}{}", format_bytes(delta.unsigned_abs()))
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

/// Formats a Unix timestamp as `HH:MM` (UTC-offset local wall-clock approximation via civil split).
pub fn format_clock_hm(ts: i64) -> String {
    let secs_in_day = ts.rem_euclid(86_400);
    let hours = secs_in_day / 3600;
    let mins = (secs_in_day % 3600) / 60;
    format!("{hours:02}:{mins:02}")
}

/// Computes used capacity ratio in `[0.0, 1.0]` safely without division by zero.
pub fn used_ratio(total_bytes: u64, free_bytes: u64) -> f32 {
    if total_bytes == 0 {
        return 0.0;
    }
    let used = total_bytes.saturating_sub(free_bytes);
    (used as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_signed_deltas_and_relative_ages() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2 * 1_048_576), "2.0 MiB");
        assert_eq!(format_signed_bytes(1_073_741_824), "+1.00 GiB");
        assert_eq!(format_signed_bytes(-512 * 1_048_576), "-512.0 MiB");
        assert_eq!(format_signed_bytes(0), "0 B");
        assert_eq!(format_relative_ts(0, 1000, AppLanguage::En), "never");
        assert_eq!(format_relative_ts(970, 1000, AppLanguage::Vi), "vừa xong");
        assert_eq!(format_relative_ts(400, 1000, AppLanguage::En), "10 m ago");
        assert!((used_ratio(100, 25) - 0.75).abs() < 1e-5);
    }
}
