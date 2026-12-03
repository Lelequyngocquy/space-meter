use spacemeter_core::ipc::{IpcClient, IpcRequest, IpcResponse};
use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    current_process_memory_bytes, AppConfig, AppLanguage, ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder,
    RawUsnRecord, Result, RootCauseMatcher, Storage, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use spacemeter_tray::{build_toast_xml, ToastAction, TrayController, UiLaunchRequest, UiLauncher};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

const GIB: u64 = 1_073_741_824;

struct TrayTestState {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    baseline: Vec<FrnEntry>,
    usn_records: Vec<RawUsnRecord>,
    live_sizes: HashMap<Frn, (u64, u16)>,
}

#[derive(Clone)]
struct TrayTestBackend(Arc<Mutex<TrayTestState>>);

impl VolumeBackend for TrayTestBackend {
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
        let recs: Vec<RawUsnRecord> = st.usn_records.iter().filter(|r| r.usn > start_usn).cloned().collect();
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

#[derive(Clone, Default)]
struct RecordingLauncher(Arc<Mutex<Vec<UiLaunchRequest>>>);

impl UiLauncher for RecordingLauncher {
    fn launch_or_focus(&self, req: &UiLaunchRequest) -> Result<()> {
        self.0.lock().unwrap().push(req.clone());
        Ok(())
    }
}

#[test]
fn tray_polls_spike_alert_builds_3_button_toast_and_executes_all_actions_against_service() {
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("tray_e2e.db")).unwrap();
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: "".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "WSL".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let backend = TrayTestBackend(Arc::new(Mutex::new(TrayTestState {
        space: VolumeSpaceInfo { total_bytes: 500 * GIB, free_bytes: 100 * GIB, cluster_size: 4096 },
        journal: UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        baseline,
        usn_records: Vec::new(),
        live_sizes: HashMap::new(),
    })));
    let mut scheduler = MultiVolumeScheduler::new(backend.clone(), ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    scheduler.ensure_baselines(1000).unwrap();
    let runtime = Arc::new(ServiceRuntime::new(scheduler, dir.path().join("config.toml")));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterTrayTest_{}", std::process::id());
    let server = Arc::new(PipeServer::new(pipe_name.clone(), Arc::new(AtomicBool::new(false))));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let srv_thread = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let launcher = RecordingLauncher::default();
    let controller = TrayController::new(pipe_name.clone(), launcher.clone());
    {
        let mut st = backend.0.lock().unwrap();
        let spike = (25 * GIB) / 10;
        st.live_sizes.insert(Frn(77), (spike, 1));
        st.space.free_bytes = 100 * GIB - spike;
        st.journal.next_usn = 300;
        st.usn_records.push(RawUsnRecord { usn: 200, timestamp_unix: 2000, frn: Frn(77), parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: "ext4.vhdx".to_string() });
    }
    controller.scan_now(Some("C:")).unwrap();
    let alerts = controller.poll_alerts(0).unwrap();
    assert_eq!(alerts.len(), 1);
    let xml_vi = build_toast_xml(&alerts[0], AppLanguage::Vi);
    assert!(xml_vi.contains("Xem chi tiết"));
    assert!(xml_vi.contains("Bỏ qua thư mục này"));
    assert!(xml_vi.contains("Tạm tắt 1 giờ"));
    let xml_en = build_toast_xml(&alerts[0], AppLanguage::En);
    assert!(xml_en.contains("View details") && xml_en.contains("Ignore this folder") && xml_en.contains("Snooze 1 hour"));
    let act1 = controller.handle_toast_uri("spacemeter://open?drive=C%3A&path=C%3A%5CWSL").unwrap();
    assert_eq!(act1, ToastAction::OpenDetails { drive: "C:".to_string(), path: r"C:\WSL".to_string() });
    let act2 = controller.handle_toast_uri("spacemeter://ignore?pattern=C%3A%5CWSL").unwrap();
    assert_eq!(act2, ToastAction::IgnoreFolder { pattern: r"C:\WSL".to_string() });
    let act3 = controller.handle_toast_uri("spacemeter://snooze?pattern=*&ttl=3600").unwrap();
    assert_eq!(act3, ToastAction::Snooze { pattern: "*".to_string(), ttl_secs: 3600 });
    let rules_resp = IpcClient::send_oneshot(&pipe_name, &IpcRequest::ListIgnoreRules).unwrap();
    let IpcResponse::IgnoreRules(rules) = rules_resp else { panic!("expected IgnoreRules") };
    assert!(rules.iter().any(|r| r.pattern == r"C:\WSL" && r.expires_ts.is_none()));
    assert!(rules.iter().any(|r| r.pattern == "*" && r.expires_ts.is_some()));
    assert!(controller.toggle_pause().unwrap());
    assert!(!controller.toggle_pause().unwrap());
    controller.open_ui(true).unwrap();
    let launches = launcher.0.lock().unwrap();
    assert_eq!(launches.len(), 2);
    assert!(launches[1].open_settings);
    let (ws, _) = current_process_memory_bytes();
    assert!(ws > 0);
    server.signal_stop();
    srv_thread.join().unwrap();
}
