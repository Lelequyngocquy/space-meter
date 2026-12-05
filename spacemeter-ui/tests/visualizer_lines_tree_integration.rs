use iced::{Point, Rectangle, Size};
use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    derive_level_interval_report, selection_index_range, AppConfig, AppLanguage, ClusterCount, EstimateStatus, Frn,
    FrnEntry, LevelPatchQuery, PathExcluder, QueryRange, RawUsnRecord, Result, RootCauseMatcher, Storage,
    UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use spacemeter_ui::theme::{delta_color, GROWTH_RED, REDUCTION_GREEN};
use spacemeter_ui::{
    build_level_rows, build_treemap_items, compute_positive_y_ceiling, compute_treemap_layout,
    resolve_root_cause_detail, IndexSelection, InspectedTarget, LaunchOptions, LevelBuildConfig, Message,
    NamedPipeClient, ServiceClient, SpaceMeterApp, TimelinePreset, TreeSortMode,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::tempdir;

const GIB: u64 = 1_073_741_824;
const MIB: u64 = 1_048_576;

struct DashboardState {
    spaces: HashMap<String, VolumeSpaceInfo>,
    journals: HashMap<String, UsnJournalState>,
    baselines: HashMap<String, Vec<FrnEntry>>,
    usn_records: HashMap<String, Vec<RawUsnRecord>>,
    live_sizes: HashMap<(String, Frn), (u64, u16)>,
}

#[derive(Clone)]
struct DashboardBackend(Arc<Mutex<DashboardState>>);

impl VolumeBackend for DashboardBackend {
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
fn multi_line_chart_reconstructs_sizes_isolates_x1_x2_intervals_and_falls_back_on_single_point() {
    assert_eq!(delta_color(1024), GROWTH_RED);
    assert_eq!(delta_color(-1024), REDUCTION_GREEN);
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("fluent_e2e.db")).unwrap();
    let now = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 / 3600) * 3600;
    let mib_clusters = (MIB / 4096) as u32;
    let c_base = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "dev".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(12), parent_frn: Frn(11), name: "AppData".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(13), parent_frn: Frn(12), name: "Local".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(14), parent_frn: Frn(13), name: "Docker".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(15), parent_frn: Frn(14), name: "wsl".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(101), parent_frn: Frn(15), name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount(320 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(20), parent_frn: Frn(5), name: "Windows".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(21), parent_frn: Frn(20), name: "SoftwareDistribution".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(22), parent_frn: Frn(21), name: "old_patch.cab".to_string(), allocated_clusters: ClusterCount(40 * mib_clusters), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let mut spaces = HashMap::new();
    spaces.insert("C:".to_string(), VolumeSpaceInfo { total_bytes: 930 * GIB, free_bytes: 400 * GIB, cluster_size: 4096 });
    let mut journals = HashMap::new();
    journals.insert("C:".to_string(), UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 });
    let mut baselines = HashMap::new();
    baselines.insert("C:".to_string(), c_base);
    let backend = DashboardBackend(Arc::new(Mutex::new(DashboardState {
        spaces,
        journals,
        baselines,
        usn_records: HashMap::new(),
        live_sizes: HashMap::new(),
    })));
    let mut sched = MultiVolumeScheduler::new(backend.clone(), ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    sched.ensure_baselines(now - 24 * 3600).unwrap();
    let grow_ts = now - 10 * 3600;
    let del_ts = now - 4 * 3600;
    {
        let mut st = backend.0.lock().unwrap();
        st.usn_records.insert(
            "C:".to_string(),
            vec![RawUsnRecord { usn: 200, frn: Frn(101), parent_frn: Frn(15), reason: reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0, timestamp_unix: grow_ts, file_name: "ext4.vhdx".to_string() }],
        );
        st.live_sizes.insert(("C:".to_string(), Frn(101)), (440 * MIB, 1));
        st.journals.get_mut("C:").unwrap().next_usn = 205;
        st.spaces.get_mut("C:").unwrap().free_bytes -= 120 * MIB;
    }
    let _ = sched.trigger_live_sync("C:", true, grow_ts).unwrap();
    {
        let mut st = backend.0.lock().unwrap();
        st.usn_records.get_mut("C:").unwrap().push(RawUsnRecord {
            usn: 210,
            frn: Frn(22),
            parent_frn: Frn(21),
            reason: reasons::FILE_DELETE | reasons::CLOSE,
            file_attributes: 0,
            timestamp_unix: del_ts,
            file_name: "old_patch.cab".to_string(),
        });
        st.journals.get_mut("C:").unwrap().next_usn = 215;
        st.spaces.get_mut("C:").unwrap().free_bytes += 40 * MIB;
    }
    let _ = sched.trigger_live_sync("C:", true, del_ts).unwrap();
    let runtime = Arc::new(ServiceRuntime::new(sched, dir.path().join("config.toml")));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterFluentE2E_{}", std::process::id());
    let server = Arc::new(PipeServer::new(&pipe_name, Arc::new(AtomicBool::new(false))));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let handle = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let client = NamedPipeClient::new(&pipe_name);
    let chart_range = QueryRange { start_ts: now - 24 * 3600, end_ts: now };
    let l1_rep = client.query_folder_level("C:", r"C:\", chart_range, 24).unwrap();
    assert_eq!(l1_rep.point_timestamps.len(), 25);
    assert_eq!(l1_rep.series.len(), 2);
    let users_line = l1_rep.series.iter().find(|s| s.path == r"C:\Users").unwrap();
    let win_line = l1_rep.series.iter().find(|s| s.path == r"C:\Windows").unwrap();
    assert_eq!(users_line.point_sizes[0], 320 * MIB);
    assert_eq!(users_line.point_sizes[13], 320 * MIB);
    assert_eq!(users_line.point_sizes[14], 440 * MIB);
    assert_eq!(users_line.point_sizes[24], 440 * MIB);
    assert_eq!(win_line.point_sizes[0], 40 * MIB);
    assert_eq!(win_line.point_sizes[19], 40 * MIB);
    assert_eq!(win_line.point_sizes[20], 0);
    assert_eq!(win_line.point_sizes[24], 0);
    assert_eq!(compute_positive_y_ceiling(&l1_rep.series, &HashSet::new()), 500 * MIB);
    let full_range = selection_index_range(&l1_rep.point_timestamps, 0, 24).unwrap();
    let full_interval = derive_level_interval_report(&l1_rep, 0, 24).unwrap();
    assert_eq!(full_interval.range, full_range);
    assert_eq!(full_interval.total_added_bytes, (120 * MIB) as i64);
    assert_eq!(full_interval.total_removed_bytes, -((40 * MIB) as i64));
    assert_eq!(full_interval.tracked_delta_bytes, (80 * MIB) as i64);
    let matcher = RootCauseMatcher::builtin();
    let empty_hidden = HashSet::new();
    let level_rows = build_level_rows(
        &full_interval.top_folders,
        &LevelBuildConfig {
            current_path: r"C:\",
            search_query: "",
            sort_mode: TreeSortMode::Magnitude,
            hidden_series: &empty_hidden,
            matcher: &matcher,
            lang: AppLanguage::En,
        },
    );
    assert_eq!(level_rows.len(), 2);
    let users_row = level_rows.iter().find(|r| r.display_name == "Users").unwrap();
    assert_eq!(users_row.delta_bytes, (120 * MIB) as i64);
    assert_eq!(users_row.total_size_bytes, 440 * MIB);
    let treemap_items = build_treemap_items(&full_interval.top_folders, r"C:\", "[Direct]");
    assert_eq!(treemap_items.len(), 2);
    let rects = compute_treemap_layout(&treemap_items, Rectangle::new(Point::ORIGIN, Size::new(500.0, 275.0)));
    assert_eq!(rects.len(), 2);
    let l1_detail = resolve_root_cause_detail(
        &InspectedTarget::Folder { drive: "C:".to_string(), path: r"C:\Users".to_string() },
        Some(&full_interval),
        Some(&l1_rep.window_files),
        &matcher,
        AppLanguage::En,
    );
    assert_eq!(l1_detail.notable_files[0].file_name, "ext4.vhdx");
    let (mut app, _) = SpaceMeterApp::boot(LaunchOptions { pipe_name: pipe_name.clone(), ..LaunchOptions::default() });
    let snap = client.fetch_snapshot().unwrap();
    let _ = app.update(Message::SnapshotLoaded(Ok(snap.clone())));
    app.overview_range = chart_range;
    app.selected_range = chart_range;
    let _ = app.update(Message::FolderLevelLoaded(Ok(Box::new(l1_rep.clone()))));
    assert!(!app.is_loading_any());
    assert_eq!(app.current_path, r"C:\");
    assert_eq!(app.chart_selection, IndexSelection::full(25));
    assert_eq!(app.interval_report.as_ref().unwrap().tracked_delta_bytes, (80 * MIB) as i64);
    let _ = app.update(Message::SnapshotLoaded(Ok(snap.clone())));
    assert!(!app.is_loading_any(), "idle refresh with unchanged USN must not reload or blink");
    let _ = app.update(Message::AutoPollTick);
    let polled_status = client.fetch_status().unwrap();
    let _ = app.update(Message::StatusPolled(Ok(polled_status)));
    assert!(!app.is_loading_any(), "automatic status poll must never show loading indicator");
    let no_change_patch = client.query_level_patch("C:", LevelPatchQuery {
        range: chart_range,
        parent_path: r"C:\".to_string(),
        bucket_count: 24,
        since_delta_id: app.folder_level.as_ref().unwrap().cursor_delta_id,
        since_file_id: app.folder_level.as_ref().unwrap().cursor_file_id,
        since_snapshot_id: app.folder_level.as_ref().unwrap().cursor_snapshot_id,
    }).unwrap();
    let _ = app.update(Message::LevelPatchLoaded(Ok(no_change_patch)));
    assert!(!app.is_loading_any(), "silent patch merge must keep loading flags false");
    let _ = app.update(Message::RefreshNow);
    assert!(app.is_loading_any(), "manual user reload must show explicit loading feedback");
    let _ = app.update(Message::SnapshotLoaded(Ok(snap)));
    app.overview_range = chart_range;
    app.selected_range = chart_range;
    let _ = app.update(Message::FolderLevelLoaded(Ok(Box::new(l1_rep))));
    assert!(!app.is_loading_any());
    let _ = app.update(Message::ChartSelectionChanged(IndexSelection::new(12, 16, 25)));
    assert_eq!(app.timeline_preset, TimelinePreset::Custom);
    assert!(!app.is_loading_interval, "dragging x1 -> x2 must slice instantly in RAM without loading");
    let grow_slice = app.interval_report.as_ref().unwrap();
    assert_eq!(grow_slice.top_folders.len(), 1);
    assert_eq!(grow_slice.top_folders[0].path_hint, r"C:\Users");
    let _ = app.update(Message::DrillDownFolder(r"C:\Users".to_string()));
    assert_eq!(app.current_path, r"C:\Users");
    assert_eq!(app.timeline_preset, TimelinePreset::Custom);
    assert_eq!(app.chart_selection, IndexSelection::new(12, 16, 25));
    let l2_rep = client.query_folder_level("C:", r"C:\Users", chart_range, 24).unwrap();
    let _ = app.update(Message::FolderLevelLoaded(Ok(Box::new(l2_rep))));
    assert_eq!(app.interval_report.as_ref().unwrap().top_folders[0].path_hint, r"C:\Users\dev");
    let wsl_rep = client.query_folder_level("C:", r"C:\Users\dev\AppData\Local\Docker", chart_range, 24).unwrap();
    let _ = app.update(Message::DrillDownFolder(r"C:\Users\dev\AppData\Local\Docker".to_string()));
    let _ = app.update(Message::FolderLevelLoaded(Ok(Box::new(wsl_rep))));
    assert_eq!(app.folder_level.as_ref().unwrap().series[0].path, r"C:\Users\dev\AppData\Local\Docker\wsl");
    let _ = app.update(Message::NavigateBreadcrumb(r"C:\".to_string()));
    assert_eq!(app.current_path, r"C:\");
    assert!(!app.is_loading_any(), "returning to cached parent level via breadcrumb must be instant");
    assert_eq!(app.folder_level.as_ref().unwrap().parent_path, r"C:\");
    let _ = app.update(Message::SelectInspectFolder { drive: "C:".to_string(), path: r"C:\Windows".to_string() });
    let _ = app.update(Message::IsolateSeriesVisibility(r"C:\Users".to_string()));
    assert!(app.inspected_target.is_none(), "hiding an inspected series must close its detail drawer");
    let isolated_rows = build_level_rows(
        &full_interval.top_folders,
        &LevelBuildConfig {
            current_path: r"C:\",
            search_query: "",
            sort_mode: TreeSortMode::Magnitude,
            hidden_series: &app.hidden_series,
            matcher: &matcher,
            lang: AppLanguage::En,
        },
    );
    assert_eq!(isolated_rows.len(), 1);
    assert_eq!(isolated_rows[0].display_name, "Users");
    let _ = app.update(Message::HideAllSeries);
    assert!(build_level_rows(
        &full_interval.top_folders,
        &LevelBuildConfig {
            current_path: r"C:\",
            search_query: "",
            sort_mode: TreeSortMode::Magnitude,
            hidden_series: &app.hidden_series,
            matcher: &matcher,
            lang: AppLanguage::En,
        },
    ).is_empty());
    let _ = app.update(Message::ShowAllSeries);
    assert!(app.hidden_series.is_empty());
    let _ = app.update(Message::ChartSelectionChanged(IndexSelection::new(18, 22, 25)));
    assert!(!app.is_loading_interval);
    let del_slice = app.interval_report.as_ref().unwrap();
    assert_eq!(del_slice.top_folders.len(), 1);
    assert_eq!(del_slice.tracked_delta_bytes, -((40 * MIB) as i64));
    let _ = app.update(Message::ChartSelectionChanged(IndexSelection::new(14, 14, 25)));
    assert!(app.chart_selection.is_single_point());
    assert_eq!(app.active_interval_range(), None);
    assert!(!app.is_loading_interval);
    assert!(app.interval_report.is_none());
    let _ = app.update(Message::IntervalLoaded(Ok(full_interval)));
    assert!(app.interval_report.is_none(), "single-point fallback must never display delta data");
    server.signal_stop();
    let _ = handle.join();
}
