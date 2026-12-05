use spacemeter_core::{
    AggregatedFolderDelta, AppConfig, AppLanguage, ClusterCount, EstimateStatus, FileEventKind, Frn, FrnEntry,
    IntervalReport, LevelEntryKind, PathExcluder, QueryRange, RawUsnRecord, Result, RootCauseMatcher, Storage,
    UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use spacemeter_ui::theme::{GROWTH_RED, REDUCTION_GREEN};
use spacemeter_ui::{
    build_explorer_args, file_event_badge, folder_ignore_pattern, resolve_root_cause_detail, InspectedTarget,
    LaunchOptions, Message, NamedPipeClient, ServiceClient, SpaceMeterApp,
};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

struct ZeroIdle;
impl IdleDetector for ZeroIdle {
    fn idle_seconds(&self) -> u64 {
        0
    }
}

struct StaticBackend;
impl VolumeBackend for StaticBackend {
    fn query_space(&self, _drive_letter: &str) -> Result<VolumeSpaceInfo> {
        Ok(VolumeSpaceInfo { total_bytes: 250 * 1_073_741_824, free_bytes: 120 * 1_073_741_824, cluster_size: 4096 })
    }
    fn query_usn_journal(&self, _drive_letter: &str) -> Result<UsnJournalState> {
        Ok(UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 10, lowest_valid_usn: 0 })
    }
    fn scan_baseline(&self, _drive_letter: &str) -> Result<Vec<FrnEntry>> {
        Ok(vec![FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }])
    }
    fn read_usn_since(&self, _drive_letter: &str, _journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        Ok((Vec::new(), start_usn))
    }
    fn query_allocated_size(&self, _drive_letter: &str, _frn: Frn) -> Result<Option<(u64, u16)>> {
        Ok(None)
    }
}

#[test]
fn root_cause_view_groups_bilingual_cards_and_executes_safe_readonly_actions() {
    let dir = tempdir().unwrap();
    let sample_file = dir.path().join("ext4.vhdx");
    std::fs::write(&sample_file, b"readonly").unwrap();
    assert_eq!(build_explorer_args(sample_file.to_str().unwrap()), vec![format!("/select,{}", sample_file.display())]);
    assert_eq!(build_explorer_args(dir.path().to_str().unwrap()), vec![dir.path().to_string_lossy().to_string()]);
    assert!(sample_file.exists());
    let storage = Storage::open(dir.path().join("rc_view.db")).unwrap();
    let mut sched = MultiVolumeScheduler::new(StaticBackend, ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    sched.ensure_baselines(1000).unwrap();
    let runtime = Arc::new(ServiceRuntime::new(sched, dir.path().join("config.toml")));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterRootCauseUi_{}", std::process::id());
    let server = Arc::new(PipeServer::new(&pipe_name, Arc::new(AtomicBool::new(false))));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let handle = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let client = NamedPipeClient::new(&pipe_name);
    let pattern = folder_ignore_pattern(r"D:\Workspace\target");
    client.add_ignore_rule(pattern.clone(), None).unwrap();
    let snap = client.fetch_snapshot().unwrap();
    assert!(snap.ignore_rules.iter().any(|r| r.pattern == pattern));
    let report = IntervalReport {
        volume_id: 1,
        range: QueryRange { start_ts: 1000, end_ts: 4600 },
        top_folders: vec![
            AggregatedFolderDelta { dir_frn: Frn(20), path_hint: r"C:\Users\dev\AppData\Local\NVIDIA\DXCache".to_string(), delta_bytes: 900_000_000, moved_bytes: 0, current_size_bytes: 2_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("gpu_shader_cache".to_string()), entry_kind: LevelEntryKind::Directory },
            AggregatedFolderDelta { dir_frn: Frn(21), path_hint: r"C:\Windows\SoftwareDistribution\Download".to_string(), delta_bytes: 1_800_000_000, moved_bytes: 0, current_size_bytes: 3_200_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::Directory },
        ],
        top_files: Vec::new(),
        tracked_delta_bytes: 2_700_000_000,
        hidden_delta_bytes: 400_000_000,
        total_added_bytes: 2_700_000_000,
        total_removed_bytes: 0,
        monitored_events: 2,
        resync_gaps: Vec::new(),
        has_estimated: false,
    };
    let matcher = RootCauseMatcher::builtin();
    assert_eq!(file_event_badge(FileEventKind::Create), ("GROW", GROWTH_RED));
    assert_eq!(file_event_badge(FileEventKind::Delete), ("FREE", REDUCTION_GREEN));
    let (mut app, _) = SpaceMeterApp::boot(LaunchOptions { pipe_name: pipe_name.clone(), ..LaunchOptions::default() });
    app.apply_snapshot(Ok(snap));
    let _ = app.update(Message::IntervalLoaded(Ok(report.clone())));
    let _ = app.update(Message::SelectInspectFolder { drive: "C:".to_string(), path: r"C:\Windows\SoftwareDistribution\Download".to_string() });
    assert_eq!(app.inspected_target, Some(InspectedTarget::Folder { drive: "C:".to_string(), path: r"C:\Windows\SoftwareDistribution\Download".to_string() }));
    let detail_vi = resolve_root_cause_detail(app.inspected_target.as_ref().unwrap(), Some(&report), None, &matcher, AppLanguage::Vi);
    let detail_en = resolve_root_cause_detail(app.inspected_target.as_ref().unwrap(), Some(&report), None, &matcher, AppLanguage::En);
    assert_eq!(detail_vi.rule_id, "windows_update");
    assert_eq!(detail_vi.net_delta_bytes, 1_800_000_000);
    assert_ne!(detail_vi.title, detail_en.title);
    assert_ne!(detail_vi.safe_hint, detail_en.safe_hint);
    let _ = app.update(Message::CloseInspectDrawer);
    assert!(app.inspected_target.is_none());
    server.signal_stop();
    let _ = handle.join();
}
