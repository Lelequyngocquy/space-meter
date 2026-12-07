use spacemeter_core::{
    apply_level_patch, classify_under_parent, derive_level_interval_report, files_in_branch_interval,
    is_deleted_level_entry, level_depth, normalize_level_path, parent_level_path, selection_index_range, ClusterCount,
    EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, LevelChildKind, LevelEntryKind,
    LevelPatchQuery, QueryRange, Storage, SyncCommitBatch, SyncKind, VolumeInfo, VolumeSnapshot,
};
use std::time::Instant;
use tempfile::tempdir;

fn sample_volume() -> VolumeInfo {
    VolumeInfo {
        volume_id: 0,
        drive_letter: "C:".to_string(),
        volume_guid: r"\\?\Volume{00000000-0000-0000-0000-000000000001}\".to_string(),
        journal_id: 9001,
        last_usn: 1000,
        cluster_size: 4096,
        enabled: true,
        last_sync_ts: 1_700_000_000,
    }
}

fn sample_snapshot(volume_id: i64, ts: i64, tracked: i64, hidden: i64, kind: SyncKind) -> VolumeSnapshot {
    VolumeSnapshot { volume_id, ts, total_bytes: 500_000_000_000, free_bytes: 200_000_000_000, tracked_delta_bytes: tracked, hidden_delta_bytes: hidden, sync_kind: kind }
}

#[test]
fn opens_wal_mode_with_capped_cache_and_page_size() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("spacemeter.db");
    let storage = Storage::open(&db_path).unwrap();
    let (journal, cache, page_size) = storage.pragma_diagnostics().unwrap();
    assert_eq!(journal.to_ascii_lowercase(), "wal");
    assert_eq!(cache, -1500);
    assert_eq!(page_size, 4096);
    assert!(storage.db_size_bytes().unwrap() > 0);
}

#[test]
fn read_only_wal_connection_reads_concurrently_without_blocking_writer() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("wal_ro.db");
    let mut writer = Storage::open(&db_path).unwrap();
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Docs".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "a.bin".to_string(), allocated_clusters: ClusterCount(64), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = writer.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    let mut reader = Storage::open_read_only(&db_path).unwrap();
    assert_eq!(reader.direct_file_allocated_clusters(vol_id, Frn(10)).unwrap(), 64);
    assert_eq!(reader.get_frn(vol_id, Frn(11)).unwrap().unwrap().allocated_clusters, ClusterCount(64));
    assert!(reader.add_ignore_rule("C:\\Tmp", 1000, None).is_err(), "read-only connection must reject writes");
}

#[test]
fn atomic_sync_rolls_back_on_error_without_partial_state() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("atomic.db")).unwrap();
    let root = Frn(5);
    let baseline = vec![
        FrnEntry { frn: root, parent_frn: root, name: "".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: root, name: "a.bin".to_string(), allocated_clusters: ClusterCount(100), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    let bad_batch = SyncCommitBatch {
        volume_id: vol_id + 999,
        journal_id: 9001,
        new_last_usn: 2000,
        sync_ts: 1060,
        upserted_frns: vec![FrnEntry { frn: Frn(20), parent_frn: root, name: "ghost.bin".to_string(), allocated_clusters: ClusterCount(50), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
        deleted_frns: vec![Frn(10)],
        folder_deltas: vec![],
        file_events: vec![],
        snapshot: sample_snapshot(vol_id + 999, 1060, 4096, 0, SyncKind::Scheduled),
    };
    assert!(storage.commit_sync_batch(&bad_batch).is_err());
    let vol = storage.get_volume_by_drive("c:").unwrap().unwrap();
    assert_eq!(vol.last_usn, 1000);
    assert!(storage.get_frn(vol_id, Frn(10)).unwrap().is_some());
    assert!(storage.get_frn(vol_id, Frn(20)).unwrap().is_none());
}

#[test]
fn atomic_sync_persists_deltas_events_and_resolves_paths() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("sync.db")).unwrap();
    let root = Frn(5);
    let docs = Frn(6);
    let baseline = vec![
        FrnEntry { frn: root, parent_frn: root, name: "".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: docs, parent_frn: root, name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    let batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 4500,
        sync_ts: 1600,
        upserted_frns: vec![FrnEntry { frn: Frn(42), parent_frn: docs, name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount(1024), is_dir: false, estimate_status: EstimateStatus::Estimated, hardlink_count: 1 }],
        deleted_frns: vec![],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: 1600, tier: 0, dir_frn: docs, path_hint: r"C:\Users".to_string(), delta_bytes: 4_194_304, moved_bytes: 0, estimate_status: EstimateStatus::Estimated, root_cause_id: Some("wsl_docker".to_string()) }],
        file_events: vec![FileEvent { volume_id: vol_id, bucket_ts: 1600, frn: Frn(42), parent_frn: docs, file_name: "ext4.vhdx".to_string(), delta_bytes: 4_194_304, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Estimated }],
        snapshot: sample_snapshot(vol_id, 1600, 4_194_304, 1_048_576, SyncKind::Live),
    };
    storage.commit_sync_batch(&batch).unwrap();
    assert_eq!(storage.resolve_path(vol_id, "C:", Frn(42)).unwrap(), r"C:\Users\ext4.vhdx");
    let report = storage.query_interval(vol_id, QueryRange::new(1500, 1700).unwrap(), 10, 10).unwrap();
    assert_eq!(report.top_folders.len(), 1);
    assert_eq!(report.top_folders[0].delta_bytes, 4_194_304);
    assert_eq!(report.top_files.len(), 1);
    assert_eq!(report.tracked_delta_bytes, 4_194_304);
    assert_eq!(report.hidden_delta_bytes, 1_048_576);
    assert!(report.has_estimated);
    let confirmed_entry = FrnEntry { frn: Frn(42), parent_frn: docs, name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount(1024), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 };
    storage.commit_confirmation(vol_id, &[confirmed_entry], &[], Some(&[docs]), &[], None).unwrap();
    let confirmed_report = storage.query_interval(vol_id, QueryRange::new(1500, 1700).unwrap(), 10, 10).unwrap();
    assert!(!confirmed_report.has_estimated);
}

#[test]
fn queries_100k_folder_deltas_under_50ms() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("bench.db")).unwrap();
    let vol_id = storage.replace_baseline(&sample_volume(), &[], &sample_snapshot(0, 1_000_000, 0, 0, SyncKind::Scheduled)).unwrap();
    let mut deltas = Vec::with_capacity(100_000);
    for i in 0..100_000u64 {
        let bucket_ts = 1_000_000 + ((i / 200) as i64) * 600;
        let dir_frn = Frn(100 + (i % 500));
        deltas.push(FolderDelta { volume_id: vol_id, bucket_ts, tier: 0, dir_frn, path_hint: format!(r"C:\Dir_{}", i % 500), delta_bytes: ((i % 97) as i64 + 1) * 4096, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None });
    }
    let batch = SyncCommitBatch { volume_id: vol_id, journal_id: 9001, new_last_usn: 99_999, sync_ts: 1_300_000, upserted_frns: vec![], deleted_frns: vec![], folder_deltas: deltas, file_events: vec![], snapshot: sample_snapshot(vol_id, 1_300_000, 100_000_000, 0, SyncKind::Scheduled) };
    storage.commit_sync_batch(&batch).unwrap();
    let range = QueryRange::new(1_100_000, 1_150_000).unwrap();
    let start = Instant::now();
    let report = storage.query_interval(vol_id, range, 20, 20).unwrap();
    let elapsed_ms = start.elapsed().as_millis();
    assert_eq!(report.top_folders.len(), 20);
    let budget_ms = if cfg!(debug_assertions) { 500 } else { 50 };
    assert!(elapsed_ms < budget_ms, "interval query took {elapsed_ms} ms (budget < {budget_ms} ms)");
}

#[test]
fn reconstructs_real_folder_point_sizes_matching_interval_queries_across_any_x1_x2() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("series.db")).unwrap();
    let mib_clusters = (1_048_576 / 4096) as u32;
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Docker".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "wsl".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(12), parent_frn: Frn(11), name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount(32 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(20), parent_frn: Frn(5), name: "OldPatch".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(21), parent_frn: Frn(20), name: "setup.cab".to_string(), allocated_clusters: ClusterCount(16 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    let grow_batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 2000,
        sync_ts: 2800,
        upserted_frns: vec![FrnEntry { frn: Frn(12), parent_frn: Frn(11), name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount(44 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
        deleted_frns: vec![],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: 2800, tier: 0, dir_frn: Frn(11), path_hint: r"C:\Docker\wsl".to_string(), delta_bytes: 12 * 1_048_576, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: Some("wsl_docker_vhdx".to_string()) }],
        file_events: vec![],
        snapshot: sample_snapshot(vol_id, 2800, 12 * 1_048_576, 0, SyncKind::Live),
    };
    storage.commit_sync_batch(&grow_batch).unwrap();
    let delete_batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 3000,
        sync_ts: 4200,
        upserted_frns: vec![],
        deleted_frns: vec![Frn(21), Frn(20)],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: 4200, tier: 0, dir_frn: Frn(20), path_hint: r"C:\OldPatch".to_string(), delta_bytes: -16 * 1_048_576, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None }],
        file_events: vec![],
        snapshot: sample_snapshot(vol_id, 4200, -16 * 1_048_576, 0, SyncKind::Live),
    };
    storage.commit_sync_batch(&delete_batch).unwrap();
    let chart_range = QueryRange::new(1000, 4600).unwrap();
    let l1_report = storage.query_folder_level(vol_id, r"C:\", chart_range, 4).unwrap();
    let l2_docker = storage.query_folder_level(vol_id, r"C:\Docker", chart_range, 4).unwrap();
    assert_eq!(l1_report.point_timestamps, vec![1000, 1900, 2800, 3700, 4600]);
    let docker = l1_report.series.iter().find(|s| s.path == r"C:\Docker").unwrap();
    let old_patch = l1_report.series.iter().find(|s| s.path == r"C:\OldPatch").unwrap();
    let mib = 1_048_576u64;
    assert_eq!(docker.point_sizes, vec![32 * mib, 32 * mib, 44 * mib, 44 * mib, 44 * mib]);
    assert_eq!(old_patch.point_sizes, vec![16 * mib, 16 * mib, 16 * mib, 16 * mib, 0]);
    let docker_wsl = l2_docker.series.iter().find(|s| s.path == r"C:\Docker\wsl").unwrap();
    assert_eq!(docker_wsl.point_sizes, vec![32 * mib, 32 * mib, 44 * mib, 44 * mib, 44 * mib]);
    assert_eq!(selection_index_range(&l1_report.point_timestamps, 2, 2), None);
    for x1 in 0..4 {
        for x2 in (x1 + 1)..=4 {
            let sub_range = selection_index_range(&l1_report.point_timestamps, x1, x2).unwrap();
            let interval = storage.query_interval(vol_id, sub_range, 50, 20).unwrap();
            let derived = derive_level_interval_report(&l1_report, x1, x2).unwrap();
            assert_eq!(derived.range, interval.range);
            assert_eq!(derived.tracked_delta_bytes, interval.tracked_delta_bytes);
            assert_eq!(derived.total_added_bytes, interval.total_added_bytes);
            assert_eq!(derived.total_removed_bytes, interval.total_removed_bytes);
            for s in &l1_report.series {
                let expected = s.point_sizes[x2] as i64 - s.point_sizes[x1] as i64;
                let actual: i64 = interval
                    .top_folders
                    .iter()
                    .filter(|f| classify_under_parent(&f.path_hint, &s.path).is_some())
                    .map(|f| f.delta_bytes)
                    .sum();
                assert_eq!(actual, expected, "mismatch on {} for ({x1} -> {x2})", s.path);
            }
        }
    }
}

#[test]
fn slim_frn_v4_omits_regular_file_names_and_incremental_series_patch_matches_full_query() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("patch_v4.db")).unwrap();
    let mib_clusters = (1_048_576 / 4096) as u32;
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Docker".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount(10 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(12), parent_frn: Frn(10), name: "ordinary_file.txt".to_string(), allocated_clusters: ClusterCount(2 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    assert_eq!(storage.get_frn(vol_id, Frn(10)).unwrap().unwrap().name, "Docker");
    assert_eq!(storage.get_frn(vol_id, Frn(11)).unwrap().unwrap().name, "ext4.vhdx");
    assert_eq!(storage.get_frn(vol_id, Frn(12)).unwrap().unwrap().name, "");
    let chart_range = QueryRange::new(1000, 5000).unwrap();
    let mut patched = storage.query_folder_level(vol_id, r"C:\", chart_range, 4).unwrap();
    let noop_patch = storage.query_level_patch(vol_id, LevelPatchQuery { range: chart_range, parent_path: r"C:\".to_string(), bucket_count: 4, since_delta_id: patched.cursor_delta_id, since_file_id: patched.cursor_file_id, since_snapshot_id: patched.cursor_snapshot_id }).unwrap();
    assert!(noop_patch.is_empty());
    assert!(!apply_level_patch(&mut patched, &noop_patch));
    let growth_batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 2000,
        sync_ts: 3200,
        upserted_frns: vec![FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount(18 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
        deleted_frns: vec![],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: 3200, tier: 0, dir_frn: Frn(10), path_hint: r"C:\Docker".to_string(), delta_bytes: 8 * 1_048_576, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None }],
        file_events: vec![FileEvent { volume_id: vol_id, bucket_ts: 3200, frn: Frn(11), parent_frn: Frn(10), file_name: "ext4.vhdx".to_string(), delta_bytes: 8 * 1_048_576, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact }],
        snapshot: sample_snapshot(vol_id, 3200, 8 * 1_048_576, 0, SyncKind::Live),
    };
    storage.commit_sync_batch(&growth_batch).unwrap();
    let patch = storage.query_level_patch(vol_id, LevelPatchQuery { range: chart_range, parent_path: r"C:\".to_string(), bucket_count: 4, since_delta_id: patched.cursor_delta_id, since_file_id: patched.cursor_file_id, since_snapshot_id: patched.cursor_snapshot_id }).unwrap();
    assert!(!patch.requires_full_reload && !patch.is_empty());
    assert!(apply_level_patch(&mut patched, &patch));
    let full = storage.query_folder_level(vol_id, r"C:\", chart_range, 4).unwrap();
    assert_eq!(patched.series[0].point_sizes, full.series[0].point_sizes);
    assert_eq!(patched.tracked_delta_bytes, full.tracked_delta_bytes);
    assert_eq!(derive_level_interval_report(&patched, 0, 4).unwrap().tracked_delta_bytes, derive_level_interval_report(&full, 0, 4).unwrap().tracked_delta_bytes);
}

#[test]
fn query_folder_level_isolates_levels_direct_files_and_scoped_branch_files() {
    assert_eq!(normalize_level_path("c:", r"c:/Users/dev/"), r"C:\Users\dev");
    assert_eq!(normalize_level_path("C:", ""), r"C:\");
    assert_eq!(parent_level_path("C:", r"C:\Users\dev"), Some(r"C:\Users".to_string()));
    assert_eq!(parent_level_path("C:", r"C:\Users"), Some(r"C:\".to_string()));
    assert_eq!(parent_level_path("C:", r"C:\"), None);
    assert_eq!(level_depth("C:", r"C:\"), 0);
    assert_eq!(level_depth("C:", r"C:\Users\dev"), 2);
    assert_eq!(classify_under_parent(r"C:\Users_backup\tmp", r"C:\Users"), None);
    assert_eq!(classify_under_parent(r"C:\Users\dev\Downloads", r"C:\Users"), Some(LevelChildKind::ImmediateChild(r"C:\Users\dev".to_string())));
    assert_eq!(classify_under_parent(r"C:\Users", r"C:\Users"), Some(LevelChildKind::DirectSelf));
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("level_drill.db")).unwrap();
    let mib_clusters = (1_048_576 / 4096) as u32;
    let mib = 1_048_576u64;
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(100), parent_frn: Frn(5), name: "pagefile.sys".to_string(), allocated_clusters: ClusterCount(64 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "dev".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(12), parent_frn: Frn(11), name: "Downloads".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(101), parent_frn: Frn(12), name: "ubuntu.iso".to_string(), allocated_clusters: ClusterCount(500 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(13), parent_frn: Frn(11), name: ".cargo".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(102), parent_frn: Frn(13), name: "cache.crate".to_string(), allocated_clusters: ClusterCount(100 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(14), parent_frn: Frn(10), name: "Public".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(103), parent_frn: Frn(14), name: "shared.bin".to_string(), allocated_clusters: ClusterCount(20 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(20), parent_frn: Frn(5), name: "Windows".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(21), parent_frn: Frn(20), name: "Logs".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(104), parent_frn: Frn(21), name: "cbs.log".to_string(), allocated_clusters: ClusterCount(30 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    storage.commit_sync_batch(&SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 2000,
        sync_ts: 2500,
        upserted_frns: vec![
            FrnEntry { frn: Frn(101), parent_frn: Frn(12), name: "ubuntu.iso".to_string(), allocated_clusters: ClusterCount(700 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(100), parent_frn: Frn(5), name: "pagefile.sys".to_string(), allocated_clusters: ClusterCount(96 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        ],
        deleted_frns: vec![],
        folder_deltas: vec![
            FolderDelta { volume_id: vol_id, bucket_ts: 2500, tier: 0, dir_frn: Frn(12), path_hint: r"C:\Users\dev\Downloads".to_string(), delta_bytes: 200 * mib as i64, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
            FolderDelta { volume_id: vol_id, bucket_ts: 2500, tier: 0, dir_frn: Frn(5), path_hint: r"C:\".to_string(), delta_bytes: 32 * mib as i64, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: Some("pagefile".to_string()) },
        ],
        file_events: vec![
            FileEvent { volume_id: vol_id, bucket_ts: 2500, frn: Frn(101), parent_frn: Frn(12), file_name: "ubuntu.iso".to_string(), delta_bytes: 200 * mib as i64, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact },
            FileEvent { volume_id: vol_id, bucket_ts: 2500, frn: Frn(100), parent_frn: Frn(5), file_name: "pagefile.sys".to_string(), delta_bytes: 32 * mib as i64, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact },
        ],
        snapshot: sample_snapshot(vol_id, 2500, 232 * mib as i64, 0, SyncKind::Live),
    }).unwrap();
    storage.commit_sync_batch(&SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 3000,
        sync_ts: 3500,
        upserted_frns: vec![FrnEntry { frn: Frn(102), parent_frn: Frn(13), name: "cache.crate".to_string(), allocated_clusters: ClusterCount(150 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
        deleted_frns: vec![],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: 3500, tier: 0, dir_frn: Frn(13), path_hint: r"C:\Users\dev\.cargo".to_string(), delta_bytes: 50 * mib as i64, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: Some("cargo_cache".to_string()) }],
        file_events: vec![FileEvent { volume_id: vol_id, bucket_ts: 3500, frn: Frn(102), parent_frn: Frn(13), file_name: "cache.crate".to_string(), delta_bytes: 50 * mib as i64, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact }],
        snapshot: sample_snapshot(vol_id, 3500, 50 * mib as i64, 0, SyncKind::Live),
    }).unwrap();
    storage.commit_sync_batch(&SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 4000,
        sync_ts: 4500,
        upserted_frns: vec![FrnEntry { frn: Frn(104), parent_frn: Frn(21), name: "cbs.log".to_string(), allocated_clusters: ClusterCount(20 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
        deleted_frns: vec![],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: 4500, tier: 0, dir_frn: Frn(21), path_hint: r"C:\Windows\Logs".to_string(), delta_bytes: -(10 * mib as i64), moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None }],
        file_events: vec![FileEvent { volume_id: vol_id, bucket_ts: 4500, frn: Frn(104), parent_frn: Frn(21), file_name: "cbs.log".to_string(), delta_bytes: -(10 * mib as i64), event_kind: FileEventKind::Shrink, estimate_status: EstimateStatus::Exact }],
        snapshot: sample_snapshot(vol_id, 4500, -(10 * mib as i64), 0, SyncKind::Live),
    }).unwrap();
    storage.commit_sync_batch(&SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 5000,
        sync_ts: 5500,
        upserted_frns: vec![FrnEntry { frn: Frn(101), parent_frn: Frn(12), name: "ubuntu.iso".to_string(), allocated_clusters: ClusterCount(660 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
        deleted_frns: vec![],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: 5500, tier: 0, dir_frn: Frn(12), path_hint: r"C:\Users\dev\Downloads".to_string(), delta_bytes: -(40 * mib as i64), moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None }],
        file_events: vec![FileEvent { volume_id: vol_id, bucket_ts: 5500, frn: Frn(101), parent_frn: Frn(12), file_name: "ubuntu.iso".to_string(), delta_bytes: -(40 * mib as i64), event_kind: FileEventKind::Shrink, estimate_status: EstimateStatus::Exact }],
        snapshot: sample_snapshot(vol_id, 5500, -(40 * mib as i64), 0, SyncKind::Live),
    }).unwrap();
    let range = QueryRange::new(1000, 5000).unwrap();
    let l1 = storage.query_folder_level(vol_id, r"C:\", range, 4).unwrap();
    assert_eq!(l1.depth, 0);
    assert_eq!(l1.parent_path, r"C:\");
    assert_eq!(l1.series.len(), 3);
    let users_l1 = l1.series.iter().find(|s| s.path == r"C:\Users").unwrap();
    let page_l1 = l1.series.iter().find(|s| s.path == r"C:\pagefile.sys").unwrap();
    let win_l1 = l1.series.iter().find(|s| s.path == r"C:\Windows").unwrap();
    assert_eq!(users_l1.point_sizes, vec![620 * mib, 620 * mib, 820 * mib, 870 * mib, 870 * mib]);
    assert_eq!(page_l1.entry_kind, LevelEntryKind::DirectFile);
    assert_eq!(page_l1.point_sizes, vec![64 * mib, 64 * mib, 96 * mib, 96 * mib, 96 * mib]);
    assert_eq!(win_l1.point_sizes, vec![30 * mib, 30 * mib, 30 * mib, 30 * mib, 20 * mib]);
    assert!(l1.direct_series.is_none());
    let l1_interval = derive_level_interval_report(&l1, 0, 4).unwrap();
    assert_eq!(l1_interval.top_folders.len(), 3);
    assert_eq!(l1_interval.top_folders.iter().find(|f| f.path_hint == r"C:\Users").unwrap().current_size_bytes, 870 * mib);
    assert_eq!(l1_interval.top_folders.iter().find(|f| f.path_hint == r"C:\pagefile.sys").unwrap().entry_kind, LevelEntryKind::DirectFile);
    let l2 = storage.query_folder_level(vol_id, r"c:/Users/", range, 4).unwrap();
    assert_eq!(l2.depth, 1);
    assert_eq!(l2.parent_path, r"C:\Users");
    assert_eq!(l2.series.len(), 1);
    assert_eq!(l2.series[0].path, r"C:\Users\dev");
    assert_eq!(l2.series[0].point_sizes, vec![600 * mib, 600 * mib, 800 * mib, 850 * mib, 850 * mib]);
    assert!(l2.direct_series.is_none());
    let l2_names: Vec<&str> = l2.window_files.iter().map(|sf| sf.event.file_name.as_str()).collect();
    assert_eq!(l2_names, vec!["ubuntu.iso", "cache.crate"]);
    let dev_files = files_in_branch_interval(&l2.window_files, range, r"C:\Users\dev", 10);
    assert_eq!(dev_files.len(), 2);
    let leaf = storage.query_folder_level(vol_id, r"C:\Users\dev\Downloads", range, 4).unwrap();
    assert_eq!(leaf.depth, 3);
    assert_eq!(leaf.series.len(), 1);
    assert_eq!(leaf.series[0].path, r"C:\Users\dev\Downloads\ubuntu.iso");
    assert_eq!(leaf.series[0].entry_kind, LevelEntryKind::DirectFile);
    assert_eq!(leaf.series[0].point_sizes, vec![500 * mib, 500 * mib, 700 * mib, 700 * mib, 700 * mib]);
    assert!(leaf.direct_series.is_none());
    assert_eq!(leaf.window_files.len(), 1);
    assert_eq!(leaf.window_files[0].event.file_name, "ubuntu.iso");
}

#[test]
fn query_level_patch_incrementally_updates_active_depth_and_direct_files() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("level_patch.db")).unwrap();
    let mib_clusters = (1_048_576 / 4096) as u32;
    let mib = 1_048_576u64;
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(100), parent_frn: Frn(5), name: "pagefile.sys".to_string(), allocated_clusters: ClusterCount(10 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "dev".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(101), parent_frn: Frn(11), name: "artifact.bin".to_string(), allocated_clusters: ClusterCount(20 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    let range = QueryRange::new(1000, 5000).unwrap();
    let mut patched_l1 = storage.query_folder_level(vol_id, r"C:\", range, 4).unwrap();
    let mut patched_l2 = storage.query_folder_level(vol_id, r"C:\Users", range, 4).unwrap();
    let empty_patch = storage.query_level_patch(vol_id, LevelPatchQuery { range, parent_path: r"C:\Users".to_string(), bucket_count: 4, since_delta_id: patched_l2.cursor_delta_id, since_file_id: patched_l2.cursor_file_id, since_snapshot_id: patched_l2.cursor_snapshot_id }).unwrap();
    assert!(empty_patch.is_empty());
    assert!(!apply_level_patch(&mut patched_l2, &empty_patch));
    storage.commit_sync_batch(&SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 2000,
        sync_ts: 3200,
        upserted_frns: vec![
            FrnEntry { frn: Frn(100), parent_frn: Frn(5), name: "pagefile.sys".to_string(), allocated_clusters: ClusterCount(18 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(101), parent_frn: Frn(11), name: "artifact.bin".to_string(), allocated_clusters: ClusterCount(35 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        ],
        deleted_frns: vec![],
        folder_deltas: vec![
            FolderDelta { volume_id: vol_id, bucket_ts: 3200, tier: 0, dir_frn: Frn(5), path_hint: r"C:\".to_string(), delta_bytes: 8 * mib as i64, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
            FolderDelta { volume_id: vol_id, bucket_ts: 3200, tier: 0, dir_frn: Frn(11), path_hint: r"C:\Users\dev".to_string(), delta_bytes: 15 * mib as i64, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
        ],
        file_events: vec![
            FileEvent { volume_id: vol_id, bucket_ts: 3200, frn: Frn(100), parent_frn: Frn(5), file_name: "pagefile.sys".to_string(), delta_bytes: 8 * mib as i64, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact },
            FileEvent { volume_id: vol_id, bucket_ts: 3200, frn: Frn(101), parent_frn: Frn(11), file_name: "artifact.bin".to_string(), delta_bytes: 15 * mib as i64, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact },
        ],
        snapshot: sample_snapshot(vol_id, 3200, 23 * mib as i64, 0, SyncKind::Live),
    }).unwrap();
    let patch_l1 = storage.query_level_patch(vol_id, LevelPatchQuery { range, parent_path: r"C:\".to_string(), bucket_count: 4, since_delta_id: patched_l1.cursor_delta_id, since_file_id: patched_l1.cursor_file_id, since_snapshot_id: patched_l1.cursor_snapshot_id }).unwrap();
    assert!(!patch_l1.requires_full_reload && !patch_l1.is_empty());
    assert!(apply_level_patch(&mut patched_l1, &patch_l1));
    let full_l1 = storage.query_folder_level(vol_id, r"C:\", range, 4).unwrap();
    assert_eq!(patched_l1.series, full_l1.series);
    assert_eq!(patched_l1.direct_series, full_l1.direct_series);
    assert!(full_l1.series.iter().any(|s| s.path == r"C:\pagefile.sys" && s.entry_kind == LevelEntryKind::DirectFile));
    assert!(full_l1.direct_series.is_none());
    assert_eq!(patched_l1.tracked_delta_bytes, full_l1.tracked_delta_bytes);
    let patch_l2 = storage.query_level_patch(vol_id, LevelPatchQuery { range, parent_path: r"C:\Users".to_string(), bucket_count: 4, since_delta_id: patched_l2.cursor_delta_id, since_file_id: patched_l2.cursor_file_id, since_snapshot_id: patched_l2.cursor_snapshot_id }).unwrap();
    assert!(patch_l2.direct_updates.is_empty());
    assert!(apply_level_patch(&mut patched_l2, &patch_l2));
    let full_l2 = storage.query_folder_level(vol_id, r"C:\Users", range, 4).unwrap();
    assert_eq!(patched_l2.series, full_l2.series);
    assert_eq!(patched_l2.window_files, full_l2.window_files);
    assert_eq!(derive_level_interval_report(&patched_l2, 0, 4).unwrap().top_folders, derive_level_interval_report(&full_l2, 0, 4).unwrap().top_folders);
}

#[test]
fn baseline_without_root_entry_synthesizes_root_and_preserves_real_level_sizes() {
    let mut storage = Storage::open_in_memory().unwrap();
    let ntfs_root = Frn((5u64 << 48) | 5u64);
    let mib_c = (1_048_576 / 4096) as u32;
    let mib = 1_048_576u64;
    let baseline = vec![
        FrnEntry { frn: Frn(10), parent_frn: ntfs_root, name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "dev".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(100), parent_frn: Frn(11), name: "vhdx.img".to_string(), allocated_clusters: ClusterCount(120 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    let rep = storage.query_folder_level(vol_id, r"C:\", QueryRange::new(1000, 2000).unwrap(), 4).unwrap();
    assert!(rep.series.is_empty());
    storage.commit_sync_batch(&SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 2000,
        sync_ts: 1500,
        upserted_frns: vec![FrnEntry { frn: Frn(100), parent_frn: Frn(11), name: "vhdx.img".to_string(), allocated_clusters: ClusterCount(148 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
        deleted_frns: vec![],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: 1500, tier: 0, dir_frn: Frn(11), path_hint: r"C:\Users\dev".to_string(), delta_bytes: (28 * mib) as i64, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None }],
        file_events: vec![],
        snapshot: sample_snapshot(vol_id, 1500, (28 * mib) as i64, 0, SyncKind::Live),
    }).unwrap();
    let l1 = storage.query_folder_level(vol_id, r"C:\", QueryRange::new(1000, 2000).unwrap(), 4).unwrap();
    assert_eq!(l1.series.len(), 1);
    assert_eq!(l1.series[0].path, r"C:\Users");
    assert_eq!(l1.series[0].current_size_bytes, 148 * mib);
    assert_eq!(l1.series[0].point_sizes, vec![120 * mib, 120 * mib, 148 * mib, 148 * mib, 148 * mib]);
}

#[test]
fn promotes_notable_direct_files_and_keeps_small_residual_in_other_direct_files() {
    let mut storage = Storage::open_in_memory().unwrap();
    let mib_c = (1_048_576 / 4096) as u32;
    let mib = 1_048_576u64;
    let small_bytes = 512 * 1024i64;
    let small_c = 128u32;
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Work".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(100), parent_frn: Frn(5), name: "big.bin".to_string(), allocated_clusters: ClusterCount(50 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(101), parent_frn: Frn(5), name: "notes.txt".to_string(), allocated_clusters: ClusterCount(small_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(102), parent_frn: Frn(10), name: "repo.pack".to_string(), allocated_clusters: ClusterCount(30 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    let range = QueryRange::new(1000, 3000).unwrap();
    let mut patched = storage.query_folder_level(vol_id, r"C:\", range, 2).unwrap();
    storage.commit_sync_batch(&SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 2000,
        sync_ts: 1500,
        upserted_frns: vec![
            FrnEntry { frn: Frn(100), parent_frn: Frn(5), name: "big.bin".to_string(), allocated_clusters: ClusterCount(70 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(101), parent_frn: Frn(5), name: "notes.txt".to_string(), allocated_clusters: ClusterCount(2 * small_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(102), parent_frn: Frn(10), name: "repo.pack".to_string(), allocated_clusters: ClusterCount(45 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        ],
        deleted_frns: vec![],
        folder_deltas: vec![
            FolderDelta { volume_id: vol_id, bucket_ts: 1500, tier: 0, dir_frn: Frn(5), path_hint: r"C:\".to_string(), delta_bytes: (20 * mib as i64) + small_bytes, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
            FolderDelta { volume_id: vol_id, bucket_ts: 1500, tier: 0, dir_frn: Frn(10), path_hint: r"C:\Work".to_string(), delta_bytes: 15 * mib as i64, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
        ],
        file_events: vec![
            FileEvent { volume_id: vol_id, bucket_ts: 1500, frn: Frn(100), parent_frn: Frn(5), file_name: "big.bin".to_string(), delta_bytes: 20 * mib as i64, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact },
            FileEvent { volume_id: vol_id, bucket_ts: 1500, frn: Frn(102), parent_frn: Frn(10), file_name: "repo.pack".to_string(), delta_bytes: 15 * mib as i64, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact },
        ],
        snapshot: sample_snapshot(vol_id, 1500, (35 * mib as i64) + small_bytes, 0, SyncKind::Live),
    }).unwrap();
    let patch = storage.query_level_patch(vol_id, LevelPatchQuery { range, parent_path: r"C:\".to_string(), bucket_count: 2, since_delta_id: patched.cursor_delta_id, since_file_id: patched.cursor_file_id, since_snapshot_id: patched.cursor_snapshot_id }).unwrap();
    assert!(apply_level_patch(&mut patched, &patch));
    let full = storage.query_folder_level(vol_id, r"C:\", range, 2).unwrap();
    assert_eq!(patched.series, full.series);
    assert_eq!(patched.direct_series, full.direct_series);
    assert_eq!(full.series.len(), 2);
    assert_eq!(full.series[0].path, r"C:\big.bin");
    assert_eq!(full.series[0].entry_kind, LevelEntryKind::DirectFile);
    assert_eq!(full.series[0].point_sizes, vec![50 * mib, 70 * mib, 70 * mib]);
    assert_eq!(full.series[1].path, r"C:\Work");
    assert_eq!(full.series[1].entry_kind, LevelEntryKind::Directory);
    let residual = full.direct_series.as_ref().unwrap();
    assert_eq!(residual.entry_kind, LevelEntryKind::OtherDirectFiles);
    assert_eq!(residual.net_delta_bytes, small_bytes);
}

#[test]
fn recovers_deleted_files_from_deleted_parent_dir_and_drops_series_to_zero() {
    let mut storage = Storage::open_in_memory().unwrap();
    let mib_c = (1_048_576 / 4096) as u32;
    let mib = 1_048_576u64;
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Apps".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "v158".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(100), parent_frn: Frn(11), name: "chrome.dll".to_string(), allocated_clusters: ClusterCount(300 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(101), parent_frn: Frn(11), name: "helper.dll".to_string(), allocated_clusters: ClusterCount(20 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let vol_id = storage.replace_baseline(&sample_volume(), &baseline, &sample_snapshot(0, 1000, 0, 0, SyncKind::Scheduled)).unwrap();
    let range = QueryRange::new(1000, 2000).unwrap();
    let mut patched = storage.query_folder_level(vol_id, r"C:\Apps\v158", range, 2).unwrap();
    assert!(patched.series.is_empty());
    storage.commit_sync_batch(&SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 9001,
        new_last_usn: 2000,
        sync_ts: 1500,
        upserted_frns: vec![],
        deleted_frns: vec![Frn(11), Frn(100), Frn(101)],
        folder_deltas: vec![
            FolderDelta { volume_id: vol_id, bucket_ts: 1500, tier: 0, dir_frn: Frn(11), path_hint: r"C:\Apps\v158".to_string(), delta_bytes: -(320 * mib as i64), moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
            FolderDelta { volume_id: vol_id, bucket_ts: 1500, tier: 0, dir_frn: Frn(10), path_hint: r"C:\Apps".to_string(), delta_bytes: -(320 * mib as i64), moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
        ],
        file_events: vec![
            FileEvent { volume_id: vol_id, bucket_ts: 1500, frn: Frn(100), parent_frn: Frn(11), file_name: "chrome.dll".to_string(), delta_bytes: -(300 * mib as i64), event_kind: FileEventKind::Delete, estimate_status: EstimateStatus::Exact },
            FileEvent { volume_id: vol_id, bucket_ts: 1500, frn: Frn(101), parent_frn: Frn(11), file_name: "helper.dll".to_string(), delta_bytes: -(20 * mib as i64), event_kind: FileEventKind::Delete, estimate_status: EstimateStatus::Exact },
        ],
        snapshot: sample_snapshot(vol_id, 1500, -(320 * mib as i64), 0, SyncKind::Live),
    }).unwrap();
    let apps = storage.query_folder_level(vol_id, r"C:\Apps", range, 2).unwrap();
    let v158 = apps.series.iter().find(|s| s.path == r"C:\Apps\v158").unwrap();
    assert_eq!(v158.entry_kind, LevelEntryKind::Directory);
    assert_eq!(v158.current_size_bytes, 0);
    assert_eq!(v158.point_sizes, vec![320 * mib, 0, 0]);
    assert!(is_deleted_level_entry(v158.current_size_bytes, v158.net_delta_bytes, v158.entry_kind));
    let full = storage.query_folder_level(vol_id, r"C:\Apps\v158", range, 2).unwrap();
    let chrome = full.series.iter().find(|s| s.path == r"C:\Apps\v158\chrome.dll").unwrap();
    assert_eq!(chrome.entry_kind, LevelEntryKind::DirectFile);
    assert_eq!(chrome.current_size_bytes, 0);
    assert_eq!(chrome.net_delta_bytes, -(300 * mib as i64));
    assert_eq!(chrome.point_sizes, vec![300 * mib, 0, 0]);
    assert!(is_deleted_level_entry(chrome.current_size_bytes, chrome.net_delta_bytes, chrome.entry_kind));
    let patch = storage.query_level_patch(vol_id, LevelPatchQuery { range, parent_path: r"C:\Apps\v158".to_string(), bucket_count: 2, since_delta_id: patched.cursor_delta_id, since_file_id: patched.cursor_file_id, since_snapshot_id: patched.cursor_snapshot_id }).unwrap();
    assert!(apply_level_patch(&mut patched, &patch));
    assert_eq!(patched.series, full.series);
}
