pub mod mft;
pub mod priority;
pub mod usn;
pub mod volume;

pub use priority::{is_on_battery_or_saver, trim_process_working_set, BackgroundPriorityGuard};
pub use volume::{current_process_handle_count, current_process_memory_bytes, enumerate_fixed_ntfs_volumes, FixedNtfsVolume};

use crate::error::Result;
use crate::model::{ColdStartBaseline, Frn, FrnEntry, RawUsnRecord, UsnJournalState, VolumeBackend, VolumeSpaceInfo};

const MAX_COLD_START_USN_RECORDS: usize = 500_000;

/// Native Windows NTFS backend powered by MFT streaming and USN Change Journal.
#[derive(Debug, Default, Clone)]
pub struct NtfsBackend;

impl NtfsBackend {
    /// Creates a new NTFS volume backend instance.
    pub fn new() -> Self {
        Self
    }
}

impl VolumeBackend for NtfsBackend {
    fn query_space(&self, drive_letter: &str) -> Result<VolumeSpaceInfo> {
        volume::query_volume_space(drive_letter)
    }

    fn query_usn_journal(&self, drive_letter: &str) -> Result<UsnJournalState> {
        mft::query_usn_journal_state(drive_letter)
    }

    fn scan_baseline(&self, drive_letter: &str) -> Result<Vec<FrnEntry>> {
        mft::scan_ntfs_mft_baseline(drive_letter)
    }

    fn scan_cold_start_baseline(&self, drive_letter: &str) -> Result<ColdStartBaseline> {
        mft::scan_ntfs_mft_cold_start(drive_letter)
    }

    fn read_usn_since(&self, drive_letter: &str, journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
        usn::read_usn_journal_since(drive_letter, journal_id, start_usn)
    }

    fn read_cold_start_usn(&self, drive_letter: &str, journal: &UsnJournalState) -> Result<Vec<RawUsnRecord>> {
        usn::read_usn_journal_cold_start(drive_letter, journal, MAX_COLD_START_USN_RECORDS)
    }

    fn query_allocated_size(&self, drive_letter: &str, frn: Frn) -> Result<Option<(u64, u16)>> {
        mft::query_file_allocated_by_frn(drive_letter, frn)
    }

    fn query_allocated_sizes_batch(&self, drive_letter: &str, frns: &[Frn]) -> Result<Vec<Option<(u64, u16)>>> {
        mft::query_files_allocated_batch(drive_letter, frns)
    }
}
