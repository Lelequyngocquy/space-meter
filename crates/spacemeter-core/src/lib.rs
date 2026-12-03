pub mod engine;
pub mod error;
pub mod model;
pub mod ntfs;
pub mod path_filter;
pub mod retention;
pub mod root_cause;
pub mod storage;

pub use engine::{ConfirmSummary, SyncConfig, SyncEngine, SyncSummary};
pub use error::{CoreError, Result};
pub use model::*;
pub use ntfs::{current_process_memory_bytes, enumerate_fixed_ntfs_volumes, BackgroundPriorityGuard, FixedNtfsVolume, NtfsBackend};
pub use path_filter::{default_data_dir, normalize_windows_path, PathExcluder};
pub use retention::{apply_retention, RetentionPolicy, RetentionReport};
pub use root_cause::{default_rules_path, RootCauseCategory, RootCauseMatcher, RootCauseRule};
pub use storage::{normalize_drive_letter, AggregatedFolderDelta, IntervalReport, Storage, SyncCommitBatch};
