use spacemeter_core::{
    apply_retention, ClusterCount, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, QueryRange,
    RetentionPolicy, Storage, SyncCommitBatch, SyncKind, VolumeInfo, VolumeSnapshot,
};
use tempfile::tempdir;

fn seed_volume(storage: &mut Storage, now_ts: i64) -> i64 {
    let vol = VolumeInfo {
        volume_id: 0,
        drive_letter: "C:".to_string(),
        volume_guid: "guid-ret".to_string(),
        journal_id: 1,
        last_usn: 100,
        cluster_size: 4096,
        enabled: true,
        last_sync_ts: now_ts,
    };
    let snap = VolumeSnapshot { volume_id: 0, ts: now_ts - 400 * 86_400, total_bytes: 500_000_000_000, free_bytes: 300_000_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled };
    storage.replace_baseline(&vol, &[], &snap).unwrap()
}

#[test]
fn tiered_rollup_packs_365_days_conserves_deltas_reconstructs_curve_and_expires_older() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("rollup_365d.db")).unwrap();
    let now_ts = 1_800_000_000i64 - (1_800_000_000i64 % 86_400) + 43_200;
    let day = 86_400i64;
    let mib_c = (1_048_576 / 4096) as u32;
    let vol = VolumeInfo { volume_id: 0, drive_letter: "C:".to_string(), volume_guid: "guid-365".to_string(), journal_id: 1, last_usn: 100, cluster_size: 4096, enabled: true, last_sync_ts: now_ts };
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Work".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(100), parent_frn: Frn(10), name: "proj.dat".to_string(), allocated_clusters: ClusterCount(100 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let snap0 = VolumeSnapshot { volume_id: 0, ts: now_ts - 400 * day, total_bytes: 500_000_000_000, free_bytes: 300_000_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled };
    let vol_id = storage.replace_baseline(&vol, &baseline, &snap0).unwrap();
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for offset_days in [0i64, 3, 20, 200, 380] {
        let base_ts = now_ts - offset_days * day;
        let path = if offset_days == 380 { r"C:\ExpiredAncientDir" } else { r"C:\Work" };
        let dir_frn = if offset_days == 380 { Frn(99) } else { Frn(10) };
        for step in 0..6i64 {
            let bkt = base_ts - step * 600;
            folders.push(FolderDelta { volume_id: vol_id, bucket_ts: bkt, tier: 0, dir_frn, path_hint: path.to_string(), delta_bytes: 1_048_576, moved_bytes: 0, estimate_status: if offset_days == 20 { EstimateStatus::Estimated } else { EstimateStatus::Exact }, root_cause_id: Some("build_artifacts".to_string()) });
        }
        files.push(FileEvent { volume_id: vol_id, bucket_ts: base_ts, frn: Frn(200 + offset_days as u64), parent_frn: dir_frn, file_name: format!("small_{offset_days}.tmp"), delta_bytes: 8_192, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact });
        files.push(FileEvent { volume_id: vol_id, bucket_ts: base_ts, frn: Frn(300 + offset_days as u64), parent_frn: dir_frn, file_name: format!("med_{offset_days}.iso"), delta_bytes: 5 * 1_048_576, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact });
        files.push(FileEvent { volume_id: vol_id, bucket_ts: base_ts, frn: Frn(400 + offset_days as u64), parent_frn: dir_frn, file_name: format!("huge_{offset_days}.iso"), delta_bytes: 60 * 1_048_576, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact });
    }
    let batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 1,
        new_last_usn: 500,
        sync_ts: now_ts,
        upserted_frns: vec![FrnEntry { frn: Frn(501), parent_frn: Frn(10), name: "hot.tmp".to_string(), allocated_clusters: ClusterCount(4), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
        deleted_frns: vec![],
        folder_deltas: folders,
        file_events: files,
        snapshot: VolumeSnapshot { volume_id: vol_id, ts: now_ts, total_bytes: 500_000_000_000, free_bytes: 299_000_000_000, tracked_delta_bytes: 24 * 1_048_576, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled },
    };
    storage.commit_sync_batch(&batch).unwrap();
    let valid_range = QueryRange::new(now_ts - 364 * day, now_ts + 3600).unwrap();
    let before = storage.query_interval(vol_id, valid_range, 10, 20).unwrap();
    assert_eq!(before.top_folders[0].delta_bytes, 24 * 1_048_576);
    let policy = RetentionPolicy::default();
    let report = apply_retention(&mut storage, now_ts, &policy).unwrap();
    assert!(report.flushed_hot_frns >= 1, "retention must flush exact frn_hot_buffer rows");
    assert!(report.tier0_rolled_rows >= 18);
    assert!(report.tier1_rolled_rows >= 2);
    assert!(report.tier2_packed_blocks >= 1, "7-30d rows must pack into Tier 2 blocks");
    assert!(report.tier3_packed_blocks >= 1, "30-365d rows must pack into Tier 3 blocks");
    assert!(report.expired_folder_rows >= 6);
    assert!(report.pruned_path_dict >= 1, "expired >365d path must be GC'd from path_dict");
    assert!(report.pruned_file_events >= 6);
    let after = storage.query_interval(vol_id, valid_range, 10, 20).unwrap();
    assert_eq!(after.top_folders.len(), 1);
    assert_eq!(after.top_folders[0].delta_bytes, 24 * 1_048_576);
    assert_eq!(after.top_folders[0].root_cause_id.as_deref(), Some("build_artifacts"));
    assert!(after.has_estimated, "packed block must retain estimated flag until confirmed");
    storage.commit_confirmation(vol_id, &[], &[], None, &[], None).unwrap();
    let after_confirm = storage.query_interval(vol_id, valid_range, 10, 20).unwrap();
    assert!(!after_confirm.has_estimated, "commit_confirmation must clear estimated bits in packed blocks");
    let old_range = QueryRange::new(now_ts - 390 * day, now_ts - 366 * day).unwrap();
    assert!(storage.query_interval(vol_id, old_range, 10, 10).unwrap().top_folders.is_empty());
    let tl = storage.query_timeline(vol_id, valid_range, 52).unwrap();
    let tl_sum: i64 = tl.iter().map(|b| b.growth_bytes).sum();
    assert_eq!(tl_sum, 24 * 1_048_576);
    let lvl365 = storage.query_folder_level(vol_id, r"C:\", QueryRange::new(now_ts - 365 * day, now_ts).unwrap(), 52).unwrap();
    let work_series = lvl365.series.iter().find(|s| s.path == r"C:\Work").unwrap();
    assert_eq!(work_series.net_delta_bytes, 24 * 1_048_576);
    assert_eq!(work_series.point_sizes[0], (100 - 24) * 1_048_576 + 4 * 4096);
    assert_eq!(*work_series.point_sizes.last().unwrap(), 100 * 1_048_576 + 4 * 4096);
    let past_window = QueryRange::new(now_ts - 220 * day, now_ts - 180 * day).unwrap();
    let lvl_past = storage.query_folder_level(vol_id, r"C:\", past_window, 10).unwrap();
    let work_past = lvl_past.series.iter().find(|s| s.path == r"C:\Work").unwrap();
    assert_eq!(work_past.net_delta_bytes, 6 * 1_048_576);
    assert_eq!(*work_past.point_sizes.last().unwrap(), (100 - 18) * 1_048_576 + 4 * 4096, "post-window packed+hot deltas must reconstruct exact historical size");
}

#[test]
fn enforces_hard_db_size_cap_by_compacting_oldest_history() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("cap.db")).unwrap();
    let now_ts = 1_800_000_000i64;
    let vol_id = seed_volume(&mut storage, now_ts);
    let mut folders = Vec::with_capacity(25_000);
    for i in 0..25_000i64 {
        folders.push(FolderDelta { volume_id: vol_id, bucket_ts: now_ts - 1000 - i, tier: 0, dir_frn: Frn(100 + (i as u64 % 500)), path_hint: format!(r"C:\Deep\Nested\History\Path\Bucket_{i:06}"), delta_bytes: 4096, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None });
    }
    let batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 1,
        new_last_usn: 900,
        sync_ts: now_ts,
        upserted_frns: vec![],
        deleted_frns: vec![],
        folder_deltas: folders,
        file_events: vec![],
        snapshot: VolumeSnapshot { volume_id: vol_id, ts: now_ts, total_bytes: 500_000_000_000, free_bytes: 299_000_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled },
    };
    storage.commit_sync_batch(&batch).unwrap();
    let initial_size = storage.db_size_bytes().unwrap();
    assert!(initial_size > 1_000_000, "expected >1 MiB DB before cap test, got {initial_size}");
    let policy = RetentionPolicy { max_db_bytes: 512 * 1024, ..RetentionPolicy::default() };
    let report = apply_retention(&mut storage, now_ts, &policy).unwrap();
    assert!(report.cap_pruned_rows > 0);
    assert!(report.db_size_after <= policy.max_db_bytes, "expected DB <= {} bytes, got {}", policy.max_db_bytes, report.db_size_after);
}

#[test]
fn preserves_history_when_static_frn_baseline_exceeds_max_db_bytes() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("baseline_big.db")).unwrap();
    let now_ts = 1_800_000_000i64;
    let vol = VolumeInfo { volume_id: 0, drive_letter: "C:".to_string(), volume_guid: "guid-big".to_string(), journal_id: 1, last_usn: 100, cluster_size: 4096, enabled: true, last_sync_ts: now_ts };
    let mut baseline = vec![FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }];
    for i in 10..6_010u64 {
        baseline.push(FrnEntry { frn: Frn(i), parent_frn: Frn(5), name: format!("dir_{i:05}"), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 });
    }
    let snap = VolumeSnapshot { volume_id: 0, ts: now_ts - 7200, total_bytes: 500_000_000_000, free_bytes: 300_000_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled };
    let vol_id = storage.replace_baseline(&vol, &baseline, &snap).unwrap();
    let batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 1,
        new_last_usn: 200,
        sync_ts: now_ts - 3600,
        upserted_frns: vec![],
        deleted_frns: vec![],
        folder_deltas: vec![FolderDelta { volume_id: vol_id, bucket_ts: now_ts - 3600, tier: 0, dir_frn: Frn(10), path_hint: r"C:\dir_00010".to_string(), delta_bytes: 16 * 1_048_576, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None }],
        file_events: vec![FileEvent { volume_id: vol_id, bucket_ts: now_ts - 3600, frn: Frn(99_999), parent_frn: Frn(10), file_name: "keep_me.iso".to_string(), delta_bytes: 16 * 1_048_576, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact }],
        snapshot: VolumeSnapshot { volume_id: vol_id, ts: now_ts - 3600, total_bytes: 500_000_000_000, free_bytes: 299_000_000_000, tracked_delta_bytes: 16 * 1_048_576, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled },
    };
    storage.commit_sync_batch(&batch).unwrap();
    assert!(storage.db_size_bytes().unwrap() > 256 * 1024);
    let policy = RetentionPolicy { max_db_bytes: 256 * 1024, ..RetentionPolicy::default() };
    let report = apply_retention(&mut storage, now_ts, &policy).unwrap();
    assert_eq!(report.cap_pruned_rows, 0, "large static FRN baseline must never wipe history tables");
    let preserved = storage.query_interval(vol_id, QueryRange::new(now_ts - 86_400, now_ts).unwrap(), 10, 10).unwrap();
    assert_eq!(preserved.top_folders.len(), 1);
    assert_eq!(preserved.top_folders[0].delta_bytes, 16 * 1_048_576);
    assert_eq!(preserved.top_files.len(), 1);
}
