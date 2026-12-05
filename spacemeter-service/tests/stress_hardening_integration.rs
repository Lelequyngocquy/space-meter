use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    current_process_handle_count, current_process_memory_bytes, derive_level_interval_report, AlertKind, AppConfig,
    ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder, QueryRange, RawUsnRecord, Result, RootCauseMatcher,
    Storage, SyncCommitBatch, SyncConfig, SyncEngine, SyncKind, UsnJournalState, VolumeBackend, VolumeSnapshot,
    VolumeSpaceInfo,
};
use spacemeter_service::{IdleDetector, MultiVolumeScheduler};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

const MIB: u64 = 1_048_576;
const GIB: u64 = 1_073_741_824;
static PROCESS_METRIC_LOCK: Mutex<()> = Mutex::new(());

struct StressState {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    baseline: Vec<FrnEntry>,
    usn_records: Vec<RawUsnRecord>,
    live_sizes: HashMap<Frn, (u64, u16)>,
}

#[derive(Clone)]
struct StressBackend {
    state: Arc<Mutex<StressState>>,
    size_queries: Arc<AtomicUsize>,
}

impl StressBackend {
    fn new(space: VolumeSpaceInfo, journal: UsnJournalState, baseline: Vec<FrnEntry>) -> Self {
        Self {
            state: Arc::new(Mutex::new(StressState { space, journal, baseline, usn_records: Vec::new(), live_sizes: HashMap::new() })),
            size_queries: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl VolumeBackend for StressBackend {
    fn query_space(&self, _drive: &str) -> Result<VolumeSpaceInfo> {
        Ok(self.state.lock().unwrap().space)
    }
    fn query_usn_journal(&self, _drive: &str) -> Result<UsnJournalState> {
        Ok(self.state.lock().unwrap().journal)
    }
    fn scan_baseline(&self, _drive: &str) -> Result<Vec<FrnEntry>> {
        Ok(self.state.lock().unwrap().baseline.clone())
    }
    fn read_usn_since(&self, _drive: &str, _journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        let st = self.state.lock().unwrap();
        let recs = st.usn_records.iter().filter(|r| r.usn > start_usn).cloned().collect();
        Ok((recs, st.journal.next_usn))
    }
    fn query_allocated_size(&self, _drive: &str, frn: Frn) -> Result<Option<(u64, u16)>> {
        self.size_queries.fetch_add(1, Ordering::Relaxed);
        Ok(self.state.lock().unwrap().live_sizes.get(&frn).copied())
    }
}

struct ZeroIdle;
impl IdleDetector for ZeroIdle {
    fn idle_seconds(&self) -> u64 {
        0
    }
}

#[test]
fn scenario_1_storm_100k_files_create_confirm_and_delete() {
    let _serial = PROCESS_METRIC_LOCK.lock().unwrap();
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("storm100k.db")).unwrap();
    let mut baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(50), parent_frn: Frn(5), name: "VMs".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    for d in 0..10u64 {
        baseline.push(FrnEntry { frn: Frn(100 + d), parent_frn: Frn(5), name: format!("pkg_{d}"), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 });
    }
    let initial_free = 200 * GIB;
    let backend = StressBackend::new(
        VolumeSpaceInfo { total_bytes: 500 * GIB, free_bytes: initial_free, cluster_size: 4096 },
        UsnJournalState { journal_id: 10, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        baseline,
    );
    let mut engine = SyncEngine::new(&backend, &mut storage, PathExcluder::with_default_data_dir(), SyncConfig::default());
    let vol = engine.scan_baseline("C:", "guid-100k".to_string(), Some(1000)).unwrap();
    let small_count = 100_000u64;
    let small_size = 8192u64;
    let big_size = 500 * MIB;
    {
        let mut st = backend.state.lock().unwrap();
        let mut recs = Vec::with_capacity((small_count + 1) as usize);
        for i in 0..small_count {
            let frn = Frn(10_000 + i);
            let parent = Frn(100 + (i % 10));
            st.live_sizes.insert(frn, (small_size, 1));
            recs.push(RawUsnRecord { usn: 200 + i as i64, timestamp_unix: 2000, frn, parent_frn: parent, reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: format!("f_{i}.js") });
        }
        let big_frn = Frn(500_000);
        st.live_sizes.insert(big_frn, (big_size, 1));
        recs.push(RawUsnRecord { usn: 200 + small_count as i64, timestamp_unix: 2000, frn: big_frn, parent_frn: Frn(50), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: "disk.vhdx".to_string() });
        st.usn_records = recs;
        st.journal.next_usn = 300 + small_count as i64;
        st.space.free_bytes = initial_free - (small_count * small_size) - big_size;
    }
    let summary = engine.sync_volume("C:", SyncKind::Scheduled, Some(2000)).unwrap();
    assert!(summary.estimated_entries >= 99_000 && summary.estimated_entries < small_count as usize);
    assert!(backend.size_queries.load(Ordering::Relaxed) < 1000, "estimation must avoid 100k OpenFileById syscalls");
    let est_report = engine.storage().query_interval(vol.volume_id, QueryRange::new(1500, 2100).unwrap(), 20, 10).unwrap();
    assert!(est_report.has_estimated);
    let vm_est = est_report.top_folders.iter().find(|f| f.dir_frn == Frn(50)).unwrap();
    assert_eq!(vm_est.delta_bytes, big_size as i64);
    assert_eq!(vm_est.estimate_status, EstimateStatus::Exact);
    let confirm = engine.confirm_estimates("C:", None, Some(2100)).unwrap();
    assert_eq!(confirm.confirmed_frns, summary.estimated_entries);
    let exact_report = engine.storage().query_interval(vol.volume_id, QueryRange::new(1500, 2200).unwrap(), 20, 10).unwrap();
    assert!(!exact_report.has_estimated);
    let storm_sum: i64 = exact_report.top_folders.iter().filter(|f| f.dir_frn != Frn(50)).map(|f| f.delta_bytes).sum();
    assert_eq!(storm_sum, (small_count * small_size) as i64);
    assert_eq!(engine.storage().subtree_allocated_clusters(vol.volume_id, Frn(100)).unwrap() * 4096, 10_000 * small_size);
    {
        let mut st = backend.state.lock().unwrap();
        let base_usn = st.journal.next_usn + 10;
        let mut del_recs = Vec::with_capacity(small_count as usize);
        for i in 0..small_count {
            let frn = Frn(10_000 + i);
            let parent = Frn(100 + (i % 10));
            st.live_sizes.remove(&frn);
            del_recs.push(RawUsnRecord { usn: base_usn + i as i64, timestamp_unix: 2500, frn, parent_frn: parent, reason: reasons::FILE_DELETE | reasons::CLOSE, file_attributes: 0x20, file_name: format!("f_{i}.js") });
        }
        st.usn_records = del_recs;
        st.journal.next_usn = base_usn + small_count as i64 + 10;
        st.space.free_bytes = initial_free - big_size;
    }
    let _ = engine.sync_volume("C:", SyncKind::Scheduled, Some(2500)).unwrap();
    let net_report = engine.storage().query_interval(vol.volume_id, QueryRange::new(1500, 2600).unwrap(), 20, 10).unwrap();
    assert_eq!(net_report.top_folders.len(), 1);
    assert_eq!(net_report.top_folders[0].dir_frn, Frn(50));
    assert_eq!(engine.storage().subtree_allocated_clusters(vol.volume_id, Frn(100)).unwrap(), 0);
    assert!(engine.storage().integrity_ok().unwrap());
}

#[test]
fn scenario_2_long_lived_unclosed_vhdx_grows_5gb_triggers_spike_toast() {
    let _serial = PROCESS_METRIC_LOCK.lock().unwrap();
    let dir = tempdir().unwrap();
    let storage = Storage::open(dir.path().join("vhdx_open.db")).unwrap();
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "dev".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(12), parent_frn: Frn(11), name: "AppData".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(13), parent_frn: Frn(12), name: "Local".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(14), parent_frn: Frn(13), name: "Docker".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(15), parent_frn: Frn(14), name: "wsl".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(16), parent_frn: Frn(15), name: "data".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(20), parent_frn: Frn(16), name: "ext4.vhdx".to_string(), allocated_clusters: ClusterCount((10 * GIB / 4096) as u32), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let backend = StressBackend::new(
        VolumeSpaceInfo { total_bytes: 500 * GIB, free_bytes: 200 * GIB, cluster_size: 4096 },
        UsnJournalState { journal_id: 20, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        baseline,
    );
    let mut sched = MultiVolumeScheduler::new(backend.clone(), ZeroIdle, storage, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    sched.ensure_baselines(10_000).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        st.usn_records.push(RawUsnRecord { usn: 200, timestamp_unix: 10_060, frn: Frn(20), parent_frn: Frn(16), reason: reasons::DATA_EXTEND, file_attributes: 0x20, file_name: "ext4.vhdx".to_string() });
        st.live_sizes.insert(Frn(20), (15 * GIB, 1));
        st.journal.next_usn = 210;
        st.space.free_bytes -= 5 * GIB;
    }
    let tick1 = sched.tick(10_060).unwrap();
    assert_eq!(tick1.watchdog_wakes, vec!["C:".to_string()]);
    assert_eq!(tick1.syncs[0].tracked_delta_bytes, (5 * GIB) as i64);
    assert_eq!(tick1.alerts.len(), 1);
    assert!(matches!(tick1.alerts[0].kind, AlertKind::StorageSpike { .. }));
    assert_eq!(tick1.alerts[0].root_cause_id.as_deref(), Some("wsl_docker_vhdx"));
    assert_eq!(tick1.alerts[0].delta_bytes, (5 * GIB) as i64);
    {
        let mut st = backend.state.lock().unwrap();
        st.live_sizes.insert(Frn(20), (16 * GIB, 1));
        st.space.free_bytes -= GIB;
    }
    let tick2 = sched.tick(10_660).unwrap();
    assert_eq!(tick2.syncs[0].tracked_delta_bytes, GIB as i64, "persisted dirty_open_files must catch ongoing unclosed VHDX growth with zero new USN records");
    let vol = sched.storage().get_volume_by_drive("C:").unwrap().unwrap();
    assert_eq!(sched.storage().subtree_allocated_clusters(vol.volume_id, Frn(16)).unwrap() * 4096, 16 * GIB);
}

#[test]
fn scenario_3_usn_wrap_around_and_abrupt_crash_recovery() {
    let _serial = PROCESS_METRIC_LOCK.lock().unwrap();
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("crash_wrap.db");
    let baseline_v1 = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Work".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "model.bin".to_string(), allocated_clusters: ClusterCount((100 * MIB / 4096) as u32), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let backend = StressBackend::new(
        VolumeSpaceInfo { total_bytes: 500 * GIB, free_bytes: 250 * GIB, cluster_size: 4096 },
        UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        baseline_v1,
    );
    let vol_id = {
        let mut storage = Storage::open(&db_path).unwrap();
        let mut engine = SyncEngine::new(&backend, &mut storage, PathExcluder::with_default_data_dir(), SyncConfig::default());
        let vol = engine.scan_baseline("C:", "guid-crash".to_string(), Some(1000)).unwrap();
        let bad_batch = SyncCommitBatch {
            volume_id: vol.volume_id + 42,
            journal_id: 1,
            new_last_usn: 999,
            sync_ts: 1200,
            upserted_frns: vec![FrnEntry { frn: Frn(99), parent_frn: Frn(10), name: "corrupt.tmp".to_string(), allocated_clusters: ClusterCount(100), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }],
            deleted_frns: vec![Frn(11)],
            folder_deltas: vec![],
            file_events: vec![],
            snapshot: VolumeSnapshot { volume_id: vol.volume_id + 42, ts: 1200, total_bytes: 500 * GIB, free_bytes: 249 * GIB, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled },
        };
        assert!(storage.commit_sync_batch(&bad_batch).is_err());
        vol.volume_id
    };
    let reopened = Storage::open(&db_path).unwrap();
    assert!(reopened.integrity_ok().unwrap());
    assert_eq!(reopened.get_volume_by_drive("C:").unwrap().unwrap().last_usn, 100);
    assert_eq!(reopened.subtree_allocated_clusters(vol_id, Frn(10)).unwrap() * 4096, 100 * MIB);
    {
        let mut st = backend.state.lock().unwrap();
        st.journal = UsnJournalState { journal_id: 2, first_usn: 50_000, next_usn: 60_000, lowest_valid_usn: 50_000 };
        st.baseline = vec![
            FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Work".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "model.bin".to_string(), allocated_clusters: ClusterCount((600 * MIB / 4096) as u32), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(12), parent_frn: Frn(10), name: "cache.dat".to_string(), allocated_clusters: ClusterCount((200 * MIB / 4096) as u32), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        ];
        st.space.free_bytes -= 700 * MIB;
    }
    let mut sched = MultiVolumeScheduler::new(backend.clone(), ZeroIdle, reopened, AppConfig::default(), PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    sched.ensure_baselines(2000).unwrap();
    let tick = sched.tick(2000).unwrap();
    assert_eq!(tick.syncs[0].sync_kind, SyncKind::ResyncGap);
    assert_eq!(tick.syncs[0].tracked_delta_bytes, (700 * MIB) as i64);
    let rep = sched.storage().query_interval(vol_id, QueryRange::new(1500, 2100).unwrap(), 20, 10).unwrap();
    assert_eq!(rep.resync_gaps, vec![2000]);
    assert_eq!(sched.storage().subtree_allocated_clusters(vol_id, Frn(10)).unwrap() * 4096, 800 * MIB);
    assert!(sched.storage().integrity_ok().unwrap());
}

#[test]
fn scenario_4_24h_soak_ram_db_cap_and_zero_handle_leak() {
    let _serial = PROCESS_METRIC_LOCK.lock().unwrap();
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("soak24h.db");
    let storage = Storage::open(&db_path).unwrap();
    let baseline = vec![
        FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Logs".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
    ];
    let backend = StressBackend::new(
        VolumeSpaceInfo { total_bytes: 500 * GIB, free_bytes: 250 * GIB, cluster_size: 4096 },
        UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
        baseline,
    );
    let mut cfg = AppConfig::default();
    cfg.system.max_db_bytes = 4 * MIB;
    let mut sched = MultiVolumeScheduler::new(backend.clone(), ZeroIdle, storage, cfg, PathExcluder::with_default_data_dir(), RootCauseMatcher::builtin(), vec!["C:".to_string()]);
    let start_ts = 1_700_000_000i64;
    sched.ensure_baselines(start_ts).unwrap();
    let mut warmup_handles = 0u32;
    let mut warmup_ws = 0u64;
    for cycle in 1..=144i64 {
        let ts = start_ts + cycle * 600;
        let frn = Frn(10_000 + cycle as u64);
        {
            let mut st = backend.state.lock().unwrap();
            let usn = st.journal.next_usn + 10;
            st.live_sizes.insert(frn, (2 * MIB, 1));
            st.usn_records.push(RawUsnRecord { usn, timestamp_unix: ts, frn, parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: format!("log_{cycle:03}.bin") });
            st.journal.next_usn = usn + 1;
            st.space.free_bytes -= 2 * MIB;
        }
        let _ = sched.tick(ts).unwrap();
        let vol = sched.storage().get_volume_by_drive("C:").unwrap().unwrap();
        let series = sched.storage().query_folder_level(vol.volume_id, r"C:\", QueryRange::new(start_ts, ts).unwrap(), 24).unwrap();
        let derived = derive_level_interval_report(&series, 0, 24).unwrap();
        assert!(derived.tracked_delta_bytes > 0);
        if cycle == 5 {
            warmup_handles = current_process_handle_count();
            warmup_ws = current_process_memory_bytes().0;
        }
    }
    let final_handles = current_process_handle_count();
    let final_ws = current_process_memory_bytes().0;
    let db_bytes = sched.storage().db_size_bytes().unwrap();
    assert!(final_handles <= warmup_handles + 8, "Win32 handle leak detected: warmup={warmup_handles}, final={final_handles}");
    assert!(final_ws.saturating_sub(warmup_ws) < 15 * MIB, "working set grew too much during 24h soak: warmup={warmup_ws}, final={final_ws}");
    assert!(db_bytes < 150 * MIB, "SQLite DB exceeded 150 MiB ceiling: {db_bytes}");
    assert!(sched.storage().integrity_ok().unwrap());
}
