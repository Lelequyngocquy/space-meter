use spacemeter_core::{
    ClusterCount, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, Storage, SyncCommitBatch,
    SyncKind, VolumeInfo, VolumeSnapshot,
};
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn seed_sample_db(db_path: &Path) {
    let mut storage = Storage::open(db_path).unwrap();
    let vol = VolumeInfo {
        volume_id: 0,
        drive_letter: "C:".to_string(),
        volume_guid: "guid-cli-test".to_string(),
        journal_id: 55,
        last_usn: 100,
        cluster_size: 4096,
        enabled: true,
        last_sync_ts: 1000,
    };
    let entries = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: "".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Projects".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "node_modules".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(12), parent_frn: Frn(11), name: "bundle.js".to_string(), allocated_clusters: ClusterCount(512), is_dir: false, estimate_status: EstimateStatus::Estimated, hardlink_count: 1 },
    ];
    let init_snap = VolumeSnapshot { volume_id: 0, ts: 1000, total_bytes: 500_000_000_000, free_bytes: 200_000_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled };
    let vol_id = storage.replace_baseline(&vol, &entries, &init_snap).unwrap();
    assert_eq!(storage.find_dir_frn_by_path(vol_id, "C:", r"C:\Projects\node_modules").unwrap(), Some(Frn(11)));
    let batch = SyncCommitBatch {
        volume_id: vol_id,
        journal_id: 55,
        new_last_usn: 900,
        sync_ts: 2000,
        upserted_frns: vec![],
        deleted_frns: vec![],
        folder_deltas: vec![
            FolderDelta { volume_id: vol_id, bucket_ts: 2000, tier: 0, dir_frn: Frn(11), path_hint: r"C:\Projects\node_modules".to_string(), delta_bytes: 50 * 1_048_576, moved_bytes: 10 * 1_048_576, estimate_status: EstimateStatus::Estimated, root_cause_id: None },
        ],
        file_events: vec![
            FileEvent { volume_id: vol_id, bucket_ts: 2000, frn: Frn(12), parent_frn: Frn(11), file_name: "ext4.vhdx".to_string(), delta_bytes: 50 * 1_048_576, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Estimated },
        ],
        snapshot: VolumeSnapshot { volume_id: vol_id, ts: 2000, total_bytes: 500_000_000_000, free_bytes: 199_900_000_000, tracked_delta_bytes: 50 * 1_048_576, hidden_delta_bytes: 4 * 1_048_576, sync_kind: SyncKind::Live },
    };
    storage.commit_sync_batch(&batch).unwrap();
}

#[test]
fn cli_status_query_and_drives_support_table_and_json_modes() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("cli_test.db");
    seed_sample_db(&db_path);
    let bin = env!("CARGO_BIN_EXE_spacemeter-cli");
    let drives_out = Command::new(bin).args(["drives", "--json"]).output().unwrap();
    assert!(drives_out.status.success());
    let drives_json: serde_json::Value = serde_json::from_slice(&drives_out.stdout).unwrap();
    assert!(drives_json.is_array() && !drives_json.as_array().unwrap().is_empty());
    let status_out = Command::new(bin).args(["--db", db_path.to_str().unwrap(), "status", "--json"]).output().unwrap();
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["volumes"][0]["drive"], "C:");
    assert_eq!(status_json["volumes"][0]["estimated_entries"], 1);
    let query_text = Command::new(bin).args(["--db", db_path.to_str().unwrap(), "query", "--drive", "C:", "--from", "1500", "--to", "2500"]).output().unwrap();
    assert!(query_text.status.success());
    let stdout = String::from_utf8_lossy(&query_text.stdout);
    assert!(stdout.contains("[~Est]"));
    assert!(stdout.contains("[~Est,Moved]"));
    assert!(stdout.contains(r"C:\Projects\node_modules"));
    assert!(stdout.contains("ext4.vhdx"));
    assert!(stdout.contains("Hidden/OS Delta"));
    let query_json_out = Command::new(bin).args(["--db", db_path.to_str().unwrap(), "query", "--drive", "C:", "--from", "1500", "--to", "2500", "--json"]).output().unwrap();
    assert!(query_json_out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&query_json_out.stdout).unwrap();
    assert_eq!(report["has_estimated"], true);
    assert_eq!(report["top_folders"][0]["delta_bytes"], 50 * 1_048_576);
}
