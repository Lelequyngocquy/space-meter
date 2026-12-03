use spacemeter_core::{EstimateStatus, IntervalReport};
use std::fmt::Write;

/// Parses a human duration shorthand (`15m`, `1h`, `24h`, `7d`, `90s`) into seconds.
pub fn parse_duration_secs(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() < 2 {
        return Err(format!("invalid duration '{raw}'; expected e.g. 15m, 1h, 24h, 7d"));
    }
    let (num_str, unit) = trimmed.split_at(trimmed.len() - 1);
    let value: i64 = num_str.parse().map_err(|_| format!("invalid number in duration '{raw}'"))?;
    if value <= 0 {
        return Err(format!("duration '{raw}' must be positive"));
    }
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("unsupported duration unit in '{raw}'; use s, m, h, or d")),
    };
    value.checked_mul(mult).ok_or_else(|| format!("duration '{raw}' overflowed"))
}

/// Formats a byte magnitude with binary units (B, KiB, MiB, GiB).
pub fn format_bytes(bytes: i64) -> String {
    let sign = if bytes < 0 { "-" } else { "" };
    format!("{sign}{}", format_abs_bytes(bytes.unsigned_abs()))
}

/// Formats a signed delta byte count with explicit `+` / `-` sign.
pub fn format_signed_bytes(bytes: i64) -> String {
    let sign = if bytes > 0 { "+" } else if bytes < 0 { "-" } else { " " };
    format!("{sign}{}", format_abs_bytes(bytes.unsigned_abs()))
}

fn format_abs_bytes(abs_u64: u64) -> String {
    let abs = abs_u64 as f64;
    if abs >= 1_073_741_824.0 {
        format!("{:.2} GiB", abs / 1_073_741_824.0)
    } else if abs >= 1_048_576.0 {
        format!("{:.2} MiB", abs / 1_048_576.0)
    } else if abs >= 1024.0 {
        format!("{:.2} KiB", abs / 1024.0)
    } else {
        format!("{abs_u64} B")
    }
}

/// Renders an interval query report into a readable terminal table.
pub fn render_interval_report(drive: &str, report: &IntervalReport) -> String {
    let mut out = String::new();
    let est_badge = if report.has_estimated { " [~Est]" } else { "" };
    let _ = writeln!(out, "SpaceMeter Delta Report — {drive} [{} -> {}]{est_badge}", report.range.start_ts, report.range.end_ts);
    let _ = writeln!(out, "  Tracked Net Delta: {}", format_signed_bytes(report.tracked_delta_bytes));
    let _ = writeln!(out, "  Hidden/OS Delta:   {} (VSS / MFT / system overhead)", format_signed_bytes(report.hidden_delta_bytes));
    if !report.resync_gaps.is_empty() {
        let _ = writeln!(out, "  Resync Gaps:       {} gap(s) detected in range", report.resync_gaps.len());
    }
    let _ = writeln!(out, "\nTop Folders:");
    if report.top_folders.is_empty() {
        let _ = writeln!(out, "  (no folder changes in range)");
    } else {
        let _ = writeln!(out, "  {:>14}  {:>14}  {:<14}  Path", "Net Delta", "Moved", "Flags");
        for f in &report.top_folders {
            let mut flags = Vec::new();
            if f.estimate_status == EstimateStatus::Estimated {
                flags.push("~Est");
            }
            if f.moved_bytes != 0 {
                flags.push("Moved");
            }
            let flag_str = if flags.is_empty() { "Exact".to_string() } else { format!("[{}]", flags.join(",")) };
            let _ = writeln!(out, "  {:>14}  {:>14}  {:<14}  {}", format_signed_bytes(f.delta_bytes), format_signed_bytes(f.moved_bytes), flag_str, f.path_hint);
        }
    }
    let _ = writeln!(out, "\nTop Notable Files (>= 1 MiB):");
    if report.top_files.is_empty() {
        let _ = writeln!(out, "  (no notable file events in range)");
    } else {
        let _ = writeln!(out, "  {:>14}  {:<8}  {:<8}  File", "Delta", "Kind", "Status");
        for ev in &report.top_files {
            let status = if ev.estimate_status == EstimateStatus::Estimated { "[~Est]" } else { "Exact" };
            let _ = writeln!(out, "  {:>14}  {:<8}  {:<8}  {}", format_signed_bytes(ev.delta_bytes), ev.event_kind.as_str(), status, ev.file_name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_rejects_invalid_durations() {
        assert_eq!(parse_duration_secs("15m").unwrap(), 900);
        assert_eq!(parse_duration_secs("1h").unwrap(), 3600);
        assert_eq!(parse_duration_secs("24h").unwrap(), 86_400);
        assert_eq!(parse_duration_secs("7d").unwrap(), 604_800);
        assert_eq!(parse_duration_secs("30s").unwrap(), 30);
        assert!(parse_duration_secs("0m").is_err());
        assert!(parse_duration_secs("abc").is_err());
        assert!(parse_duration_secs("5w").is_err());
    }

    #[test]
    fn formats_signed_byte_deltas_cleanly() {
        assert_eq!(format_signed_bytes(0), " 0 B");
        assert_eq!(format_signed_bytes(1_048_576), "+1.00 MiB");
        assert_eq!(format_signed_bytes(-2_147_483_648), "-2.00 GiB");
    }
}
