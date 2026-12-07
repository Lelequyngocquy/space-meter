use spacemeter_core::ipc::{IpcClient, IpcRequest, IpcResponse};
use spacemeter_core::{
    AppConfig, ClusterCount, EstimateStatus, Frn, FrnEntry, LevelPatchQuery, PathExcluder, QueryRange, RawUsnRecord,
    Result, RootCauseMatcher, Storage, SystemSettings, UsnJournalState, UserSettings, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

struct PipeTestBackend {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    baseline: Vec<FrnEntry>,
    live_sizes: Mutex<HashMap<Frn, (u64, u16)>>,
}

impl VolumeBackend for PipeTestBackend {
    fn query_space(&self, _drive_letter: &str) -> Result<VolumeSpaceInfo> {
        Ok(self.space)
    }

    fn query_usn_journal(&self, _drive_letter: &str) -> Result<UsnJournalState> {
        Ok(self.journal)
    }

    fn scan_baseline(&self, _drive_letter: &str) -> Result<Vec<FrnEntry>> {
        Ok(self.baseline.clone())
    }

    fn read_usn_since(&self, _drive_letter: &str, _journal_id: u64, _start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        Ok((Vec::new(), self.journal.next_usn))
    }

    fn query_allocated_size(&self, _drive_letter: &str, frn: Frn) -> Result<Option<(u64, u16)>> {
        Ok(self.live_sizes.lock().unwrap().get(&frn).copied())
    }
}

struct ZeroIdle;
impl IdleDetector for ZeroIdle {
    fn idle_seconds(&self) -> u64 {
        0
    }
}

#[test]
fn named_pipe_allows_user_queries_sync_confirm_and_blocks_non_admin_system_config() {
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("ipc_test.db")).unwrap();
    let config_path = dir.path().join("config.toml");
    let baseline = vec![FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: "".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }];
    let backend = PipeTestBackend {
        space: VolumeSpaceInfo { total_bytes: 500_000_000_000, free_bytes: 200_000_000_000, cluster_size: 4096 },
        journal: UsnJournalState { journal_id: 42, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        baseline,
        live_sizes: Mutex::new(HashMap::new()),
    };
    let mut scheduler = MultiVolumeScheduler::new(backend, ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    scheduler.ensure_baselines(1000).unwrap();
    let runtime = Arc::new(ServiceRuntime::new(scheduler, config_path));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterTestPipe_{}", std::process::id());
    let stop_flag = Arc::new(AtomicBool::new(false));
    let server = Arc::new(PipeServer::new(pipe_name.clone(), stop_flag));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let handle = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let pong = IpcClient::send_oneshot(&pipe_name, &IpcRequest::Ping).unwrap();
    assert!(matches!(pong, IpcResponse::Pong { .. }));
    {
        let _initial_busy = runtime.scheduler.lock().unwrap();
        let initial_status = IpcClient::send_oneshot(&pipe_name, &IpcRequest::GetStatus).unwrap();
        assert!(matches!(initial_status, IpcResponse::Status(s) if s.volumes.is_empty()));
    }
    let status = IpcClient::send_oneshot(&pipe_name, &IpcRequest::GetStatus).unwrap();
    assert!(matches!(status, IpcResponse::Status(s) if s.volumes.len() == 1 && s.volumes[0].drive_letter == "C:"));
    let sync = IpcClient::send_oneshot(&pipe_name, &IpcRequest::TriggerSync { drive: "C:".to_string(), exact: false }).unwrap();
    assert!(matches!(sync, IpcResponse::SyncDone(_)));
    let confirm = IpcClient::send_oneshot(&pipe_name, &IpcRequest::TriggerConfirm { drive: "C:".to_string(), path: None }).unwrap();
    assert!(matches!(confirm, IpcResponse::ConfirmDone(_)));
    let query = IpcClient::send_oneshot(&pipe_name, &IpcRequest::QueryInterval { drive: "C:".to_string(), range: QueryRange::new(0, 2_000_000_000).unwrap(), folder_limit: 10, file_limit: 10 }).unwrap();
    assert!(matches!(query, IpcResponse::Interval(_)));
    let lvl = IpcClient::send_oneshot(&pipe_name, &IpcRequest::QueryFolderLevel { drive: "C:".to_string(), parent_path: r"C:\".to_string(), range: QueryRange::new(0, 2_000_000_000).unwrap(), bucket_count: 4 }).unwrap();
    assert!(matches!(lvl, IpcResponse::FolderLevel(ref r) if r.parent_path == r"C:\" && r.depth == 0));
    let lvl_patch = IpcClient::send_oneshot(&pipe_name, &IpcRequest::QueryLevelPatch {
        drive: "C:".to_string(),
        query: LevelPatchQuery { range: QueryRange::new(0, 2_000_000_000).unwrap(), parent_path: r"C:\".to_string(), bucket_count: 4, since_delta_id: 0, since_file_id: 0, since_snapshot_id: 0 },
    }).unwrap();
    assert!(matches!(lvl_patch, IpcResponse::LevelPatch(ref p) if !p.requires_full_reload));
    let add_ignore = IpcClient::send_oneshot(&pipe_name, &IpcRequest::AddIgnoreRule { pattern: r"C:\Steam".to_string(), ttl_secs: Some(3600) }).unwrap();
    assert_eq!(add_ignore, IpcResponse::Ok);
    let upd_user = IpcClient::send_oneshot(&pipe_name, &IpcRequest::UpdateUserConfig { settings: UserSettings { sync_interval_secs: 1800, ..UserSettings::default() } }).unwrap();
    assert_eq!(upd_user, IpcResponse::Ok);
    let upd_sys = IpcClient::send_oneshot(&pipe_name, &IpcRequest::UpdateSystemConfig { settings: SystemSettings::default() }).unwrap();
    let denied_on_non_admin = runtime.handle_request(IpcRequest::UpdateSystemConfig { settings: SystemSettings::default() }, false);
    assert!(matches!(denied_on_non_admin, IpcResponse::AccessDenied(_)));
    assert!(matches!(upd_sys, IpcResponse::AccessDenied(_) | IpcResponse::Ok));
    let allowed_on_admin = runtime.handle_request(IpcRequest::UpdateSystemConfig { settings: SystemSettings::default() }, true);
    assert_eq!(allowed_on_admin, IpcResponse::Ok);
    {
        let _busy_guard = runtime.scheduler.lock().unwrap();
        let busy_status = IpcClient::send_oneshot(&pipe_name, &IpcRequest::GetStatus).unwrap();
        assert!(matches!(busy_status, IpcResponse::Status(s) if s.volumes.len() == 1 && s.volumes[0].drive_letter == "C:"));
        let busy_cfg = IpcClient::send_oneshot(&pipe_name, &IpcRequest::GetConfig).unwrap();
        assert!(matches!(busy_cfg, IpcResponse::Config(_)));
        let busy_level = IpcClient::send_oneshot(&pipe_name, &IpcRequest::QueryFolderLevel { drive: "C:".to_string(), parent_path: r"C:\".to_string(), range: QueryRange::new(0, 2_000_000_000).unwrap(), bucket_count: 4 }).unwrap();
        assert!(matches!(busy_level, IpcResponse::FolderLevel(ref r) if r.parent_path == r"C:\" && r.depth == 0));
        let busy_interval = IpcClient::send_oneshot(&pipe_name, &IpcRequest::QueryInterval { drive: "C:".to_string(), range: QueryRange::new(0, 2_000_000_000).unwrap(), folder_limit: 10, file_limit: 10 }).unwrap();
        assert!(matches!(busy_interval, IpcResponse::Interval(_)));
        let busy_timeline = IpcClient::send_oneshot(&pipe_name, &IpcRequest::QueryTimeline { drive: "C:".to_string(), range: QueryRange::new(0, 2_000_000_000).unwrap(), bucket_count: 8 }).unwrap();
        assert!(matches!(busy_timeline, IpcResponse::Timeline(_)));
        let busy_patch = IpcClient::send_oneshot(&pipe_name, &IpcRequest::QueryLevelPatch {
            drive: "C:".to_string(),
            query: LevelPatchQuery { range: QueryRange::new(0, 2_000_000_000).unwrap(), parent_path: r"C:\".to_string(), bucket_count: 4, since_delta_id: 0, since_file_id: 0, since_snapshot_id: 0 },
        }).unwrap();
        assert!(matches!(busy_patch, IpcResponse::LevelPatch(_)));
        let busy_ignores = IpcClient::send_oneshot(&pipe_name, &IpcRequest::ListIgnoreRules).unwrap();
        assert!(matches!(busy_ignores, IpcResponse::IgnoreRules(ref rules) if rules.len() == 1));
    }
    server.signal_stop();
    handle.join().unwrap();
}
