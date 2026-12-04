use spacemeter_core::{
    apply_series_patch, derive_interval_report, selection_index_range, truncate_path_to_depth, ClusterCount,
    EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, QueryRange, SeriesPatchQuery, Storage,
    SyncCommitBatch, SyncKind, VolumeInfo, VolumeSnapshot,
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
    assert_eq!(cache, -4000);
    assert_eq!(page_size, 4096);
    assert!(storage.db_size_bytes().unwrap() > 0);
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
    let series_report = storage.query_folder_series(vol_id, chart_range, 5, 4).unwrap();
    assert_eq!(series_report.point_timestamps, vec![1000, 1900, 2800, 3700, 4600]);
    let docker = series_report.series.iter().find(|s| s.path == r"C:\Docker\wsl").unwrap();
    let old_patch = series_report.series.iter().find(|s| s.path == r"C:\OldPatch").unwrap();
    let mib = 1_048_576u64;
    assert_eq!(docker.point_sizes, vec![32 * mib, 32 * mib, 44 * mib, 44 * mib, 44 * mib]);
    assert_eq!(old_patch.point_sizes, vec![16 * mib, 16 * mib, 16 * mib, 16 * mib, 0]);
    assert_eq!(selection_index_range(&series_report.point_timestamps, 2, 2), None);
    for x1 in 0..4 {
        for x2 in (x1 + 1)..=4 {
            let sub_range = selection_index_range(&series_report.point_timestamps, x1, x2).unwrap();
            let interval = storage.query_interval(vol_id, sub_range, 50, 20).unwrap();
            let derived = derive_interval_report(&series_report, x1, x2).unwrap();
            assert_eq!(derived.range, interval.range);
            assert_eq!(derived.tracked_delta_bytes, interval.tracked_delta_bytes);
            assert_eq!(derived.total_added_bytes, interval.total_added_bytes);
            assert_eq!(derived.total_removed_bytes, interval.total_removed_bytes);
            assert_eq!(derived.top_folders.len(), interval.top_folders.len());
            for s in &series_report.series {
                let expected = s.point_sizes[x2] as i64 - s.point_sizes[x1] as i64;
                let actual: i64 = interval
                    .top_folders
                    .iter()
                    .filter(|f| truncate_path_to_depth(&f.path_hint, 5) == s.path)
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
    let mut patched = storage.query_folder_series(vol_id, chart_range, 10, 4).unwrap();
    let noop_patch = storage.query_series_patch(vol_id, SeriesPatchQuery { range: chart_range, max_depth: 10, bucket_count: 4, since_delta_id: patched.cursor_delta_id, since_file_id: patched.cursor_file_id, since_snapshot_id: patched.cursor_snapshot_id }).unwrap();
    assert!(noop_patch.is_empty());
    assert!(!apply_series_patch(&mut patched, &noop_patch));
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
    let patch = storage.query_series_patch(vol_id, SeriesPatchQuery { range: chart_range, max_depth: 10, bucket_count: 4, since_delta_id: patched.cursor_delta_id, since_file_id: patched.cursor_file_id, since_snapshot_id: patched.cursor_snapshot_id }).unwrap();
    assert!(!patch.requires_full_reload && !patch.is_empty());
    assert!(apply_series_patch(&mut patched, &patch));
    let full = storage.query_folder_series(vol_id, chart_range, 10, 4).unwrap();
    assert_eq!(patched.series[0].point_sizes, full.series[0].point_sizes);
    assert_eq!(patched.all_folders[0].point_sizes, full.all_folders[0].point_sizes);
    assert_eq!(patched.tracked_delta_bytes, full.tracked_delta_bytes);
    assert_eq!(derive_interval_report(&patched, 0, 4).unwrap().tracked_delta_bytes, derive_interval_report(&full, 0, 4).unwrap().tracked_delta_bytes);
}
