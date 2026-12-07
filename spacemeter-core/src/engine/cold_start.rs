use crate::engine::coalesce::{coalesce_usn_records, CoalescedFrnChange};
use crate::model::{
    ColdStartFileMeta, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, RawUsnRecord, SyncKind,
    VolumeId, VolumeSnapshot, VolumeSpaceInfo,
};
use crate::ntfs::usn::reasons;
use crate::path_filter::PathExcluder;
use crate::retention::RetentionPolicy;
use crate::root_cause::RootCauseMatcher;
use std::collections::{HashMap, HashSet};

const RECENT_FINE_WINDOW_SECS: i64 = 7200;
const RECENT_FINE_BUCKET_SECS: i64 = 60;
const TIER0_COLD_BUCKET_SECS: i64 = 900;
const MAX_OLDER_FILE_EVENTS: usize = 600;
const MAX_DELETED_USN_EVENTS: usize = 128;
const TINY_LEAF_HOT_BYTES: i64 = 64 * 1024;
const TINY_LEAF_TIER2_BYTES: i64 = 256 * 1024;
const TINY_LEAF_TIER3_BYTES: i64 = 1024 * 1024;

/// Pre-packed daily folder delta row destined for Tier 2 or Tier 3 `history_packed_blocks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdStartPackedDelta {
    pub bucket_ts: i64,
    pub dir_frn: Frn,
    pub path_hint: String,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub root_cause_id: Option<String>,
}

/// Complete reconstructed pre-install history ready for atomic SQLite persistence.
#[derive(Debug, Clone, Default)]
pub struct ColdStartPayload {
    pub hot_folder_deltas: Vec<FolderDelta>,
    pub tier2_packed_deltas: Vec<ColdStartPackedDelta>,
    pub tier3_packed_deltas: Vec<ColdStartPackedDelta>,
    pub file_events: Vec<FileEvent>,
    pub snapshots: Vec<VolumeSnapshot>,
}

impl ColdStartPayload {
    /// Returns true when no historical deltas or events were reconstructed.
    pub fn is_empty(&self) -> bool {
        self.hot_folder_deltas.is_empty()
            && self.tier2_packed_deltas.is_empty()
            && self.tier3_packed_deltas.is_empty()
            && self.file_events.is_empty()
    }
}

/// Borrowed inputs driving deterministic `$MFT` + pre-existing `$UsnJrnl` historical reconstruction.
pub struct ColdStartInput<'a> {
    pub volume_id: VolumeId,
    pub drive_letter: &'a str,
    pub cluster_size: u32,
    pub space: VolumeSpaceInfo,
    pub anchor_free_bytes: u64,
    pub cutoff_ts: i64,
    pub is_backfill: bool,
    pub entries: &'a [FrnEntry],
    pub file_timestamps: &'a [ColdStartFileMeta],
    pub usn_records: &'a [RawUsnRecord],
    pub excluder: &'a PathExcluder,
    pub root_cause: &'a RootCauseMatcher,
    pub policy: &'a RetentionPolicy,
}

/// Reconstructs pre-install storage history strictly prior to `input.cutoff_ts` without false spikes.
pub fn build_cold_start_payload(input: &ColdStartInput<'_>) -> ColdStartPayload {
    if input.cutoff_ts <= 1 || input.cluster_size == 0 {
        return ColdStartPayload::default();
    }
    let max_ts = input.cutoff_ts - 1;
    let horizon_start = input.cutoff_ts.saturating_sub(input.policy.tier3_retention_secs).max(1);
    let mut pre_usn = Vec::new();
    let mut first_create_by_frn: HashMap<Frn, i64> = HashMap::new();
    for rec in input.usn_records {
        if rec.timestamp_unix >= horizon_start && rec.timestamp_unix < input.cutoff_ts {
            if (rec.reason & reasons::FILE_CREATE) != 0 {
                first_create_by_frn.entry(rec.frn).and_modify(|ts| *ts = (*ts).min(rec.timestamp_unix)).or_insert(rec.timestamp_unix);
            }
            pre_usn.push(rec.clone());
        }
    }
    let (coalesced_usn, _) = coalesce_usn_records(&pre_usn);
    drop(pre_usn);
    let usn_by_frn: HashMap<Frn, CoalescedFrnChange> = coalesced_usn.into_iter().map(|c| (c.frn, c)).collect();
    let dir_lookup: HashMap<Frn, (Frn, &str)> = input.entries.iter().filter(|e| e.is_dir).map(|e| (e.frn, (e.parent_frn, e.name.as_str()))).collect();
    let root_frn = input.entries.iter().find(|e| e.is_dir && (e.frn == e.parent_frn || e.frn.mft_index() == 5)).map(|e| e.frn);
    let ts_by_frn: HashMap<Frn, ColdStartFileMeta> = input.file_timestamps.iter().map(|m| (m.frn, *m)).collect();
    let surviving_frns: HashSet<Frn> = if usn_by_frn.is_empty() { HashSet::new() } else { input.entries.iter().map(|e| e.frn).collect() };
    let mut dir_path_cache: HashMap<Frn, String> = HashMap::new();
    let mut cap4_cache: HashMap<Frn, Frn> = HashMap::new();
    let mut cap8_cache: HashMap<Frn, Frn> = HashMap::new();
    let mut cap12_cache: HashMap<Frn, Frn> = HashMap::new();
    let mut folder_acc: HashMap<(u8, i64, Frn), (i64, i64)> = HashMap::new();
    let mut snapshot_acc: HashMap<i64, i64> = HashMap::new();
    let mut tier0_events: Vec<FileEvent> = Vec::new();
    let mut older_events: Vec<FileEvent> = Vec::new();
    for entry in input.entries {
        if entry.is_dir || entry.allocated_clusters.0 == 0 {
            continue;
        }
        let bytes = entry.allocated_clusters.to_bytes(input.cluster_size) as i64;
        if bytes <= 0 {
            continue;
        }
        let meta = ts_by_frn.get(&entry.frn).copied();
        let usn = usn_by_frn.get(&entry.frn);
        let mut arrival_ts = resolve_arrival_ts(entry, meta, usn, &first_create_by_frn);
        if arrival_ts >= input.cutoff_ts {
            if input.is_backfill {
                arrival_ts = 0;
            } else {
                arrival_ts = max_ts;
            }
        }
        if arrival_ts >= horizon_start && arrival_ts <= max_ts {
            let (bkt, tier) = cold_start_bucket(arrival_ts, input.cutoff_ts, max_ts, input.policy);
            let target_dir = if tier <= 1 {
                cap_dir_depth_cached(entry.parent_frn, root_frn, 12, &dir_lookup, &mut cap12_cache)
            } else {
                cap_dir_depth_cached(entry.parent_frn, root_frn, 8, &dir_lookup, &mut cap8_cache)
            };
            folder_acc.entry((tier, bkt, target_dir)).or_default().0 += bytes;
            *snapshot_acc.entry(bkt).or_default() += bytes;
            let thresh = file_threshold_for_tier(tier, input.policy);
            if (bytes as u64) >= thresh && !entry.name.is_empty() && target_dir == entry.parent_frn {
                let ev = FileEvent {
                    volume_id: input.volume_id,
                    bucket_ts: bkt,
                    frn: entry.frn,
                    parent_frn: entry.parent_frn,
                    file_name: entry.name.clone(),
                    delta_bytes: bytes,
                    event_kind: FileEventKind::Create,
                    estimate_status: EstimateStatus::Estimated,
                };
                if tier == 0 { tier0_events.push(ev); } else { older_events.push(ev); }
            }
        }
        if let Some(u) = usn {
            if !u.created && u.renamed && u.last_timestamp >= horizon_start && u.last_timestamp <= max_ts {
                if let Some(src_parent) = u.initial_parent {
                    if src_parent != entry.parent_frn && dir_lookup.contains_key(&src_parent) {
                        let src_path = resolve_dir_cached(input.drive_letter, src_parent, &dir_lookup, &mut dir_path_cache);
                        if !input.excluder.is_excluded(&src_path) {
                            let (mbkt, mtier) = cold_start_bucket(u.last_timestamp, input.cutoff_ts, max_ts, input.policy);
                            let (src_cap, dst_cap) = if mtier <= 1 {
                                (
                                    cap_dir_depth_cached(src_parent, root_frn, 12, &dir_lookup, &mut cap12_cache),
                                    cap_dir_depth_cached(entry.parent_frn, root_frn, 12, &dir_lookup, &mut cap12_cache),
                                )
                            } else {
                                (
                                    cap_dir_depth_cached(src_parent, root_frn, 8, &dir_lookup, &mut cap8_cache),
                                    cap_dir_depth_cached(entry.parent_frn, root_frn, 8, &dir_lookup, &mut cap8_cache),
                                )
                            };
                            if src_cap != dst_cap {
                                folder_acc.entry((mtier, mbkt, src_cap)).or_default().1 -= bytes;
                                folder_acc.entry((mtier, mbkt, dst_cap)).or_default().1 += bytes;
                                let thresh = file_threshold_for_tier(mtier, input.policy);
                                if (bytes as u64) >= thresh && !entry.name.is_empty() && dst_cap == entry.parent_frn {
                                    let ev = FileEvent {
                                        volume_id: input.volume_id,
                                        bucket_ts: mbkt,
                                        frn: entry.frn,
                                        parent_frn: entry.parent_frn,
                                        file_name: entry.name.clone(),
                                        delta_bytes: bytes,
                                        event_kind: FileEventKind::Move,
                                        estimate_status: EstimateStatus::Estimated,
                                    };
                                    if mtier == 0 { tier0_events.push(ev); } else { older_events.push(ev); }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let mut rolled_acc: HashMap<(u8, i64, Frn), (i64, i64)> = HashMap::with_capacity(folder_acc.len() / 2 + 1);
    for ((tier, bkt, dir_frn), (delta, moved)) in folder_acc {
        if delta == 0 && moved == 0 {
            continue;
        }
        let tiny_limit = match tier {
            0 | 1 => TINY_LEAF_HOT_BYTES,
            2 => TINY_LEAF_TIER2_BYTES,
            _ => TINY_LEAF_TIER3_BYTES,
        };
        let final_dir = if moved == 0 && delta.abs() < tiny_limit {
            cap_dir_depth_cached(dir_frn, root_frn, 4, &dir_lookup, &mut cap4_cache)
        } else {
            dir_frn
        };
        let slot = rolled_acc.entry((tier, bkt, final_dir)).or_default();
        slot.0 += delta;
        slot.1 += moved;
    }
    let delete_cutoff = input.cutoff_ts.saturating_sub(input.policy.tier1_retention_secs).max(horizon_start);
    let mut del_candidates: Vec<&CoalescedFrnChange> = usn_by_frn
        .values()
        .filter(|u| u.deleted && !u.created && !u.is_dir && !surviving_frns.contains(&u.frn) && u.last_timestamp >= delete_cutoff && u.last_timestamp <= max_ts)
        .collect();
    del_candidates.sort_by_key(|a| std::cmp::Reverse(a.last_timestamp));
    let mut delete_events = Vec::new();
    for u in del_candidates {
        if delete_events.len() >= MAX_DELETED_USN_EVENTS {
            break;
        }
        let parent = u.initial_parent.unwrap_or(u.latest_parent);
        if !dir_lookup.contains_key(&parent) || !is_notable_deleted_filename(&u.latest_name) {
            continue;
        }
        let parent_path = resolve_dir_cached(input.drive_letter, parent, &dir_lookup, &mut dir_path_cache);
        if input.excluder.is_excluded_entry(&parent_path, &u.latest_name) {
            continue;
        }
        let (dbkt, _) = cold_start_bucket(u.last_timestamp, input.cutoff_ts, max_ts, input.policy);
        delete_events.push(FileEvent {
            volume_id: input.volume_id,
            bucket_ts: dbkt,
            frn: u.frn,
            parent_frn: parent,
            file_name: u.latest_name.clone(),
            delta_bytes: 0,
            event_kind: FileEventKind::Delete,
            estimate_status: EstimateStatus::Estimated,
        });
    }
    older_events.sort_by_key(|a| std::cmp::Reverse(a.delta_bytes.unsigned_abs()));
    older_events.truncate(MAX_OLDER_FILE_EVENTS);
    let mut file_events = tier0_events;
    file_events.extend(older_events);
    file_events.extend(delete_events);
    file_events.sort_by_key(|e| (e.bucket_ts, e.frn.0));
    let mut hot_folder_deltas = Vec::new();
    let mut tier2_packed_deltas = Vec::new();
    let mut tier3_packed_deltas = Vec::new();
    for ((tier, bucket_ts, dir_frn), (delta_bytes, moved_bytes)) in rolled_acc {
        if delta_bytes == 0 && moved_bytes == 0 {
            continue;
        }
        let path_hint = resolve_dir_cached(input.drive_letter, dir_frn, &dir_lookup, &mut dir_path_cache);
        if input.excluder.is_excluded(&path_hint) {
            continue;
        }
        let root_cause_id = input.root_cause.match_path(&path_hint).map(|r| r.id.clone());
        match tier {
            0 | 1 => hot_folder_deltas.push(FolderDelta {
                volume_id: input.volume_id,
                bucket_ts,
                tier,
                dir_frn,
                path_hint,
                delta_bytes,
                moved_bytes,
                estimate_status: EstimateStatus::Estimated,
                root_cause_id,
            }),
            2 => tier2_packed_deltas.push(ColdStartPackedDelta { bucket_ts, dir_frn, path_hint, delta_bytes, moved_bytes, root_cause_id }),
            _ => tier3_packed_deltas.push(ColdStartPackedDelta { bucket_ts, dir_frn, path_hint, delta_bytes, moved_bytes, root_cause_id }),
        }
    }
    hot_folder_deltas.sort_by_key(|d| (d.bucket_ts, d.dir_frn.0));
    tier2_packed_deltas.sort_by_key(|d| (d.bucket_ts, d.dir_frn.0));
    tier3_packed_deltas.sort_by_key(|d| (d.bucket_ts, d.dir_frn.0));
    let snapshots = build_cold_start_snapshots(input.volume_id, input.space.total_bytes, input.anchor_free_bytes, snapshot_acc);
    ColdStartPayload { hot_folder_deltas, tier2_packed_deltas, tier3_packed_deltas, file_events, snapshots }
}

fn resolve_arrival_ts(
    entry: &FrnEntry,
    meta: Option<ColdStartFileMeta>,
    usn: Option<&CoalescedFrnChange>,
    first_create_by_frn: &HashMap<Frn, i64>,
) -> i64 {
    if let Some(u) = usn {
        if u.created {
            return first_create_by_frn.get(&entry.frn).copied().unwrap_or(u.last_timestamp);
        }
    }
    let Some(m) = meta else { return 0; };
    if (entry.hardlink_count > 1 || usn.is_some_and(|u| u.renamed)) && m.si_create_ts > 0 {
        return m.si_create_ts;
    }
    m.si_create_ts.max(m.fn_create_ts)
}

fn cold_start_bucket(ts: i64, cutoff_ts: i64, max_ts: i64, policy: &RetentionPolicy) -> (i64, u8) {
    let fine_cut = cutoff_ts.saturating_sub(RECENT_FINE_WINDOW_SECS);
    let t0_cut = cutoff_ts.saturating_sub(policy.tier0_retention_secs);
    let t1_cut = cutoff_ts.saturating_sub(policy.tier1_retention_secs);
    let t2_cut = cutoff_ts.saturating_sub(policy.tier2_retention_secs);
    let (span, tier) = if ts >= fine_cut {
        (RECENT_FINE_BUCKET_SECS, 0)
    } else if ts >= t0_cut {
        (TIER0_COLD_BUCKET_SECS, 0)
    } else if ts >= t1_cut {
        (policy.tier1_bucket_secs.max(60), 1)
    } else if ts >= t2_cut {
        (policy.tier2_bucket_secs.max(3600), 2)
    } else {
        (policy.tier3_bucket_secs.max(3600), 3)
    };
    let aligned = ts.div_euclid(span) * span;
    (aligned.clamp(1, max_ts), tier)
}

fn file_threshold_for_tier(tier: u8, policy: &RetentionPolicy) -> u64 {
    match tier {
        0 => policy.notable_file_threshold_bytes,
        1 => policy.tier2_file_threshold_bytes,
        _ => policy.tier3_file_threshold_bytes,
    }
}

fn resolve_dir_cached(drive_letter: &str, target: Frn, lookup: &HashMap<Frn, (Frn, &str)>, cache: &mut HashMap<Frn, String>) -> String {
    if let Some(hit) = cache.get(&target) {
        return hit.clone();
    }
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = target;
    while visited.insert(cur) {
        let Some(&(parent, name)) = lookup.get(&cur) else { break; };
        if !name.is_empty() && name != "." && name != "\\" {
            chain.push(name);
        }
        if parent == cur || parent.0 == 0 {
            break;
        }
        cur = parent;
    }
    chain.reverse();
    let full = if chain.is_empty() { format!(r"{drive_letter}\") } else { format!(r"{drive_letter}\{}", chain.join(r"\")) };
    cache.insert(target, full.clone());
    full
}

fn cap_dir_depth_cached(
    target: Frn,
    root_frn: Option<Frn>,
    max_depth: usize,
    lookup: &HashMap<Frn, (Frn, &str)>,
    cache: &mut HashMap<Frn, Frn>,
) -> Frn {
    if let Some(&hit) = cache.get(&target) {
        return hit;
    }
    let resolved = cap_dir_depth(target, root_frn, max_depth, lookup);
    cache.insert(target, resolved);
    resolved
}

fn cap_dir_depth(target: Frn, root_frn: Option<Frn>, max_depth: usize, lookup: &HashMap<Frn, (Frn, &str)>) -> Frn {
    if !lookup.contains_key(&target) {
        return root_frn.unwrap_or(target);
    }
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = target;
    while visited.insert(cur) {
        let Some(&(parent, name)) = lookup.get(&cur) else { break; };
        if !name.is_empty() && name != "." && name != "\\" {
            chain.push(cur);
        }
        if parent == cur || parent.0 == 0 {
            break;
        }
        cur = parent;
    }
    if chain.len() <= max_depth || max_depth == 0 {
        return target;
    }
    chain.reverse();
    chain[max_depth - 1]
}

fn is_notable_deleted_filename(file_name: &str) -> bool {
    let trimmed = file_name.trim();
    if trimmed.len() < 3 || trimmed.starts_with('~') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let Some((_, ext)) = lower.rsplit_once('.') else { return false; };
    !matches!(ext, "tmp" | "temp" | "etl" | "lock" | "log" | "ldb" | "journal" | "pf" | "odl" | "dat")
        && !lower.ends_with("-wal")
        && !lower.ends_with("-shm")
}

fn build_cold_start_snapshots(volume_id: VolumeId, total_bytes: u64, anchor_free_bytes: u64, snapshot_acc: HashMap<i64, i64>) -> Vec<VolumeSnapshot> {
    let mut buckets: Vec<(i64, i64)> = snapshot_acc.into_iter().filter(|&(_, delta)| delta != 0).collect();
    buckets.sort_by_key(|&(ts, _)| ts);
    let mut out = Vec::with_capacity(buckets.len());
    let mut running_free = anchor_free_bytes as i128;
    for &(ts, delta) in buckets.iter().rev() {
        let free_at_ts = running_free.clamp(0, total_bytes as i128) as u64;
        out.push(VolumeSnapshot {
            volume_id,
            ts,
            total_bytes,
            free_bytes: free_at_ts,
            tracked_delta_bytes: delta,
            hidden_delta_bytes: 0,
            sync_kind: SyncKind::ColdStart,
        });
        running_free += delta as i128;
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ClusterCount;

    #[test]
    fn fuses_mft_and_usn_without_false_vhdx_spike_or_double_counting() {
        let now = 1_750_000_000i64;
        let day = 86_400i64;
        let entries = vec![
            FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: ".".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Downloads".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(11), parent_frn: Frn(5), name: "Games".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(100), parent_frn: Frn(10), name: "ubuntu.iso".to_string(), allocated_clusters: ClusterCount(1024), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(101), parent_frn: Frn(11), name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount(50_000), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(102), parent_frn: Frn(11), name: "moved.pak".to_string(), allocated_clusters: ClusterCount(4096), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        ];
        let file_timestamps = vec![
            ColdStartFileMeta { frn: Frn(100), si_create_ts: 1_600_000_000, fn_create_ts: now - 3600, last_write_ts: 1_600_000_000 },
            ColdStartFileMeta { frn: Frn(101), si_create_ts: now - 500 * day, fn_create_ts: now - 500 * day, last_write_ts: now - 600 },
            ColdStartFileMeta { frn: Frn(102), si_create_ts: now - 20 * day, fn_create_ts: now - 1800, last_write_ts: now - 20 * day },
        ];
        let usn_records = vec![
            RawUsnRecord { usn: 10, timestamp_unix: now - 1800, frn: Frn(102), parent_frn: Frn(10), reason: reasons::RENAME_OLD_NAME, file_attributes: 0, file_name: "moved.pak".to_string() },
            RawUsnRecord { usn: 20, timestamp_unix: now - 1800, frn: Frn(102), parent_frn: Frn(11), reason: reasons::RENAME_NEW_NAME | reasons::CLOSE, file_attributes: 0, file_name: "moved.pak".to_string() },
            RawUsnRecord { usn: 30, timestamp_unix: now - 900, frn: Frn(999), parent_frn: Frn(10), reason: reasons::FILE_DELETE | reasons::CLOSE, file_attributes: 0, file_name: "old_setup.msi".to_string() },
        ];
        let excluder = PathExcluder::from_prefixes([r"C:\ProgramData\SpaceMeter"]);
        let matcher = RootCauseMatcher::builtin();
        let policy = RetentionPolicy::default();
        let payload = build_cold_start_payload(&ColdStartInput {
            volume_id: 1,
            drive_letter: "C:",
            cluster_size: 4096,
            space: VolumeSpaceInfo { total_bytes: 500_000_000_000, free_bytes: 200_000_000_000, cluster_size: 4096 },
            anchor_free_bytes: 200_000_000_000,
            cutoff_ts: now,
            is_backfill: false,
            entries: &entries,
            file_timestamps: &file_timestamps,
            usn_records: &usn_records,
            excluder: &excluder,
            root_cause: &matcher,
            policy: &policy,
        });
        let hot_added: i64 = payload.hot_folder_deltas.iter().map(|d| d.delta_bytes).sum();
        assert_eq!(hot_added, 1024 * 4096, "500d-old vhdx modified recently must never cause a false recent delta spike");
        assert_eq!(payload.tier2_packed_deltas.len(), 1, "20d-old moved.pak creation belongs in tier2");
        assert_eq!(payload.tier2_packed_deltas[0].delta_bytes, 4096 * 4096);
        let moved_sum: i64 = payload.hot_folder_deltas.iter().map(|d| d.moved_bytes.abs()).sum();
        assert_eq!(moved_sum, 2 * 4096 * 4096, "recent USN rename across dirs must record symmetric moved_bytes");
        assert!(payload.file_events.iter().any(|e| e.event_kind == FileEventKind::Delete && e.file_name == "old_setup.msi"));
        assert!(payload.snapshots.iter().all(|s| s.ts < now && s.sync_kind == SyncKind::ColdStart));
    }
}
