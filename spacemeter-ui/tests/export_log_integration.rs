use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    AppConfig, ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder, QueryRange, RawUsnRecord, Result,
    RootCauseMatcher, Storage, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use spacemeter_ui::{
    build_export_context_query, build_export_document, can_export_visible_log, default_export_filename,
    render_and_write_export, DiagnosticExportDocument, ExportBuildInput, ExportEligibility, IndexSelection,
    LaunchOptions, Message, NamedPipeClient, ServiceClient, SpaceMeterApp, TimelinePreset, WindowsLogSaveTarget,
};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::tempdir;

const MIB: u64 = 1_048_576;
const GIB: u64 = 1_073_741_824;

struct ExportMockState {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    baseline: Vec<FrnEntry>,
    usn_records: Vec<RawUsnRecord>,
    live_sizes: HashMap<Frn, (u64, u16)>,
}

#[derive(Clone)]
struct ExportMockBackend(Arc<Mutex<ExportMockState>>);

impl VolumeBackend for ExportMockBackend {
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

fn mk_dir(frn: u64, parent: u64, name: &str) -> FrnEntry {
    FrnEntry { frn: Frn(frn), parent_frn: Frn(parent), name: name.to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }
}

#[test]
fn export_context_pipe_and_ui_exporter_strictly_exclude_hidden_branches_and_handle_all_hidden() {
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("export_ui.db")).unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let baseline = vec![
        mk_dir(5, 5, "."),
        mk_dir(10, 5, "Users"),
        mk_dir(11, 10, "dev"),
        mk_dir(12, 11, "AppData"),
        mk_dir(13, 12, "Local"),
        mk_dir(14, 13, "Docker"),
        mk_dir(15, 14, "wsl"),
        mk_dir(16, 15, "disk"),
        mk_dir(20, 5, "Windows"),
        mk_dir(21, 20, "WinSxS"),
        mk_dir(22, 21, "SecretHidden"),
    ];
    let backend = ExportMockBackend(Arc::new(Mutex::new(ExportMockState {
        space: VolumeSpaceInfo { total_bytes: 500 * GIB, free_bytes: 200 * GIB, cluster_size: 4096 },
        journal: UsnJournalState { journal_id: 4, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        baseline,
        usn_records: Vec::new(),
        live_sizes: HashMap::new(),
    })));
    let mut sched = MultiVolumeScheduler::new(backend.clone(), ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    sched.ensure_baselines(now - 3600).unwrap();
    {
        let mut st = backend.0.lock().unwrap();
        st.usn_records.push(RawUsnRecord { usn: 120, timestamp_unix: now - 1200, frn: Frn(1001), parent_frn: Frn(16), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0, file_name: "ext4.vhdx".to_string() });
        st.usn_records.push(RawUsnRecord { usn: 130, timestamp_unix: now - 1100, frn: Frn(1002), parent_frn: Frn(22), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0, file_name: "secret_patch.cab".to_string() });
        st.usn_records.push(RawUsnRecord { usn: 140, timestamp_unix: now - 1000, frn: Frn(1003), parent_frn: Frn(5), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0, file_name: "root_dump.bin".to_string() });
        st.live_sizes.insert(Frn(1001), (120 * MIB, 1));
        st.live_sizes.insert(Frn(1002), (200 * MIB, 1));
        st.live_sizes.insert(Frn(1003), (50 * MIB, 1));
        st.journal.next_usn = 150;
        st.space.free_bytes -= 370 * MIB;
    }
    let runtime = Arc::new(ServiceRuntime::new(sched, dir.path().join("config.toml")));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterExportUi_{}", std::process::id());
    let server = Arc::new(PipeServer::new(&pipe_name, Arc::new(AtomicBool::new(false))));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let handle = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let client = NamedPipeClient::new(&pipe_name);
    let _ = client.trigger_sync("C:", true).unwrap();
    let range = QueryRange::new(now - 7200, now + 60).unwrap();
    let level = client.query_folder_level("C:", r"C:\", range, 12).unwrap();
    let (mut app, _) = SpaceMeterApp::boot(LaunchOptions { pipe_name: pipe_name.clone(), ..LaunchOptions::default() });
    app.apply_snapshot(client.fetch_snapshot());
    let _ = app.update(Message::FolderLevelLoaded(Ok(Box::new(level.clone()))));
    let _ = app.update(Message::IsolateSeriesVisibility(r"C:\Users".to_string()));
    let elig = can_export_visible_log(true, false, false, app.folder_level.as_ref(), &app.hidden_series, app.chart_selection);
    assert_eq!(elig, ExportEligibility::Ready { visible_count: 1, is_single_point: false });
    let query = build_export_context_query(&app.current_path, range, app.folder_level.as_ref().unwrap(), &app.hidden_series);
    assert_eq!(query.visible_paths, vec![r"C:\Users".to_string()]);
    assert!(!query.include_direct_self);
    let ctx = client.query_export_context("C:", query).unwrap();
    assert!(ctx.subtree_contributors.iter().any(|s| s.path.eq_ignore_ascii_case(r"C:\Users\dev\AppData\Local\Docker\wsl\disk")));
    assert!(!ctx.subtree_contributors.iter().any(|s| s.path.to_ascii_lowercase().contains("windows")));
    assert!(ctx.scoped_files.iter().any(|f| f.event.file_name == "ext4.vhdx"));
    assert!(!ctx.scoped_files.iter().any(|f| f.event.file_name == "secret_patch.cab" || f.event.file_name == "root_dump.bin"));
    let doc = build_export_document(&ExportBuildInput {
        drive: "C:",
        current_path: &app.current_path,
        range,
        preset: TimelinePreset::Last24h,
        selection: app.chart_selection,
        level_report: app.folder_level.as_ref().unwrap(),
        interval_report: app.interval_report.as_ref(),
        hidden_series: &app.hidden_series,
        search_query: "",
        inspected_path: None,
        ignore_rules: &app.ignore_rules,
        matcher: &app.matcher,
        total_bytes_fallback: 500 * GIB,
        free_bytes_fallback: 200 * GIB,
        backend_context: Some(&ctx),
    })
    .unwrap();
    let md_path = dir.path().join(default_export_filename("C:", r"C:\", range.start_ts, range.end_ts));
    let md_bytes = render_and_write_export(&WindowsLogSaveTarget, &md_path, &doc).unwrap();
    assert!(md_bytes > 500);
    let md_text = std::fs::read_to_string(&md_path).unwrap();
    assert!(md_text.contains("# SpaceMeter Diagnostic Log (AI-Ready Context)"));
    assert!(md_text.contains(r"C:\Users\dev\AppData\Local\Docker\wsl\disk"));
    assert!(md_text.contains("ext4.vhdx"));
    assert!(md_text.contains("## 8. Suggested Diagnostic Prompts"));
    assert!(!md_text.contains("SecretHidden"));
    assert!(!md_text.contains("secret_patch.cab"));
    assert!(!md_text.contains("root_dump.bin"));
    let json_path = dir.path().join("export_report.json");
    let _ = render_and_write_export(&WindowsLogSaveTarget, &json_path, &doc).unwrap();
    let parsed: DiagnosticExportDocument = serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(parsed.visible_series_count, 1);
    assert_eq!(parsed.visible_net_delta_bytes, (120 * MIB) as i64);
    let single_doc = build_export_document(&ExportBuildInput {
        drive: "C:",
        current_path: &app.current_path,
        range,
        preset: TimelinePreset::Last24h,
        selection: IndexSelection::new(4, 4, level.point_timestamps.len()),
        level_report: app.folder_level.as_ref().unwrap(),
        interval_report: None,
        hidden_series: &app.hidden_series,
        search_query: "",
        inspected_path: None,
        ignore_rules: &app.ignore_rules,
        matcher: &app.matcher,
        total_bytes_fallback: 500 * GIB,
        free_bytes_fallback: 200 * GIB,
        backend_context: Some(&ctx),
    })
    .unwrap();
    assert!(single_doc.is_single_point);
    assert!(single_doc.to_markdown().contains("Single-point snapshot"));
    let _ = app.update(Message::HideAllSeries);
    let disabled = can_export_visible_log(true, false, false, app.folder_level.as_ref(), &app.hidden_series, app.chart_selection);
    assert_eq!(disabled, ExportEligibility::DisabledAllHidden);
    assert!(build_export_document(&ExportBuildInput {
        drive: "C:",
        current_path: &app.current_path,
        range,
        preset: TimelinePreset::Last24h,
        selection: app.chart_selection,
        level_report: app.folder_level.as_ref().unwrap(),
        interval_report: None,
        hidden_series: &app.hidden_series,
        search_query: "",
        inspected_path: None,
        ignore_rules: &app.ignore_rules,
        matcher: &app.matcher,
        total_bytes_fallback: 500 * GIB,
        free_bytes_fallback: 200 * GIB,
        backend_context: Some(&ctx),
    })
    .is_none());
    server.signal_stop();
    let _ = handle.join();
}
