use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    apply_retention, ClusterCount, ColdStartBaseline, ColdStartFileMeta, EstimateStatus, FileEventKind, Frn, FrnEntry,
    PathExcluder, QueryRange, RawUsnRecord, Result, RetentionPolicy, Storage, SyncConfig, SyncEngine, SyncKind,
    UsnJournalState, VolumeBackend, VolumeInfo, VolumeSnapshot, VolumeSpaceInfo,
};
use std::collections::HashMap;
use tempfile::tempdir;

const NOW: i64 = 1_750_000_000;
const DAY: i64 = 86_400;
const MIB: u64 = 1_048_576;

struct ColdBackend {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    entries: Vec<FrnEntry>,
    timestamps: Vec<ColdStartFileMeta>,
    history_usn: Vec<RawUsnRecord>,
    sizes: HashMap<Frn, (u64, u16)>,
}

impl VolumeBackend for ColdBackend {
    fn query_space(&self, _drive_letter: &str) -> Result<VolumeSpaceInfo> {
        Ok(self.space)
    }
    fn query_usn_journal(&self, _drive_letter: &str) -> Result<UsnJournalState> {
        Ok(self.journal)
    }
    fn scan_baseline(&self, _drive_letter: &str) -> Result<Vec<FrnEntry>> {
        Ok(self.entries.clone())
    }
    fn scan_cold_start_baseline(&self, _drive_letter: &str) -> Result<ColdStartBaseline> {
        Ok(ColdStartBaseline { entries: self.entries.clone(), file_timestamps: self.timestamps.clone() })
    }
    fn read_usn_since(&self, _drive_letter: &str, _journal_id: u64, _start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        Ok((Vec::new(), self.journal.next_usn))
    }
    fn read_cold_start_usn(&self, _drive_letter: &str, _journal: &UsnJournalState) -> Result<Vec<RawUsnRecord>> {
        Ok(self.history_usn.clone())
    }
    fn query_allocated_size(&self, _drive_letter: &str, frn: Frn) -> Result<Option<(u64, u16)>> {
        Ok(self.sizes.get(&frn).copied())
    }
}

fn dir(frn: u64, parent: u64, name: &str) -> FrnEntry {
    FrnEntry { frn: Frn(frn), parent_frn: Frn(parent), name: name.to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }
}

fn file(frn: u64, parent: u64, name: &str, mib: u64) -> FrnEntry {
    FrnEntry { frn: Frn(frn), parent_frn: Frn(parent), name: name.to_string(), allocated_clusters: ClusterCount((mib * MIB / 4096) as u32), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }
}

fn build_backend() -> ColdBackend {
    let entries = vec![
        dir(5, 5, "."),
        dir(10, 5, "Downloads"),
        dir(11, 5, "Games"),
        dir(12, 5, "Archive"),
        file(100, 10, "ubuntu.iso", 40),
        file(101, 11, "level.pak", 120),
        file(102, 12, "photos.zip", 300),
        file(103, 11, "ext4.vhdx", 900),
    ];
    let timestamps = vec![
        ColdStartFileMeta { frn: Frn(100), si_create_ts: 1_500_000_000, fn_create_ts: NOW - 3 * 3600, last_write_ts: 1_500_000_000 },
        ColdStartFileMeta { frn: Frn(101), si_create_ts: NOW - 10 * DAY, fn_create_ts: NOW - 10 * DAY, last_write_ts: NOW - 10 * DAY },
        ColdStartFileMeta { frn: Frn(102), si_create_ts: NOW - 200 * DAY, fn_create_ts: NOW - 200 * DAY, last_write_ts: NOW - 200 * DAY },
        ColdStartFileMeta { frn: Frn(103), si_create_ts: NOW - 900 * DAY, fn_create_ts: NOW - 900 * DAY, last_write_ts: NOW - 60 },
    ];
    let history_usn = vec![RawUsnRecord {
        usn: 50,
        timestamp_unix: NOW - 2 * 3600,
        frn: Frn(999),
        parent_frn: Frn(10),
        reason: reasons::FILE_DELETE | reasons::CLOSE,
        file_attributes: 0,
        file_name: "old_installer.msi".to_string(),
    }];
    let sizes = entries.iter().filter(|e| !e.is_dir).map(|e| (e.frn, (e.allocated_clusters.to_bytes(4096), 1))).collect();
    ColdBackend {
        space: VolumeSpaceInfo { total_bytes: 500_000_000_000, free_bytes: 200_000_000_000, cluster_size: 4096 },
        journal: UsnJournalState { journal_id: 9, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        entries,
        timestamps,
        history_usn,
        sizes,
    }
}

fn excluder() -> PathExcluder {
    PathExcluder::from_prefixes([r"C:\ProgramData\SpaceMeter"])
}

#[test]
fn first_install_reconstructs_365d_history_without_false_spike_and_survives_confirm_and_retention() {
    let dir_tmp = tempdir().unwrap();
    let mut storage = Storage::open(dir_tmp.path().join("cold.db")).unwrap();
    let backend = build_backend();
    let vol = {
        let mut engine = SyncEngine::new(&backend, &mut storage, excluder(), SyncConfig::default());
        engine.scan_baseline("C:", "vol-c".to_string(), Some(NOW)).unwrap()
    };
    assert_eq!(storage.cold_start_cutoff_ts(vol.volume_id).unwrap(), Some(NOW));
    assert!(!storage.volume_needs_cold_start_backfill("C:").unwrap());
    let year = QueryRange::new(NOW - 365 * DAY, NOW).unwrap();
    let report = storage.query_interval(vol.volume_id, year, 50, 50).unwrap();
    let expected = ((40 + 120 + 300) * MIB) as i64;
    assert_eq!(report.total_added_bytes, expected, "900-day-old vhdx touched 60s ago must not be counted as recent growth");
    assert_eq!(report.tracked_delta_bytes, expected);
    assert!(report.has_estimated);
    assert!(report.top_files.iter().any(|f| f.file_name == "ubuntu.iso" && f.event_kind == FileEventKind::Create));
    let day_range = QueryRange::new(NOW - DAY, NOW).unwrap();
    let day_report = storage.query_interval(vol.volume_id, day_range, 50, 50).unwrap();
    assert_eq!(day_report.total_added_bytes, (40 * MIB) as i64, "zip-extracted iso uses $FN creation (3h ago), not stale $SI 2017");
    assert!(day_report.top_files.iter().any(|f| f.event_kind == FileEventKind::Delete && f.file_name == "old_installer.msi"));
    let timeline = storage.query_timeline(vol.volume_id, year, 52).unwrap();
    let growth: i64 = timeline.iter().map(|b| b.growth_bytes).sum();
    assert_eq!(growth, expected);
    let level = storage.query_folder_level(vol.volume_id, r"C:\", QueryRange::new(NOW - 30 * DAY, NOW).unwrap(), 30).unwrap();
    let games = level.series.iter().find(|s| s.path.eq_ignore_ascii_case(r"C:\Games")).unwrap();
    assert_eq!(*games.point_sizes.first().unwrap(), 900 * MIB, "older vhdx must form the baseline, not a spike");
    assert_eq!(*games.point_sizes.last().unwrap(), 1020 * MIB);
    assert!(games.point_sizes.windows(2).all(|w| w[1] >= w[0]));
    let snap = storage.latest_snapshot(vol.volume_id).unwrap().unwrap();
    assert_eq!(snap.ts, NOW);
    assert_eq!(snap.sync_kind, SyncKind::Scheduled);
    storage.commit_confirmation(vol.volume_id, &[], &[], None, &[], None).unwrap();
    let after_confirm = storage.query_interval(vol.volume_id, year, 50, 50).unwrap();
    assert!(after_confirm.has_estimated, "exact confirm must never relabel reconstructed pre-install history as exact");
    let policy = RetentionPolicy::default();
    apply_retention(&mut storage, NOW + 60, &policy).unwrap();
    let after_ret = storage.query_interval(vol.volume_id, QueryRange::new(NOW - 364 * DAY, NOW).unwrap(), 50, 50).unwrap();
    assert_eq!(after_ret.total_added_bytes, expected, "retention rollups must preserve reconstructed history totals");
    let summary = {
        let mut engine = SyncEngine::new(&backend, &mut storage, excluder(), SyncConfig::default());
        engine.sync_volume("C:", SyncKind::Scheduled, Some(NOW + 900)).unwrap()
    };
    assert_eq!(summary.tracked_delta_bytes, 0, "no false post-install delta at the install boundary");
}

#[test]
fn upgraded_install_backfills_once_strictly_before_first_live_snapshot() {
    let dir_tmp = tempdir().unwrap();
    let mut storage = Storage::open(dir_tmp.path().join("backfill.db")).unwrap();
    let backend = build_backend();
    let install_ts = NOW - 5 * DAY;
    let vol_info = VolumeInfo { volume_id: 0, drive_letter: "C:".to_string(), volume_guid: "vol-c".to_string(), journal_id: 9, last_usn: 100, cluster_size: 4096, enabled: true, last_sync_ts: install_ts };
    let snap = VolumeSnapshot { volume_id: 0, ts: install_ts, total_bytes: 500_000_000_000, free_bytes: 200_100_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled };
    let vol_id = storage.replace_baseline(&vol_info, &backend.entries, &snap).unwrap();
    assert!(storage.volume_needs_cold_start_backfill("C:").unwrap());
    let reconstructed = {
        let mut engine = SyncEngine::new(&backend, &mut storage, excluder(), SyncConfig::default());
        engine.backfill_cold_start_history("C:", NOW).unwrap()
    };
    assert!(reconstructed);
    assert_eq!(storage.cold_start_cutoff_ts(vol_id).unwrap(), Some(install_ts));
    assert!(!storage.volume_needs_cold_start_backfill("C:").unwrap());
    let before = storage.query_interval(vol_id, QueryRange::new(NOW - 365 * DAY, install_ts - 1).unwrap(), 50, 50).unwrap();
    assert_eq!(before.total_added_bytes, ((120 + 300) * MIB) as i64, "files created after install_ts belong to live tracking, not backfill");
    let after = storage.query_interval(vol_id, QueryRange::new(install_ts, NOW).unwrap(), 50, 50).unwrap();
    assert_eq!(after.total_added_bytes, 0, "backfill must never write rows at or after the first live snapshot");
    let again = {
        let mut engine = SyncEngine::new(&backend, &mut storage, excluder(), SyncConfig::default());
        engine.backfill_cold_start_history("C:", NOW).unwrap()
    };
    assert!(!again, "backfill runs exactly once per volume");
}

#[test]
fn fallback_without_timestamps_does_not_lock_cold_start_backfill() {
    let dir_tmp = tempdir().unwrap();
    let mut storage = Storage::open(dir_tmp.path().join("fallback.db")).unwrap();
    let mut fallback_backend = build_backend();
    fallback_backend.timestamps.clear();
    fallback_backend.history_usn.clear();
    let vol = {
        let mut engine = SyncEngine::new(&fallback_backend, &mut storage, excluder(), SyncConfig::default());
        engine.scan_baseline("C:", "vol-c".to_string(), Some(NOW)).unwrap()
    };
    assert!(storage.volume_needs_cold_start_backfill("C:").unwrap(), "fallback without MFT timestamps must allow later backfill");
    let full_backend = build_backend();
    let reconstructed = {
        let mut engine = SyncEngine::new(&full_backend, &mut storage, excluder(), SyncConfig::default());
        engine.backfill_cold_start_history("C:", NOW + 600).unwrap()
    };
    assert!(reconstructed);
    assert!(!storage.volume_needs_cold_start_backfill("C:").unwrap());
    let report = storage.query_interval(vol.volume_id, QueryRange::new(NOW - 365 * DAY, NOW).unwrap(), 50, 50).unwrap();
    assert!(report.has_estimated);
    assert_eq!(report.total_added_bytes, ((40 + 120 + 300) * MIB) as i64);
}

#[test]
fn reconcile_gap_reconstructs_in_gap_file_timestamps_without_double_counting() {
    let dir_tmp = tempdir().unwrap();
    let mut storage = Storage::open(dir_tmp.path().join("gap.db")).unwrap();
    let mut backend = build_backend();
    let vol = {
        let mut engine = SyncEngine::new(&backend, &mut storage, excluder(), SyncConfig::default());
        engine.scan_baseline("C:", "vol-c".to_string(), Some(NOW)).unwrap()
    };
    // Advance 5 days with a wrapped USN journal and two new files created inside the gap.
    let gap_end = NOW + 5 * DAY;
    backend.journal.lowest_valid_usn = 500;
    backend.journal.next_usn = 900;
    backend.space.free_bytes -= 75 * MIB;
    backend.entries.push(file(200, 10, "day2_drop.iso", 50));
    backend.entries.push(file(201, 11, "day4_patch.pak", 25));
    backend.timestamps.push(ColdStartFileMeta { frn: Frn(200), si_create_ts: NOW + 2 * DAY, fn_create_ts: NOW + 2 * DAY, last_write_ts: NOW + 2 * DAY });
    backend.timestamps.push(ColdStartFileMeta { frn: Frn(201), si_create_ts: 1_500_000_000, fn_create_ts: NOW + 4 * DAY + 1800, last_write_ts: 1_500_000_000 });
    let summary = {
        let mut engine = SyncEngine::new(&backend, &mut storage, excluder(), SyncConfig::default());
        engine.sync_volume("C:", SyncKind::Scheduled, Some(gap_end)).unwrap()
    };
    assert_eq!(summary.sync_kind, SyncKind::ResyncGap);
    assert_eq!(summary.tracked_delta_bytes, (75 * MIB) as i64);
    assert_eq!(summary.estimated_entries, 0);
    let mid_gap = storage.query_interval(vol.volume_id, QueryRange::new(NOW + DAY, NOW + 3 * DAY).unwrap(), 50, 50).unwrap();
    assert!(mid_gap.has_estimated);
    assert_eq!(mid_gap.total_added_bytes, (50 * MIB) as i64);
    assert!(mid_gap.top_files.iter().any(|f| f.file_name == "day2_drop.iso" && f.estimate_status == EstimateStatus::Estimated));
    let full_gap = storage.query_interval(vol.volume_id, QueryRange::new(NOW + 1, gap_end).unwrap(), 50, 50).unwrap();
    assert_eq!(full_gap.total_added_bytes, (75 * MIB) as i64);
    assert_eq!(full_gap.resync_gaps, vec![gap_end]);
}
