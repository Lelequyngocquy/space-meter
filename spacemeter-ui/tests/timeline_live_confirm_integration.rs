use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    AppConfig, ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder, QueryRange, RawUsnRecord, Result,
    RootCauseMatcher, Storage, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use spacemeter_ui::{IndexSelection, LaunchOptions, Message, NamedPipeClient, ServiceClient, SpaceMeterApp, TimelinePreset};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::tempdir;

const GIB: u64 = 1_073_741_824;

struct StormState {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    baseline: Vec<FrnEntry>,
    usn_records: Vec<RawUsnRecord>,
    live_sizes: HashMap<Frn, (u64, u16)>,
}

#[derive(Clone)]
struct StormBackend(Arc<Mutex<StormState>>);

impl VolumeBackend for StormBackend {
    fn query_space(&self, _drive_letter: &str) -> Result<VolumeSpaceInfo> {
        Ok(self.0.lock().unwrap().space)
    }
    fn query_usn_journal(&self, _drive_letter: &str) -> Result<UsnJournalState> {
        Ok(self.0.lock().unwrap().journal)
    }
    fn scan_baseline(&self, _drive_letter: &str) -> Result<Vec<FrnEntry>> {
        Ok(self.0.lock().unwrap().baseline.clone())
    }
    fn read_usn_since(&self, _drive_letter: &str, _journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        let st = self.0.lock().unwrap();
        let recs = st.usn_records.iter().filter(|r| r.usn > start_usn).cloned().collect();
        Ok((recs, st.journal.next_usn))
    }
    fn query_allocated_size(&self, _drive_letter: &str, frn: Frn) -> Result<Option<(u64, u16)>> {
        Ok(self.0.lock().unwrap().live_sizes.get(&frn).copied())
    }
}

struct ZeroIdle;
impl IdleDetector for ZeroIdle {
    fn idle_seconds(&self) -> u64 {
        0
    }
}

#[test]
fn timeline_scrubber_live_scan_and_confirm_upgrade_estimated_storm_to_exact() {
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("timeline_ui.db")).unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "StormDir".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let backend = StormBackend(Arc::new(Mutex::new(StormState {
        space: VolumeSpaceInfo { total_bytes: 500 * GIB, free_bytes: 200 * GIB, cluster_size: 4096 },
        journal: UsnJournalState { journal_id: 7, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        baseline,
        usn_records: Vec::new(),
        live_sizes: HashMap::new(),
    })));
    let mut sched = MultiVolumeScheduler::new(backend.clone(), ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    sched.ensure_baselines(now - 1200).unwrap();
    {
        let mut st = backend.0.lock().unwrap();
        let file_count = 600u64;
        let file_size = 8192u64;
        for i in 0..file_count {
            let frn = Frn(1000 + i);
            st.usn_records.push(RawUsnRecord {
                usn: 200 + i as i64,
                frn,
                parent_frn: Frn(10),
                reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE,
                file_attributes: 0,
                timestamp_unix: now,
                file_name: format!("chunk_{i:04}.tmp"),
            });
            st.live_sizes.insert(frn, (file_size, 1));
        }
        st.journal.next_usn = 200 + file_count as i64;
        st.space.free_bytes -= file_count * file_size;
    }
    let runtime = Arc::new(ServiceRuntime::new(sched, dir.path().join("config.toml")));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterTimelineUi_{}", std::process::id());
    let server = Arc::new(PipeServer::new(&pipe_name, Arc::new(AtomicBool::new(false))));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let handle = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let client = NamedPipeClient::new(&pipe_name);
    let sync_summary = client.trigger_sync("C:", false).unwrap();
    assert!(sync_summary.estimated_entries > 0);
    let started = Instant::now();
    let range = QueryRange { start_ts: now - 3600, end_ts: now + 60 };
    let report = client.query_interval("C:", range, 100, 50).unwrap();
    let level = client.query_folder_level("C:", r"C:\", range, 24).unwrap();
    let budget_ms = if cfg!(debug_assertions) { 1_000 } else { 100 };
    assert!(started.elapsed() < Duration::from_millis(budget_ms));
    assert!(report.has_estimated);
    assert_eq!(level.point_timestamps.len(), 25);
    assert!(level.has_estimated);
    let (mut app, _) = SpaceMeterApp::boot(LaunchOptions { pipe_name: pipe_name.clone(), ..LaunchOptions::default() });
    app.apply_snapshot(client.fetch_snapshot());
    let _ = app.update(Message::IntervalLoaded(Ok(report)));
    let _ = app.update(Message::FolderLevelLoaded(Ok(Box::new(level))));
    assert!(app.has_unconfirmed_estimates());
    let confirm = client.trigger_confirm("C:", None).unwrap();
    assert!(confirm.confirmed_frns >= 500);
    let exact_report = client.query_interval("C:", range, 100, 50).unwrap();
    assert!(!exact_report.has_estimated);
    assert_eq!(exact_report.top_folders[0].delta_bytes, 600 * 8192);
    let _ = app.update(Message::SelectPreset(TimelinePreset::Last24h));
    assert_eq!(app.timeline_preset, TimelinePreset::Last24h);
    assert_eq!(app.chart_selection, IndexSelection::full(25));
    let exact_level = client.query_folder_level("C:", r"C:\", range, 24).unwrap();
    let _ = app.update(Message::FolderLevelLoaded(Ok(Box::new(exact_level))));
    assert!(!app.is_loading_any());
    let _ = app.update(Message::ChartSelectionChanged(IndexSelection::new(2, 24, 25)));
    assert_eq!(app.timeline_preset, TimelinePreset::Custom);
    assert!(!app.is_loading_interval, "in-RAM slicing must never trigger IPC loading");
    assert!(app.interval_report.is_some());
    let _ = app.update(Message::ChartSelectionChanged(IndexSelection::new(6, 6, 25)));
    assert!(app.chart_selection.is_single_point());
    assert!(!app.is_loading_interval);
    assert!(app.interval_report.is_none());
    assert_eq!(app.timeline_preset, TimelinePreset::Custom);
    server.signal_stop();
    let _ = handle.join();
}
