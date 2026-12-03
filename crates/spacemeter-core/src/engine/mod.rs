pub mod coalesce;
pub mod reconcile;

use crate::engine::coalesce::{coalesce_usn_records, is_watched_long_lived_file, CoalescedFrnChange};
use crate::engine::reconcile::reconcile_mft_diff;
use crate::error::{CoreError, Result};
use crate::model::{
    ClusterCount, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, SyncKind, VolumeBackend,
    VolumeInfo, VolumeSnapshot,
};
use crate::path_filter::PathExcluder;
use crate::storage::{normalize_drive_letter, Storage, SyncCommitBatch};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

/// Single source of truth for sync thresholds and delta capture tuning.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    pub notable_file_threshold_bytes: u64,
    pub estimation_frn_threshold: usize,
    pub estimation_sample_per_dir: usize,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self { notable_file_threshold_bytes: 1_048_576, estimation_frn_threshold: 500, estimation_sample_per_dir: 40 }
    }
}

/// Summary returned after executing a baseline scan or incremental USN sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSummary {
    pub drive_letter: String,
    pub sync_kind: SyncKind,
    pub tracked_delta_bytes: i64,
    pub hidden_delta_bytes: i64,
    pub folder_deltas_count: usize,
    pub file_events_count: usize,
    pub cancelled_transient_count: usize,
    pub dirty_open_tracked: usize,
    pub estimated_entries: usize,
    pub new_last_usn: i64,
}

/// Coordinates NTFS/backend volume syncing, edge cases, and atomic SQLite commits.
pub struct SyncEngine<'a, B: VolumeBackend> {
    backend: &'a B,
    storage: &'a mut Storage,
    excluder: PathExcluder,
    config: SyncConfig,
    dirty_open_files: HashSet<Frn>,
}

impl<'a, B: VolumeBackend> SyncEngine<'a, B> {
    /// Creates a new sync engine bound to a volume backend and persistent storage.
    pub fn new(backend: &'a B, storage: &'a mut Storage, excluder: PathExcluder, config: SyncConfig) -> Self {
        Self { backend, storage, excluder, config, dirty_open_files: HashSet::new() }
    }

    /// Returns currently tracked long-lived open FRNs awaiting close events.
    pub fn dirty_open_files(&self) -> &HashSet<Frn> {
        &self.dirty_open_files
    }

    /// Performs a full baseline scan and stores the initial FRN index and snapshot.
    pub fn scan_baseline(&mut self, drive_letter: &str, volume_guid: String, now_ts: Option<i64>) -> Result<VolumeInfo> {
        let drive = normalize_drive_letter(drive_letter);
        let space = self.backend.query_space(&drive)?;
        let journal = self.backend.query_usn_journal(&drive)?;
        let raw_entries = self.backend.scan_baseline(&drive)?;
        let entries = self.excluder.filter_baseline_entries(&drive, raw_entries);
        let ts = now_ts.unwrap_or_else(unix_now);
        let allocated_bytes: u64 = entries.iter().map(|e| e.allocated_clusters.to_bytes(space.cluster_size)).sum();
        let used_bytes = space.total_bytes.saturating_sub(space.free_bytes);
        let hidden_bytes = (used_bytes as i64).saturating_sub(allocated_bytes as i64);
        let mut vol_info = VolumeInfo {
            volume_id: 0,
            drive_letter: drive,
            volume_guid,
            journal_id: journal.journal_id,
            last_usn: journal.next_usn,
            cluster_size: space.cluster_size,
            enabled: true,
            last_sync_ts: ts,
        };
        let snapshot = VolumeSnapshot {
            volume_id: 0,
            ts,
            total_bytes: space.total_bytes,
            free_bytes: space.free_bytes,
            tracked_delta_bytes: 0,
            hidden_delta_bytes: hidden_bytes,
            sync_kind: SyncKind::Scheduled,
        };
        vol_info.volume_id = self.storage.replace_baseline(&vol_info, &entries, &snapshot)?;
        self.dirty_open_files.clear();
        for entry in &entries {
            if !entry.is_dir && is_watched_long_lived_file(&entry.name) {
                self.dirty_open_files.insert(entry.frn);
            }
        }
        Ok(vol_info)
    }

    /// Runs an incremental USN sync cycle, falling back to MFT reconciliation on USN wrap-around.
    pub fn sync_volume(&mut self, drive_letter: &str, sync_kind: SyncKind, now_ts: Option<i64>) -> Result<SyncSummary> {
        let drive = normalize_drive_letter(drive_letter);
        let vol = self.storage.get_volume_by_drive(&drive)?.ok_or_else(|| CoreError::VolumeNotFound(drive.clone()))?;
        let ts = now_ts.unwrap_or_else(unix_now);
        let space = self.backend.query_space(&drive)?;
        let prev_snap = self.storage.latest_snapshot(vol.volume_id)?;
        let journal = self.backend.query_usn_journal(&drive)?;
        if journal.journal_id != vol.journal_id || vol.last_usn < journal.lowest_valid_usn {
            return self.reconcile_gap(&vol, journal.journal_id, journal.next_usn, space, prev_snap.as_ref(), ts);
        }
        let read_res = self.backend.read_usn_since(&drive, vol.journal_id, vol.last_usn);
        let (records, new_last_usn) = match read_res {
            Ok(pair) => pair,
            Err(CoreError::UsnJournalWrapped { .. }) => {
                return self.reconcile_gap(&vol, journal.journal_id, journal.next_usn, space, prev_snap.as_ref(), ts);
            }
            Err(err) => return Err(err),
        };
        let (changes, cancelled_transient) = coalesce_usn_records(&records);
        let mut dir_deltas: HashMap<Frn, (i64, i64)> = HashMap::new();
        let mut upserted_frns: Vec<FrnEntry> = Vec::new();
        let mut deleted_frns: Vec<Frn> = Vec::new();
        let mut file_events: Vec<FileEvent> = Vec::new();
        let mut touched_frns: HashSet<Frn> = HashSet::new();
        let mut tracked_delta_bytes = 0i64;
        for change in &changes {
            touched_frns.insert(change.frn);
            self.apply_exact_change(
                &vol,
                change,
                ts,
                &mut dir_deltas,
                &mut upserted_frns,
                &mut deleted_frns,
                &mut file_events,
                &mut tracked_delta_bytes,
            )?;
        }
        let extra_dirty: Vec<Frn> = self.dirty_open_files.iter().copied().filter(|f| !touched_frns.contains(f)).collect();
        for frn in extra_dirty {
            self.probe_dirty_open_frn(&vol, frn, ts, &mut dir_deltas, &mut upserted_frns, &mut file_events, &mut tracked_delta_bytes)?;
        }
        let folder_deltas = self.materialize_folder_deltas(&vol, ts, &dir_deltas)?;
        let os_used_delta = prev_snap.as_ref().map(|s| (s.free_bytes as i64) - (space.free_bytes as i64)).unwrap_or(tracked_delta_bytes);
        let hidden_delta_bytes = os_used_delta - tracked_delta_bytes;
        let snapshot = VolumeSnapshot {
            volume_id: vol.volume_id,
            ts,
            total_bytes: space.total_bytes,
            free_bytes: space.free_bytes,
            tracked_delta_bytes,
            hidden_delta_bytes,
            sync_kind,
        };
        let batch = SyncCommitBatch {
            volume_id: vol.volume_id,
            journal_id: vol.journal_id,
            new_last_usn,
            sync_ts: ts,
            upserted_frns,
            deleted_frns,
            folder_deltas: folder_deltas.clone(),
            file_events: file_events.clone(),
            snapshot,
        };
        self.storage.commit_sync_batch(&batch)?;
        Ok(SyncSummary {
            drive_letter: drive,
            sync_kind,
            tracked_delta_bytes,
            hidden_delta_bytes,
            folder_deltas_count: folder_deltas.len(),
            file_events_count: file_events.len(),
            cancelled_transient_count: cancelled_transient,
            dirty_open_tracked: self.dirty_open_files.len(),
            estimated_entries: 0,
            new_last_usn,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_exact_change(
        &mut self,
        vol: &VolumeInfo,
        change: &CoalescedFrnChange,
        ts: i64,
        dir_deltas: &mut HashMap<Frn, (i64, i64)>,
        upserted_frns: &mut Vec<FrnEntry>,
        deleted_frns: &mut Vec<Frn>,
        file_events: &mut Vec<FileEvent>,
        tracked_delta_bytes: &mut i64,
    ) -> Result<()> {
        let old_opt = self.storage.get_frn(vol.volume_id, change.frn)?;
        let parent_for_path = if change.deleted { old_opt.as_ref().map(|o| o.parent_frn).unwrap_or(change.latest_parent) } else { change.latest_parent };
        let parent_path = self.storage.resolve_path(vol.volume_id, &vol.drive_letter, parent_for_path)?;
        let full_path = if parent_path.ends_with('\\') { format!("{parent_path}{}", change.latest_name) } else { format!(r"{parent_path}\{}", change.latest_name) };
        if self.excluder.is_excluded(&full_path) {
            return Ok(());
        }
        if change.deleted {
            self.dirty_open_files.remove(&change.frn);
            deleted_frns.push(change.frn);
            if let Some(old) = old_opt {
                let old_bytes = old.allocated_clusters.to_bytes(vol.cluster_size) as i64;
                if old_bytes > 0 {
                    dir_deltas.entry(old.parent_frn).or_default().0 -= old_bytes;
                    *tracked_delta_bytes -= old_bytes;
                    if old_bytes as u64 >= self.config.notable_file_threshold_bytes {
                        file_events.push(FileEvent { volume_id: vol.volume_id, bucket_ts: ts, frn: old.frn, parent_frn: old.parent_frn, file_name: old.name, delta_bytes: -old_bytes, event_kind: FileEventKind::Delete, estimate_status: old.estimate_status });
                    }
                }
            }
            return Ok(());
        }
        if change.is_dir {
            let old_parent = change.initial_parent.or_else(|| old_opt.as_ref().map(|o| o.parent_frn));
            if let Some(src_parent) = old_parent {
                if src_parent != change.latest_parent {
                    let subtree_clusters = self.storage.subtree_allocated_clusters(vol.volume_id, change.frn)?;
                    let moved_bytes = (subtree_clusters * vol.cluster_size as u64) as i64;
                    if moved_bytes > 0 {
                        dir_deltas.entry(src_parent).or_default().1 -= moved_bytes;
                        dir_deltas.entry(change.latest_parent).or_default().1 += moved_bytes;
                    }
                }
            }
            upserted_frns.push(FrnEntry { frn: change.frn, parent_frn: change.latest_parent, name: change.latest_name.clone(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 });
            return Ok(());
        }
        if change.is_dirty_open() || is_watched_long_lived_file(&change.latest_name) {
            self.dirty_open_files.insert(change.frn);
        } else if change.closed && !is_watched_long_lived_file(&change.latest_name) {
            self.dirty_open_files.remove(&change.frn);
        }
        let queried = self.backend.query_allocated_size(&vol.drive_letter, change.frn)?;
        let Some((new_alloc_bytes, hardlinks)) = queried else {
            return Ok(());
        };
        let new_clusters = ClusterCount::from_bytes(new_alloc_bytes, vol.cluster_size)?;
        let old_clusters = old_opt.as_ref().map(|o| o.allocated_clusters).unwrap_or(ClusterCount(0));
        let old_bytes = old_clusters.to_bytes(vol.cluster_size) as i64;
        let new_bytes = new_clusters.to_bytes(vol.cluster_size) as i64;
        let net_delta = new_bytes - old_bytes;
        let old_parent = change.initial_parent.or_else(|| old_opt.as_ref().map(|o| o.parent_frn));
        let moved_across_dirs = old_parent.is_some_and(|p| p != change.latest_parent);
        if moved_across_dirs {
            if let Some(src_parent) = old_parent {
                if old_bytes > 0 {
                    dir_deltas.entry(src_parent).or_default().1 -= old_bytes;
                    dir_deltas.entry(change.latest_parent).or_default().1 += old_bytes;
                    if old_bytes as u64 >= self.config.notable_file_threshold_bytes {
                        file_events.push(FileEvent { volume_id: vol.volume_id, bucket_ts: ts, frn: change.frn, parent_frn: change.latest_parent, file_name: change.latest_name.clone(), delta_bytes: old_bytes, event_kind: FileEventKind::Move, estimate_status: EstimateStatus::Exact });
                    }
                }
            }
        }
        if net_delta != 0 {
            dir_deltas.entry(change.latest_parent).or_default().0 += net_delta;
            *tracked_delta_bytes += net_delta;
            if net_delta.unsigned_abs() >= self.config.notable_file_threshold_bytes {
                let kind = if old_opt.is_none() { FileEventKind::Create } else if net_delta > 0 { FileEventKind::Grow } else { FileEventKind::Shrink };
                file_events.push(FileEvent { volume_id: vol.volume_id, bucket_ts: ts, frn: change.frn, parent_frn: change.latest_parent, file_name: change.latest_name.clone(), delta_bytes: net_delta, event_kind: kind, estimate_status: EstimateStatus::Exact });
            }
        }
        upserted_frns.push(FrnEntry { frn: change.frn, parent_frn: change.latest_parent, name: change.latest_name.clone(), allocated_clusters: new_clusters, is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: hardlinks });
        Ok(())
    }

    fn probe_dirty_open_frn(
        &mut self,
        vol: &VolumeInfo,
        frn: Frn,
        ts: i64,
        dir_deltas: &mut HashMap<Frn, (i64, i64)>,
        upserted_frns: &mut Vec<FrnEntry>,
        file_events: &mut Vec<FileEvent>,
        tracked_delta_bytes: &mut i64,
    ) -> Result<()> {
        let Some(old) = self.storage.get_frn(vol.volume_id, frn)? else {
            self.dirty_open_files.remove(&frn);
            return Ok(());
        };
        let Some((new_alloc_bytes, hardlinks)) = self.backend.query_allocated_size(&vol.drive_letter, frn)? else {
            return Ok(());
        };
        let new_clusters = ClusterCount::from_bytes(new_alloc_bytes, vol.cluster_size)?;
        let net_delta = ClusterCount::delta_bytes(old.allocated_clusters, new_clusters, vol.cluster_size);
        if net_delta != 0 {
            dir_deltas.entry(old.parent_frn).or_default().0 += net_delta;
            *tracked_delta_bytes += net_delta;
            if net_delta.unsigned_abs() >= self.config.notable_file_threshold_bytes {
                let kind = if net_delta > 0 { FileEventKind::Grow } else { FileEventKind::Shrink };
                file_events.push(FileEvent { volume_id: vol.volume_id, bucket_ts: ts, frn, parent_frn: old.parent_frn, file_name: old.name.clone(), delta_bytes: net_delta, event_kind: kind, estimate_status: EstimateStatus::Exact });
            }
            upserted_frns.push(FrnEntry { frn, parent_frn: old.parent_frn, name: old.name, allocated_clusters: new_clusters, is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: hardlinks });
        }
        Ok(())
    }

    fn reconcile_gap(
        &mut self,
        vol: &VolumeInfo,
        new_journal_id: u64,
        new_last_usn: i64,
        space: crate::model::VolumeSpaceInfo,
        prev_snap: Option<&VolumeSnapshot>,
        ts: i64,
    ) -> Result<SyncSummary> {
        let old_map = self.storage.load_all_frns(vol.volume_id)?;
        let raw_entries = self.backend.scan_baseline(&vol.drive_letter)?;
        let new_entries = self.excluder.filter_baseline_entries(&vol.drive_letter, raw_entries);
        let diff = reconcile_mft_diff(vol.volume_id, &vol.drive_letter, vol.cluster_size, ts, self.config.notable_file_threshold_bytes, &old_map, &new_entries);
        let os_used_delta = prev_snap.map(|s| (s.free_bytes as i64) - (space.free_bytes as i64)).unwrap_or(diff.tracked_delta_bytes);
        let hidden_delta_bytes = os_used_delta - diff.tracked_delta_bytes;
        let snapshot = VolumeSnapshot {
            volume_id: vol.volume_id,
            ts,
            total_bytes: space.total_bytes,
            free_bytes: space.free_bytes,
            tracked_delta_bytes: diff.tracked_delta_bytes,
            hidden_delta_bytes,
            sync_kind: SyncKind::ResyncGap,
        };
        let batch = SyncCommitBatch {
            volume_id: vol.volume_id,
            journal_id: new_journal_id,
            new_last_usn,
            sync_ts: ts,
            upserted_frns: diff.upserted_frns,
            deleted_frns: diff.deleted_frns,
            folder_deltas: diff.folder_deltas.clone(),
            file_events: diff.file_events.clone(),
            snapshot,
        };
        self.storage.commit_sync_batch(&batch)?;
        self.dirty_open_files.clear();
        for entry in &new_entries {
            if !entry.is_dir && is_watched_long_lived_file(&entry.name) {
                self.dirty_open_files.insert(entry.frn);
            }
        }
        Ok(SyncSummary {
            drive_letter: vol.drive_letter.clone(),
            sync_kind: SyncKind::ResyncGap,
            tracked_delta_bytes: diff.tracked_delta_bytes,
            hidden_delta_bytes,
            folder_deltas_count: diff.folder_deltas.len(),
            file_events_count: diff.file_events.len(),
            cancelled_transient_count: 0,
            dirty_open_tracked: self.dirty_open_files.len(),
            estimated_entries: 0,
            new_last_usn,
        })
    }

    fn materialize_folder_deltas(&self, vol: &VolumeInfo, ts: i64, dir_deltas: &HashMap<Frn, (i64, i64)>) -> Result<Vec<FolderDelta>> {
        let mut result = Vec::with_capacity(dir_deltas.len());
        for (&dir_frn, &(delta_bytes, moved_bytes)) in dir_deltas {
            if delta_bytes == 0 && moved_bytes == 0 {
                continue;
            }
            let path_hint = self.storage.resolve_path(vol.volume_id, &vol.drive_letter, dir_frn)?;
            result.push(FolderDelta { volume_id: vol.volume_id, bucket_ts: ts, tier: 0, dir_frn, path_hint, delta_bytes, moved_bytes, estimate_status: EstimateStatus::Exact, root_cause_id: None });
        }
        Ok(result)
    }
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
