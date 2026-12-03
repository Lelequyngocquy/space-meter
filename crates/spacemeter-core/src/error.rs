use thiserror::Error;

/// Core error type for SpaceMeter operations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid cluster size: {0}")]
    InvalidClusterSize(u32),
    #[error("allocated size {bytes} exceeds u32 cluster limit for cluster size {cluster_size}")]
    ClusterOverflow { bytes: u64, cluster_size: u32 },
    #[error("access denied opening volume {volume}; administrator privileges required")]
    AccessDenied { volume: String },
    #[error("volume not found: {0}")]
    VolumeNotFound(String),
    #[error("unsupported filesystem on {volume}: {fs_name}")]
    UnsupportedFilesystem { volume: String, fs_name: String },
    #[error("USN journal wrapped or invalid on {volume}; MFT reconciliation required")]
    UsnJournalWrapped { volume: String },
    #[error("invalid query range: start {start_ts} exceeds end {end_ts}")]
    InvalidQueryRange { start_ts: i64, end_ts: i64 },
    #[error("storage error: {0}")]
    Storage(String),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("platform io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, CoreError>;
