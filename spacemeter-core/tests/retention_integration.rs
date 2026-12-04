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
    let snap = VolumeSnapshot { volume_id: 0, ts: now_ts - 100 * 86_400, total_bytes: 500_000_000_000, free_bytes: 300_000_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled };
    storage.replace_baseline(&vol, &[], &snap).unwrap()
}

#[test]
fn tiered_rollup_conserves_deltas_across_90_days_and_expires_older() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("rollup.db")).unwrap();
    let now_ts = 1_800_000_000i64 - (1_800_000_000i64 % 86_400) + 43_200;
    let vol_id = seed_volume(&mut storage, now_ts);
    let mut folders = Vec::new();
    let mut files = Vec::new();
    let day = 86_400i64;
    for offset_days in [0i64, 3, 20, 95] {
        let base_ts = now_ts - offset_days * day;
        for step in 0..6i64 {
            let bkt = base_ts - step * 600;
            folders.push(FolderDelta { volume_id: vol_id, bucket_ts: bkt, tier: 0, dir_frn: Frn(10), path_hint: r"C:\Work".to_string(), delta_bytes: 1_000_000, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None });
        }
        files.push(FileEvent { volume_id: vol_id, bucket_ts: base_ts, frn: Frn(200 + offset_days as u64), parent_frn: Frn(10), file_name: format!("small_{offset_days}.tmp"), delta_bytes: 8_192, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact });
        files.push(FileEvent { volume_id: vol_id, bucket_ts: base_ts, frn: Frn(300 + offset_days as u64), parent_frn: Frn(10), file_name: format!("big_{offset_days}.iso"), delta_bytes: 5 * 1_048_576, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact });
    }
    let batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 1,
        new_last_usn: 500,
        sync_ts: now_ts,
        upserted_frns: vec![],
        deleted_frns: vec![],
        folder_deltas: folders,
        file_events: files,
        snapshot: VolumeSnapshot { volume_id: vol_id, ts: now_ts, total_bytes: 500_000_000_000, free_bytes: 299_000_000_000, tracked_delta_bytes: 24_000_000, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled },
    };
    storage.commit_sync_batch(&batch).unwrap();
    let valid_range = QueryRange::new(now_ts - 89 * day, now_ts + 3600).unwrap();
    let before = storage.query_interval(vol_id, valid_range, 10, 20).unwrap();
    assert_eq!(before.top_folders[0].delta_bytes, 18_000_000);
    let policy = RetentionPolicy::default();
    let report = apply_retention(&mut storage, now_ts, &policy).unwrap();
    assert!(report.tier0_rolled_rows >= 12);
    assert!(report.tier1_rolled_rows >= 1);
    assert!(report.expired_folder_rows >= 1);
    assert!(report.pruned_file_events >= 3);
    let after = storage.query_interval(vol_id, valid_range, 10, 20).unwrap();
    assert_eq!(after.top_folders[0].delta_bytes, 18_000_000);
    let old_range = QueryRange::new(now_ts - 100 * day, now_ts - 91 * day).unwrap();
    let expired_check = storage.query_interval(vol_id, old_range, 10, 10).unwrap();
    assert!(expired_check.top_folders.is_empty());
    let _ = ClusterCount(0);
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
