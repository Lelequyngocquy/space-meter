use crate::engine::coalesce::is_watched_long_lived_file;
use crate::model::{ClusterCount, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, VolumeInfo};
use crate::root_cause::RootCauseMatcher;
use std::collections::{HashMap, HashSet};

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
    let volume_id = vol.volume_id;
    let drive_letter = vol.drive_letter.as_str();
    let cluster_size = vol.cluster_size;
    let new_map: HashMap<Frn, &FrnEntry> = new_entries.iter().map(|e| (e.frn, e)).collect();
    let mut dir_deltas: HashMap<Frn, (i64, i64)> = HashMap::new();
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
                    dir_deltas.entry(entry.parent_frn).or_default().0 += bytes;
                    tracked_delta_bytes += bytes;
                    if bytes as u64 >= notable_file_threshold {
                        file_events.push(FileEvent { volume_id, bucket_ts, frn: entry.frn, parent_frn: entry.parent_frn, file_name: entry.name.clone(), delta_bytes: bytes, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact });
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
    let mut folder_deltas = Vec::with_capacity(dir_deltas.len());
    for (dir_frn, (delta_bytes, moved_bytes)) in dir_deltas {
        if delta_bytes == 0 && moved_bytes == 0 {
            continue;
        }
        let path_hint = resolve_dir_path(drive_letter, dir_frn, &new_map, old_map);
        let root_cause_id = root_cause.match_path(&path_hint).map(|r| r.id.clone());
        folder_deltas.push(FolderDelta { volume_id, bucket_ts, tier: 0, dir_frn, path_hint, delta_bytes, moved_bytes, estimate_status: EstimateStatus::Exact, root_cause_id });
    }
    let _ = ClusterCount(0);
    // Sort mutations by FRN for sequential chunk-cache and B-tree access.
    upserted_frns.sort_by_key(|e| e.frn.0);
    deleted_frns.sort_by_key(|f| f.0);
    ReconciliationDiff { upserted_frns, deleted_frns, folder_deltas, file_events, tracked_delta_bytes }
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
