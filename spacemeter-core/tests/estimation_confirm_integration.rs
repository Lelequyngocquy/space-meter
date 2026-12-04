use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    ClusterCount, EstimateStatus, Frn, FrnEntry, PathExcluder, QueryRange, RawUsnRecord, Result, Storage, SyncConfig,
    SyncEngine, SyncKind, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;
use tempfile::tempdir;

struct StormState {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    baseline: Vec<FrnEntry>,
    usn_records: Vec<RawUsnRecord>,
    live_sizes: HashMap<Frn, (u64, u16)>,
}

struct StormBackend {
    state: Mutex<StormState>,
    size_queries: AtomicUsize,
}

impl StormBackend {
    fn new(free_bytes: u64, baseline: Vec<FrnEntry>) -> Self {
        Self {
            state: Mutex::new(StormState {
                space: VolumeSpaceInfo { total_bytes: 500_000_000_000, free_bytes, cluster_size: 4096 },
                journal: UsnJournalState { journal_id: 7, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
                baseline,
                usn_records: Vec::new(),
                live_sizes: HashMap::new(),
            }),
            size_queries: AtomicUsize::new(0),
        }
    }
}

impl VolumeBackend for StormBackend {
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
        self.size_queries.fetch_add(1, Ordering::Relaxed);
        Ok(self.state.lock().unwrap().live_sizes.get(&frn).copied())
    }
}

fn dir_entry(frn: u64, parent: u64, name: &str) -> FrnEntry {
    FrnEntry { frn: Frn(frn), parent_frn: Frn(parent), name: name.to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }
}

#[test]
fn storm_of_5000_small_files_plus_500mb_file_estimates_fast_and_confirms_exact() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("storm.db")).unwrap();
    let baseline = vec![dir_entry(5, 5, ""), dir_entry(10, 5, "node_modules"), dir_entry(20, 5, "Downloads")];
    let initial_free = 10 * 1_073_741_824u64;
    let backend = StormBackend::new(initial_free, baseline);
    let mut engine = SyncEngine::new(&backend, &mut storage, PathExcluder::with_default_data_dir(), SyncConfig::default());
    let vol = engine.scan_baseline("C:", "guid-storm".to_string(), Some(1000)).unwrap();
    let mut true_small_bytes = 0u64;
    let big_file_bytes = 500 * 1_048_576u64;
    {
        let mut st = backend.state.lock().unwrap();
        let mut recs = Vec::with_capacity(5001);
        for i in 0..5000u64 {
            let frn = Frn(10_000 + i);
            let bytes = if i % 2 == 0 { 8192 } else { 16384 };
            true_small_bytes += bytes;
            st.live_sizes.insert(frn, (bytes, 1));
            recs.push(RawUsnRecord { usn: 200 + i as i64, timestamp_unix: 1600, frn, parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: format!("mod_{i}.js") });
        }
        let big_frn = Frn(99_999);
        st.live_sizes.insert(big_frn, (big_file_bytes, 1));
        recs.push(RawUsnRecord { usn: 9000, timestamp_unix: 1600, frn: big_frn, parent_frn: Frn(20), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: "installer.iso".to_string() });
        st.usn_records = recs;
        st.journal.next_usn = 9500;
        st.space.free_bytes = initial_free - true_small_bytes - big_file_bytes;
    }
    let start = Instant::now();
    let summary = engine.sync_volume("C:", SyncKind::Scheduled, Some(1600)).unwrap();
    let elapsed_ms = start.elapsed().as_millis();
    let budget_ms = if cfg!(debug_assertions) { 2_000 } else { 200 };
    assert!(elapsed_ms < budget_ms, "estimation storm took {elapsed_ms} ms (budget < {budget_ms} ms)");
    assert!(summary.estimated_entries > 4900);
    assert!(backend.size_queries.load(Ordering::Relaxed) < 100, "should only probe sampled + large files");
    let est_report = engine.storage().query_interval(vol.volume_id, QueryRange::new(1500, 1700).unwrap(), 10, 10).unwrap();
    assert!(est_report.has_estimated);
    let dl_est = est_report.top_folders.iter().find(|f| f.dir_frn == Frn(20)).unwrap();
    assert_eq!(dl_est.delta_bytes, big_file_bytes as i64);
    assert_eq!(dl_est.estimate_status, EstimateStatus::Exact);
    let nm_est = est_report.top_folders.iter().find(|f| f.dir_frn == Frn(10)).unwrap();
    assert_eq!(nm_est.estimate_status, EstimateStatus::Estimated);
    let confirm = engine.confirm_estimates("C:", Some(Frn(10)), Some(1650)).unwrap();
    assert_eq!(confirm.confirmed_frns, summary.estimated_entries);
    let exact_report = storage.query_interval(vol.volume_id, QueryRange::new(1500, 1700).unwrap(), 10, 10).unwrap();
    assert!(!exact_report.has_estimated);
    let nm_exact = exact_report.top_folders.iter().find(|f| f.dir_frn == Frn(10)).unwrap();
    assert_eq!(nm_exact.delta_bytes, true_small_bytes as i64);
    assert_eq!(nm_exact.estimate_status, EstimateStatus::Exact);
}

#[test]
fn deleting_estimated_storm_before_confirm_nets_cleanly_to_zero() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("est_del.db")).unwrap();
    let baseline = vec![dir_entry(5, 5, ""), dir_entry(10, 5, "temp_build")];
    let initial_free = 2 * 1_073_741_824u64;
    let backend = StormBackend::new(initial_free, baseline);
    let mut engine = SyncEngine::new(&backend, &mut storage, PathExcluder::with_default_data_dir(), SyncConfig::default());
    let vol = engine.scan_baseline("C:", "guid-del".to_string(), Some(1000)).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        for i in 0..600u64 {
            let frn = Frn(20_000 + i);
            st.live_sizes.insert(frn, (8192, 1));
            st.usn_records.push(RawUsnRecord { usn: 200 + i as i64, timestamp_unix: 1600, frn, parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: format!("t_{i}.o") });
        }
        st.journal.next_usn = 1000;
        st.space.free_bytes = initial_free - 600 * 8192;
    }
    engine.sync_volume("C:", SyncKind::Scheduled, Some(1600)).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        st.usn_records.clear();
        st.live_sizes.clear();
        for i in 0..600u64 {
            let frn = Frn(20_000 + i);
            st.usn_records.push(RawUsnRecord { usn: 1100 + i as i64, timestamp_unix: 2200, frn, parent_frn: Frn(10), reason: reasons::FILE_DELETE | reasons::CLOSE, file_attributes: 0x20, file_name: format!("t_{i}.o") });
        }
        st.journal.next_usn = 2000;
        st.space.free_bytes = initial_free;
    }
    engine.sync_volume("C:", SyncKind::Scheduled, Some(2200)).unwrap();
    let report = storage.query_interval(vol.volume_id, QueryRange::new(1500, 2300).unwrap(), 10, 10).unwrap();
    assert!(report.top_folders.is_empty());
    assert_eq!(report.tracked_delta_bytes, 0);
}
