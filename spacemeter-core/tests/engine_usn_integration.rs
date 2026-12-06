use spacemeter_core::ntfs::mft::query_file_allocated_by_frn;
use spacemeter_core::ntfs::usn::reasons;
use spacemeter_core::{
    ClusterCount, EstimateStatus, FileEventKind, Frn, FrnEntry, PathExcluder, QueryRange, RawUsnRecord, Result,
    Storage, SyncConfig, SyncEngine, SyncKind, UsnJournalState, VolumeBackend, VolumeSpaceInfo,
};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tempfile::tempdir;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};

struct MockState {
    space: VolumeSpaceInfo,
    journal: UsnJournalState,
    baseline: Vec<FrnEntry>,
    usn_records: Vec<RawUsnRecord>,
    live_sizes: HashMap<Frn, (u64, u16)>,
}

struct MockBackend {
    state: Mutex<MockState>,
    batch_calls: AtomicUsize,
}

impl MockBackend {
    fn new(free_bytes: u64, baseline: Vec<FrnEntry>) -> Self {
        let mut live_sizes = HashMap::new();
        for e in &baseline {
            if !e.is_dir {
                live_sizes.insert(e.frn, (e.allocated_clusters.to_bytes(4096), e.hardlink_count));
            }
        }
        Self {
            state: Mutex::new(MockState {
                space: VolumeSpaceInfo { total_bytes: 500_000_000_000, free_bytes, cluster_size: 4096 },
                journal: UsnJournalState { journal_id: 1, first_usn: 0, next_usn: 100, lowest_valid_usn: 0 },
                baseline,
                usn_records: Vec::new(),
                live_sizes,
            }),
            batch_calls: AtomicUsize::new(0),
        }
    }
}

impl VolumeBackend for MockBackend {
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

    fn query_allocated_sizes_batch(&self, _drive_letter: &str, frns: &[Frn]) -> Result<Vec<Option<(u64, u16)>>> {
        self.batch_calls.fetch_add(1, Ordering::Relaxed);
        let st = self.state.lock().unwrap();
        Ok(frns.iter().map(|frn| st.live_sizes.get(frn).copied()).collect())
    }
}

fn entry(frn: u64, parent: u64, name: &str, bytes: u64, is_dir: bool) -> FrnEntry {
    FrnEntry { frn: Frn(frn), parent_frn: Frn(parent), name: name.to_string(), allocated_clusters: ClusterCount::from_bytes(bytes, 4096).unwrap(), is_dir, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }
}

#[test]
fn handles_create_delete_coalescing_move_subtree_dirty_open_and_hidden_space() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("engine.db")).unwrap();
    let baseline = vec![
        entry(5, 5, "", 0, true),
        entry(10, 5, "Downloads", 0, true),
        entry(11, 10, "BigFolder", 0, true),
        entry(12, 11, "iso.bin", 10 * 1_048_576, false),
        entry(20, 5, "Archive", 0, true),
        entry(30, 5, "WSL", 0, true),
        entry(31, 30, "ext4.vhdx", 4 * 1_048_576, false),
        entry(40, 10, "old.log", 2 * 1_048_576, false),
    ];
    let backend = MockBackend::new(100 * 1_048_576, baseline);
    let mut engine = SyncEngine::new(&backend, &mut storage, PathExcluder::from_prefixes([r"C:\ProgramData\SpaceMeter"]), SyncConfig::default());
    let vol = engine.scan_baseline("C:", "guid-1".to_string(), Some(1000)).unwrap();
    assert!(engine.dirty_open_files().contains(&Frn(31)));
    {
        let mut st = backend.state.lock().unwrap();
        st.live_sizes.insert(Frn(31), (9 * 1_048_576, 1));
        st.live_sizes.remove(&Frn(40));
        st.space.free_bytes = (100 - 3 - 1) * 1_048_576;
        st.journal.next_usn = 500;
        st.usn_records = vec![
            RawUsnRecord { usn: 150, timestamp_unix: 1600, frn: Frn(99), parent_frn: Frn(10), reason: reasons::FILE_CREATE, file_attributes: 0x20, file_name: "tmp.obj".to_string() },
            RawUsnRecord { usn: 160, timestamp_unix: 1600, frn: Frn(99), parent_frn: Frn(10), reason: reasons::FILE_DELETE | reasons::CLOSE, file_attributes: 0x20, file_name: "tmp.obj".to_string() },
            RawUsnRecord { usn: 200, timestamp_unix: 1600, frn: Frn(40), parent_frn: Frn(10), reason: reasons::FILE_DELETE | reasons::CLOSE, file_attributes: 0x20, file_name: "old.log".to_string() },
            RawUsnRecord { usn: 250, timestamp_unix: 1600, frn: Frn(11), parent_frn: Frn(10), reason: reasons::RENAME_OLD_NAME, file_attributes: reasons::ATTR_DIRECTORY, file_name: "BigFolder".to_string() },
            RawUsnRecord { usn: 260, timestamp_unix: 1600, frn: Frn(11), parent_frn: Frn(20), reason: reasons::RENAME_NEW_NAME | reasons::CLOSE, file_attributes: reasons::ATTR_DIRECTORY, file_name: "BigFolder".to_string() },
            RawUsnRecord { usn: 300, timestamp_unix: 1600, frn: Frn(31), parent_frn: Frn(30), reason: reasons::DATA_EXTEND, file_attributes: 0x20, file_name: "ext4.vhdx".to_string() },
        ];
    }
    let summary = engine.sync_volume("C:", SyncKind::Scheduled, Some(1600)).unwrap();
    assert_eq!(summary.cancelled_transient_count, 1);
    assert_eq!(summary.tracked_delta_bytes, 3 * 1_048_576);
    assert_eq!(summary.hidden_delta_bytes, 1_048_576);
    let report = storage.query_interval(vol.volume_id, QueryRange::new(1500, 1700).unwrap(), 10, 10).unwrap();
    let dl = report.top_folders.iter().find(|f| f.dir_frn == Frn(10)).unwrap();
    assert_eq!(dl.delta_bytes, -2 * 1_048_576);
    assert_eq!(dl.moved_bytes, -10 * 1_048_576);
    let arch = report.top_folders.iter().find(|f| f.dir_frn == Frn(20)).unwrap();
    assert_eq!(arch.delta_bytes, 0);
    assert_eq!(arch.moved_bytes, 10 * 1_048_576);
    let wsl = report.top_folders.iter().find(|f| f.dir_frn == Frn(30)).unwrap();
    assert_eq!(wsl.delta_bytes, 5 * 1_048_576);
    assert!(report.top_files.iter().any(|f| f.file_name == "ext4.vhdx" && f.event_kind == FileEventKind::Grow));
    assert!(report.top_files.iter().any(|f| f.file_name == "old.log" && f.event_kind == FileEventKind::Delete));
}

#[test]
fn recovers_from_usn_wrap_around_with_mft_reconciliation_gap() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("wrap.db")).unwrap();
    let baseline = vec![entry(5, 5, "", 0, true), entry(10, 5, "Games", 0, true), entry(11, 10, "pak0.pak", 2 * 1_048_576, false)];
    let backend = MockBackend::new(50 * 1_048_576, baseline);
    let mut engine = SyncEngine::new(&backend, &mut storage, PathExcluder::with_default_data_dir(), SyncConfig::default());
    let vol = engine.scan_baseline("C:", "guid-2".to_string(), Some(1000)).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        st.journal.lowest_valid_usn = 500;
        st.journal.next_usn = 900;
        st.space.free_bytes = 44 * 1_048_576;
        st.baseline = vec![
            entry(5, 5, "", 0, true),
            entry(10, 5, "Games", 0, true),
            entry(11, 10, "pak0.pak", 8 * 1_048_576, false),
        ];
    }
    let summary = engine.sync_volume("C:", SyncKind::Scheduled, Some(2000)).unwrap();
    assert_eq!(summary.sync_kind, SyncKind::ResyncGap);
    assert_eq!(summary.tracked_delta_bytes, 6 * 1_048_576);
    assert_eq!(summary.hidden_delta_bytes, 0);
    let report = storage.query_interval(vol.volume_id, QueryRange::new(1500, 2500).unwrap(), 10, 10).unwrap();
    assert_eq!(report.resync_gaps, vec![2000]);
    assert_eq!(report.top_folders[0].delta_bytes, 6 * 1_048_576);
}

#[test]
fn real_windows_open_file_by_id_tracks_live_open_growth_and_hardlinks() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("live_open.bin");
    let link_path = dir.path().join("live_hardlink.bin");
    let mut file = OpenOptions::new().create(true).truncate(true).write(true).read(true).open(&file_path).unwrap();
    file.write_all(&vec![0xAAu8; 64 * 1024]).unwrap();
    file.flush().unwrap();
    std::fs::hard_link(&file_path, &link_path).unwrap();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info).unwrap() };
    let frn = Frn(((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64));
    let drive = file_path.to_string_lossy().chars().take(2).collect::<String>();
    let (alloc1, links1) = query_file_allocated_by_frn(&drive, frn).unwrap().expect("expected OpenFileById result");
    assert!(alloc1 >= 64 * 1024);
    assert_eq!(links1, 2);
    file.write_all(&vec![0xBBu8; 128 * 1024]).unwrap();
    file.flush().unwrap();
    let (alloc2, _) = query_file_allocated_by_frn(&drive, frn).unwrap().expect("expected updated AllocationSize");
    assert!(alloc2 >= alloc1 + 128 * 1024);
}

#[test]
fn same_batch_new_subdirs_resolve_full_paths_and_confirm_updates_volume_allocated_bytes() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("batch_overlay.db")).unwrap();
    let baseline = vec![entry(5, 5, ".", 0, true)];
    let backend = MockBackend::new(200 * 1_048_576, baseline);
    let mut engine = SyncEngine::new(&backend, &mut storage, PathExcluder::from_prefixes([r"C:\ProgramData\SpaceMeter"]), SyncConfig::default());
    let vol = engine.scan_baseline("C:", "guid-overlay".to_string(), Some(1000)).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        st.live_sizes.insert(Frn(9003), (12 * 1_048_576, 1));
        st.usn_records = vec![
            RawUsnRecord { usn: 110, timestamp_unix: 1600, frn: Frn(9003), parent_frn: Frn(9002), reason: reasons::FILE_CREATE | reasons::DATA_EXTEND | reasons::CLOSE, file_attributes: 0x20, file_name: "crate.rlib".to_string() },
            RawUsnRecord { usn: 120, timestamp_unix: 1600, frn: Frn(9001), parent_frn: Frn(5), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: reasons::ATTR_DIRECTORY, file_name: "Projects".to_string() },
            RawUsnRecord { usn: 130, timestamp_unix: 1600, frn: Frn(9002), parent_frn: Frn(9001), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: reasons::ATTR_DIRECTORY, file_name: "deps".to_string() },
        ];
    }
    engine.sync_volume("C:", SyncKind::Live, Some(1600)).unwrap();
    let l1 = engine.storage().query_folder_level(vol.volume_id, r"C:\", QueryRange::new(1500, 1700).unwrap(), 4).unwrap();
    assert!(l1.direct_series.is_none());
    assert_eq!(l1.series.len(), 1);
    assert_eq!(l1.series[0].path, r"C:\Projects");
    assert_eq!(l1.series[0].current_size_bytes, 12 * 1_048_576);
    {
        let mut st = backend.state.lock().unwrap();
        let mut recs = Vec::with_capacity(520);
        for i in 0..520u64 {
            let f = Frn(20_000 + i);
            st.live_sizes.insert(f, (4096, 1));
            recs.push(RawUsnRecord { usn: 300 + i as i64, timestamp_unix: 1800, frn: f, parent_frn: Frn(9002), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: format!("o_{i}.tmp") });
        }
        st.usn_records = recs;
        st.live_sizes.insert(Frn(20_000), (8 * 1_048_576, 1));
        st.space.free_bytes = 180 * 1_048_576;
    }
    engine.sync_volume("C:", SyncKind::Watchdog, Some(1800)).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        for i in 1..520u64 {
            st.live_sizes.insert(Frn(20_000 + i), (4096, 1));
        }
    }
    engine.confirm_estimates("C:", None, Some(1850)).unwrap();
    let (_, _, fast_alloc, fast_est) = storage.fast_volume_stats(vol.volume_id).unwrap();
    let (_, _, exact_alloc, exact_est) = storage.volume_index_stats(vol.volume_id, 4096).unwrap();
    assert_eq!(fast_est, 0);
    assert_eq!(exact_est, 0);
    assert_eq!(fast_alloc, exact_alloc);
    assert!(backend.batch_calls.load(Ordering::Relaxed) >= 2);
}

#[test]
fn usn_sync_treats_ntfs_resident_allocations_under_cluster_size_as_zero_clusters() {
    let dir = tempdir().unwrap();
    let mut storage = Storage::open(dir.path().join("resident.db")).unwrap();
    let baseline = vec![entry(5, 5, ".", 0, true), entry(10, 5, "DesktopBubbleChat", 0, true)];
    let backend = MockBackend::new(100 * 1_048_576, baseline);
    let mut engine = SyncEngine::new(&backend, &mut storage, PathExcluder::with_default_data_dir(), SyncConfig::default());
    let vol = engine.scan_baseline("C:", "guid-res".to_string(), Some(1000)).unwrap();
    {
        let mut st = backend.state.lock().unwrap();
        st.live_sizes.insert(Frn(101), (56, 1));
        st.live_sizes.insert(Frn(102), (656, 1));
        st.live_sizes.insert(Frn(103), (4095, 1));
        st.live_sizes.insert(Frn(104), (4096, 1));
        st.usn_records = vec![
            RawUsnRecord { usn: 110, timestamp_unix: 1600, frn: Frn(101), parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: "HEAD".to_string() },
            RawUsnRecord { usn: 120, timestamp_unix: 1600, frn: Frn(102), parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: "obj1".to_string() },
            RawUsnRecord { usn: 130, timestamp_unix: 1600, frn: Frn(103), parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: "edge".to_string() },
            RawUsnRecord { usn: 140, timestamp_unix: 1600, frn: Frn(104), parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: "FETCH_HEAD".to_string() },
        ];
    }
    engine.sync_volume("C:", SyncKind::Live, Some(1600)).unwrap();
    assert_eq!(engine.storage().get_frn(vol.volume_id, Frn(101)).unwrap().unwrap().allocated_clusters.0, 0);
    assert_eq!(engine.storage().get_frn(vol.volume_id, Frn(102)).unwrap().unwrap().allocated_clusters.0, 0);
    assert_eq!(engine.storage().get_frn(vol.volume_id, Frn(103)).unwrap().unwrap().allocated_clusters.0, 0);
    assert_eq!(engine.storage().get_frn(vol.volume_id, Frn(104)).unwrap().unwrap().allocated_clusters.0, 1);
    assert_eq!(engine.storage().subtree_allocated_clusters(vol.volume_id, Frn(10)).unwrap(), 1);
    let (_, _, alloc_bytes, _) = engine.storage().fast_volume_stats(vol.volume_id).unwrap();
    assert_eq!(alloc_bytes, 4096);
    {
        let mut st = backend.state.lock().unwrap();
        let mut recs = Vec::with_capacity(520);
        for i in 0..520u64 {
            let f = Frn(20_000 + i);
            st.live_sizes.insert(f, (if i % 2 == 0 { 128 } else { 4096 }, 1));
            recs.push(RawUsnRecord { usn: 300 + i as i64, timestamp_unix: 1800, frn: f, parent_frn: Frn(10), reason: reasons::FILE_CREATE | reasons::CLOSE, file_attributes: 0x20, file_name: format!("r_{i}.txt") });
        }
        st.usn_records = recs;
        st.space.free_bytes = 98 * 1_048_576;
    }
    engine.sync_volume("C:", SyncKind::Watchdog, Some(1800)).unwrap();
    engine.confirm_estimates("C:", None, Some(1850)).unwrap();
    assert_eq!(storage.subtree_allocated_clusters(vol.volume_id, Frn(10)).unwrap(), 1 + 260);
}
