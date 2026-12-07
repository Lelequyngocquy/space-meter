use crate::config::UserSettings;
use crate::error::Result;
use crate::model::{QueryRange, VolumeInfo, VolumeSpaceInfo};
use crate::path_filter::normalize_windows_path;
use crate::root_cause::RootCauseMatcher;
use crate::storage::{IgnoreRule, Storage};
use serde::{Deserialize, Serialize};

/// Distinguishes storage surge alerts from low free-space threshold warnings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlertKind {
    StorageSpike { window_secs: i64 },
    LowDiskSpace { free_bytes: u64, free_pct: u8 },
}

/// Actionable alert payload emitted by the service for Tray Toast notifications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertEvent {
    pub id: i64,
    pub drive_letter: String,
    pub kind: AlertKind,
    pub source_key: String,
    pub path_hint: String,
    pub root_cause_id: Option<String>,
    pub title_en: String,
    pub title_vi: String,
    pub delta_bytes: i64,
    pub fired_ts: i64,
}

/// Evaluates spike (>2 GiB / 15m) and low-space (<10% or <15 GiB) rules with cooldown and mute filtering.
pub fn evaluate_alerts(
    storage: &mut Storage,
    vol: &VolumeInfo,
    space: &VolumeSpaceInfo,
    now_ts: i64,
    settings: &UserSettings,
    matcher: &RootCauseMatcher,
) -> Result<Vec<AlertEvent>> {
    if !settings.alerts_enabled {
        return Ok(Vec::new());
    }
    let active_ignores = storage.list_active_ignore_rules(now_ts)?;
    let mut fired = Vec::new();
    let window_secs = settings.alert_spike_window_secs.max(settings.sync_interval_secs as i64);
    let cold_cutoff = storage.cold_start_cutoff_ts(vol.volume_id)?.unwrap_or(0);
    let window_start = now_ts.saturating_sub(window_secs).max(cold_cutoff);
    if window_start <= now_ts {
        let range = QueryRange::new(window_start, now_ts)?;
        let report = storage.query_interval(vol.volume_id, range, 16, 0)?;
        for folder in &report.top_folders {
            if folder.delta_bytes <= 0 || (folder.delta_bytes as u64) < settings.alert_spike_bytes {
                continue;
            }
            let source_key = folder.root_cause_id.clone().unwrap_or_else(|| normalize_windows_path(&folder.path_hint).to_lowercase());
            if is_ignored(&active_ignores, &folder.path_hint, folder.root_cause_id.as_deref(), &source_key) {
                continue;
            }
            if storage.is_in_alert_cooldown(vol.volume_id, &source_key, now_ts, settings.alert_cooldown_secs)? {
                continue;
            }
            let (title_en, title_vi) = match folder.root_cause_id.as_deref().and_then(|id| matcher.rule_by_id(id)) {
                Some(rule) => (rule.title_en.clone(), rule.title_vi.clone()),
                None => (format!("Rapid growth in {}", folder.path_hint), format!("Tăng đột biến tại {}", folder.path_hint)),
            };
            let id = storage.record_alert(vol.volume_id, &source_key, now_ts, folder.delta_bytes)?;
            fired.push(AlertEvent {
                id,
                drive_letter: vol.drive_letter.clone(),
                kind: AlertKind::StorageSpike { window_secs },
                source_key,
                path_hint: folder.path_hint.clone(),
                root_cause_id: folder.root_cause_id.clone(),
                title_en,
                title_vi,
                delta_bytes: folder.delta_bytes,
                fired_ts: now_ts,
            });
        }
    }
    if let Some(raw_pct) = space.free_bytes.saturating_mul(100).checked_div(space.total_bytes) {
        let free_pct = raw_pct.min(100) as u8;
        if free_pct < settings.alert_low_free_pct || space.free_bytes < settings.alert_low_free_bytes {
            let source_key = format!("low_disk:{}", vol.drive_letter.to_ascii_lowercase());
            let drive_root = format!(r"{}\", vol.drive_letter);
            if !is_ignored(&active_ignores, &drive_root, None, &source_key) && !storage.is_in_alert_cooldown(vol.volume_id, &source_key, now_ts, settings.alert_cooldown_secs)? {
                let id = storage.record_alert(vol.volume_id, &source_key, now_ts, space.free_bytes as i64)?;
                fired.push(AlertEvent {
                    id,
                    drive_letter: vol.drive_letter.clone(),
                    kind: AlertKind::LowDiskSpace { free_bytes: space.free_bytes, free_pct },
                    source_key,
                    path_hint: drive_root,
                    root_cause_id: None,
                    title_en: format!("Low disk space on {} ({}% free)", vol.drive_letter, free_pct),
                    title_vi: format!("Ổ đĩa {} sắp đầy (còn {}% trống)", vol.drive_letter, free_pct),
                    delta_bytes: 0,
                    fired_ts: now_ts,
                });
            }
        }
    }
    Ok(fired)
}

fn is_ignored(rules: &[IgnoreRule], path_hint: &str, root_cause_id: Option<&str>, source_key: &str) -> bool {
    let norm_path = normalize_windows_path(path_hint).to_lowercase();
    for rule in rules {
        let pat = rule.pattern.trim().to_lowercase();
        if pat == "*" || pat == source_key.to_lowercase() {
            return true;
        }
        if let Some(rc) = root_cause_id {
            if pat == rc.to_lowercase() {
                return true;
            }
        }
        let norm_pat = normalize_windows_path(&pat);
        if norm_path == norm_pat || (norm_path.starts_with(&norm_pat) && norm_path.as_bytes().get(norm_pat.len()) == Some(&b'\\')) {
            return true;
        }
    }
    false
}
