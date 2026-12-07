use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    AlertKind, AppConfig, ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder, RawUsnRecord, Result,
    RootCauseMatcher, Storage, SyncKind, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

const GIB: u64 = 1_073_741_824;

struct SimState {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    baseline: Vec<FrnEntry>,
    usn_records: Vec<RawUsnRecord>,
    live_sizes: HashMap<Frn, (u64, u16)>,
}

#[derive(Clone)]
struct SimBackend {
    state: Arc<Mutex<SimState>>,
}

impl SimBackend {
    fn new(free_bytes: u64, baseline: Vec<FrnEntry>) -> Self {
        let mut live_sizes = HashMap::new();
        for e in &baseline {
            if !e.is_dir {
                live_sizes.insert(e.frn, (e.allocated_clusters.to_bytes(4096), e.hardlink_count));
            }
        }
        Self {
            state: Arc::new(Mutex::new(SimState {
                space: VolumeSpaceInfo { total_bytes: 500 * GIB, free_bytes, cluster_size: 4096 },
                journal: UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
                baseline,
                usn_records: Vec::new(),
                live_sizes,
            })),
        }
    }
}

impl VolumeBackend for SimBackend {
    fn query_space(&self, _drive_letter: &str) -> Result<VolumeSpaceInfo> {
        Ok(self.state.lock().unwrap().space)
    }

    fn query_usn_journal(&self, _drive_letter: &str) -> Result<UsnJournalState> {
        Ok(self.state.lock().unwrap().journal)
    }

    fn scan_baseline(&self, _drive_letter: &str) -> Result<Vec<FrnEntry>> {
        Ok(self.state.lock().unwrap().baseline.clone())
    }

    fn read_usn_since(&self, _drive_letter: &str, _journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        let st = self.state.lock().unwrap();
        let recs: Vec<RawUsnRecord> = st.usn_records.iter().filter(|r| r.usn > start_usn).cloned().collect();
        Ok((recs, st.journal.next_usn))
    }

    fn query_allocated_size(&self, _drive_letter: &str, frn: Frn) -> Result<Option<(u64, u16)>> {
        Ok(self.state.lock().unwrap().live_sizes.get(&frn).copied())
    }
}

#[derive(Clone)]
struct MockIdle(Arc<AtomicU64>);

impl IdleDetector for MockIdle {
    fn idle_seconds(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

fn entry(frn: u64, parent: u64, name: &str, bytes: u64, is_dir: bool) -> FrnEntry {
    FrnEntry { frn: Frn(frn), parent_frn: Frn(parent), name: name.to_string(), allocated_clusters: ClusterCount::from_bytes(bytes, 4096).unwrap(), is_dir, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }
}

#[test]
fn watchdog_wakes_early_on_2_5gb_spike_ignores_3gb_move_and_enforces_cooldown_and_mute() {
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("sched.db")).unwrap();
    let baseline = vec![
        entry(5, 5, "", 0, true),
        entry(10, 5, "Downloads", 0, true),
        entry(11, 10, "BigGame", 0, true),
        entry(12, 11, "game.pak", 3 * GIB, false),
        entry(20, 5, "Archive", 0, true),
        entry(30, 5, "WSL", 0, true),
    ];
    let backend = SimBackend::new(100 * GIB, baseline);
    let idle = MockIdle(Arc::new(AtomicU64::new(0)));
    let mut scheduler = MultiVolumeScheduler::new(
        backend.clone(),
        idle,
        storage,
        AppConfig::default(),
        PathExcluder::with_default_data_dir(),
        RootCauseMatcher::builtin(),
        vec!["C:".to_string()],
    );
    let t0 = 1_700_000_000i64;
    scheduler.ensure_baselines(t0).unwrap();
    let quiet_tick = scheduler.tick(t0 + 60).unwrap();
    assert!(quiet_tick.syncs.is_empty());
    assert!(quiet_tick.alerts.is_empty());
    {
        let mut st = backend.state.lock().unwrap();
        st.journal.next_usn = 250;
        st.usn_records = vec![
            RawUsnRecord { usn: 200, timestamp_unix: t0 + 120, frn: Frn(11), parent_frn: Frn(10), reason: reasons::RENAME_OLD_NAME, file_attributes: reasons::ATTR_DIRECTORY, file_name: "BigGame".to_string() },
            RawUsnRecord { usn: 210, timestamp_unix: t0 + 120, frn: Frn(11), parent_frn: Frn(20), reason: reasons::RENAME_NEW_NAME | reasons::CLOSE, file_attributes: reasons::ATTR_DIRECTORY, file_name: "BigGame".to_string() },
        ];
    }
    let still_quiet = scheduler.tick(t0 + 600).unwrap();
    assert!(still_quiet.syncs.is_empty(), "default 15m cadence must remain quiet at 10m");
    let move_tick = scheduler.tick(t0 + 900).unwrap();
    assert_eq!(move_tick.syncs.len(), 1);
    assert!(move_tick.alerts.is_empty(), "3 GB move must not trigger false spike alert");
    let spike_bytes = (25 * GIB) / 10;
    {
        let mut st = backend.state.lock().unwrap();
        st.live_sizes.insert(Frn(99), (spike_bytes, 1));
        st.space.free_bytes = 100 * GIB - spike_bytes;
        st.journal.next_usn = 400;
        st.usn_records.push(RawUsnRecord { usn: 350, timestamp_unix: t0 + 960, frn: Frn(99), parent_frn: Frn(30), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: "ext4.vhdx".to_string() });
    }
    let wake_tick = scheduler.tick(t0 + 960).unwrap();
    assert_eq!(wake_tick.watchdog_wakes, vec!["C:".to_string()]);
    assert_eq!(wake_tick.syncs[0].sync_kind, SyncKind::Watchdog);
    assert_eq!(wake_tick.alerts.len(), 1);
    assert!(matches!(wake_tick.alerts[0].kind, AlertKind::StorageSpike { window_secs } if window_secs >= 900));
    assert_eq!(wake_tick.alerts[0].delta_bytes, spike_bytes as i64);
    {
        let mut st = backend.state.lock().unwrap();
        st.live_sizes.insert(Frn(100), (spike_bytes, 1));
        st.space.free_bytes = 100 * GIB - 2 * spike_bytes;
        st.journal.next_usn = 500;
        st.usn_records.push(RawUsnRecord { usn: 450, timestamp_unix: t0 + 1020, frn: Frn(100), parent_frn: Frn(30), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: "docker_data.vhdx".to_string() });
    }
    let cooldown_tick = scheduler.tick(t0 + 1020).unwrap();
    assert_eq!(cooldown_tick.watchdog_wakes, vec!["C:".to_string()]);
    assert!(cooldown_tick.alerts.is_empty(), "cooldown must suppress repeated alert for same source");
    scheduler.storage_mut().add_ignore_rule(r"C:\WSL", t0 + 1020, Some(3600)).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        st.live_sizes.insert(Frn(101), (spike_bytes, 1));
        st.space.free_bytes = 100 * GIB - 3 * spike_bytes;
        st.journal.next_usn = 600;
        st.usn_records.push(RawUsnRecord { usn: 550, timestamp_unix: t0 + 3600, frn: Frn(101), parent_frn: Frn(30), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: "extra.vhdx".to_string() });
    }
    let muted_tick = scheduler.tick(t0 + 3600).unwrap();
    assert!(muted_tick.alerts.is_empty(), "active 1h mute must suppress alert after cooldown expires");
}

#[test]
fn idle_confirm_upgrades_estimated_storm_automatically_when_machine_is_idle() {
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("idle_confirm.db")).unwrap();
    let baseline = vec![entry(5, 5, "", 0, true), entry(10, 5, "node_modules", 0, true)];
    let backend = SimBackend::new(100 * GIB, baseline);
    let idle_secs = Arc::new(AtomicU64::new(0));
    let mut scheduler = MultiVolumeScheduler::new(
        backend.clone(),
        MockIdle(idle_secs.clone()),
        storage,
        AppConfig::default(),
        PathExcluder::with_default_data_dir(),
        RootCauseMatcher::builtin(),
        vec!["C:".to_string()],
    );
    let t0 = 1_700_000_000i64;
    scheduler.ensure_baselines(t0).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        for i in 0..600u64 {
            let frn = Frn(5000 + i);
            st.live_sizes.insert(frn, (8192, 1));
            st.usn_records.push(RawUsnRecord { usn: 200 + i as i64, timestamp_unix: t0 + 600, frn, parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: format!("pkg_{i}.js") });
        }
        st.journal.next_usn = 1000;
        st.space.free_bytes = 100 * GIB - 600 * 8192;
    }
    let sync_tick = scheduler.tick(t0 + 900).unwrap();
    assert!(sync_tick.syncs[0].estimated_entries > 500);
    assert!(scheduler.has_pending_estimates("C:"));
    assert!(sync_tick.idle_confirmations.is_empty());
    idle_secs.store(400, Ordering::Relaxed);
    let idle_tick = scheduler.tick(t0 + 960).unwrap();
    assert_eq!(idle_tick.idle_confirmations.len(), 1);
    assert!(idle_tick.idle_confirmations[0].confirmed_frns > 500);
    assert!(!scheduler.has_pending_estimates("C:"));
}

#[test]
fn battery_mode_relaxes_cadence_to_30m_defers_idle_confirm_and_pure_collector_skips_alerts() {
    use std::sync::atomic::AtomicBool;
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("battery_pure.db")).unwrap();
    let baseline = vec![entry(5, 5, "", 0, true), entry(10, 5, "Build", 0, true)];
    let backend = SimBackend::new(100 * GIB, baseline);
    let idle_secs = Arc::new(AtomicU64::new(600));
    let on_battery = Arc::new(AtomicBool::new(true));
    let bat_flag = on_battery.clone();
    let mut cfg = AppConfig::default();
    cfg.user.alerts_enabled = false;
    let mut scheduler = MultiVolumeScheduler::new(
        backend.clone(),
        MockIdle(idle_secs),
        storage,
        cfg,
        PathExcluder::with_default_data_dir(),
        RootCauseMatcher::builtin(),
        vec!["C:".to_string()],
    )
    .with_power_probe(move || bat_flag.load(Ordering::Relaxed));
    let t0 = 1_700_000_000i64;
    scheduler.ensure_baselines(t0).unwrap();
    assert!(!scheduler.has_pending_estimates("C:"));
    {
        let mut st = backend.state.lock().unwrap();
        for i in 0..600u64 {
            let frn = Frn(7000 + i);
            st.live_sizes.insert(frn, (8192, 1));
            st.usn_records.push(RawUsnRecord { usn: 200 + i as i64, timestamp_unix: t0 + 900, frn, parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: format!("b_{i}.o") });
        }
        st.journal.next_usn = 1000;
        st.space.free_bytes = 100 * GIB - 600 * 8192;
    }
    let bat_15m = scheduler.tick(t0 + 900).unwrap();
    assert!(bat_15m.syncs.is_empty(), "battery mode must relax cadence from 15m to 30m");
    assert!(!bat_15m.retention_ran, "battery mode must defer retention compaction");
    let bat_30m = scheduler.tick(t0 + 1800).unwrap();
    assert_eq!(bat_30m.syncs.len(), 1);
    assert!(scheduler.has_pending_estimates("C:"));
    assert!(bat_30m.idle_confirmations.is_empty(), "battery mode must defer idle_confirm");
    assert!(!bat_30m.retention_ran);
    {
        let mut st = backend.state.lock().unwrap();
        let spike = 3 * GIB;
        st.live_sizes.insert(Frn(9999), (spike, 1));
        st.space.free_bytes -= spike;
        st.journal.next_usn = 1100;
        st.usn_records.push(RawUsnRecord { usn: 1050, timestamp_unix: t0 + 1860, frn: Frn(9999), parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: "huge.bin".to_string() });
    }
    let pure_spike = scheduler.tick(t0 + 1860).unwrap();
    assert_eq!(pure_spike.watchdog_wakes, vec!["C:".to_string()]);
    assert!(pure_spike.alerts.is_empty(), "pure collector with alerts_enabled=false must emit zero alerts");
    on_battery.store(false, Ordering::Relaxed);
    let ac_tick = scheduler.tick(t0 + 4000).unwrap();
    assert_eq!(ac_tick.idle_confirmations.len(), 1, "plugged-in AC tick must run deferred idle_confirm");
    assert!(ac_tick.retention_ran, "plugged-in AC tick must run deferred retention");
    assert!(!scheduler.has_pending_estimates("C:"));
}
