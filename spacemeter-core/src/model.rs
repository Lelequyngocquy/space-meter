use crate::error::{CoreError, Result};
use serde::{Deserialize, Serialize};

/// Unique identifier for a tracked volume in storage.
pub type VolumeId = i64;

/// 64-bit NTFS File Reference Number (48-bit MFT index + 16-bit sequence).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Frn(pub u64);

impl Frn {
    /// Extracts the 48-bit MFT record index from the FRN.
    pub const fn mft_index(self) -> u64 {
        self.0 & 0x0000_FFFF_FFFF_FFFF
    }

    /// Extracts the 16-bit sequence number from the FRN.
    pub const fn sequence_number(self) -> u16 {
        (self.0 >> 48) as u16
    }
}

/// Allocated on-disk size stored in cluster units (up to 16 TiB at 4 KiB clusters).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct ClusterCount(pub u32);

impl ClusterCount {
    /// Converts allocated byte count to cluster units using ceiling division.
    pub fn from_bytes(bytes: u64, cluster_size: u32) -> Result<Self> {
        if cluster_size == 0 {
            return Err(CoreError::InvalidClusterSize(0));
        }
        let clusters = bytes.div_ceil(cluster_size as u64);
        let raw = u32::try_from(clusters).map_err(|_| CoreError::ClusterOverflow { bytes, cluster_size })?;
        Ok(Self(raw))
    }

    /// Converts Win32 `AllocationSize` to cluster units, treating NTFS resident files (`< cluster_size`) as zero data clusters.
    pub fn from_ntfs_allocation(bytes: u64, cluster_size: u32) -> Result<Self> {
        if cluster_size == 0 {
            return Err(CoreError::InvalidClusterSize(0));
        }
        if bytes < cluster_size as u64 {
            return Ok(Self(0));
        }
        Self::from_bytes(bytes, cluster_size)
    }

    /// Converts cluster count back to allocated bytes.
    pub const fn to_bytes(self, cluster_size: u32) -> u64 {
        (self.0 as u64) * (cluster_size as u64)
    }

    /// Computes signed byte delta between old and new cluster counts.
    pub const fn delta_bytes(old: Self, new: Self, cluster_size: u32) -> i64 {
        (new.0 as i64 - old.0 as i64) * (cluster_size as i64)
    }
}

/// Indicates whether a delta entry is exact or statistically estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EstimateStatus {
    #[default]
    Exact,
    Estimated,
}

impl EstimateStatus {
    /// Converts to compact SQLite integer flag.
    pub const fn as_flag(self) -> i32 {
        match self {
            Self::Exact => 0,
            Self::Estimated => 1,
        }
    }

    /// Restores status from SQLite integer flag.
    pub const fn from_flag(flag: i32) -> Self {
        if flag == 0 { Self::Exact } else { Self::Estimated }
    }
}

/// Classifies how a volume synchronization cycle was triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncKind {
    Scheduled,
    Live,
    Watchdog,
    ResyncGap,
    ColdStart,
}

impl SyncKind {
    /// Serializes sync kind to canonical database string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Live => "live",
            Self::Watchdog => "watchdog",
            Self::ResyncGap => "resync_gap",
            Self::ColdStart => "cold_start",
        }
    }

    /// Parses canonical database string into sync kind.
    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "scheduled" => Some(Self::Scheduled),
            "live" => Some(Self::Live),
            "watchdog" => Some(Self::Watchdog),
            "resync_gap" => Some(Self::ResyncGap),
            "cold_start" => Some(Self::ColdStart),
            _ => None,
        }
    }
}

/// Classifies file-level delta events stored in history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileEventKind {
    Create,
    Grow,
    Shrink,
    Delete,
    Move,
}

impl FileEventKind {
    /// Serializes event kind to canonical database string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Grow => "grow",
            Self::Shrink => "shrink",
            Self::Delete => "delete",
            Self::Move => "move",
        }
    }

    /// Parses canonical database string into event kind.
    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "create" => Some(Self::Create),
            "grow" => Some(Self::Grow),
            "shrink" => Some(Self::Shrink),
            "delete" => Some(Self::Delete),
            "move" => Some(Self::Move),
            _ => None,
        }
    }
}

/// Metadata describing a tracked NTFS volume and its USN checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub volume_id: VolumeId,
    pub drive_letter: String,
    pub volume_guid: String,
    pub journal_id: u64,
    pub last_usn: i64,
    pub cluster_size: u32,
    pub enabled: bool,
    pub last_sync_ts: i64,
}

/// Current indexed metadata for a single file or directory FRN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrnEntry {
    pub frn: Frn,
    pub parent_frn: Frn,
    pub name: String,
    pub allocated_clusters: ClusterCount,
    pub is_dir: bool,
    pub estimate_status: EstimateStatus,
    pub hardlink_count: u16,
}

/// Point-in-time volume space reconciliation snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeSnapshot {
    pub volume_id: VolumeId,
    pub ts: i64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub tracked_delta_bytes: i64,
    pub hidden_delta_bytes: i64,
    pub sync_kind: SyncKind,
}

/// Aggregated folder-level delta within a single time bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderDelta {
    pub volume_id: VolumeId,
    pub bucket_ts: i64,
    pub tier: u8,
    pub dir_frn: Frn,
    pub path_hint: String,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub estimate_status: EstimateStatus,
    pub root_cause_id: Option<String>,
}

/// Notable file-level change event stored for root-cause inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEvent {
    pub volume_id: VolumeId,
    pub bucket_ts: i64,
    pub frn: Frn,
    pub parent_frn: Frn,
    pub file_name: String,
    pub delta_bytes: i64,
    pub event_kind: FileEventKind,
    pub estimate_status: EstimateStatus,
}

/// Inclusive Unix-second interval [start_ts, end_ts] for history queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryRange {
    pub start_ts: i64,
    pub end_ts: i64,
}

impl QueryRange {
    /// Creates a validated query interval.
    pub fn new(start_ts: i64, end_ts: i64) -> Result<Self> {
        if start_ts > end_ts {
            return Err(CoreError::InvalidQueryRange { start_ts, end_ts });
        }
        Ok(Self { start_ts, end_ts })
    }
}

/// Current volume free/total capacity reported by the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeSpaceInfo {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub cluster_size: u32,
}

/// Snapshot of a volume's active NTFS USN journal bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsnJournalState {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
}

/// Raw USN change record decoded from the kernel or test fixture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawUsnRecord {
    pub usn: i64,
    pub timestamp_unix: i64,
    pub frn: Frn,
    pub parent_frn: Frn,
    pub reason: u32,
    pub file_attributes: u32,
    pub file_name: String,
}

/// File-level NTFS `$MFT` timestamps extracted during cold-start baseline scans without bloating runtime `FrnEntry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdStartFileMeta {
    pub frn: Frn,
    pub si_create_ts: i64,
    pub fn_create_ts: i64,
    pub last_write_ts: i64,
}

/// Enriched baseline scan combining exact `FrnEntry` rows with optional `$MFT` timestamps for cold-start reconstruction.
#[derive(Debug, Clone, Default)]
pub struct ColdStartBaseline {
    pub entries: Vec<FrnEntry>,
    pub file_timestamps: Vec<ColdStartFileMeta>,
}

/// Trait abstracting filesystem access so non-NTFS backends can plug in later.
pub trait VolumeBackend: Send + Sync {
    /// Queries total bytes, free bytes, and cluster size via O(1) OS call.
    fn query_space(&self, drive_letter: &str) -> Result<VolumeSpaceInfo>;
    /// Queries active USN journal metadata for the target volume.
    fn query_usn_journal(&self, drive_letter: &str) -> Result<UsnJournalState>;
    /// Enumerates full baseline file/directory entries from MFT or filesystem.
    fn scan_baseline(&self, drive_letter: &str) -> Result<Vec<FrnEntry>>;
    /// Enumerates baseline entries plus optional `$MFT` timestamps for one-time cold-start reconstruction.
    fn scan_cold_start_baseline(&self, drive_letter: &str) -> Result<ColdStartBaseline> {
        Ok(ColdStartBaseline { entries: self.scan_baseline(drive_letter)?, file_timestamps: Vec::new() })
    }
    /// Reads USN journal records starting after `start_usn`.
    fn read_usn_since(&self, drive_letter: &str, journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)>;
    /// Reads bounded pre-existing USN journal records `[first_usn .. next_usn)` for cold-start history reconstruction.
    fn read_cold_start_usn(&self, _drive_letter: &str, _journal: &UsnJournalState) -> Result<Vec<RawUsnRecord>> {
        Ok(Vec::new())
    }
    /// Queries current allocated bytes and hardlink count for an existing FRN.
    fn query_allocated_size(&self, drive_letter: &str, frn: Frn) -> Result<Option<(u64, u16)>>;
    /// Batch-queries allocated bytes and hardlink counts across multiple FRNs using one volume handle.
    fn query_allocated_sizes_batch(&self, drive_letter: &str, frns: &[Frn]) -> Result<Vec<Option<(u64, u16)>>> {
        let mut out = Vec::with_capacity(frns.len());
        for &frn in frns {
            out.push(self.query_allocated_size(drive_letter, frn)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_count_supports_up_to_16tb_at_4k() {
        let cluster_size = 4096u32;
        let max_supported_bytes = (u32::MAX as u64) * (cluster_size as u64);
        assert!(max_supported_bytes > 15 * 1024 * 1024 * 1024 * 1024);
        let count = ClusterCount::from_bytes(max_supported_bytes, cluster_size).unwrap();
        assert_eq!(count.0, u32::MAX);
        assert_eq!(count.to_bytes(cluster_size), max_supported_bytes);
        let overflow = ClusterCount::from_bytes(max_supported_bytes + 1, cluster_size);
        assert!(matches!(overflow, Err(CoreError::ClusterOverflow { .. })));
    }

    #[test]
    fn cluster_count_handles_rounding_zero_and_deltas() {
        assert!(matches!(ClusterCount::from_bytes(100, 0), Err(CoreError::InvalidClusterSize(0))));
        assert_eq!(ClusterCount::from_bytes(0, 4096).unwrap().0, 0);
        assert_eq!(ClusterCount::from_bytes(1, 4096).unwrap().0, 1);
        assert_eq!(ClusterCount::from_bytes(4096, 4096).unwrap().0, 1);
        assert_eq!(ClusterCount::from_bytes(4097, 4096).unwrap().0, 2);
        assert!(matches!(ClusterCount::from_ntfs_allocation(100, 0), Err(CoreError::InvalidClusterSize(0))));
        assert_eq!(ClusterCount::from_ntfs_allocation(0, 4096).unwrap().0, 0);
        assert_eq!(ClusterCount::from_ntfs_allocation(56, 4096).unwrap().0, 0);
        assert_eq!(ClusterCount::from_ntfs_allocation(672, 4096).unwrap().0, 0);
        assert_eq!(ClusterCount::from_ntfs_allocation(4095, 4096).unwrap().0, 0);
        assert_eq!(ClusterCount::from_ntfs_allocation(4096, 4096).unwrap().0, 1);
        assert_eq!(ClusterCount::from_ntfs_allocation(4097, 4096).unwrap().0, 2);
        let old = ClusterCount(10);
        let new = ClusterCount(4);
        assert_eq!(ClusterCount::delta_bytes(old, new, 4096), -24_576);
        assert_eq!(ClusterCount::delta_bytes(ClusterCount(0), ClusterCount(u32::MAX), 4096), (u32::MAX as i64) * 4096);
    }

    #[test]
    fn frn_splits_index_and_sequence() {
        let frn = Frn((0x0007u64 << 48) | 0x0000_0000_1234_5678u64);
        assert_eq!(frn.mft_index(), 0x1234_5678);
        assert_eq!(frn.sequence_number(), 7);
    }

    #[test]
    fn query_range_validates_bounds() {
        assert!(QueryRange::new(100, 100).is_ok());
        assert!(QueryRange::new(100, 200).is_ok());
        assert!(matches!(QueryRange::new(201, 200), Err(CoreError::InvalidQueryRange { .. })));
    }
}
