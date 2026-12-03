use spacemeter_core::{
    AppConfig, AppLanguage, AutoUpdateMode, ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder, RawUsnRecord,
    Result, RootCauseMatcher, Storage, SystemSettings, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler, PipeServer, ServiceRuntime};
use spacemeter_ui::{
    save_system_settings_selective, validate_rules_toml, ApplyOutcome, IpcError, NamedPipeClient, ServiceClient,
    SettingsDraft, UacElevationRunner,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

struct ZeroIdle;
impl IdleDetector for ZeroIdle {
    fn idle_seconds(&self) -> u64 {
        0
    }
}

struct DummyBackend;
impl VolumeBackend for DummyBackend {
    fn query_space(&self, _drive_letter: &str) -> Result<VolumeSpaceInfo> {
        Ok(VolumeSpaceInfo { total_bytes: 300 * 1_073_741_824, free_bytes: 150 * 1_073_741_824, cluster_size: 4096 })
    }
    fn query_usn_journal(&self, _drive_letter: &str) -> Result<UsnJournalState> {
        Ok(UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 5, lowest_valid_usn: 0 })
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

struct RecordingElevator {
    invocations: AtomicUsize,
    captured_settings: Mutex<Option<SystemSettings>>,
}

impl RecordingElevator {
    fn new() -> Self {
        Self { invocations: AtomicUsize::new(0), captured_settings: Mutex::new(None) }
    }
}

impl UacElevationRunner for RecordingElevator {
    fn run_elevated_apply(&self, payload_path: &Path, _pipe_name: &str) -> std::result::Result<(), IpcError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        let raw = std::fs::read_to_string(payload_path).map_err(|e| IpcError::Protocol(e.to_string()))?;
        let parsed: SystemSettings = toml::from_str(&raw).map_err(|e| IpcError::Protocol(e.to_string()))?;
        *self.captured_settings.lock().unwrap() = Some(parsed);
        Ok(())
    }
}

#[test]
fn settings_persist_user_prefs_without_uac_trigger_uac_only_for_system_and_validate_rules_toml() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let storage = Storage::open(dir.path().join("settings_ui.db")).unwrap();
    let mut sched = MultiVolumeScheduler::new(DummyBackend, ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string(), "D:".to_string()]);
    sched.ensure_baselines(1000).unwrap();
    let runtime = Arc::new(ServiceRuntime::new(sched, cfg_path.clone()));
    let pipe_name = format!(r"\\.\pipe\SpaceMeterSettingsUi_{}", std::process::id());
    let server = Arc::new(PipeServer::new(&pipe_name, Arc::new(AtomicBool::new(false))));
    let srv_ref = server.clone();
    let rt_ref = runtime.clone();
    let handle = thread::spawn(move || {
        let _ = srv_ref.serve(rt_ref);
    });
    thread::sleep(Duration::from_millis(80));
    let client = NamedPipeClient::new(&pipe_name);
    let snap = client.fetch_snapshot().unwrap();
    let mut draft = SettingsDraft::from_config(&snap.config);
    draft.sync_minutes = "30".to_string();
    draft.idle_confirm_enabled = false;
    draft.language = AppLanguage::En;
    draft.auto_update_mode = AutoUpdateMode::NotifyOnly;
    draft.spike_gb = "4".to_string();
    draft.low_free_pct = "15".to_string();
    draft.low_free_gb = "20".to_string();
    draft.cooldown_minutes = "45".to_string();
    let user_cfg = draft.to_user_settings(&snap.config.user).unwrap();
    client.update_user_config(user_cfg.clone()).unwrap();
    let persisted = AppConfig::load_or_default(&cfg_path);
    assert_eq!(persisted.user.sync_interval_secs, 1800);
    assert!(!persisted.user.idle_confirm_enabled);
    assert_eq!(persisted.user.language, AppLanguage::En);
    assert_eq!(persisted.user.auto_update_mode, AutoUpdateMode::NotifyOnly);
    assert_eq!(persisted.user.alert_spike_bytes, 4 * 1_073_741_824);
    assert_eq!(persisted.user.alert_low_free_pct, 15);
    assert_eq!(persisted.user.alert_cooldown_secs, 2700);
    client.add_ignore_rule(r"D:\Scratch\**".to_string(), None).unwrap();
    assert_eq!(client.fetch_snapshot().unwrap().ignore_rules.len(), 1);
    client.remove_ignore_rule(r"D:\Scratch\**".to_string()).unwrap();
    assert!(client.fetch_snapshot().unwrap().ignore_rules.is_empty());
    draft.toggle_drive("D:");
    draft.max_db_mb = "120".to_string();
    let sys_cfg = draft.to_system_settings(&snap.config.system).unwrap();
    assert_eq!(sys_cfg.disabled_drives, vec!["D:".to_string()]);
    assert_eq!(sys_cfg.max_db_bytes, 120 * 1_048_576);
    let elevator = RecordingElevator::new();
    let outcome = save_system_settings_selective(&client, &pipe_name, &sys_cfg, &elevator).unwrap();
    assert_eq!(outcome, ApplyOutcome::SavedElevated);
    assert_eq!(elevator.invocations.load(Ordering::SeqCst), 1);
    assert_eq!(elevator.captured_settings.lock().unwrap().as_ref(), Some(&sys_cfg));
    let valid_rules = dir.path().join("rules_ok.toml");
    std::fs::write(&valid_rules, "[[rules]]\nid = \"my_cache\"\ncategory = \"custom\"\npatterns = [\"**/my_cache/**\"]\ntitle_en = \"My Cache\"\ntitle_vi = \"Cache của tôi\"\nsafe_hint_en = \"Safe\"\nsafe_hint_vi = \"An toàn\"\n").unwrap();
    let (ok, msg, matcher) = validate_rules_toml(&valid_rules);
    assert!(ok, "{msg}");
    assert!(matcher.rule_by_id("my_cache").is_some());
    let broken_rules = dir.path().join("rules_bad.toml");
    std::fs::write(&broken_rules, "[[rules]\nbroken = !!!").unwrap();
    let (bad_ok, bad_msg, _) = validate_rules_toml(&broken_rules);
    assert!(!bad_ok);
    assert!(bad_msg.contains("invalid TOML"));
    server.signal_stop();
    let _ = handle.join();
}
