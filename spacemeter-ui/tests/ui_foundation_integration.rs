use spacemeter_core::{
    AppConfig, AppLanguage, ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder, RawUsnRecord, Result,
    RootCauseMatcher, Storage, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use spacemeter_ui::ipc_client::{classify_snapshot_result, spawn_blocking};
use spacemeter_ui::{
    ActiveView, ConnectionState, DriveChoice, IndexSelection, IpcError, LaunchOptions, Message, NamedPipeClient,
    ServiceClient, SpaceMeterApp, YScaleMode,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

struct StubIdle;
impl IdleDetector for StubIdle {
    fn idle_seconds(&self) -> u64 {
        0
    }
}

struct MockBackend {
    baseline: Vec<FrnEntry>,
}

impl MockBackend {
    fn with_c_drive() -> Self {
        Self {
            baseline: vec![
                FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
                FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
                FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "data.bin".to_string(), allocated_clusters: ClusterCount(1024), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            ],
        }
    }
}

impl VolumeBackend for MockBackend {
    fn query_space(&self, _drive_letter: &str) -> Result<VolumeSpaceInfo> {
        Ok(VolumeSpaceInfo { total_bytes: 200 * 1_073_741_824, free_bytes: 90 * 1_073_741_824, cluster_size: 4096 })
    }
    fn query_usn_journal(&self, _drive_letter: &str) -> Result<UsnJournalState> {
        Ok(UsnJournalState { journal_id: 42, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 })
    }
    fn scan_baseline(&self, _drive_letter: &str) -> Result<Vec<FrnEntry>> {
        Ok(self.baseline.clone())
    }
    fn read_usn_since(&self, _drive_letter: &str, _journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        Ok((Vec::new(), start_usn))
    }
    fn query_allocated_size(&self, _drive_letter: &str, _frn: Frn) -> Result<Option<(u64, u16)>> {
        Ok(Some((4 * 1_048_576, 1)))
    }
}

fn block_on_simple<F: Future>(mut fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut pinned = unsafe { Pin::new_unchecked(&mut fut) };
    loop {
        if let Poll::Ready(val) = pinned.as_mut().poll(&mut cx) {
            return val;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn ui_client_connects_over_named_pipe_handles_offline_and_switches_language_dynamically() {
    let missing_pipe = format!(r"\\.\pipe\SpaceMeterUiMissing_{}", std::process::id());
    let offline_client = NamedPipeClient::new(&missing_pipe);
    let offline_res = block_on_simple(spawn_blocking(move || offline_client.fetch_snapshot()));
    assert!(matches!(offline_res, Err(IpcError::Offline(_))));
    assert!(matches!(classify_snapshot_result(&offline_res), ConnectionState::ServiceOffline(_)));
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let storage = Storage::open(dir.path().join("ui_test.db")).unwrap();
    let mut sched = MultiVolumeScheduler::new(MockBackend::with_c_drive(), StubIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    sched.ensure_baselines(1_700_000_000).unwrap();
    let runtime = Arc::new(ServiceRuntime::new(sched, cfg_path));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterUiLive_{}", std::process::id());
    let stop_flag = Arc::new(AtomicBool::new(false));
    let server = Arc::new(PipeServer::new(&pipe_name, stop_flag));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let handle = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let client = NamedPipeClient::new(&pipe_name);
    let snap = block_on_simple(spawn_blocking(move || client.fetch_snapshot())).unwrap();
    assert_eq!(snap.status.volumes.len(), 1);
    assert_eq!(snap.status.volumes[0].drive_letter, "C:");
    let (mut app, _) = SpaceMeterApp::boot(LaunchOptions { pipe_name: pipe_name.clone(), open_settings: true, focus_drive: Some("c:".to_string()), focus_path: Some(r"C:\Users".to_string()) });
    assert!(app.is_loading_any());
    assert!(app.loading_message().is_some());
    assert_eq!(app.active_view, ActiveView::Settings);
    assert_eq!(app.selected_drive.as_deref(), Some("C:"));
    assert_eq!(app.chart_selection, IndexSelection::full(25));
    let _ = app.update(Message::SnapshotLoaded(Ok(snap)));
    assert_eq!(app.connection, ConnectionState::Connected);
    assert!(app.is_loading_interval);
    assert!(app.is_loading_timeline);
    assert!(app.is_loading_any());
    let prev_phase = app.loading_phase;
    let _ = app.update(Message::LoadingTick);
    assert!(app.loading_phase > prev_phase);
    let _ = app.update(Message::IntervalLoaded(Err(IpcError::Protocol("transient".to_string()))));
    let _ = app.update(Message::FolderLevelLoaded(Err(IpcError::Protocol("transient".to_string()))));
    assert!(!app.is_loading_any());
    assert!(app.loading_message().is_none());
    assert_eq!(app.current_path, r"C:\");
    let _ = app.update(Message::DrillDownFolder(r"C:\Users".to_string()));
    assert_eq!(app.current_path, r"C:\Users");
    assert!(app.is_loading_timeline);
    let _ = app.update(Message::FolderLevelLoaded(Err(IpcError::Protocol("done".to_string()))));
    let _ = app.update(Message::NavigateUp);
    assert_eq!(app.current_path, r"C:\");
    let _ = app.update(Message::FolderLevelLoaded(Err(IpcError::Protocol("done".to_string()))));
    let _ = app.update(Message::SetChartScale(YScaleMode::Log));
    assert_eq!(app.chart_scale_mode, YScaleMode::Log);
    let _ = app.update(Message::ToggleSeriesVisibility(r"C:\Users".to_string()));
    assert!(app.hidden_series.contains(r"C:\Users"));
    let _ = app.update(Message::ShowAllSeries);
    assert!(app.hidden_series.is_empty());
    let _ = app.update(Message::SelectDrive(DriveChoice { drive_letter: "C:".to_string(), total_bytes: 0 }));
    assert_eq!(app.chart_selection, IndexSelection::full(25));
    assert!(app.is_loading_interval && app.is_loading_timeline);
    assert_eq!(app.language, AppLanguage::Vi);
    let _ = app.update(Message::ToggleLanguage);
    assert_eq!(app.language, AppLanguage::En);
    let _ = app.update(Message::ToggleLanguage);
    assert_eq!(app.language, AppLanguage::Vi);
    let _ = app.update(Message::SwitchView(ActiveView::Dashboard));
    assert_eq!(app.active_view, ActiveView::Dashboard);
    server.signal_stop();
    let _ = handle.join();
}
