pub mod coalesce;
pub mod cold_start;
pub mod estimator;
pub mod reconcile;

use crate::engine::coalesce::{coalesce_usn_records, is_watched_long_lived_file, CoalescedFrnChange};
use crate::engine::cold_start::{build_cold_start_payload, ColdStartInput};
use crate::engine::estimator::{build_estimation_plan, compute_calibration_scale, should_use_estimation};
use crate::engine::reconcile::reconcile_mft_diff_with_timestamps;
use crate::error::{CoreError, Result};
use crate::model::{
    ClusterCount, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, SyncKind, VolumeBackend,
    VolumeId, VolumeInfo, VolumeSnapshot,
};
use crate::ntfs::BackgroundPriorityGuard;
use crate::path_filter::PathExcluder;
use crate::retention::RetentionPolicy;
use crate::root_cause::RootCauseMatcher;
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

/// Summary returned after upgrading estimated entries to exact measurements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmSummary {
    pub drive_letter: String,
    pub confirmed_frns: usize,
    pub removed_missing_frns: usize,
    pub correction_delta_bytes: i64,
}

/// Mutable accumulator collecting per-cycle sync mutations prior to atomic commit.
#[derive(Default)]
struct SyncAccumulator {
    dir_deltas: HashMap<Frn, (i64, i64, bool)>,
    upserted_frns: Vec<FrnEntry>,
    deleted_frns: Vec<Frn>,
    file_events: Vec<FileEvent>,
    tracked_delta_bytes: i64,
}

/// Coordinates NTFS/backend volume syncing, edge cases, and atomic SQLite commits.
pub struct SyncEngine<'a, B: VolumeBackend> {
    backend: &'a B,
    storage: &'a mut Storage,
    excluder: PathExcluder,
    config: SyncConfig,
    root_cause: RootCauseMatcher,
    dirty_open_files: HashSet<Frn>,
}

impl<'a, B: VolumeBackend> SyncEngine<'a, B> {
    /// Creates a new sync engine bound to a volume backend and persistent storage.
    pub fn new(backend: &'a B, storage: &'a mut Storage, excluder: PathExcluder, config: SyncConfig) -> Self {
        Self { backend, storage, excluder, config, root_cause: RootCauseMatcher::builtin(), dirty_open_files: HashSet::new() }
    }

    /// Overrides the active root-cause matcher (e.g. after loading user `rules.toml`).
    pub fn with_root_cause_matcher(mut self, matcher: RootCauseMatcher) -> Self {
        self.root_cause = matcher;
        self
    }

    /// Returns read-only access to the active root-cause matcher.
    pub fn root_cause_matcher(&self) -> &RootCauseMatcher {
        &self.root_cause
    }

    /// Returns read-only access to the underlying SQLite storage.
    pub fn storage(&self) -> &Storage {
        self.storage
    }

    /// Seeds tracked long-lived open FRNs persisted across scheduler ticks.
    pub fn with_dirty_open_files(mut self, dirty: HashSet<Frn>) -> Self {
        self.dirty_open_files = dirty;
        self
    }

    /// Returns currently tracked long-lived open FRNs awaiting close events.
    pub fn dirty_open_files(&self) -> &HashSet<Frn> {
        &self.dirty_open_files
    }

    /// Consumes the engine and extracts tracked open FRNs for persistence across ticks.
    pub fn into_dirty_open_files(self) -> HashSet<Frn> {
        self.dirty_open_files
    }

    /// Performs a full baseline scan, stores the initial FRN index, and reconstructs pre-install NTFS history.
    pub fn scan_baseline(&mut self, drive_letter: &str, volume_guid: String, now_ts: Option<i64>) -> Result<VolumeInfo> {
        let drive = normalize_drive_letter(drive_letter);
        let space = self.backend.query_space(&drive)?;
        let journal = self.backend.query_usn_journal(&drive)?;
        let cs_baseline = self.backend.scan_cold_start_baseline(&drive)?;
        let usn_records = self.backend.read_cold_start_usn(&drive, &journal).unwrap_or_default();
        let entries = self.excluder.filter_baseline_entries(&drive, cs_baseline.entries);
        let ts = now_ts.unwrap_or_else(unix_now);
        let allocated_bytes: u64 = entries.iter().map(|e| e.allocated_clusters.to_bytes(space.cluster_size)).sum();
        let used_bytes = space.total_bytes.saturating_sub(space.free_bytes);
        let hidden_bytes = (used_bytes as i64).saturating_sub(allocated_bytes as i64);
        let mut vol_info = VolumeInfo {
            volume_id: 0,
            drive_letter: drive.clone(),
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
        let has_allocated_files = entries.iter().any(|e| !e.is_dir && e.allocated_clusters.0 > 0);
        // Do not lock cold_start_done when $MFT streaming fell back to USN enum without timestamps.
        if !cs_baseline.file_timestamps.is_empty() || !has_allocated_files {
            let policy = RetentionPolicy::default();
            let payload = build_cold_start_payload(&ColdStartInput {
                volume_id: vol_info.volume_id,
                drive_letter: &drive,
                cluster_size: space.cluster_size,
                space,
                anchor_free_bytes: space.free_bytes,
                cutoff_ts: ts,
                is_backfill: false,
                entries: &entries,
                file_timestamps: &cs_baseline.file_timestamps,
                usn_records: &usn_records,
                excluder: &self.excluder,
                root_cause: &self.root_cause,
                policy: &policy,
            });
            self.storage.persist_cold_start_history(vol_info.volume_id, ts, &payload)?;
        }
        self.seed_dirty_open_files(&entries);
        Ok(vol_info)
    }

    /// Backfills pre-install NTFS history once for an already-tracked volume prior to its earliest live snapshot.
    pub fn backfill_cold_start_history(&mut self, drive_letter: &str, now_ts: i64) -> Result<bool> {
        let drive = normalize_drive_letter(drive_letter);
        let Some(vol) = self.storage.get_volume_by_drive(&drive)? else { return Ok(false); };
        if !self.storage.volume_needs_cold_start_backfill(&drive)? {
            return Ok(false);
        }
        let (cutoff_ts, anchor_free) = self.storage.first_live_snapshot_anchor(vol.volume_id)?.unwrap_or((now_ts, 0));
        let space = self.backend.query_space(&drive)?;
        let journal = self.backend.query_usn_journal(&drive)?;
        let cs_baseline = self.backend.scan_cold_start_baseline(&drive)?;
        let usn_records = self.backend.read_cold_start_usn(&drive, &journal).unwrap_or_default();
        let entries = self.excluder.filter_baseline_entries(&drive, cs_baseline.entries);
        let has_allocated_files = entries.iter().any(|e| !e.is_dir && e.allocated_clusters.0 > 0);
        if cs_baseline.file_timestamps.is_empty() && has_allocated_files {
            return Ok(false);
        }
        let eff_free = if anchor_free > 0 { anchor_free } else { space.free_bytes };
        let policy = RetentionPolicy::default();
        let payload = build_cold_start_payload(&ColdStartInput {
            volume_id: vol.volume_id,
            drive_letter: &drive,
            cluster_size: space.cluster_size,
            space,
            anchor_free_bytes: eff_free,
            cutoff_ts,
            is_backfill: true,
            entries: &entries,
            file_timestamps: &cs_baseline.file_timestamps,
            usn_records: &usn_records,
            excluder: &self.excluder,
            root_cause: &self.root_cause,
            policy: &policy,
        });
        let reconstructed = !payload.is_empty();
        self.storage.persist_cold_start_history(vol.volume_id, cutoff_ts, &payload)?;
        Ok(reconstructed)
    }

    /// Re-scans the volume's NTFS baseline to refresh `frn_index` and `dir_sizes` while keeping delta history intact.
    pub fn refresh_baseline_preserving_history(&mut self, drive_letter: &str) -> Result<VolumeId> {
        let drive = normalize_drive_letter(drive_letter);
        let space = self.backend.query_space(&drive)?;
        let journal = self.backend.query_usn_journal(&drive)?;
        let raw_entries = self.backend.scan_baseline(&drive)?;
        let entries = self.excluder.filter_baseline_entries(&drive, raw_entries);
        let vol_id = self.storage.refresh_baseline_preserving_history(&drive, journal.journal_id, journal.next_usn, space.cluster_size, &entries)?;
        self.seed_dirty_open_files(&entries);
        Ok(vol_id)
    }

    fn seed_dirty_open_files(&mut self, entries: &[FrnEntry]) {
        self.dirty_open_files.clear();
        for entry in entries {
            if !entry.is_dir && is_watched_long_lived_file(&entry.name) {
                self.dirty_open_files.insert(entry.frn);
            }
        }
    }

    /// Runs an incremental USN sync cycle (Estimate-First on file storms unless `force_exact`).
    pub fn sync_volume(&mut self, drive_letter: &str, sync_kind: SyncKind, now_ts: Option<i64>) -> Result<SyncSummary> {
        self.sync_volume_with_mode(drive_letter, sync_kind, false, now_ts)
    }

    /// Runs an incremental USN sync cycle with explicit control over Exact vs Estimate-First mode.
    pub fn sync_volume_with_mode(
        &mut self,
        drive_letter: &str,
        sync_kind: SyncKind,
        force_exact: bool,
        now_ts: Option<i64>,
    ) -> Result<SyncSummary> {
        let _bg_guard = (sync_kind != SyncKind::Live).then(BackgroundPriorityGuard::enter_thread_background);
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
        let dir_overlay: HashMap<Frn, (Frn, String)> = changes
            .iter()
            .filter(|c| c.is_dir && !c.deleted && !c.latest_name.is_empty())
            .map(|c| (c.frn, (c.latest_parent, c.latest_name.clone())))
            .collect();
        let mut acc = SyncAccumulator::default();
        let mut touched_frns: HashSet<Frn> = HashSet::new();
        let mut estimated_entries = 0usize;
        let os_used_delta = prev_snap.as_ref().map(|s| (s.free_bytes as i64) - (space.free_bytes as i64));
        let use_estimation = should_use_estimation(changes.len(), force_exact, &self.config);
        let mut plan_opt = use_estimation.then(|| build_estimation_plan(&changes, &self.config));
        let size_cache = self.prefetch_sync_sizes(&drive, &changes, plan_opt.as_ref())?;
        if let Some(plan) = plan_opt.take() {
            for idx in plan.exact_indices {
                let change = &changes[idx];
                touched_frns.insert(change.frn);
                self.apply_exact_change(&vol, change, ts, &dir_overlay, &size_cache, &mut acc)?;
            }
            let mut raw_est_records: Vec<(Frn, &CoalescedFrnChange, ClusterCount, i64)> = Vec::new();
            let mut raw_est_total_bytes = 0i64;
            for (dir_frn, storm) in plan.storm_dirs {
                let storm_dir_excluded = self
                    .storage
                    .resolve_path_checked(vol.volume_id, &vol.drive_letter, dir_frn, &dir_overlay)?
                    .is_some_and(|p| self.excluder.is_excluded(&p));
                let mut sample_clusters_sum = 0u64;
                let mut sample_measured = 0u64;
                for idx in storm.sample_indices {
                    let change = &changes[idx];
                    touched_frns.insert(change.frn);
                    let before_len = acc.upserted_frns.len();
                    self.apply_exact_change(&vol, change, ts, &dir_overlay, &size_cache, &mut acc)?;
                    if acc.upserted_frns.len() > before_len {
                        sample_clusters_sum += acc.upserted_frns.last().unwrap().allocated_clusters.0 as u64;
                        sample_measured += 1;
                    }
                }
                if storm_dir_excluded {
                    continue;
                }
                let mean_clusters = sample_clusters_sum.checked_div(sample_measured).unwrap_or(1).min(u32::MAX as u64) as u32;
                for idx in storm.unsampled_indices {
                    let change = &changes[idx];
                    if self.excluder.is_excluded_entry(&change.latest_name, &change.latest_name) {
                        continue;
                    }
                    touched_frns.insert(change.frn);
                    let old_clusters = if change.created {
                        ClusterCount(0)
                    } else {
                        self.storage.get_frn(vol.volume_id, change.frn)?.map(|o| o.allocated_clusters).unwrap_or(ClusterCount(0))
                    };
                    let est_clusters = ClusterCount(mean_clusters);
                    let raw_delta = ClusterCount::delta_bytes(old_clusters, est_clusters, vol.cluster_size);
                    raw_est_total_bytes += raw_delta;
                    raw_est_records.push((dir_frn, change, old_clusters, mean_clusters as i64));
                }
            }
            let scale = compute_calibration_scale(os_used_delta, acc.tracked_delta_bytes, raw_est_total_bytes);
            for (dir_frn, change, old_clusters, mean_clusters) in raw_est_records {
                let scaled = ((mean_clusters as f64) * scale).round().clamp(0.0, u32::MAX as f64) as u32;
                let est_clusters = ClusterCount(scaled);
                let delta = ClusterCount::delta_bytes(old_clusters, est_clusters, vol.cluster_size);
                let slot = acc.dir_deltas.entry(dir_frn).or_insert((0, 0, false));
                slot.0 += delta;
                slot.2 = true;
                acc.tracked_delta_bytes += delta;
                estimated_entries += 1;
                acc.upserted_frns.push(FrnEntry { frn: change.frn, parent_frn: dir_frn, name: change.latest_name.clone(), allocated_clusters: est_clusters, is_dir: false, estimate_status: EstimateStatus::Estimated, hardlink_count: 1 });
            }
        } else {
            for change in &changes {
                touched_frns.insert(change.frn);
                self.apply_exact_change(&vol, change, ts, &dir_overlay, &size_cache, &mut acc)?;
            }
        }
        let extra_dirty: Vec<Frn> = self.dirty_open_files.iter().copied().filter(|f| !touched_frns.contains(f)).collect();
        for frn in extra_dirty {
            self.probe_dirty_open_frn(&vol, frn, ts, &size_cache, &mut acc)?;
        }
        let folder_deltas = self.materialize_folder_deltas(&vol, ts, &dir_overlay, &acc.dir_deltas)?;
        let hidden_delta_bytes = os_used_delta.unwrap_or(acc.tracked_delta_bytes) - acc.tracked_delta_bytes;
        let snapshot = VolumeSnapshot {
            volume_id: vol.volume_id,
            ts,
            total_bytes: space.total_bytes,
            free_bytes: space.free_bytes,
            tracked_delta_bytes: acc.tracked_delta_bytes,
            hidden_delta_bytes,
            sync_kind,
        };
        let batch = SyncCommitBatch {
            volume_id: vol.volume_id,
            journal_id: vol.journal_id,
            new_last_usn,
            sync_ts: ts,
            upserted_frns: acc.upserted_frns,
            deleted_frns: acc.deleted_frns,
            folder_deltas: folder_deltas.clone(),
            file_events: acc.file_events.clone(),
            snapshot,
        };
        self.storage.commit_sync_batch(&batch)?;
        self.storage.clear_chunk_cache();
        Ok(SyncSummary {
            drive_letter: drive,
            sync_kind,
            tracked_delta_bytes: acc.tracked_delta_bytes,
            hidden_delta_bytes,
            folder_deltas_count: folder_deltas.len(),
            file_events_count: acc.file_events.len(),
            cancelled_transient_count: cancelled_transient,
            dirty_open_tracked: self.dirty_open_files.len(),
            estimated_entries,
            new_last_usn,
        })
    }

    /// Upgrades estimated FRN entries (volume-wide or under `target_dir_frn`) to exact measurements.
    pub fn confirm_estimates(&mut self, drive_letter: &str, target_dir_frn: Option<Frn>, now_ts: Option<i64>) -> Result<ConfirmSummary> {
        let _bg_guard = BackgroundPriorityGuard::enter_thread_background();
        let drive = normalize_drive_letter(drive_letter);
        let vol = self.storage.get_volume_by_drive(&drive)?.ok_or_else(|| CoreError::VolumeNotFound(drive.clone()))?;
        let ts = now_ts.unwrap_or_else(unix_now);
        let allowed_dirs = match target_dir_frn {
            Some(root_dir) => Some(self.collect_subtree_dirs(vol.volume_id, root_dir)?),
            None => None,
        };
        let estimated: Vec<FrnEntry> = self
            .storage
            .list_estimated_frns(vol.volume_id)?
            .into_iter()
            .filter(|e| allowed_dirs.as_ref().is_none_or(|allowed| allowed.contains(&e.parent_frn)))
            .collect();
        let frns: Vec<Frn> = estimated.iter().map(|e| e.frn).collect();
        let queried_sizes = self.backend.query_allocated_sizes_batch(&drive, &frns)?;
        let mut updated_frns = Vec::new();
        let mut deleted_frns = Vec::new();
        let mut dir_corrections: HashMap<Frn, i64> = HashMap::new();
        let mut total_correction = 0i64;
        for (entry, alloc_opt) in estimated.into_iter().zip(queried_sizes) {
            match alloc_opt {
                Some((exact_bytes, hardlinks)) => {
                    let exact_clusters = ClusterCount::from_ntfs_allocation(exact_bytes, vol.cluster_size)?;
                    let diff = ClusterCount::delta_bytes(entry.allocated_clusters, exact_clusters, vol.cluster_size);
                    if diff != 0 {
                        *dir_corrections.entry(entry.parent_frn).or_insert(0) += diff;
                        total_correction += diff;
                    }
                    updated_frns.push(FrnEntry { frn: entry.frn, parent_frn: entry.parent_frn, name: entry.name, allocated_clusters: exact_clusters, is_dir: entry.is_dir, estimate_status: EstimateStatus::Exact, hardlink_count: hardlinks });
                }
                None => {
                    let old_bytes = entry.allocated_clusters.to_bytes(vol.cluster_size) as i64;
                    if old_bytes != 0 {
                        *dir_corrections.entry(entry.parent_frn).or_insert(0) -= old_bytes;
                        total_correction -= old_bytes;
                    }
                    deleted_frns.push(entry.frn);
                }
            }
        }
        let empty_overlay = HashMap::new();
        let mut correction_deltas = Vec::with_capacity(dir_corrections.len());
        for (dir_frn, delta_bytes) in dir_corrections {
            if delta_bytes == 0 {
                continue;
            }
            let path_hint = resolve_delta_path_hint(self.storage, vol.volume_id, &drive, dir_frn, &empty_overlay)?;
            let root_cause_id = self.root_cause.match_path(&path_hint).map(|r| r.id.clone());
            correction_deltas.push(FolderDelta { volume_id: vol.volume_id, bucket_ts: ts, tier: 0, dir_frn, path_hint, delta_bytes, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id });
        }
        let confirmed_dirs_vec: Option<Vec<Frn>> = allowed_dirs.map(|s| s.into_iter().collect());
        let snapshot = if total_correction != 0 {
            let space = self.backend.query_space(&drive)?;
            Some(VolumeSnapshot { volume_id: vol.volume_id, ts, total_bytes: space.total_bytes, free_bytes: space.free_bytes, tracked_delta_bytes: total_correction, hidden_delta_bytes: -total_correction, sync_kind: SyncKind::Live })
        } else {
            None
        };
        self.storage.commit_confirmation(vol.volume_id, &updated_frns, &deleted_frns, confirmed_dirs_vec.as_deref(), &correction_deltas, snapshot.as_ref())?;
        Ok(ConfirmSummary { drive_letter: drive, confirmed_frns: updated_frns.len(), removed_missing_frns: deleted_frns.len(), correction_delta_bytes: total_correction })
    }

    fn collect_subtree_dirs(&self, volume_id: i64, root_dir: Frn) -> Result<HashSet<Frn>> {
        let mut dirs = HashSet::new();
        let mut stack = vec![root_dir];
        while let Some(cur) = stack.pop() {
            if !dirs.insert(cur) {
                continue;
            }
            for child in self.storage.list_child_dirs(volume_id, cur)? {
                stack.push(child.frn);
            }
        }
        Ok(dirs)
    }

    fn prefetch_sync_sizes(
        &self,
        drive_letter: &str,
        changes: &[CoalescedFrnChange],
        plan: Option<&crate::engine::estimator::EstimationPlan>,
    ) -> Result<HashMap<Frn, Option<(u64, u16)>>> {
        let mut seen = HashSet::new();
        let mut frns = Vec::new();
        let mut push_if_file = |c: &CoalescedFrnChange| {
            if !c.deleted && !c.is_dir && seen.insert(c.frn) {
                frns.push(c.frn);
            }
        };
        if let Some(p) = plan {
            for &idx in &p.exact_indices {
                push_if_file(&changes[idx]);
            }
            for storm in p.storm_dirs.values() {
                for &idx in &storm.sample_indices {
                    push_if_file(&changes[idx]);
                }
            }
        } else {
            for c in changes {
                push_if_file(c);
            }
        }
        for &dirty in &self.dirty_open_files {
            if seen.insert(dirty) {
                frns.push(dirty);
            }
        }
        let queried = self.backend.query_allocated_sizes_batch(drive_letter, &frns)?;
        Ok(frns.into_iter().zip(queried).collect())
    }

    fn apply_exact_change(
        &mut self,
        vol: &VolumeInfo,
        change: &CoalescedFrnChange,
        ts: i64,
        dir_overlay: &HashMap<Frn, (Frn, String)>,
        size_cache: &HashMap<Frn, Option<(u64, u16)>>,
        acc: &mut SyncAccumulator,
    ) -> Result<()> {
        let old_opt = self.storage.get_frn(vol.volume_id, change.frn)?;
        let parent_for_path = if change.deleted { old_opt.as_ref().map(|o| o.parent_frn).unwrap_or(change.latest_parent) } else { change.latest_parent };
        let parent_path = self
            .storage
            .resolve_path_checked(vol.volume_id, &vol.drive_letter, parent_for_path, dir_overlay)?
            .unwrap_or_else(|| format!(r"{}\", normalize_drive_letter(&vol.drive_letter)));
        let full_path = if parent_path.ends_with('\\') { format!("{parent_path}{}", change.latest_name) } else { format!(r"{parent_path}\{}", change.latest_name) };
        if self.excluder.is_excluded_entry(&full_path, &change.latest_name) {
            return Ok(());
        }
        if change.deleted {
            self.dirty_open_files.remove(&change.frn);
            acc.deleted_frns.push(change.frn);
            if let Some(old) = old_opt {
                let old_bytes = old.allocated_clusters.to_bytes(vol.cluster_size) as i64;
                if old_bytes > 0 {
                    acc.dir_deltas.entry(old.parent_frn).or_insert((0, 0, false)).0 -= old_bytes;
                    acc.tracked_delta_bytes -= old_bytes;
                    if old_bytes as u64 >= self.config.notable_file_threshold_bytes {
                        let del_name = if !change.latest_name.is_empty() { change.latest_name.clone() } else { old.name };
                        acc.file_events.push(FileEvent { volume_id: vol.volume_id, bucket_ts: ts, frn: old.frn, parent_frn: old.parent_frn, file_name: del_name, delta_bytes: -old_bytes, event_kind: FileEventKind::Delete, estimate_status: old.estimate_status });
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
                        acc.dir_deltas.entry(src_parent).or_insert((0, 0, false)).1 -= moved_bytes;
                        acc.dir_deltas.entry(change.latest_parent).or_insert((0, 0, false)).1 += moved_bytes;
                    }
                }
            }
            acc.upserted_frns.push(FrnEntry { frn: change.frn, parent_frn: change.latest_parent, name: change.latest_name.clone(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 });
            return Ok(());
        }
        if change.is_dirty_open() || is_watched_long_lived_file(&change.latest_name) {
            self.dirty_open_files.insert(change.frn);
        } else if change.closed && !is_watched_long_lived_file(&change.latest_name) {
            self.dirty_open_files.remove(&change.frn);
        }
        let queried = match size_cache.get(&change.frn) {
            Some(&cached) => cached,
            None => self.backend.query_allocated_size(&vol.drive_letter, change.frn)?,
        };
        let Some((new_alloc_bytes, hardlinks)) = queried else {
            return Ok(());
        };
        let new_clusters = ClusterCount::from_ntfs_allocation(new_alloc_bytes, vol.cluster_size)?;
        let old_clusters = old_opt.as_ref().map(|o| o.allocated_clusters).unwrap_or(ClusterCount(0));
        let old_bytes = old_clusters.to_bytes(vol.cluster_size) as i64;
        let new_bytes = new_clusters.to_bytes(vol.cluster_size) as i64;
        let net_delta = new_bytes - old_bytes;
        let old_parent = change.initial_parent.or_else(|| old_opt.as_ref().map(|o| o.parent_frn));
        let moved_across_dirs = old_parent.is_some_and(|p| p != change.latest_parent);
        if moved_across_dirs {
            if let Some(src_parent) = old_parent {
                if old_bytes > 0 {
                    acc.dir_deltas.entry(src_parent).or_insert((0, 0, false)).1 -= old_bytes;
                    acc.dir_deltas.entry(change.latest_parent).or_insert((0, 0, false)).1 += old_bytes;
                    if old_bytes as u64 >= self.config.notable_file_threshold_bytes {
                        acc.file_events.push(FileEvent { volume_id: vol.volume_id, bucket_ts: ts, frn: change.frn, parent_frn: change.latest_parent, file_name: change.latest_name.clone(), delta_bytes: old_bytes, event_kind: FileEventKind::Move, estimate_status: EstimateStatus::Exact });
                    }
                }
            }
        }
        if net_delta != 0 {
            acc.dir_deltas.entry(change.latest_parent).or_insert((0, 0, false)).0 += net_delta;
            acc.tracked_delta_bytes += net_delta;
            if net_delta.unsigned_abs() >= self.config.notable_file_threshold_bytes {
                let kind = if old_opt.is_none() { FileEventKind::Create } else if net_delta > 0 { FileEventKind::Grow } else { FileEventKind::Shrink };
                acc.file_events.push(FileEvent { volume_id: vol.volume_id, bucket_ts: ts, frn: change.frn, parent_frn: change.latest_parent, file_name: change.latest_name.clone(), delta_bytes: net_delta, event_kind: kind, estimate_status: EstimateStatus::Exact });
            }
        }
        acc.upserted_frns.push(FrnEntry { frn: change.frn, parent_frn: change.latest_parent, name: change.latest_name.clone(), allocated_clusters: new_clusters, is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: hardlinks });
        Ok(())
    }

    fn probe_dirty_open_frn(
        &mut self,
        vol: &VolumeInfo,
        frn: Frn,
        ts: i64,
        size_cache: &HashMap<Frn, Option<(u64, u16)>>,
        acc: &mut SyncAccumulator,
    ) -> Result<()> {
        let Some(old) = self.storage.get_frn(vol.volume_id, frn)? else {
            self.dirty_open_files.remove(&frn);
            return Ok(());
        };
        let queried = match size_cache.get(&frn) {
            Some(&cached) => cached,
            None => self.backend.query_allocated_size(&vol.drive_letter, frn)?,
        };
        let Some((new_alloc_bytes, hardlinks)) = queried else {
            return Ok(());
        };
        let new_clusters = ClusterCount::from_ntfs_allocation(new_alloc_bytes, vol.cluster_size)?;
        let net_delta = ClusterCount::delta_bytes(old.allocated_clusters, new_clusters, vol.cluster_size);
        if net_delta != 0 {
            acc.dir_deltas.entry(old.parent_frn).or_insert((0, 0, false)).0 += net_delta;
            acc.tracked_delta_bytes += net_delta;
            if net_delta.unsigned_abs() >= self.config.notable_file_threshold_bytes {
                let kind = if net_delta > 0 { FileEventKind::Grow } else { FileEventKind::Shrink };
                acc.file_events.push(FileEvent { volume_id: vol.volume_id, bucket_ts: ts, frn, parent_frn: old.parent_frn, file_name: old.name.clone(), delta_bytes: net_delta, event_kind: kind, estimate_status: EstimateStatus::Exact });
            }
            acc.upserted_frns.push(FrnEntry { frn, parent_frn: old.parent_frn, name: old.name, allocated_clusters: new_clusters, is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: hardlinks });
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
        let drive = &vol.drive_letter;
        let old_map = self.storage.load_all_frns(vol.volume_id)?;
        let cs_baseline = self.backend.scan_cold_start_baseline(drive)?;
        let new_entries = self.excluder.filter_baseline_entries(drive, cs_baseline.entries);
        let gap_ts = prev_snap.map(|s| (s.ts, cs_baseline.file_timestamps.as_slice()));
        let diff = reconcile_mft_diff_with_timestamps(vol, ts, self.config.notable_file_threshold_bytes, &old_map, &new_entries, &self.root_cause, gap_ts);
        self.seed_dirty_open_files(&new_entries);
        // Release large in-memory maps before bulk commit re-reads the index.
        drop(old_map);
        drop(new_entries);
        drop(cs_baseline.file_timestamps);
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
        let folder_deltas_count = diff.folder_deltas.len();
        let file_events_count = diff.file_events.len();
        let batch = SyncCommitBatch {
            volume_id: vol.volume_id,
            journal_id: new_journal_id,
            new_last_usn,
            sync_ts: ts,
            upserted_frns: diff.upserted_frns,
            deleted_frns: diff.deleted_frns,
            folder_deltas: diff.folder_deltas,
            file_events: diff.file_events,
            snapshot,
        };
        self.storage.commit_sync_batch(&batch)?;
        Ok(SyncSummary {
            drive_letter: vol.drive_letter.clone(),
            sync_kind: SyncKind::ResyncGap,
            tracked_delta_bytes: diff.tracked_delta_bytes,
            hidden_delta_bytes,
            folder_deltas_count,
            file_events_count,
            cancelled_transient_count: 0,
            dirty_open_tracked: self.dirty_open_files.len(),
            estimated_entries: 0,
            new_last_usn,
        })
    }

    fn materialize_folder_deltas(&self, vol: &VolumeInfo, ts: i64, dir_overlay: &HashMap<Frn, (Frn, String)>, dir_deltas: &HashMap<Frn, (i64, i64, bool)>) -> Result<Vec<FolderDelta>> {
        let mut result = Vec::with_capacity(dir_deltas.len());
        for (&dir_frn, &(delta_bytes, moved_bytes, is_est)) in dir_deltas {
            if delta_bytes == 0 && moved_bytes == 0 {
                continue;
            }
            let path_hint = resolve_delta_path_hint(self.storage, vol.volume_id, &vol.drive_letter, dir_frn, dir_overlay)?;
            let estimate_status = if is_est { EstimateStatus::Estimated } else { EstimateStatus::Exact };
            let root_cause_id = self.root_cause.match_path(&path_hint).map(|r| r.id.clone());
            result.push(FolderDelta { volume_id: vol.volume_id, bucket_ts: ts, tier: 0, dir_frn, path_hint, delta_bytes, moved_bytes, estimate_status, root_cause_id });
        }
        Ok(result)
    }
}

fn resolve_delta_path_hint(
    storage: &Storage,
    volume_id: i64,
    drive_letter: &str,
    dir_frn: Frn,
    dir_overlay: &HashMap<Frn, (Frn, String)>,
) -> Result<String> {
    if let Some(resolved) = storage.resolve_path_checked(volume_id, drive_letter, dir_frn, dir_overlay)? {
        return Ok(resolved);
    }
    if let Some(prior) = storage.find_last_known_folder_path(volume_id, drive_letter, dir_frn)? {
        return Ok(prior);
    }
    Ok(String::new())
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
