pub mod alerts;
pub mod codec;
pub mod config;
pub mod engine;
pub mod error;
pub(crate) mod frn_store;
pub(crate) mod history_store;
pub mod ipc;
pub mod model;
pub mod ntfs;
pub mod packed_frn;
pub mod packed_history;
pub mod path_filter;
pub mod retention;
pub mod root_cause;
pub mod storage;
pub mod updater;

pub use alerts::{evaluate_alerts, AlertEvent, AlertKind};
pub use config::{default_config_path, AppConfig, AppLanguage, AutoUpdateMode, SystemSettings, UserSettings};
pub use engine::{ConfirmSummary, SyncConfig, SyncEngine, SyncSummary};
pub use error::{CoreError, Result};
pub use ipc::{IpcClient, IpcRequest, IpcResponse, ServiceStatusDto, VolumeStatusDto, DEFAULT_PIPE_NAME};
pub use model::*;
pub use ntfs::{
    current_process_handle_count, current_process_memory_bytes, enumerate_fixed_ntfs_volumes, is_on_battery_or_saver,
    trim_process_working_set, BackgroundPriorityGuard, FixedNtfsVolume, NtfsBackend,
};
pub use path_filter::{default_data_dir, normalize_windows_path, PathExcluder};
pub use retention::{apply_retention, RetentionPolicy, RetentionReport};
pub use root_cause::{default_rules_path, RootCauseCategory, RootCauseMatcher, RootCauseRule};
pub use storage::{
    apply_level_patch, build_grid_timestamps, classify_under_parent, derive_level_interval_report,
    files_in_branch_interval, is_deleted_level_entry, level_depth, normalize_drive_letter, normalize_level_path,
    parent_level_path, selection_index_range, AggregatedFolderDelta, ExportContextPayload, ExportContextQuery,
    FolderLevelReport, FolderPatchItem, FolderSeriesDto, IgnoreRule, IntervalReport, LevelChildKind, LevelDeltaPatch,
    LevelEntryKind, LevelPatchQuery, ScopedFileEvent, Storage, SyncCommitBatch, TimelineBucket, VisibleSubtreeDelta,
};
pub use updater::{
    build_silent_installer_command, sha256_file_hex, sha256_hex, verify_authenticode_signature, PendingUpdate,
    ReleaseManifest, SemVer, Sha256Hasher, SystemCurlTransport, UpdateManager, UpdateOutcome, UpdateTransport,
    DEFAULT_MANIFEST_URL, UPDATE_CHECK_INTERVAL_SECS,
};
