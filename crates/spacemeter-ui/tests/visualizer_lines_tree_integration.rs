use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    AppConfig, AppLanguage, ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder, QueryRange, RawUsnRecord,
    Result, RootCauseMatcher, Storage, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use spacemeter_ui::theme::{delta_color, ADDED_GREEN, REMOVED_RED};
use spacemeter_ui::{
    build_changed_depth_tree, build_plotted_series, group_hover_rows_alphabetical, resolve_root_cause_detail,
    InspectedTarget, LaunchOptions, LineAxisMode, Message, NamedPipeClient, ServiceClient, SpaceMeterApp,
    TreeSortMode, VisualizeMode,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::tempdir;

const GIB: u64 = 1_073_741_824;
const MIB: u64 = 1_048_576;

struct MultiDriveState {
    spaces: HashMap<String, VolumeSpaceInfo>,
    journals: HashMap<String, UsnJournalState>,
    baselines: HashMap<String, Vec<FrnEntry>>,
    usn_records: HashMap<String, Vec<RawUsnRecord>>,
    live_sizes: HashMap<(String, Frn), (u64, u16)>,
}

#[derive(Clone)]
struct MultiDriveBackend(Arc<Mutex<MultiDriveState>>);

impl VolumeBackend for MultiDriveBackend {
    fn query_space(&self, drive: &str) -> Result<VolumeSpaceInfo> {
        Ok(self.0.lock().unwrap().spaces[drive])
    }
    fn query_usn_journal(&self, drive: &str) -> Result<UsnJournalState> {
        Ok(self.0.lock().unwrap().journals[drive])
    }
    fn scan_baseline(&self, drive: &str) -> Result<Vec<FrnEntry>> {
        Ok(self.0.lock().unwrap().baselines[drive].clone())
    }
    fn read_usn_since(&self, drive: &str, _journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        let st = self.0.lock().unwrap();
        let recs = st.usn_records.get(drive).map(|v| v.iter().filter(|r| r.usn > start_usn).cloned().collect()).unwrap_or_default();
        Ok((recs, st.journals[drive].next_usn))
    }
    fn query_allocated_size(&self, drive: &str, frn: Frn) -> Result<Option<(u64, u16)>> {
        Ok(self.0.lock().unwrap().live_sizes.get(&(drive.to_string(), frn)).copied())
    }
}

struct ZeroIdle;
impl IdleDetector for ZeroIdle {
    fn idle_seconds(&self) -> u64 {
        0
    }
}

#[test]
fn multi_drive_depth_rollup_lines_tree_colors_and_click_root_cause_drawer_work_end_to_end() {
    assert_eq!(delta_color(1024), ADDED_GREEN);
    assert_eq!(delta_color(-1024), REMOVED_RED);
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("viz_e2e.db")).unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let c_base = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "dev".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(12), parent_frn: Frn(11), name: "AppData".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(13), parent_frn: Frn(12), name: "Local".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(14), parent_frn: Frn(13), name: "Docker".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(15), parent_frn: Frn(14), name: "wsl".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(16), parent_frn: Frn(15), name: "data".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(17), parent_frn: Frn(5), name: "UnchangedDir".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let d_base = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(20), parent_frn: Frn(5), name: "OldLogs".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(21), parent_frn: Frn(20), name: "trace.log".to_string(), allocated_clusters: ClusterCount((40 * MIB / 4096) as u32), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let mut spaces = HashMap::new();
    spaces.insert("C:".to_string(), VolumeSpaceInfo { total_bytes: 400 * GIB, free_bytes: 180 * GIB, cluster_size: 4096 });
    spaces.insert("D:".to_string(), VolumeSpaceInfo { total_bytes: 200 * GIB, free_bytes: 110 * GIB, cluster_size: 4096 });
    let mut journals = HashMap::new();
    journals.insert("C:".to_string(), UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 });
    journals.insert("D:".to_string(), UsnJournalState { journal_id: 2, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 });
    let mut baselines = HashMap::new();
    baselines.insert("C:".to_string(), c_base);
    baselines.insert("D:".to_string(), d_base);
    let backend = MultiDriveBackend(Arc::new(Mutex::new(MultiDriveState {
        spaces,
        journals,
        baselines,
        usn_records: HashMap::new(),
        live_sizes: HashMap::new(),
    })));
    let mut sched = MultiVolumeScheduler::new(backend.clone(), ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string(), "D:".to_string()]);
    sched.ensure_baselines(now - 1800).unwrap();
    {
        let mut st = backend.0.lock().unwrap();
        st.usn_records.insert("C:".to_string(), vec![RawUsnRecord { usn: 200, frn: Frn(101), parent_frn: Frn(16), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0, timestamp_unix: now - 300, file_name: "ext4.vhdx".to_string() }]);
        st.live_sizes.insert(("C:".to_string(), Frn(101)), (120 * MIB, 1));
        st.journals.get_mut("C:").unwrap().next_usn = 210;
        st.spaces.get_mut("C:").unwrap().free_bytes -= 120 * MIB;
        st.usn_records.insert("D:".to_string(), vec![RawUsnRecord { usn: 200, frn: Frn(21), parent_frn: Frn(20), reason: reasons::FILE_DELETE | reasons::CLOSE, file_attributes: 0, timestamp_unix: now - 200, file_name: "trace.log".to_string() }]);
        st.journals.get_mut("D:").unwrap().next_usn = 210;
        st.spaces.get_mut("D:").unwrap().free_bytes += 40 * MIB;
    }
    let runtime = Arc::new(ServiceRuntime::new(sched, dir.path().join("config.toml")));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterVizE2E_{}", std::process::id());
    let server = Arc::new(PipeServer::new(&pipe_name, Arc::new(AtomicBool::new(false))));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let handle = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let client = NamedPipeClient::new(&pipe_name);
    let _ = client.trigger_sync("C:", true).unwrap();
    let _ = client.trigger_sync("D:", true).unwrap();
    let range = QueryRange { start_ts: now - 3600, end_ts: now + 60 };
    let c_depth5 = client.query_folder_series("C:", range, 5, 12).unwrap();
    let c_depth10 = client.query_folder_series("C:", range, 10, 12).unwrap();
    let d_depth5 = client.query_folder_series("D:", range, 5, 12).unwrap();
    assert_eq!(c_depth5.series.len(), 1);
    assert_eq!(c_depth5.series[0].path, r"C:\Users\dev\AppData\Local\Docker");
    assert_eq!(c_depth5.series[0].net_delta_bytes, (120 * MIB) as i64);
    assert_eq!(c_depth10.series[0].path, r"C:\Users\dev\AppData\Local\Docker\wsl\data");
    assert_eq!(d_depth5.series.len(), 1);
    assert_eq!(d_depth5.series[0].path, r"D:\OldLogs");
    assert_eq!(d_depth5.series[0].net_delta_bytes, -((40 * MIB) as i64));
    let plotted_c = build_plotted_series(&c_depth5, LineAxisMode::Cumulative, "", &HashSet::new());
    assert_eq!(*plotted_c[0].values.last().unwrap(), (120 * MIB) as i64);
    let hover = group_hover_rows_alphabetical(&plotted_c, plotted_c[0].values.len() - 1, 1024);
    assert_eq!(hover.len(), 1);
    let c_interval = client.query_interval("C:", range, 200, 50).unwrap();
    let tree_depth5 = build_changed_depth_tree(&c_interval.top_folders, 5, "", &HashSet::new(), true, TreeSortMode::Alphabetical);
    assert!(tree_depth5.iter().all(|r| r.depth <= 5));
    assert!(!tree_depth5.iter().any(|r| r.path.contains("UnchangedDir")));
    let detail = resolve_root_cause_detail(
        &InspectedTarget::Folder { drive: "C:".to_string(), path: r"C:\Users\dev\AppData\Local\Docker".to_string() },
        Some(&c_interval),
        &RootCauseMatcher::builtin(),
        AppLanguage::Vi,
    );
    assert_eq!(detail.rule_id, "wsl_docker_vhdx");
    assert_eq!(detail.notable_files.len(), 1);
    assert_eq!(detail.notable_files[0].file_name, "ext4.vhdx");
    let (mut app, _) = SpaceMeterApp::boot(LaunchOptions { pipe_name: pipe_name.clone(), ..LaunchOptions::default() });
    app.apply_snapshot(client.fetch_snapshot());
    assert_eq!(app.visible_volumes().len(), 2);
    let _ = app.update(Message::SetMaxDepth(10));
    assert_eq!(app.max_depth, 10);
    let _ = app.update(Message::SetVisualizeMode(VisualizeMode::Tree));
    assert_eq!(app.viz_mode, VisualizeMode::Tree);
    let _ = app.update(Message::SelectInspectFolder { drive: "C:".to_string(), path: r"C:\Users\dev\AppData\Local\Docker".to_string() });
    assert!(app.inspected_target.is_some());
    server.signal_stop();
    let _ = handle.join();
}
