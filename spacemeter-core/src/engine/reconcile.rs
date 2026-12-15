use crate::engine::coalesce::is_watched_long_lived_file;
use crate::model::{ClusterCount, ColdStartFileMeta, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, VolumeInfo};
use crate::root_cause::RootCauseMatcher;
use std::collections::{HashMap, HashSet};

const GAP_RECONSTRUCT_MIN_SECS: i64 = 3600;
const GAP_TIER0_WINDOW_SECS: i64 = 86_400;
const GAP_TIER0_BUCKET_SECS: i64 = 900;
const GAP_TIER1_BUCKET_SECS: i64 = 3600;

/// Result of reconciling a fresh MFT baseline against a previously stored FRN index.
#[derive(Debug, Clone)]
pub struct ReconciliationDiff {
    pub upserted_frns: Vec<FrnEntry>,
    pub deleted_frns: Vec<Frn>,
    pub folder_deltas: Vec<FolderDelta>,
    pub file_events: Vec<FileEvent>,
    pub tracked_delta_bytes: i64,
}

/// Computes exact net deltas between old indexed FRNs and a newly scanned MFT baseline.
pub fn reconcile_mft_diff(
    vol: &VolumeInfo,
    bucket_ts: i64,
    notable_file_threshold: u64,
    old_map: &HashMap<Frn, FrnEntry>,
    new_entries: &[FrnEntry],
    root_cause: &RootCauseMatcher,
) -> ReconciliationDiff {
    reconcile_mft_diff_with_timestamps(vol, bucket_ts, notable_file_threshold, old_map, new_entries, root_cause, None)
}

/// Reconciles an MFT baseline diff and optionally places newly arrived gap files at their MFT timestamps.
pub fn reconcile_mft_diff_with_timestamps(
    vol: &VolumeInfo,
    bucket_ts: i64,
    notable_file_threshold: u64,
    old_map: &HashMap<Frn, FrnEntry>,
    new_entries: &[FrnEntry],
    root_cause: &RootCauseMatcher,
    gap_timestamps: Option<(i64, &[ColdStartFileMeta])>,
) -> ReconciliationDiff {
    let volume_id = vol.volume_id;
    let drive_letter = vol.drive_letter.as_str();
    let cluster_size = vol.cluster_size;
    let new_map: HashMap<Frn, &FrnEntry> = new_entries.iter().map(|e| (e.frn, e)).collect();
    let (gap_start_ts, ts_by_frn): (Option<i64>, HashMap<Frn, ColdStartFileMeta>) = match gap_timestamps {
        Some((prev_ts, metas)) if bucket_ts.saturating_sub(prev_ts) >= GAP_RECONSTRUCT_MIN_SECS && !metas.is_empty() => {
            (Some(prev_ts), metas.iter().map(|m| (m.frn, *m)).collect())
        }
        _ => (None, HashMap::new()),
    };
    let mut dir_deltas: HashMap<Frn, (i64, i64)> = HashMap::new();
    let mut gap_dir_deltas: HashMap<(u8, i64, Frn), i64> = HashMap::new();
    let mut upserted_frns = Vec::new();
    let mut deleted_frns = Vec::new();
    let mut file_events = Vec::new();
    let mut tracked_delta_bytes = 0i64;
    for entry in new_entries {
        match old_map.get(&entry.frn) {
            None => {
                upserted_frns.push(entry.clone());
                let bytes = entry.allocated_clusters.to_bytes(cluster_size) as i64;
                if bytes > 0 {
                    tracked_delta_bytes += bytes;
                    let gap_slot = gap_start_ts.and_then(|prev_ts| {
                        let meta = ts_by_frn.get(&entry.frn)?;
                        let arrival_ts = resolve_gap_arrival_ts(entry, *meta);
                        if arrival_ts > prev_ts && arrival_ts < bucket_ts {
                            Some(gap_history_bucket(arrival_ts, prev_ts, bucket_ts))
                        } else {
                            None
                        }
                    });
                    if let Some((bkt, tier)) = gap_slot {
                        *gap_dir_deltas.entry((tier, bkt, entry.parent_frn)).or_default() += bytes;
                        if bytes as u64 >= notable_file_threshold {
                            file_events.push(FileEvent { volume_id, bucket_ts: bkt, frn: entry.frn, parent_frn: entry.parent_frn, file_name: entry.name.clone(), delta_bytes: bytes, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Estimated });
                        }
                    } else {
                        dir_deltas.entry(entry.parent_frn).or_default().0 += bytes;
                        if bytes as u64 >= notable_file_threshold {
                            file_events.push(FileEvent { volume_id, bucket_ts, frn: entry.frn, parent_frn: entry.parent_frn, file_name: entry.name.clone(), delta_bytes: bytes, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact });
                        }
                    }
                }
            }
            Some(old) => {
                let keep_name = entry.is_dir || is_watched_long_lived_file(&entry.name);
                let changed = old.parent_frn != entry.parent_frn || (keep_name && old.name != entry.name) || old.allocated_clusters != entry.allocated_clusters || old.hardlink_count != entry.hardlink_count || old.estimate_status != entry.estimate_status;
                if changed {
                    upserted_frns.push(entry.clone());
                }
                let old_bytes = old.allocated_clusters.to_bytes(cluster_size) as i64;
                let new_bytes = entry.allocated_clusters.to_bytes(cluster_size) as i64;
                let net = new_bytes - old_bytes;
                if old.parent_frn != entry.parent_frn && old_bytes > 0 {
                    dir_deltas.entry(old.parent_frn).or_default().1 -= old_bytes;
                    dir_deltas.entry(entry.parent_frn).or_default().1 += old_bytes;
                }
                if net != 0 {
                    dir_deltas.entry(entry.parent_frn).or_default().0 += net;
                    tracked_delta_bytes += net;
                    if net.unsigned_abs() >= notable_file_threshold {
                        let kind = if net > 0 { FileEventKind::Grow } else { FileEventKind::Shrink };
                        file_events.push(FileEvent { volume_id, bucket_ts, frn: entry.frn, parent_frn: entry.parent_frn, file_name: entry.name.clone(), delta_bytes: net, event_kind: kind, estimate_status: EstimateStatus::Exact });
                    }
                }
            }
        }
    }
    for (frn, old) in old_map {
        if !new_map.contains_key(frn) {
            deleted_frns.push(*frn);
            let old_bytes = old.allocated_clusters.to_bytes(cluster_size) as i64;
            if old_bytes > 0 {
                dir_deltas.entry(old.parent_frn).or_default().0 -= old_bytes;
                tracked_delta_bytes -= old_bytes;
                if old_bytes as u64 >= notable_file_threshold {
                    let del_name = if !old.name.is_empty() { old.name.clone() } else { format!("file#{}", old.frn.mft_index()) };
                    file_events.push(FileEvent { volume_id, bucket_ts, frn: old.frn, parent_frn: old.parent_frn, file_name: del_name, delta_bytes: -old_bytes, event_kind: FileEventKind::Delete, estimate_status: EstimateStatus::Exact });
                }
            }
        }
    }
    let mut path_cache: HashMap<Frn, String> = HashMap::with_capacity(dir_deltas.len() + gap_dir_deltas.len());
    let mut folder_deltas = Vec::with_capacity(dir_deltas.len() + gap_dir_deltas.len());
    for ((tier, gap_bkt, dir_frn), delta_bytes) in gap_dir_deltas {
        if delta_bytes == 0 {
            continue;
        }
        let path_hint = resolve_dir_path_cached(drive_letter, dir_frn, &new_map, old_map, &mut path_cache);
        let root_cause_id = root_cause.match_path(&path_hint).map(|r| r.id.clone());
        folder_deltas.push(FolderDelta { volume_id, bucket_ts: gap_bkt, tier, dir_frn, path_hint, delta_bytes, moved_bytes: 0, estimate_status: EstimateStatus::Estimated, root_cause_id });
    }
    for (dir_frn, (delta_bytes, moved_bytes)) in dir_deltas {
        if delta_bytes == 0 && moved_bytes == 0 {
            continue;
        }
        let path_hint = resolve_dir_path_cached(drive_letter, dir_frn, &new_map, old_map, &mut path_cache);
        let root_cause_id = root_cause.match_path(&path_hint).map(|r| r.id.clone());
        folder_deltas.push(FolderDelta { volume_id, bucket_ts, tier: 0, dir_frn, path_hint, delta_bytes, moved_bytes, estimate_status: EstimateStatus::Exact, root_cause_id });
    }
    let _ = ClusterCount(0);
    // Sort mutations by FRN for sequential chunk-cache and B-tree access.
    upserted_frns.sort_by_key(|e| e.frn.0);
    deleted_frns.sort_by_key(|f| f.0);
    ReconciliationDiff { upserted_frns, deleted_frns, folder_deltas, file_events, tracked_delta_bytes }
}

fn resolve_gap_arrival_ts(entry: &FrnEntry, meta: ColdStartFileMeta) -> i64 {
    if entry.hardlink_count > 1 && meta.si_create_ts > 0 {
        return meta.si_create_ts;
    }
    meta.si_create_ts.max(meta.fn_create_ts)
}

fn gap_history_bucket(arrival_ts: i64, prev_ts: i64, now_ts: i64) -> (i64, u8) {
    let (span, tier) = if now_ts.saturating_sub(arrival_ts) <= GAP_TIER0_WINDOW_SECS {
        (GAP_TIER0_BUCKET_SECS, 0)
    } else {
        (GAP_TIER1_BUCKET_SECS, 1)
    };
    let aligned = arrival_ts.div_euclid(span) * span;
    (aligned.clamp(prev_ts + 1, now_ts - 1), tier)
}

fn resolve_dir_path_cached(
    drive_letter: &str,
    target: Frn,
    new_map: &HashMap<Frn, &FrnEntry>,
    old_map: &HashMap<Frn, FrnEntry>,
    cache: &mut HashMap<Frn, String>,
) -> String {
    if let Some(hit) = cache.get(&target) {
        return hit.clone();
    }
    let resolved = resolve_dir_path(drive_letter, target, new_map, old_map);
    cache.insert(target, resolved.clone());
    resolved
}

fn resolve_dir_path(drive_letter: &str, target: Frn, new_map: &HashMap<Frn, &FrnEntry>, old_map: &HashMap<Frn, FrnEntry>) -> String {
    let mut parts = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = target;
    while seen.insert(cur) {
        let found = new_map.get(&cur).copied().or_else(|| old_map.get(&cur));
        let Some(entry) = found else { break; };
        if !entry.name.is_empty() && entry.name != "." && entry.name != "\\" {
            parts.push(entry.name.as_str());
        }
        if entry.parent_frn == cur || entry.parent_frn.0 == 0 {
            break;
        }
        cur = entry.parent_frn;
    }
    parts.reverse();
    if parts.is_empty() { format!(r"{drive_letter}\") } else { format!(r"{drive_letter}\{}", parts.join(r"\")) }
}
