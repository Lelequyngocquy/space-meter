use crate::engine::cold_start::ColdStartPayload;
use crate::error::{CoreError, Result};
use crate::frn_store::{self, ChunkCache, EntryLoc, CHUNK_CACHE_CAPACITY, FRN_V9_TABLES_SQL};
use crate::history_store::{self, PathInterner, HISTORY_V9_TABLES_SQL};
use crate::model::{
    EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, QueryRange, SyncKind, VolumeId, VolumeInfo,
    VolumeSnapshot,
};
use crate::packed_frn::frn_chunk_id;
use crate::packed_history::{PackedHistoryBlock, PackedHistoryRow};
use crate::retention::{TIER2_BLOCK_WINDOW_SECS, TIER3_BLOCK_WINDOW_SECS};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const SCHEMA_VERSION: i32 = 10;
const LEVEL_SERIES_LIMIT: usize = 100;

const SCHEMA_V9_FRESH_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS volumes (
    volume_id            INTEGER PRIMARY KEY,
    drive_letter         TEXT NOT NULL UNIQUE,
    volume_guid          TEXT NOT NULL UNIQUE,
    journal_id           INTEGER NOT NULL,
    last_usn             INTEGER NOT NULL,
    cluster_size         INTEGER NOT NULL,
    enabled              INTEGER NOT NULL DEFAULT 1,
    last_sync_ts         INTEGER NOT NULL,
    file_count           INTEGER NOT NULL DEFAULT 0,
    dir_count            INTEGER NOT NULL DEFAULT 0,
    allocated_bytes      INTEGER NOT NULL DEFAULT 0,
    index_epoch          INTEGER NOT NULL DEFAULT 0,
    cold_start_cutoff_ts INTEGER NOT NULL DEFAULT 0,
    cold_start_done      INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS dir_sizes (
    volume_id        INTEGER NOT NULL,
    dir_frn          INTEGER NOT NULL,
    direct_clusters  INTEGER NOT NULL DEFAULT 0,
    subtree_clusters INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (volume_id, dir_frn)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS volume_snapshots (
    id                  INTEGER PRIMARY KEY,
    volume_id           INTEGER NOT NULL,
    ts                  INTEGER NOT NULL,
    total_bytes         INTEGER NOT NULL,
    free_bytes          INTEGER NOT NULL,
    tracked_delta_bytes INTEGER NOT NULL,
    hidden_delta_bytes  INTEGER NOT NULL,
    sync_kind           TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_snapshots_vol_ts ON volume_snapshots(volume_id, ts);

CREATE TABLE IF NOT EXISTS folder_deltas (
    id            INTEGER PRIMARY KEY,
    volume_id     INTEGER NOT NULL,
    bucket_ts     INTEGER NOT NULL,
    tier          INTEGER NOT NULL,
    dir_frn       INTEGER NOT NULL,
    path_id       INTEGER NOT NULL,
    delta_bytes   INTEGER NOT NULL,
    moved_bytes   INTEGER NOT NULL DEFAULT 0,
    is_estimated  INTEGER NOT NULL DEFAULT 0,
    root_cause_id TEXT
);

CREATE INDEX IF NOT EXISTS idx_folder_deltas_vol_ts ON folder_deltas(volume_id, bucket_ts, tier);
CREATE INDEX IF NOT EXISTS idx_folder_deltas_est ON folder_deltas(volume_id, dir_frn) WHERE is_estimated = 1;
CREATE INDEX IF NOT EXISTS idx_folder_deltas_dir ON folder_deltas(volume_id, dir_frn, id);

CREATE TABLE IF NOT EXISTS file_events (
    id            INTEGER PRIMARY KEY,
    volume_id     INTEGER NOT NULL,
    bucket_ts     INTEGER NOT NULL,
    frn           INTEGER NOT NULL,
    parent_frn    INTEGER NOT NULL,
    file_name     TEXT NOT NULL,
    delta_bytes   INTEGER NOT NULL,
    event_kind    TEXT NOT NULL,
    is_estimated  INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_file_events_vol_ts ON file_events(volume_id, bucket_ts);
CREATE INDEX IF NOT EXISTS idx_file_events_parent ON file_events(volume_id, parent_frn, bucket_ts);

CREATE TABLE IF NOT EXISTS ignore_rules (
    id         INTEGER PRIMARY KEY,
    pattern    TEXT NOT NULL UNIQUE,
    created_ts INTEGER NOT NULL,
    expires_ts INTEGER
);

CREATE TABLE IF NOT EXISTS alert_history (
    id          INTEGER PRIMARY KEY,
    volume_id   INTEGER NOT NULL,
    source_key  TEXT NOT NULL,
    fired_ts    INTEGER NOT NULL,
    delta_bytes INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_alert_history_source ON alert_history(volume_id, source_key, fired_ts);
"#;

#[cfg(test)]
const SCHEMA_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS volumes (
    volume_id     INTEGER PRIMARY KEY,
    drive_letter  TEXT NOT NULL UNIQUE,
    volume_guid   TEXT NOT NULL UNIQUE,
    journal_id    INTEGER NOT NULL,
    last_usn      INTEGER NOT NULL,
    cluster_size  INTEGER NOT NULL,
    enabled       INTEGER NOT NULL DEFAULT 1,
    last_sync_ts  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS frn_index (
    volume_id          INTEGER NOT NULL,
    frn                INTEGER NOT NULL,
    parent_frn         INTEGER NOT NULL,
    name               TEXT NOT NULL,
    allocated_clusters INTEGER NOT NULL,
    is_dir             INTEGER NOT NULL,
    is_estimated       INTEGER NOT NULL DEFAULT 0,
    hardlink_count     INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (volume_id, frn)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_frn_estimated ON frn_index(volume_id, frn) WHERE is_estimated = 1;
CREATE INDEX IF NOT EXISTS idx_frn_parent ON frn_index(volume_id, parent_frn);

CREATE TABLE IF NOT EXISTS volume_snapshots (
    id                  INTEGER PRIMARY KEY,
    volume_id           INTEGER NOT NULL,
    ts                  INTEGER NOT NULL,
    total_bytes         INTEGER NOT NULL,
    free_bytes          INTEGER NOT NULL,
    tracked_delta_bytes INTEGER NOT NULL,
    hidden_delta_bytes  INTEGER NOT NULL,
    sync_kind           TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_snapshots_vol_ts ON volume_snapshots(volume_id, ts);

CREATE TABLE IF NOT EXISTS folder_deltas (
    id            INTEGER PRIMARY KEY,
    volume_id     INTEGER NOT NULL,
    bucket_ts     INTEGER NOT NULL,
    tier          INTEGER NOT NULL,
    dir_frn       INTEGER NOT NULL,
    path_hint     TEXT NOT NULL,
    delta_bytes   INTEGER NOT NULL,
    moved_bytes   INTEGER NOT NULL DEFAULT 0,
    is_estimated  INTEGER NOT NULL DEFAULT 0,
    root_cause_id TEXT
);

CREATE INDEX IF NOT EXISTS idx_folder_deltas_vol_ts ON folder_deltas(volume_id, bucket_ts, tier);
CREATE INDEX IF NOT EXISTS idx_folder_deltas_est ON folder_deltas(volume_id, dir_frn) WHERE is_estimated = 1;

CREATE TABLE IF NOT EXISTS file_events (
    id            INTEGER PRIMARY KEY,
    volume_id     INTEGER NOT NULL,
    bucket_ts     INTEGER NOT NULL,
    frn           INTEGER NOT NULL,
    parent_frn    INTEGER NOT NULL,
    file_name     TEXT NOT NULL,
    delta_bytes   INTEGER NOT NULL,
    event_kind    TEXT NOT NULL,
    is_estimated  INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_file_events_vol_ts ON file_events(volume_id, bucket_ts);
CREATE INDEX IF NOT EXISTS idx_file_events_parent ON file_events(volume_id, parent_frn, bucket_ts);

CREATE TABLE IF NOT EXISTS ignore_rules (
    id         INTEGER PRIMARY KEY,
    pattern    TEXT NOT NULL UNIQUE,
    created_ts INTEGER NOT NULL,
    expires_ts INTEGER
);

CREATE TABLE IF NOT EXISTS alert_history (
    id          INTEGER PRIMARY KEY,
    volume_id   INTEGER NOT NULL,
    source_key  TEXT NOT NULL,
    fired_ts    INTEGER NOT NULL,
    delta_bytes INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_alert_history_source ON alert_history(volume_id, source_key, fired_ts);
"#;

/// Atomic write payload applied in a single SQLite transaction per sync cycle.
#[derive(Debug, Clone)]
pub struct SyncCommitBatch {
    pub volume_id: VolumeId,
    pub journal_id: u64,
    pub new_last_usn: i64,
    pub sync_ts: i64,
    pub upserted_frns: Vec<FrnEntry>,
    pub deleted_frns: Vec<Frn>,
    pub folder_deltas: Vec<FolderDelta>,
    pub file_events: Vec<FileEvent>,
    pub snapshot: VolumeSnapshot,
}

/// Semantic classification of an active-level entry (subfolder, notable direct file, or small-file residual).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LevelEntryKind {
    #[default]
    Directory,
    DirectFile,
    OtherDirectFiles,
}

/// Returns true when a level entry was removed completely and currently occupies zero bytes on disk.
pub const fn is_deleted_level_entry(current_size_bytes: u64, net_delta_bytes: i64, entry_kind: LevelEntryKind) -> bool {
    current_size_bytes == 0 && net_delta_bytes < 0 && !matches!(entry_kind, LevelEntryKind::OtherDirectFiles)
}

/// Aggregated folder or direct-file delta summed across a queried [T1 -> T2] interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregatedFolderDelta {
    pub dir_frn: Frn,
    pub path_hint: String,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub current_size_bytes: u64,
    pub estimate_status: EstimateStatus,
    pub root_cause_id: Option<String>,
    #[serde(default)]
    pub entry_kind: LevelEntryKind,
}

/// Query result summarizing space changes over an arbitrary [T1 -> T2] interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntervalReport {
    pub volume_id: VolumeId,
    pub range: QueryRange,
    pub top_folders: Vec<AggregatedFolderDelta>,
    pub top_files: Vec<FileEvent>,
    pub tracked_delta_bytes: i64,
    pub hidden_delta_bytes: i64,
    pub total_added_bytes: i64,
    pub total_removed_bytes: i64,
    pub monitored_events: u64,
    pub resync_gaps: Vec<i64>,
    pub has_estimated: bool,
}

/// Aggregated timeline bar slot representing growth, freed space, peak callout, and sync anomalies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineBucket {
    pub start_ts: i64,
    pub end_ts: i64,
    pub growth_bytes: i64,
    pub freed_bytes: i64,
    pub has_resync_gap: bool,
    pub has_estimated: bool,
    pub peak_path: Option<String>,
    pub peak_delta_bytes: i64,
    pub peak_root_cause_id: Option<String>,
}

/// Single folder or direct-files storage time-series at the active level across `N` grid marks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSeriesDto {
    pub path: String,
    pub dir_frn: Frn,
    pub net_delta_bytes: i64,
    pub moved_bytes: i64,
    pub current_size_bytes: u64,
    pub estimate_status: EstimateStatus,
    pub root_cause_id: Option<String>,
    pub bucket_deltas: Vec<i64>,
    pub bucket_moved: Vec<i64>,
    pub point_sizes: Vec<u64>,
    #[serde(default)]
    pub entry_kind: LevelEntryKind,
}

/// Single incremental folder update emitted inside a `LevelDeltaPatch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderPatchItem {
    pub path: String,
    pub dir_frn: Frn,
    pub root_cause_id: Option<String>,
    pub estimate_status: EstimateStatus,
    pub seg_idx: usize,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub current_size_bytes: u64,
    #[serde(default)]
    pub entry_kind: LevelEntryKind,
}

/// Classification of a candidate path relative to a browsed parent directory level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LevelChildKind {
    DirectSelf,
    ImmediateChild(String),
}

/// Notable file-level event enriched with its resolved directory path for level-agnostic drawer matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedFileEvent {
    pub folder_path: String,
    pub event: FileEvent,
}

/// Parameters scoping an on-demand AI diagnostic export strictly to currently visible paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportContextQuery {
    pub parent_path: String,
    pub range: QueryRange,
    pub visible_paths: Vec<String>,
    pub include_direct_self: bool,
    pub subtree_limit_per_series: usize,
    pub file_limit: usize,
}

/// Aggregated deep descendant directory delta beneath one visible parent series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleSubtreeDelta {
    pub parent_series_path: String,
    pub path: String,
    pub depth_relative_to_parent: usize,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub current_size_bytes: u64,
    pub estimate_status: EstimateStatus,
    pub root_cause_id: Option<String>,
}

/// Server-side deep subtree and scoped file payload backing AI-ready diagnostic log exports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportContextPayload {
    pub drive_letter: String,
    pub cluster_size: u32,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub volume_tracked_delta_in_range: i64,
    pub volume_added_bytes_in_range: i64,
    pub volume_removed_bytes_in_range: i64,
    pub volume_monitored_events_in_range: u64,
    pub subtree_contributors: Vec<VisibleSubtreeDelta>,
    pub scoped_files: Vec<ScopedFileEvent>,
    pub total_matching_files: usize,
    pub truncated_files: usize,
    pub resync_gaps: Vec<i64>,
}

/// Single-level pre-bucketed window bundle for on-demand `L1 -> L2 -> Ln` drill-down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderLevelReport {
    pub volume_id: VolumeId,
    pub parent_path: String,
    pub depth: usize,
    pub range: QueryRange,
    pub point_timestamps: Vec<i64>,
    pub series: Vec<FolderSeriesDto>,
    pub direct_series: Option<FolderSeriesDto>,
    pub window_files: Vec<ScopedFileEvent>,
    pub segment_tracked_deltas: Vec<i64>,
    pub segment_hidden_deltas: Vec<i64>,
    pub segment_added_bytes: Vec<i64>,
    pub segment_removed_bytes: Vec<i64>,
    pub segment_event_counts: Vec<u64>,
    pub tracked_delta_bytes: i64,
    pub hidden_delta_bytes: i64,
    pub resync_gaps: Vec<i64>,
    pub has_estimated: bool,
    pub cursor_delta_id: i64,
    pub cursor_file_id: i64,
    pub cursor_snapshot_id: i64,
}

/// Parameters for querying incremental single-level changes since a client cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevelPatchQuery {
    pub range: QueryRange,
    pub parent_path: String,
    pub bucket_count: usize,
    pub since_delta_id: i64,
    pub since_file_id: i64,
    pub since_snapshot_id: i64,
}

/// Incremental diff patch carrying only newly recorded level updates since a client cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevelDeltaPatch {
    pub volume_id: VolumeId,
    pub cursor_delta_id: i64,
    pub cursor_file_id: i64,
    pub cursor_snapshot_id: i64,
    pub requires_full_reload: bool,
    pub series_updates: Vec<FolderPatchItem>,
    pub direct_updates: Vec<FolderPatchItem>,
    pub new_files: Vec<ScopedFileEvent>,
    pub segment_tracked_deltas: Vec<i64>,
    pub segment_hidden_deltas: Vec<i64>,
    pub segment_added_bytes: Vec<i64>,
    pub segment_removed_bytes: Vec<i64>,
    pub segment_event_counts: Vec<u64>,
    pub new_resync_gaps: Vec<i64>,
    pub has_estimated: bool,
}

impl LevelDeltaPatch {
    /// Returns true when no level deltas, files, snapshots, or resync gaps changed since the cursor.
    pub fn is_empty(&self) -> bool {
        !self.requires_full_reload
            && self.series_updates.is_empty()
            && self.direct_updates.is_empty()
            && self.new_files.is_empty()
            && self.new_resync_gaps.is_empty()
            && self.segment_tracked_deltas.iter().all(|&v| v == 0)
            && self.segment_hidden_deltas.iter().all(|&v| v == 0)
            && self.segment_event_counts.iter().all(|&v| v == 0)
    }
}

/// Stored alert mute or ignore rule (permanent or temporary snooze).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoreRule {
    pub id: i64,
    pub pattern: String,
    pub created_ts: i64,
    pub expires_ts: Option<i64>,
}

/// Atomic SQLite WAL storage backing SpaceMeter's hybrid packed FRN store and delta history.
pub struct Storage {
    conn: Connection,
    db_path: Option<PathBuf>,
    chunk_cache: RefCell<ChunkCache>,
}

impl Storage {
    /// Opens or creates a persistent SQLite WAL database at `path`.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        if let Some(parent) = path_ref.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path_ref)?;
        let mut storage = Self { conn, db_path: Some(path_ref.to_path_buf()), chunk_cache: RefCell::new(ChunkCache::new(CHUNK_CACHE_CAPACITY)) };
        storage.configure_and_migrate()?;
        Ok(storage)
    }

    /// Opens an existing on-disk SQLite WAL database in strict read-only mode for lock-free concurrent readers.
    pub fn open_read_only<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        let conn = Connection::open_with_flags(path_ref, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -1500; PRAGMA busy_timeout = 5000;")?;
        Ok(Self { conn, db_path: Some(path_ref.to_path_buf()), chunk_cache: RefCell::new(ChunkCache::new(0)) })
    }

    /// Opens an ephemeral in-memory SQLite database for unit testing.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut storage = Self { conn, db_path: None, chunk_cache: RefCell::new(ChunkCache::new(CHUNK_CACHE_CAPACITY)) };
        storage.configure_and_migrate()?;
        Ok(storage)
    }

    /// Clears the ephemeral decoded chunk cache so idle RAM remains near zero.
    pub fn clear_chunk_cache(&self) {
        self.chunk_cache.borrow_mut().clear();
    }

    /// Releases cached SQLite pages and clears the ephemeral decoded chunk cache.
    pub fn shrink_memory(&self) -> Result<()> {
        self.clear_chunk_cache();
        self.conn.execute_batch("PRAGMA shrink_memory;")?;
        Ok(())
    }

    /// Flushes exact and tombstone entries from `frn_hot_buffer` into `frn_chunks`.
    pub fn flush_frn_hot_buffer(&mut self) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let flushed = frn_store::flush_hot_buffer_tx(&tx, None, false, None)?;
        tx.commit()?;
        self.clear_chunk_cache();
        Ok(flushed)
    }

    /// Applies WAL, RAM cache cap, incremental vacuum, and schema v1..v9 migrations.
    fn configure_and_migrate(&mut self) -> Result<()> {
        let current_version: i32 = self.conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if current_version == 0 {
            self.conn.execute_batch("PRAGMA page_size = 4096; PRAGMA auto_vacuum = INCREMENTAL;")?;
        }
        self.conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA cache_size = -1500; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
        )?;
        let mut needs_vacuum = false;
        if current_version == 0 {
            let tx = self.conn.transaction()?;
            tx.execute_batch(SCHEMA_V9_FRESH_SQL)?;
            tx.execute_batch(FRN_V9_TABLES_SQL)?;
            tx.execute_batch(HISTORY_V9_TABLES_SQL)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        } else if current_version < SCHEMA_VERSION {
            let _ = self.conn.execute_batch("PRAGMA cache_size = -65536; PRAGMA temp_store = MEMORY;");
            let tx = self.conn.transaction()?;
            if current_version < 2 {
                tx.execute_batch(
                    "ALTER TABLE volumes ADD COLUMN file_count INTEGER NOT NULL DEFAULT 0; \
                     ALTER TABLE volumes ADD COLUMN dir_count INTEGER NOT NULL DEFAULT 0; \
                     ALTER TABLE volumes ADD COLUMN allocated_bytes INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if current_version < 3 {
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS dir_sizes ( \
                         volume_id        INTEGER NOT NULL, \
                         dir_frn          INTEGER NOT NULL, \
                         subtree_clusters INTEGER NOT NULL DEFAULT 0, \
                         PRIMARY KEY (volume_id, dir_frn) \
                     ) WITHOUT ROWID; \
                     CREATE INDEX IF NOT EXISTS idx_frn_dir_lookup ON frn_index(volume_id, parent_frn, name COLLATE NOCASE) WHERE is_dir = 1;",
                )?;
                rebuild_all_dir_sizes_legacy(&tx)?;
            }
            if current_version < 4 {
                tx.execute_batch(
                    "UPDATE frn_index SET name = '' \
                     WHERE is_dir = 0 AND name != '' \
                       AND lower(name) NOT LIKE '%.vhdx' \
                       AND lower(name) NOT LIKE '%.vmdk' \
                       AND lower(name) NOT IN ('pagefile.sys', 'hiberfil.sys', 'swapfile.sys');",
                )?;
                needs_vacuum = true;
            }
            if current_version < 5 {
                migrate_v4_to_v5(&tx)?;
            }
            if current_version < 6 {
                tx.execute_batch("CREATE INDEX IF NOT EXISTS idx_file_events_parent ON file_events(volume_id, parent_frn, bucket_ts);")?;
            }
            if current_version < 7 {
                tx.execute_batch("CREATE INDEX IF NOT EXISTS idx_frn_parent ON frn_index(volume_id, parent_frn);")?;
            }
            if current_version < 8 {
                tx.execute_batch("ALTER TABLE volumes ADD COLUMN index_epoch INTEGER NOT NULL DEFAULT 0;")?;
            }
            if current_version < 9 {
                frn_store::migrate_frn_index_v8_to_v9_tx(&tx)?;
                history_store::migrate_folder_deltas_v8_to_v9_tx(&tx)?;
                needs_vacuum = true;
            }
            if current_version < 10 {
                ensure_volume_cold_start_columns_tx(&tx)?;
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        if needs_vacuum && self.db_path.is_some() {
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            if self.conn.execute_batch("VACUUM;").is_err() {
                let _ = self.conn.execute_batch("PRAGMA incremental_vacuum;");
            }
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        if current_version > 0 && current_version < SCHEMA_VERSION {
            let _ = self.conn.execute_batch("PRAGMA cache_size = -1500; PRAGMA temp_store = DEFAULT; PRAGMA shrink_memory;");
        }
        self.backfill_zero_volume_stats()?;
        Ok(())
    }

    fn backfill_zero_volume_stats(&mut self) -> Result<()> {
        let zero_vols: Vec<(VolumeId, u32)> = {
            let mut stmt = self.conn.prepare("SELECT volume_id, cluster_size FROM volumes WHERE file_count = 0 AND dir_count = 0")?;
            let mapped = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(512) as u32)))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (vol_id, cluster_size) in zero_vols {
            let (files, dirs, alloc_bytes, _) = self.volume_index_stats(vol_id, cluster_size)?;
            if files > 0 || dirs > 0 {
                self.conn.execute(
                    "UPDATE volumes SET file_count = ?1, dir_count = ?2, allocated_bytes = ?3 WHERE volume_id = ?4",
                    params![files as i64, dirs as i64, alloc_bytes as i64, vol_id],
                )?;
            }
        }
        Ok(())
    }

    /// Returns the database path if opened on disk.
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Returns total bytes on disk for database + WAL + SHM files.
    pub fn db_size_bytes(&self) -> Result<u64> {
        let Some(path) = &self.db_path else { return Ok(0); };
        let mut total = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{}{}", path.display(), suffix));
            total += std::fs::metadata(&sidecar).map(|m| m.len()).unwrap_or(0);
        }
        Ok(total)
    }

    /// Returns true when the hybrid FRN store holds at least one indexed baseline entry.
    pub fn has_frn_baseline(&self) -> Result<bool> {
        frn_store::has_any_frn_baseline(&self.conn)
    }

    /// Estimates on-disk bytes consumed solely by history tables (`folder_deltas`, `path_dict`, `history_packed_blocks`, `file_events`, `volume_snapshots`).
    pub fn history_bytes_estimate(&self) -> Result<u64> {
        let fd_bytes: i64 = self.conn.query_row("SELECT COUNT(*) * 64 FROM folder_deltas", [], |r| r.get(0))?;
        let pd_bytes: i64 = self.conn.query_row("SELECT COALESCE(SUM(LENGTH(path_text) + 24), 0) FROM path_dict", [], |r| r.get(0))?;
        let hb_bytes: i64 = self.conn.query_row("SELECT COALESCE(SUM(LENGTH(payload) + 48), 0) FROM history_packed_blocks", [], |r| r.get(0))?;
        let fe_bytes: i64 = self.conn.query_row("SELECT COALESCE(SUM(LENGTH(file_name) + 80), 0) FROM file_events", [], |r| r.get(0))?;
        let vs_bytes: i64 = self.conn.query_row("SELECT COUNT(*) * 80 FROM volume_snapshots", [], |r| r.get(0))?;
        Ok((fd_bytes.max(0) as u64)
            .saturating_add(pd_bytes.max(0) as u64)
            .saturating_add(hb_bytes.max(0) as u64)
            .saturating_add(fe_bytes.max(0) as u64)
            .saturating_add(vs_bytes.max(0) as u64))
    }

    /// Executes `PRAGMA integrity_check` and returns true only when SQLite reports `"ok"`.
    pub fn integrity_ok(&self) -> Result<bool> {
        let status: String = self.conn.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
        Ok(status.eq_ignore_ascii_case("ok"))
    }

    /// Queries active SQLite journal mode and cache size for diagnostics/tests.
    pub fn pragma_diagnostics(&self) -> Result<(String, i64, i64)> {
        let journal: String = self.conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        let cache: i64 = self.conn.pragma_query_value(None, "cache_size", |r| r.get(0))?;
        let page_size: i64 = self.conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
        Ok((journal, cache, page_size))
    }

    /// Atomically replaces a volume's baseline FRN index and records an initial snapshot.
    pub fn replace_baseline(&mut self, volume: &VolumeInfo, entries: &[FrnEntry], snapshot: &VolumeSnapshot) -> Result<VolumeId> {
        let drive_upper = normalize_drive_letter(&volume.drive_letter);
        let synthesized = synthesize_root_if_missing(entries);
        let entries_ref: &[FrnEntry] = synthesized.as_deref().unwrap_or(entries);
        let (file_count, dir_count, allocated_bytes) = baseline_counts(entries_ref, volume.cluster_size);
        let tx = self.conn.transaction()?;
        let existing_id: Option<VolumeId> = tx
            .query_row("SELECT volume_id FROM volumes WHERE drive_letter = ?1", params![drive_upper], |r| r.get(0))
            .optional()?;
        let volume_id = if let Some(id) = existing_id {
            tx.execute(
                "UPDATE volumes SET volume_guid = ?1, journal_id = ?2, last_usn = ?3, cluster_size = ?4, enabled = ?5, last_sync_ts = ?6, file_count = ?7, dir_count = ?8, allocated_bytes = ?9, index_epoch = 1 WHERE volume_id = ?10",
                params![volume.volume_guid, volume.journal_id as i64, volume.last_usn, volume.cluster_size as i64, i32::from(volume.enabled), volume.last_sync_ts, file_count, dir_count, allocated_bytes, id],
            )?;
            id
        } else {
            tx.execute(
                "INSERT INTO volumes (drive_letter, volume_guid, journal_id, last_usn, cluster_size, enabled, last_sync_ts, file_count, dir_count, allocated_bytes, index_epoch) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1)",
                params![drive_upper, volume.volume_guid, volume.journal_id as i64, volume.last_usn, volume.cluster_size as i64, i32::from(volume.enabled), volume.last_sync_ts, file_count, dir_count, allocated_bytes],
            )?;
            tx.last_insert_rowid()
        };
        rewrite_baseline_frn_tables(&tx, volume_id, entries_ref)?;
        tx.execute(
            "INSERT INTO volume_snapshots (volume_id, ts, total_bytes, free_bytes, tracked_delta_bytes, hidden_delta_bytes, sync_kind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![volume_id, snapshot.ts, snapshot.total_bytes as i64, snapshot.free_bytes as i64, snapshot.tracked_delta_bytes, snapshot.hidden_delta_bytes, snapshot.sync_kind.as_str()],
        )?;
        tx.commit()?;
        self.clear_chunk_cache();
        Ok(volume_id)
    }

    /// Returns true when an upgraded volume needs a one-time FRN baseline refresh (`index_epoch < 1`).
    pub fn volume_needs_baseline_refresh(&self, drive_letter: &str) -> Result<bool> {
        let drive_upper = normalize_drive_letter(drive_letter);
        let epoch: Option<i64> = self
            .conn
            .query_row("SELECT index_epoch FROM volumes WHERE drive_letter = ?1", params![drive_upper], |r| r.get(0))
            .optional()?;
        Ok(matches!(epoch, Some(e) if e < 1))
    }

    /// Returns true when a tracked volume has not yet executed cold-start historical reconstruction.
    pub fn volume_needs_cold_start_backfill(&self, drive_letter: &str) -> Result<bool> {
        let drive_upper = normalize_drive_letter(drive_letter);
        let done: Option<i64> = self
            .conn
            .query_row("SELECT cold_start_done FROM volumes WHERE drive_letter = ?1", params![drive_upper], |r| r.get(0))
            .optional()?;
        Ok(matches!(done, Some(d) if d == 0))
    }

    /// Returns the timestamp boundary dividing reconstructed pre-install history (`< cutoff`) from live USN history.
    pub fn cold_start_cutoff_ts(&self, volume_id: VolumeId) -> Result<Option<i64>> {
        let ts: Option<i64> = self
            .conn
            .query_row("SELECT cold_start_cutoff_ts FROM volumes WHERE volume_id = ?1", params![volume_id], |r| r.get(0))
            .optional()?;
        Ok(ts.filter(|&v| v > 0))
    }

    /// Returns the earliest non-cold-start snapshot `(ts, free_bytes)` for anchoring a one-time backfill.
    pub fn first_live_snapshot_anchor(&self, volume_id: VolumeId) -> Result<Option<(i64, u64)>> {
        let row = self
            .conn
            .query_row(
                "SELECT ts, free_bytes FROM volume_snapshots WHERE volume_id = ?1 AND sync_kind != 'cold_start' ORDER BY ts ASC, id ASC LIMIT 1",
                params![volume_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64)),
            )
            .optional()?;
        Ok(row)
    }

    /// Atomically persists reconstructed pre-install deltas, packed blocks, file events, and snapshots prior to `cutoff_ts`.
    pub fn persist_cold_start_history(&mut self, volume_id: VolumeId, cutoff_ts: i64, payload: &ColdStartPayload) -> Result<()> {
        let _ = self.conn.execute_batch("PRAGMA cache_size = -16384;");
        let res = (|| -> Result<()> {
            let tx = self.conn.transaction()?;
            let cluster_size = tx
                .query_row("SELECT cluster_size FROM volumes WHERE volume_id = ?1", params![volume_id], |r| r.get::<_, i64>(0))
                .optional()?
                .unwrap_or(4096)
                .max(512) as u32;
            tx.execute("DELETE FROM folder_deltas WHERE volume_id = ?1 AND bucket_ts < ?2", params![volume_id, cutoff_ts])?;
            tx.execute("DELETE FROM file_events WHERE volume_id = ?1 AND bucket_ts < ?2", params![volume_id, cutoff_ts])?;
            tx.execute("DELETE FROM volume_snapshots WHERE volume_id = ?1 AND sync_kind = 'cold_start'", params![volume_id])?;
            prune_packed_blocks_before_cutoff_tx(&tx, volume_id, cutoff_ts, cluster_size)?;
            if !payload.is_empty() || !payload.snapshots.is_empty() {
                let mut interner = PathInterner::default();
                {
                    let mut ins_folder = tx.prepare_cached(
                        "INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_id, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8)",
                    )?;
                    for d in &payload.hot_folder_deltas {
                        let path_id = interner.intern_tx(&tx, &d.path_hint, d.bucket_ts)?;
                        ins_folder.execute(params![volume_id, d.bucket_ts, d.tier as i64, d.dir_frn.0 as i64, path_id, d.delta_bytes, d.moved_bytes, d.root_cause_id])?;
                    }
                }
                if !payload.tier2_packed_deltas.is_empty() {
                    let mut rows = Vec::with_capacity(payload.tier2_packed_deltas.len());
                    for d in &payload.tier2_packed_deltas {
                        let path_id = interner.intern_tx(&tx, &d.path_hint, d.bucket_ts)?;
                        rows.push(PackedHistoryRow { bucket_ts: d.bucket_ts, path_id, dir_frn: d.dir_frn.0, delta_bytes: d.delta_bytes, moved_bytes: d.moved_bytes, is_estimated: true, root_cause_id: d.root_cause_id.clone() });
                    }
                    let _ = history_store::upsert_packed_block_rows_tx(&tx, volume_id, 2, TIER2_BLOCK_WINDOW_SECS, cluster_size, rows)?;
                }
                if !payload.tier3_packed_deltas.is_empty() {
                    let mut rows = Vec::with_capacity(payload.tier3_packed_deltas.len());
                    for d in &payload.tier3_packed_deltas {
                        let path_id = interner.intern_tx(&tx, &d.path_hint, d.bucket_ts)?;
                        rows.push(PackedHistoryRow { bucket_ts: d.bucket_ts, path_id, dir_frn: d.dir_frn.0, delta_bytes: d.delta_bytes, moved_bytes: d.moved_bytes, is_estimated: true, root_cause_id: d.root_cause_id.clone() });
                    }
                    let _ = history_store::upsert_packed_block_rows_tx(&tx, volume_id, 3, TIER3_BLOCK_WINDOW_SECS, cluster_size, rows)?;
                }
                {
                    let mut ins_file = tx.prepare_cached(
                        "INSERT INTO file_events (volume_id, bucket_ts, frn, parent_frn, file_name, delta_bytes, event_kind, is_estimated) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
                    )?;
                    for ev in &payload.file_events {
                        ins_file.execute(params![volume_id, ev.bucket_ts, ev.frn.0 as i64, ev.parent_frn.0 as i64, ev.file_name, ev.delta_bytes, ev.event_kind.as_str()])?;
                    }
                }
                {
                    let mut ins_snap = tx.prepare_cached(
                        "INSERT INTO volume_snapshots (volume_id, ts, total_bytes, free_bytes, tracked_delta_bytes, hidden_delta_bytes, sync_kind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )?;
                    for snap in &payload.snapshots {
                        ins_snap.execute(params![volume_id, snap.ts, snap.total_bytes as i64, snap.free_bytes as i64, snap.tracked_delta_bytes, snap.hidden_delta_bytes, snap.sync_kind.as_str()])?;
                    }
                }
            }
            tx.execute("UPDATE volumes SET cold_start_cutoff_ts = ?1, cold_start_done = 1 WHERE volume_id = ?2", params![cutoff_ts, volume_id])?;
            tx.commit()?;
            Ok(())
        })();
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA cache_size = -1500; PRAGMA shrink_memory;");
        res
    }

    /// Replaces `frn_index` and `dir_sizes` for an existing volume while preserving historical deltas and events.
    pub fn refresh_baseline_preserving_history(
        &mut self,
        drive_letter: &str,
        journal_id: u64,
        last_usn: i64,
        cluster_size: u32,
        entries: &[FrnEntry],
    ) -> Result<VolumeId> {
        let drive_upper = normalize_drive_letter(drive_letter);
        let synthesized = synthesize_root_if_missing(entries);
        let entries_ref: &[FrnEntry] = synthesized.as_deref().unwrap_or(entries);
        let (file_count, dir_count, allocated_bytes) = baseline_counts(entries_ref, cluster_size);
        let tx = self.conn.transaction()?;
        let volume_id: VolumeId = tx
            .query_row("SELECT volume_id FROM volumes WHERE drive_letter = ?1", params![drive_upper], |r| r.get(0))
            .optional()?
            .ok_or_else(|| CoreError::VolumeNotFound(drive_upper.clone()))?;
        tx.execute(
            "UPDATE volumes SET journal_id = ?1, last_usn = ?2, cluster_size = ?3, file_count = ?4, dir_count = ?5, allocated_bytes = ?6, index_epoch = 1 WHERE volume_id = ?7",
            params![journal_id as i64, last_usn, cluster_size as i64, file_count, dir_count, allocated_bytes, volume_id],
        )?;
        rewrite_baseline_frn_tables(&tx, volume_id, entries_ref)?;
        tx.commit()?;
        self.clear_chunk_cache();
        Ok(volume_id)
    }

    /// Commits USN sync changes, FRN updates, deltas, events, and snapshot atomically.
    pub fn commit_sync_batch(&mut self, batch: &SyncCommitBatch) -> Result<()> {
        let large_batch = batch.upserted_frns.len() + batch.deleted_frns.len() > LARGE_COMMIT_BATCH_THRESHOLD;
        if large_batch {
            let _ = self.conn.execute_batch("PRAGMA cache_size = -65536;");
        }
        let res = self.commit_sync_batch_inner(batch, large_batch);
        if large_batch {
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA cache_size = -1500; PRAGMA shrink_memory;");
        }
        res
    }

    fn commit_sync_batch_inner(&mut self, batch: &SyncCommitBatch, large_batch: bool) -> Result<()> {
        let tx = self.conn.transaction()?;
        let updated = tx.execute(
            "UPDATE volumes SET journal_id = ?1, last_usn = ?2, last_sync_ts = ?3, allocated_bytes = MAX(0, allocated_bytes + ?4) WHERE volume_id = ?5",
            params![batch.journal_id as i64, batch.new_last_usn, batch.sync_ts, batch.snapshot.tracked_delta_bytes, batch.volume_id],
        )?;
        if updated != 1 {
            return Err(CoreError::VolumeNotFound(format!("volume_id={}", batch.volume_id)));
        }
        if large_batch {
            let cluster_size = tx
                .query_row("SELECT cluster_size FROM volumes WHERE volume_id = ?1", params![batch.volume_id], |r| r.get::<_, i64>(0))
                .optional()?
                .unwrap_or(4096)
                .max(512) as u32;
            let (file_count, dir_count, allocated_bytes) = apply_large_sync_batch_tx(&tx, batch.volume_id, cluster_size, &batch.upserted_frns, &batch.deleted_frns)?;
            // Self-heal cached volume counters directly from the rewritten FRN set.
            let _ = tx.execute(
                "UPDATE volumes SET file_count = ?1, dir_count = ?2, allocated_bytes = ?3 WHERE volume_id = ?4",
                params![file_count, dir_count, allocated_bytes, batch.volume_id],
            )?;
        } else {
            let stats = apply_frn_mutations_and_dir_sizes(&tx, batch.volume_id, &batch.upserted_frns, &batch.deleted_frns, false)?;
            let _ = tx.execute(
                "UPDATE volumes SET file_count = MAX(0, file_count + ?1), dir_count = MAX(0, dir_count + ?2) WHERE volume_id = ?3",
                params![stats.file_delta, stats.dir_delta, batch.volume_id],
            )?;
        }
        {
            let mut interner = PathInterner::default();
            let mut ins_folder = tx.prepare_cached(
                "INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_id, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for delta in &batch.folder_deltas {
                let path_id = interner.intern_tx(&tx, &delta.path_hint, delta.bucket_ts)?;
                ins_folder.execute(params![
                    batch.volume_id,
                    delta.bucket_ts,
                    delta.tier as i64,
                    delta.dir_frn.0 as i64,
                    path_id,
                    delta.delta_bytes,
                    delta.moved_bytes,
                    delta.estimate_status.as_flag(),
                    delta.root_cause_id,
                ])?;
            }
        }
        {
            let mut ins_file = tx.prepare_cached(
                "INSERT INTO file_events (volume_id, bucket_ts, frn, parent_frn, file_name, delta_bytes, event_kind, is_estimated) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for ev in &batch.file_events {
                ins_file.execute(params![
                    batch.volume_id,
                    ev.bucket_ts,
                    ev.frn.0 as i64,
                    ev.parent_frn.0 as i64,
                    ev.file_name,
                    ev.delta_bytes,
                    ev.event_kind.as_str(),
                    ev.estimate_status.as_flag(),
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO volume_snapshots (volume_id, ts, total_bytes, free_bytes, tracked_delta_bytes, hidden_delta_bytes, sync_kind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                batch.volume_id,
                batch.snapshot.ts,
                batch.snapshot.total_bytes as i64,
                batch.snapshot.free_bytes as i64,
                batch.snapshot.tracked_delta_bytes,
                batch.snapshot.hidden_delta_bytes,
                batch.snapshot.sync_kind.as_str(),
            ],
        )?;
        tx.commit()?;
        self.clear_chunk_cache();
        Ok(())
    }

    /// Atomically upgrades confirmed FRNs and historical folder/file estimates to Exact.
    pub fn commit_confirmation(
        &mut self,
        volume_id: VolumeId,
        updated_frns: &[FrnEntry],
        deleted_frns: &[Frn],
        confirmed_dirs: Option<&[Frn]>,
        correction_deltas: &[FolderDelta],
        snapshot: Option<&VolumeSnapshot>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let stats = apply_frn_mutations_and_dir_sizes(&tx, volume_id, updated_frns, deleted_frns, true)?;
        let (cluster_size, cold_cutoff): (i64, i64) = tx
            .query_row("SELECT cluster_size, cold_start_cutoff_ts FROM volumes WHERE volume_id = ?1", params![volume_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .unwrap_or((4096, 0));
        let bytes_delta = stats.cluster_delta.saturating_mul(cluster_size.max(512));
        tx.execute(
            "UPDATE volumes SET file_count = MAX(0, file_count + ?1), dir_count = MAX(0, dir_count + ?2), allocated_bytes = MAX(0, allocated_bytes + ?3) WHERE volume_id = ?4",
            params![stats.file_delta, stats.dir_delta, bytes_delta, volume_id],
        )?;
        if let Some(dirs) = confirmed_dirs {
            let mut upd_folder = tx.prepare_cached("UPDATE folder_deltas SET is_estimated = 0 WHERE volume_id = ?1 AND dir_frn = ?2 AND is_estimated = 1 AND bucket_ts >= ?3")?;
            let mut upd_file = tx.prepare_cached("UPDATE file_events SET is_estimated = 0 WHERE volume_id = ?1 AND parent_frn = ?2 AND is_estimated = 1 AND bucket_ts >= ?3")?;
            let mut dir_set = HashSet::with_capacity(dirs.len());
            for dir_frn in dirs {
                dir_set.insert(dir_frn.0);
                upd_folder.execute(params![volume_id, dir_frn.0 as i64, cold_cutoff])?;
                upd_file.execute(params![volume_id, dir_frn.0 as i64, cold_cutoff])?;
            }
            history_store::clear_packed_estimated_tx(&tx, volume_id, Some(&dir_set), cold_cutoff, cluster_size.max(512) as u32)?;
        } else {
            tx.execute("UPDATE folder_deltas SET is_estimated = 0 WHERE volume_id = ?1 AND is_estimated = 1 AND bucket_ts >= ?2", params![volume_id, cold_cutoff])?;
            tx.execute("UPDATE file_events SET is_estimated = 0 WHERE volume_id = ?1 AND is_estimated = 1 AND bucket_ts >= ?2", params![volume_id, cold_cutoff])?;
            history_store::clear_packed_estimated_tx(&tx, volume_id, None, cold_cutoff, cluster_size.max(512) as u32)?;
        }
        {
            let mut interner = PathInterner::default();
            let mut ins_folder = tx.prepare_cached(
                "INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_id, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
            )?;
            for delta in correction_deltas {
                let path_id = interner.intern_tx(&tx, &delta.path_hint, delta.bucket_ts)?;
                ins_folder.execute(params![
                    volume_id,
                    delta.bucket_ts,
                    delta.tier as i64,
                    delta.dir_frn.0 as i64,
                    path_id,
                    delta.delta_bytes,
                    delta.moved_bytes,
                    delta.root_cause_id,
                ])?;
            }
        }
        if let Some(snap) = snapshot {
            tx.execute(
                "INSERT INTO volume_snapshots (volume_id, ts, total_bytes, free_bytes, tracked_delta_bytes, hidden_delta_bytes, sync_kind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![volume_id, snap.ts, snap.total_bytes as i64, snap.free_bytes as i64, snap.tracked_delta_bytes, snap.hidden_delta_bytes, snap.sync_kind.as_str()],
            )?;
        }
        tx.commit()?;
        self.clear_chunk_cache();
        Ok(())
    }

    /// Queries aggregated folder deltas, notable file events, and volume reconciliation in [T1 -> T2].
    pub fn query_interval(&self, volume_id: VolumeId, range: QueryRange, folder_limit: usize, file_limit: usize) -> Result<IntervalReport> {
        let cluster_size: i64 = self
            .conn
            .query_row("SELECT cluster_size FROM volumes WHERE volume_id = ?1", params![volume_id], |r| r.get(0))
            .optional()?
            .unwrap_or(4096);
        let mut top_folders = Vec::new();
        let mut has_estimated = false;
        let (total_added_bytes, total_removed_bytes, folder_row_count): (i64, i64, i64) =
            if !history_store::has_overlapping_packed_blocks(&self.conn, volume_id, range.start_ts, range.end_ts)? {
                let mut folder_stmt = self.conn.prepare_cached(
                    "SELECT fd.dir_frn, MAX(p.path_text) AS path_hint, SUM(fd.delta_bytes) AS net_delta, SUM(fd.moved_bytes) AS net_moved, MAX(fd.is_estimated) AS est, MAX(fd.root_cause_id) AS rc \
                     FROM folder_deltas fd \
                     JOIN path_dict p ON p.path_id = fd.path_id \
                     WHERE fd.volume_id = ?1 AND fd.bucket_ts >= ?2 AND fd.bucket_ts <= ?3 \
                     GROUP BY fd.dir_frn \
                     HAVING SUM(fd.delta_bytes) != 0 OR SUM(fd.moved_bytes) != 0 \
                     ORDER BY ABS(SUM(fd.delta_bytes)) DESC, ABS(SUM(fd.moved_bytes)) DESC \
                     LIMIT ?4",
                )?;
                let folder_rows = folder_stmt.query_map(params![volume_id, range.start_ts, range.end_ts, folder_limit as i64], |row| {
                    Ok(AggregatedFolderDelta {
                        dir_frn: Frn(row.get::<_, i64>(0)? as u64),
                        path_hint: row.get(1)?,
                        delta_bytes: row.get(2)?,
                        moved_bytes: row.get(3)?,
                        current_size_bytes: 0,
                        estimate_status: EstimateStatus::from_flag(row.get(4)?),
                        root_cause_id: row.get(5)?,
                        entry_kind: LevelEntryKind::Directory,
                    })
                })?;
                for row in folder_rows {
                    let item = row?;
                    if item.estimate_status == EstimateStatus::Estimated {
                        has_estimated = true;
                    }
                    top_folders.push(item);
                }
                self.conn.query_row(
                    "SELECT COALESCE(SUM(CASE WHEN delta_bytes > 0 THEN delta_bytes ELSE 0 END), 0), \
                            COALESCE(SUM(CASE WHEN delta_bytes < 0 THEN delta_bytes ELSE 0 END), 0), \
                            COUNT(*) \
                     FROM folder_deltas WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3",
                    params![volume_id, range.start_ts, range.end_ts],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?
            } else {
                let mut agg: HashMap<u64, AggregatedFolderDelta> = HashMap::new();
                let mut added = 0i64;
                let mut removed = 0i64;
                let mut row_count = 0i64;
                let mut hot_stmt = self.conn.prepare_cached(
                    "SELECT fd.dir_frn, p.path_text, fd.delta_bytes, fd.moved_bytes, fd.is_estimated, fd.root_cause_id \
                     FROM folder_deltas fd \
                     JOIN path_dict p ON p.path_id = fd.path_id \
                     WHERE fd.volume_id = ?1 AND fd.bucket_ts >= ?2 AND fd.bucket_ts <= ?3",
                )?;
                let hot_rows = hot_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |r| {
                    Ok((
                        Frn(r.get::<_, i64>(0)? as u64),
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i32>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                })?;
                for row in hot_rows {
                    let (dir_frn, path_hint, d_bytes, m_bytes, est_flag, rc) = row?;
                    row_count += 1;
                    if d_bytes > 0 {
                        added = added.saturating_add(d_bytes);
                    } else if d_bytes < 0 {
                        removed = removed.saturating_add(d_bytes);
                    }
                    merge_interval_folder(&mut agg, dir_frn, path_hint, d_bytes, m_bytes, est_flag, rc);
                }
                for packed in history_store::collect_packed_rows_in_range(&self.conn, volume_id, range.start_ts, false, Some(range.end_ts))? {
                    row_count += 1;
                    if packed.delta_bytes > 0 {
                        added = added.saturating_add(packed.delta_bytes);
                    } else if packed.delta_bytes < 0 {
                        removed = removed.saturating_add(packed.delta_bytes);
                    }
                    merge_interval_folder(&mut agg, packed.dir_frn, packed.path_hint, packed.delta_bytes, packed.moved_bytes, packed.is_estimated, packed.root_cause_id);
                }
                let mut merged: Vec<AggregatedFolderDelta> = agg.into_values().filter(|f| f.delta_bytes != 0 || f.moved_bytes != 0).collect();
                sort_aggregated_folders(&mut merged);
                merged.truncate(folder_limit);
                has_estimated = merged.iter().any(|f| f.estimate_status == EstimateStatus::Estimated);
                top_folders = merged;
                (added, removed, row_count)
            };
        let mut dir_size_stmt = self.conn.prepare_cached(
            "SELECT COALESCE(subtree_clusters, 0) FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2",
        )?;
        for folder in top_folders.iter_mut().take(60) {
            let clusters: i64 = dir_size_stmt
                .query_row(params![volume_id, folder.dir_frn.0 as i64], |r| r.get(0))
                .unwrap_or(0);
            let direct_bytes = (clusters.max(0) as u64).saturating_mul(cluster_size.max(512) as u64);
            folder.current_size_bytes = direct_bytes.max(folder.delta_bytes.max(0) as u64);
        }
        let file_event_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM file_events WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3",
            params![volume_id, range.start_ts, range.end_ts],
            |r| r.get(0),
        )?;
        let monitored_events = (folder_row_count.max(0) as u64).saturating_add(file_event_count.max(0) as u64);
        let mut file_stmt = self.conn.prepare_cached(
            "SELECT bucket_ts, frn, parent_frn, file_name, delta_bytes, event_kind, is_estimated \
             FROM file_events \
             WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3 \
             ORDER BY ABS(delta_bytes) DESC \
             LIMIT ?4",
        )?;
        let file_rows = file_stmt.query_map(params![volume_id, range.start_ts, range.end_ts, file_limit as i64], |row| {
            let kind_str: String = row.get(5)?;
            Ok(FileEvent {
                volume_id,
                bucket_ts: row.get(0)?,
                frn: Frn(row.get::<_, i64>(1)? as u64),
                parent_frn: Frn(row.get::<_, i64>(2)? as u64),
                file_name: row.get(3)?,
                delta_bytes: row.get(4)?,
                event_kind: FileEventKind::from_db_str(&kind_str).unwrap_or(FileEventKind::Grow),
                estimate_status: EstimateStatus::from_flag(row.get(6)?),
            })
        })?;
        let mut top_files = Vec::new();
        for row in file_rows {
            let item = row?;
            if item.estimate_status == EstimateStatus::Estimated {
                has_estimated = true;
            }
            top_files.push(item);
        }
        let (tracked_delta_bytes, hidden_delta_bytes): (i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(tracked_delta_bytes), 0), COALESCE(SUM(hidden_delta_bytes), 0) FROM volume_snapshots WHERE volume_id = ?1 AND ts >= ?2 AND ts <= ?3",
            params![volume_id, range.start_ts, range.end_ts],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut gap_stmt = self.conn.prepare_cached(
            "SELECT ts FROM volume_snapshots WHERE volume_id = ?1 AND ts >= ?2 AND ts <= ?3 AND sync_kind = 'resync_gap' ORDER BY ts ASC",
        )?;
        let resync_gaps = gap_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |r| r.get(0))?.collect::<std::result::Result<Vec<i64>, _>>()?;
        Ok(IntervalReport {
            volume_id,
            range,
            top_folders,
            top_files,
            tracked_delta_bytes,
            hidden_delta_bytes,
            total_added_bytes,
            total_removed_bytes,
            monitored_events,
            resync_gaps,
            has_estimated,
        })
    }

    /// Queries bucketed positive/negative delta surges, top peak callout, and resync gaps for the timeline chart.
    pub fn query_timeline(&self, volume_id: VolumeId, range: QueryRange, bucket_count: usize) -> Result<Vec<TimelineBucket>> {
        let slots = bucket_count.clamp(1, 240);
        let span = (range.end_ts - range.start_ts).max(1);
        let step = ((span + slots as i64 - 1) / slots as i64).max(1);
        let mut buckets: Vec<TimelineBucket> = (0..slots)
            .map(|i| {
                let start = range.start_ts + (i as i64) * step;
                let end = (start + step).min(range.end_ts);
                TimelineBucket {
                    start_ts: start,
                    end_ts: end,
                    growth_bytes: 0,
                    freed_bytes: 0,
                    has_resync_gap: false,
                    has_estimated: false,
                    peak_path: None,
                    peak_delta_bytes: 0,
                    peak_root_cause_id: None,
                }
            })
            .collect();
        let mut delta_stmt = self.conn.prepare_cached(
            "SELECT fd.bucket_ts, fd.delta_bytes, fd.is_estimated, p.path_text, fd.root_cause_id \
             FROM folder_deltas fd \
             JOIN path_dict p ON p.path_id = fd.path_id \
             WHERE fd.volume_id = ?1 AND fd.bucket_ts >= ?2 AND fd.bucket_ts <= ?3",
        )?;
        let delta_rows = delta_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in delta_rows {
            let (ts, delta, est, path_hint, rc_id) = row?;
            apply_timeline_delta(&mut buckets, range.start_ts, step, slots, ts, delta, est != 0, path_hint, rc_id);
        }
        for packed in history_store::collect_packed_rows_in_range(&self.conn, volume_id, range.start_ts, false, Some(range.end_ts))? {
            apply_timeline_delta(&mut buckets, range.start_ts, step, slots, packed.bucket_ts, packed.delta_bytes, packed.is_estimated != 0, packed.path_hint, packed.root_cause_id);
        }
        let mut gap_stmt = self.conn.prepare_cached(
            "SELECT ts FROM volume_snapshots WHERE volume_id = ?1 AND ts >= ?2 AND ts <= ?3 AND sync_kind = 'resync_gap'",
        )?;
        let gap_rows = gap_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |r| r.get::<_, i64>(0))?;
        for row in gap_rows {
            let ts = row?;
            let idx = (((ts - range.start_ts).max(0) / step) as usize).min(slots - 1);
            buckets[idx].has_resync_gap = true;
        }
        Ok(buckets)
    }

    /// Queries immediate children and direct files of `parent_path` across `bucket_count` time segments.
    pub fn query_folder_level(
        &self,
        volume_id: VolumeId,
        parent_path: &str,
        range: QueryRange,
        bucket_count: usize,
    ) -> Result<FolderLevelReport> {
        let segments = bucket_count.clamp(1, 120);
        let point_timestamps = build_grid_timestamps(range, segments);
        let (drive_letter, cluster_size): (String, i64) = self
            .conn
            .query_row("SELECT drive_letter, cluster_size FROM volumes WHERE volume_id = ?1", params![volume_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .unwrap_or_else(|| ("C:".to_string(), 4096));
        let cluster_bytes = cluster_size.max(512) as u64;
        let canonical_parent = normalize_level_path(&drive_letter, parent_path);
        let depth = level_depth(&drive_letter, &canonical_parent);
        let mut stmt = self.conn.prepare_cached(
            "SELECT fd.bucket_ts, fd.tier, fd.dir_frn, p.path_text, fd.delta_bytes, fd.moved_bytes, fd.is_estimated, fd.root_cause_id \
             FROM folder_deltas fd \
             JOIN path_dict p ON p.path_id = fd.path_id \
             WHERE fd.volume_id = ?1 AND fd.bucket_ts >= ?2 AND fd.bucket_ts <= ?3 ORDER BY fd.bucket_ts ASC",
        )?;
        let rows = stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |row| {
            Ok(history_store::HistoryDeltaRow {
                bucket_ts: row.get::<_, i64>(0)?,
                tier: row.get::<_, i64>(1)?,
                dir_frn: Frn(row.get::<_, i64>(2)? as u64),
                path_hint: row.get::<_, String>(3)?,
                delta_bytes: row.get::<_, i64>(4)?,
                moved_bytes: row.get::<_, i64>(5)?,
                is_estimated: row.get::<_, i32>(6)?,
                root_cause_id: row.get::<_, Option<String>>(7)?,
            })
        })?;
        let mut all_rows: Vec<history_store::HistoryDeltaRow> = history_store::collect_packed_rows_in_range(&self.conn, volume_id, range.start_ts, false, Some(range.end_ts))?;
        for row in rows {
            all_rows.push(row?);
        }
        let mut grouped_children: HashMap<String, FolderSeriesDto> = HashMap::new();
        let mut grouped_direct: HashMap<String, FolderSeriesDto> = HashMap::new();
        let mut in_scope_dirs: HashMap<u64, String> = HashMap::new();
        let mut segment_added_bytes = vec![0i64; segments];
        let mut segment_removed_bytes = vec![0i64; segments];
        let mut segment_event_counts = vec![0u64; segments];
        let mut has_estimated = false;
        let mut has_rollup_direct = false;
        for row in all_rows {
            let seg_idx = segment_index_for_ts(&point_timestamps, row.bucket_ts);
            segment_event_counts[seg_idx] = segment_event_counts[seg_idx].saturating_add(1);
            if row.delta_bytes > 0 {
                segment_added_bytes[seg_idx] = segment_added_bytes[seg_idx].saturating_add(row.delta_bytes);
            } else if row.delta_bytes < 0 {
                segment_removed_bytes[seg_idx] = segment_removed_bytes[seg_idx].saturating_add(row.delta_bytes);
            }
            let Some(kind) = classify_under_parent(&row.path_hint, &canonical_parent) else { continue; };
            in_scope_dirs.entry(row.dir_frn.0).or_insert_with(|| row.path_hint.clone());
            if row.delta_bytes == 0 && row.moved_bytes == 0 {
                continue;
            }
            let est = EstimateStatus::from_flag(row.is_estimated);
            if est == EstimateStatus::Estimated {
                has_estimated = true;
            }
            let sample = BucketSample { dir_frn: row.dir_frn, delta: row.delta_bytes, moved: row.moved_bytes, est, rc_id: &row.root_cause_id };
            match kind {
                LevelChildKind::ImmediateChild(child_path) => {
                    accumulate_series_bucket(&mut grouped_children, child_path.to_ascii_lowercase(), child_path, seg_idx, segments, LevelEntryKind::Directory, sample);
                }
                LevelChildKind::DirectSelf => {
                    if row.tier > 0 {
                        has_rollup_direct = true;
                    }
                    accumulate_series_bucket(&mut grouped_direct, canonical_parent.to_ascii_lowercase(), canonical_parent.clone(), seg_idx, segments, LevelEntryKind::OtherDirectFiles, sample);
                }
            }
        }
        let root_frn = self.find_root_frn(volume_id)?;
        let norm_drive = normalize_drive_letter(&drive_letter);
        let parent_frns = self.resolve_level_parent_frns(volume_id, root_frn, &norm_drive, &canonical_parent, &in_scope_dirs)?;
        let parent_frn_opt = parent_frns.first().copied();
        if let Some(pf) = parent_frn_opt {
            in_scope_dirs.entry(pf.0).or_insert_with(|| canonical_parent.clone());
        }
        let mut post_by_child: HashMap<String, i128> = HashMap::new();
        let mut post_direct = 0i128;
        let direct_file_acc = if !parent_frns.is_empty() {
            self.collect_direct_file_series(volume_id, &parent_frns, &canonical_parent, range, &point_timestamps, segments, &mut grouped_children, &mut post_by_child, &mut has_estimated)?
        } else {
            DirectFileSeriesStats::empty(segments)
        };
        subtract_direct_files_from_residual(&mut grouped_direct, &direct_file_acc, has_rollup_direct);
        let mut series = finalize_top_series(grouped_children, LEVEL_SERIES_LIMIT);
        let mut direct_series = finalize_top_series(grouped_direct, 1).into_iter().next();
        if !series.is_empty() || direct_series.is_some() {
            let mut post_stmt = self.conn.prepare_cached(
                "SELECT p.path_text, fd.delta_bytes FROM folder_deltas fd JOIN path_dict p ON p.path_id = fd.path_id WHERE fd.volume_id = ?1 AND fd.bucket_ts > ?2",
            )?;
            let post_rows = post_stmt.query_map(params![volume_id, range.end_ts], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for post_row in post_rows {
                let (p_hint, d_bytes) = post_row?;
                accumulate_post_delta(&p_hint, d_bytes, &canonical_parent, &mut post_by_child, &mut post_direct);
            }
            for packed in history_store::collect_packed_rows_in_range(&self.conn, volume_id, range.end_ts, true, None)? {
                accumulate_post_delta(&packed.path_hint, packed.delta_bytes, &canonical_parent, &mut post_by_child, &mut post_direct);
            }
        }
        let direct_file_now_bytes = self.populate_series_point_sizes(volume_id, &drive_letter, cluster_bytes, segments, &mut series, &post_by_child)?;
        if let Some(ref mut ds) = direct_series {
            ds.entry_kind = LevelEntryKind::OtherDirectFiles;
            let total_direct_now = match parent_frn_opt {
                Some(pf) => {
                    ds.dir_frn = pf;
                    self.direct_file_allocated_clusters(volume_id, pf)?.saturating_mul(cluster_bytes)
                }
                None => 0,
            };
            let residual_now = total_direct_now.saturating_sub(direct_file_now_bytes);
            let residual_post = post_direct - direct_file_acc.post_delta_sum;
            reconstruct_point_sizes_into(ds, segments, residual_now, residual_post);
        }
        let mut ev_count_stmt = self.conn.prepare_cached("SELECT bucket_ts FROM file_events WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3")?;
        let ev_ts_rows = ev_count_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |r| r.get::<_, i64>(0))?;
        for ts_res in ev_ts_rows {
            let seg = segment_index_for_ts(&point_timestamps, ts_res?);
            segment_event_counts[seg] = segment_event_counts[seg].saturating_add(1);
        }
        let window_files = self.collect_scoped_file_events(volume_id, &drive_letter, &canonical_parent, range, &in_scope_dirs, 200)?;
        if window_files.iter().any(|sf| sf.event.estimate_status == EstimateStatus::Estimated) {
            has_estimated = true;
        }
        let snaps = self.collect_window_snapshots(volume_id, range, &point_timestamps, segments)?;
        let (cursor_delta_id, cursor_file_id, cursor_snapshot_id) = self.history_cursors(volume_id)?;
        Ok(FolderLevelReport {
            volume_id,
            parent_path: canonical_parent,
            depth,
            range,
            point_timestamps,
            series,
            direct_series,
            window_files,
            segment_tracked_deltas: snaps.tracked_segments,
            segment_hidden_deltas: snaps.hidden_segments,
            segment_added_bytes,
            segment_removed_bytes,
            segment_event_counts,
            tracked_delta_bytes: snaps.tracked_total,
            hidden_delta_bytes: snaps.hidden_total,
            resync_gaps: snaps.resync_gaps,
            has_estimated,
            cursor_delta_id,
            cursor_file_id,
            cursor_snapshot_id,
        })
    }

    fn collect_window_snapshots(
        &self,
        volume_id: VolumeId,
        range: QueryRange,
        point_timestamps: &[i64],
        segments: usize,
    ) -> Result<WindowSnapshots> {
        let mut tracked_segments = vec![0i64; segments];
        let mut hidden_segments = vec![0i64; segments];
        let mut tracked_total = 0i64;
        let mut hidden_total = 0i64;
        let mut resync_gaps = Vec::new();
        let mut snap_stmt = self.conn.prepare_cached(
            "SELECT ts, tracked_delta_bytes, hidden_delta_bytes, sync_kind FROM volume_snapshots WHERE volume_id = ?1 AND ts >= ?2 AND ts <= ?3 ORDER BY ts ASC",
        )?;
        let snap_rows = snap_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))
        })?;
        for snap_row in snap_rows {
            let (s_ts, trk, hid, kind) = snap_row?;
            let seg = segment_index_for_ts(point_timestamps, s_ts);
            tracked_segments[seg] = tracked_segments[seg].saturating_add(trk);
            hidden_segments[seg] = hidden_segments[seg].saturating_add(hid);
            tracked_total = tracked_total.saturating_add(trk);
            hidden_total = hidden_total.saturating_add(hid);
            if kind == "resync_gap" {
                resync_gaps.push(s_ts);
            }
        }
        Ok(WindowSnapshots { tracked_segments, hidden_segments, tracked_total, hidden_total, resync_gaps })
    }

    fn collect_scoped_file_events(
        &self,
        volume_id: VolumeId,
        drive_letter: &str,
        canonical_parent: &str,
        range: QueryRange,
        in_scope_dirs: &HashMap<u64, String>,
        limit: usize,
    ) -> Result<Vec<ScopedFileEvent>> {
        let mut file_stmt = self.conn.prepare_cached(
            "SELECT bucket_ts, frn, parent_frn, file_name, delta_bytes, event_kind, is_estimated \
             FROM file_events WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3 ORDER BY ABS(delta_bytes) DESC",
        )?;
        let file_rows = file_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |row| {
            let kind_str: String = row.get(5)?;
            Ok(FileEvent {
                volume_id,
                bucket_ts: row.get(0)?,
                frn: Frn(row.get::<_, i64>(1)? as u64),
                parent_frn: Frn(row.get::<_, i64>(2)? as u64),
                file_name: row.get(3)?,
                delta_bytes: row.get(4)?,
                event_kind: FileEventKind::from_db_str(&kind_str).unwrap_or(FileEventKind::Grow),
                estimate_status: EstimateStatus::from_flag(row.get(6)?),
            })
        })?;
        let mut resolved_cache: HashMap<u64, Option<String>> = HashMap::new();
        let mut out = Vec::new();
        for f_row in file_rows {
            let item = f_row?;
            let Some(folder_path) = self.resolve_scoped_parent(volume_id, drive_letter, canonical_parent, item.parent_frn, in_scope_dirs, &mut resolved_cache)? else {
                continue;
            };
            out.push(ScopedFileEvent { folder_path, event: item });
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Queries deep subtrees and notable file events strictly scoped to `query.visible_paths` (zero hidden-data leak).
    pub fn query_export_context(&self, volume_id: VolumeId, query: &ExportContextQuery) -> Result<ExportContextPayload> {
        let (drive_letter, cluster_size_i64): (String, i64) = self
            .conn
            .query_row("SELECT drive_letter, cluster_size FROM volumes WHERE volume_id = ?1", params![volume_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .unwrap_or_else(|| ("C:".to_string(), 4096));
        let cluster_size = cluster_size_i64.max(512) as u32;
        let canonical_parent = normalize_level_path(&drive_letter, &query.parent_path);
        let parent_depth = level_depth(&drive_letter, &canonical_parent);
        let mut visible_norm: Vec<String> = Vec::with_capacity(query.visible_paths.len());
        let mut seen_vis: HashSet<String> = HashSet::new();
        for raw in &query.visible_paths {
            let norm = normalize_level_path(&drive_letter, raw);
            if !norm.is_empty() && seen_vis.insert(norm.to_ascii_lowercase()) {
                visible_norm.push(norm);
            }
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT fd.bucket_ts, fd.tier, fd.dir_frn, p.path_text, fd.delta_bytes, fd.moved_bytes, fd.is_estimated, fd.root_cause_id \
             FROM folder_deltas fd \
             JOIN path_dict p ON p.path_id = fd.path_id \
             WHERE fd.volume_id = ?1 AND fd.bucket_ts >= ?2 AND fd.bucket_ts <= ?3",
        )?;
        let rows = stmt.query_map(params![volume_id, query.range.start_ts, query.range.end_ts], |row| {
            Ok(history_store::HistoryDeltaRow {
                bucket_ts: row.get::<_, i64>(0)?,
                tier: row.get::<_, i64>(1)?,
                dir_frn: Frn(row.get::<_, i64>(2)? as u64),
                path_hint: row.get::<_, String>(3)?,
                delta_bytes: row.get::<_, i64>(4)?,
                moved_bytes: row.get::<_, i64>(5)?,
                is_estimated: row.get::<_, i32>(6)?,
                root_cause_id: row.get::<_, Option<String>>(7)?,
            })
        })?;
        let mut all_rows = history_store::collect_packed_rows_in_range(&self.conn, volume_id, query.range.start_ts, false, Some(query.range.end_ts))?;
        for row in rows {
            all_rows.push(row?);
        }
        let mut volume_added = 0i64;
        let mut volume_removed = 0i64;
        let folder_row_count = all_rows.len() as u64;
        let mut in_scope_dirs: HashMap<u64, String> = HashMap::new();
        let mut sub_agg: HashMap<(String, String), SubtreeAcc> = HashMap::new();
        for row in all_rows {
            if row.delta_bytes > 0 {
                volume_added = volume_added.saturating_add(row.delta_bytes);
            } else if row.delta_bytes < 0 {
                volume_removed = volume_removed.saturating_add(row.delta_bytes);
            }
            if row.delta_bytes == 0 && row.moved_bytes == 0 {
                continue;
            }
            let norm_path = normalize_level_path(&drive_letter, &row.path_hint);
            if query.include_direct_self && norm_path.eq_ignore_ascii_case(&canonical_parent) {
                in_scope_dirs.entry(row.dir_frn.0).or_insert_with(|| norm_path.clone());
            }
            let Some(owner_vis) = visible_norm.iter().find(|vp| path_is_same_or_descendant(&norm_path, vp)) else { continue; };
            in_scope_dirs.entry(row.dir_frn.0).or_insert_with(|| norm_path.clone());
            if !path_is_strict_descendant(&norm_path, owner_vis) {
                continue;
            }
            let key = (owner_vis.to_ascii_lowercase(), norm_path.to_ascii_lowercase());
            let est = EstimateStatus::from_flag(row.is_estimated);
            let entry = sub_agg.entry(key).or_insert_with(|| SubtreeAcc {
                owner: owner_vis.clone(),
                path: norm_path.clone(),
                dir_frn: row.dir_frn,
                delta: 0,
                moved: 0,
                est: EstimateStatus::Exact,
                rc_id: None,
            });
            entry.delta = entry.delta.saturating_add(row.delta_bytes);
            entry.moved = entry.moved.saturating_add(row.moved_bytes);
            if est == EstimateStatus::Estimated {
                entry.est = EstimateStatus::Estimated;
            }
            if entry.rc_id.is_none() && row.root_cause_id.is_some() {
                entry.rc_id = row.root_cause_id;
            }
        }
        let per_series_cap = query.subtree_limit_per_series.clamp(1, 50);
        let mut by_owner: HashMap<String, Vec<SubtreeAcc>> = HashMap::new();
        for item in sub_agg.into_values() {
            if item.delta == 0 && item.moved == 0 {
                continue;
            }
            by_owner.entry(item.owner.to_ascii_lowercase()).or_default().push(item);
        }
        let mut raw_subtrees = Vec::new();
        for mut items in by_owner.into_values() {
            items.sort_by(|a, b| {
                b.delta
                    .unsigned_abs()
                    .cmp(&a.delta.unsigned_abs())
                    .then_with(|| b.moved.unsigned_abs().cmp(&a.moved.unsigned_abs()))
                    .then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
            });
            items.truncate(per_series_cap);
            raw_subtrees.extend(items);
        }
        raw_subtrees.sort_by(|a, b| {
            b.delta
                .unsigned_abs()
                .cmp(&a.delta.unsigned_abs())
                .then_with(|| b.moved.unsigned_abs().cmp(&a.moved.unsigned_abs()))
                .then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
        });
        raw_subtrees.truncate(200);
        let mut dir_size_stmt = self.conn.prepare_cached("SELECT COALESCE(subtree_clusters, 0) FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2")?;
        let root_frn = self.find_root_frn(volume_id)?;
        let norm_drive = normalize_drive_letter(&drive_letter);
        let mut subtree_contributors = Vec::with_capacity(raw_subtrees.len());
        for acc in raw_subtrees {
            let live_frn = root_frn.and_then(|rf| self.find_dir_frn_by_path_with_root(volume_id, rf, &norm_drive, &acc.path).ok().flatten()).unwrap_or(acc.dir_frn);
            let clusters: i64 = dir_size_stmt.query_row(params![volume_id, live_frn.0 as i64], |r| r.get(0)).unwrap_or(0);
            let current_size_bytes = (clusters.max(0) as u64).saturating_mul(cluster_size as u64);
            let depth_relative_to_parent = level_depth(&drive_letter, &acc.path).saturating_sub(parent_depth);
            subtree_contributors.push(VisibleSubtreeDelta {
                parent_series_path: acc.owner,
                path: acc.path,
                depth_relative_to_parent,
                delta_bytes: acc.delta,
                moved_bytes: acc.moved,
                current_size_bytes,
                estimate_status: acc.est,
                root_cause_id: acc.rc_id,
            });
        }
        let file_cap = query.file_limit.clamp(1, 500);
        let mut file_stmt = self.conn.prepare_cached(
            "SELECT bucket_ts, frn, parent_frn, file_name, delta_bytes, event_kind, is_estimated \
             FROM file_events WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3 \
             ORDER BY ABS(delta_bytes) DESC, bucket_ts DESC",
        )?;
        let file_rows = file_stmt.query_map(params![volume_id, query.range.start_ts, query.range.end_ts], |row| {
            let kind_str: String = row.get(5)?;
            Ok(FileEvent {
                volume_id,
                bucket_ts: row.get(0)?,
                frn: Frn(row.get::<_, i64>(1)? as u64),
                parent_frn: Frn(row.get::<_, i64>(2)? as u64),
                file_name: row.get(3)?,
                delta_bytes: row.get(4)?,
                event_kind: FileEventKind::from_db_str(&kind_str).unwrap_or(FileEventKind::Grow),
                estimate_status: EstimateStatus::from_flag(row.get(6)?),
            })
        })?;
        let mut parent_cache: HashMap<u64, Option<String>> = HashMap::new();
        let empty_overlay = HashMap::new();
        let mut scoped_files = Vec::new();
        let mut total_matching_files = 0usize;
        let mut all_file_events_count = 0u64;
        for f_row in file_rows {
            let item = f_row?;
            all_file_events_count = all_file_events_count.saturating_add(1);
            let folder_opt = if let Some(hit) = in_scope_dirs.get(&item.parent_frn.0) {
                Some(hit.clone())
            } else if let Some(cached) = parent_cache.get(&item.parent_frn.0) {
                cached.clone()
            } else {
                let resolved = match self.resolve_path_checked(volume_id, &drive_letter, item.parent_frn, &empty_overlay)? {
                    Some(p) => Some(normalize_level_path(&drive_letter, &p)),
                    None => self.find_last_known_folder_path(volume_id, &drive_letter, item.parent_frn)?.map(|p| normalize_level_path(&drive_letter, &p)),
                };
                parent_cache.insert(item.parent_frn.0, resolved.clone());
                resolved
            };
            let Some(folder_path) = folder_opt else { continue; };
            let full_file_path = join_level_child_path(&folder_path, &item.file_name);
            let matches_visible = visible_norm.iter().any(|vp| path_is_same_or_descendant(&folder_path, vp) || full_file_path.eq_ignore_ascii_case(vp))
                || (query.include_direct_self && folder_path.eq_ignore_ascii_case(&canonical_parent));
            if !matches_visible {
                continue;
            }
            total_matching_files += 1;
            if scoped_files.len() < file_cap {
                scoped_files.push(ScopedFileEvent { folder_path, event: item });
            }
        }
        let truncated_files = total_matching_files.saturating_sub(scoped_files.len());
        let volume_tracked_delta_in_range: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(tracked_delta_bytes), 0) FROM volume_snapshots WHERE volume_id = ?1 AND ts >= ?2 AND ts <= ?3",
            params![volume_id, query.range.start_ts, query.range.end_ts],
            |r| r.get(0),
        )?;
        let mut gap_stmt = self.conn.prepare_cached(
            "SELECT ts FROM volume_snapshots WHERE volume_id = ?1 AND ts >= ?2 AND ts <= ?3 AND sync_kind = 'resync_gap' ORDER BY ts ASC",
        )?;
        let resync_gaps = gap_stmt.query_map(params![volume_id, query.range.start_ts, query.range.end_ts], |r| r.get(0))?.collect::<std::result::Result<Vec<i64>, _>>()?;
        let latest = self.latest_snapshot(volume_id)?;
        let total_bytes = latest.as_ref().map(|s| s.total_bytes).unwrap_or(0);
        let free_bytes = latest.as_ref().map(|s| s.free_bytes).unwrap_or(0);
        Ok(ExportContextPayload {
            drive_letter,
            cluster_size,
            total_bytes,
            free_bytes,
            volume_tracked_delta_in_range,
            volume_added_bytes_in_range: volume_added,
            volume_removed_bytes_in_range: volume_removed,
            volume_monitored_events_in_range: folder_row_count.saturating_add(all_file_events_count),
            subtree_contributors,
            scoped_files,
            total_matching_files,
            truncated_files,
            resync_gaps,
        })
    }

    fn resolve_scoped_parent(
        &self,
        volume_id: VolumeId,
        drive_letter: &str,
        canonical_parent: &str,
        parent_frn: Frn,
        in_scope_dirs: &HashMap<u64, String>,
        cache: &mut HashMap<u64, Option<String>>,
    ) -> Result<Option<String>> {
        if let Some(known) = in_scope_dirs.get(&parent_frn.0) {
            return Ok(Some(known.clone()));
        }
        if let Some(cached) = cache.get(&parent_frn.0) {
            return Ok(cached.clone());
        }
        let empty = HashMap::new();
        let resolved_opt = match self.resolve_path_checked(volume_id, drive_letter, parent_frn, &empty)? {
            Some(p) => Some(p),
            None => self.find_last_known_folder_path(volume_id, drive_letter, parent_frn)?,
        };
        let matched = resolved_opt.and_then(|resolved| classify_under_parent(&resolved, canonical_parent).map(|_| resolved));
        cache.insert(parent_frn.0, matched.clone());
        Ok(matched)
    }

    /// Returns the latest monotonic row IDs `(folder_deltas, file_events, volume_snapshots)` for `volume_id`.
    pub fn history_cursors(&self, volume_id: VolumeId) -> Result<(i64, i64, i64)> {
        let d_id: i64 = self.conn.query_row("SELECT COALESCE(MAX(id), 0) FROM folder_deltas WHERE volume_id = ?1", params![volume_id], |r| r.get(0))?;
        let f_id: i64 = self.conn.query_row("SELECT COALESCE(MAX(id), 0) FROM file_events WHERE volume_id = ?1", params![volume_id], |r| r.get(0))?;
        let s_id: i64 = self.conn.query_row("SELECT COALESCE(MAX(id), 0) FROM volume_snapshots WHERE volume_id = ?1", params![volume_id], |r| r.get(0))?;
        Ok((d_id, f_id, s_id))
    }

    /// Queries only newly recorded rows after `query.since_*_id` scoped to `query.parent_path`.
    pub fn query_level_patch(&self, volume_id: VolumeId, query: LevelPatchQuery) -> Result<LevelDeltaPatch> {
        let segments = query.bucket_count.clamp(1, 120);
        let (max_d, max_f, max_s) = self.history_cursors(volume_id)?;
        let mut patch = LevelDeltaPatch {
            volume_id,
            cursor_delta_id: max_d,
            cursor_file_id: max_f,
            cursor_snapshot_id: max_s,
            requires_full_reload: false,
            series_updates: Vec::new(),
            direct_updates: Vec::new(),
            new_files: Vec::new(),
            segment_tracked_deltas: vec![0i64; segments],
            segment_hidden_deltas: vec![0i64; segments],
            segment_added_bytes: vec![0i64; segments],
            segment_removed_bytes: vec![0i64; segments],
            segment_event_counts: vec![0u64; segments],
            new_resync_gaps: Vec::new(),
            has_estimated: false,
        };
        if query.since_delta_id > max_d || query.since_file_id > max_f || query.since_snapshot_id > max_s {
            patch.requires_full_reload = true;
            return Ok(patch);
        }
        if max_d == query.since_delta_id && max_f == query.since_file_id && max_s == query.since_snapshot_id {
            return Ok(patch);
        }
        let point_timestamps = build_grid_timestamps(query.range, segments);
        let (drive_letter, cluster_size): (String, i64) = self
            .conn
            .query_row("SELECT drive_letter, cluster_size FROM volumes WHERE volume_id = ?1", params![volume_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .unwrap_or_else(|| ("C:".to_string(), 4096));
        let cluster_bytes = cluster_size.max(512) as u64;
        let canonical_parent = normalize_level_path(&drive_letter, &query.parent_path);
        let mut child_map: HashMap<(String, usize), FolderPatchItem> = HashMap::new();
        let mut direct_map: HashMap<(String, usize), FolderPatchItem> = HashMap::new();
        let mut in_scope_dirs: HashMap<u64, String> = HashMap::new();
        if max_d > query.since_delta_id {
            let mut stmt = self.conn.prepare_cached(
                "SELECT fd.bucket_ts, fd.dir_frn, p.path_text, fd.delta_bytes, fd.moved_bytes, fd.is_estimated, fd.root_cause_id \
                 FROM folder_deltas fd \
                 JOIN path_dict p ON p.path_id = fd.path_id \
                 WHERE fd.volume_id = ?1 AND fd.id > ?2 ORDER BY fd.id ASC",
            )?;
            let rows = stmt.query_map(params![volume_id, query.since_delta_id], |r| {
                Ok((r.get::<_, i64>(0)?, Frn(r.get::<_, i64>(1)? as u64), r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i32>(5)?, r.get::<_, Option<String>>(6)?))
            })?;
            for row in rows {
                let (ts, dir_frn, path_hint, delta, moved, est_flag, rc_id) = row?;
                if ts > query.range.end_ts {
                    patch.requires_full_reload = true;
                    return Ok(patch);
                }
                if ts < query.range.start_ts {
                    continue;
                }
                let seg_idx = segment_index_for_ts(&point_timestamps, ts);
                patch.segment_event_counts[seg_idx] = patch.segment_event_counts[seg_idx].saturating_add(1);
                if delta > 0 {
                    patch.segment_added_bytes[seg_idx] = patch.segment_added_bytes[seg_idx].saturating_add(delta);
                } else if delta < 0 {
                    patch.segment_removed_bytes[seg_idx] = patch.segment_removed_bytes[seg_idx].saturating_add(delta);
                }
                let Some(kind) = classify_under_parent(&path_hint, &canonical_parent) else { continue; };
                in_scope_dirs.entry(dir_frn.0).or_insert_with(|| path_hint.clone());
                if delta == 0 && moved == 0 {
                    continue;
                }
                let est = EstimateStatus::from_flag(est_flag);
                if est == EstimateStatus::Estimated {
                    patch.has_estimated = true;
                }
                let sample = BucketSample { dir_frn, delta, moved, est, rc_id: &rc_id };
                match kind {
                    LevelChildKind::ImmediateChild(cp) => {
                        accumulate_patch_item(&mut child_map, (cp.to_ascii_lowercase(), seg_idx), cp, seg_idx, LevelEntryKind::Directory, sample);
                    }
                    LevelChildKind::DirectSelf => {
                        accumulate_patch_item(&mut direct_map, (canonical_parent.to_ascii_lowercase(), seg_idx), canonical_parent.clone(), seg_idx, LevelEntryKind::OtherDirectFiles, sample);
                    }
                }
            }
        }
        let root_frn = self.find_root_frn(volume_id)?;
        let norm_drive = normalize_drive_letter(&drive_letter);
        let parent_frns = self.resolve_level_parent_frns(volume_id, root_frn, &norm_drive, &canonical_parent, &in_scope_dirs)?;
        let parent_frn_opt = parent_frns.first().copied();
        if let Some(pf) = parent_frn_opt {
            in_scope_dirs.entry(pf.0).or_insert_with(|| canonical_parent.clone());
        }
        if max_f > query.since_file_id {
            let mut resolved_cache: HashMap<u64, Option<String>> = HashMap::new();
            let mut fstmt = self.conn.prepare_cached(
                "SELECT bucket_ts, frn, parent_frn, file_name, delta_bytes, event_kind, is_estimated \
                 FROM file_events WHERE volume_id = ?1 AND id > ?2 ORDER BY id ASC",
            )?;
            let frows = fstmt.query_map(params![volume_id, query.since_file_id], |row| {
                let kind_str: String = row.get(5)?;
                Ok(FileEvent {
                    volume_id,
                    bucket_ts: row.get(0)?,
                    frn: Frn(row.get::<_, i64>(1)? as u64),
                    parent_frn: Frn(row.get::<_, i64>(2)? as u64),
                    file_name: row.get(3)?,
                    delta_bytes: row.get(4)?,
                    event_kind: FileEventKind::from_db_str(&kind_str).unwrap_or(FileEventKind::Grow),
                    estimate_status: EstimateStatus::from_flag(row.get(6)?),
                })
            })?;
            for frow in frows {
                let ev = frow?;
                if ev.bucket_ts > query.range.end_ts {
                    patch.requires_full_reload = true;
                    return Ok(patch);
                }
                if ev.bucket_ts >= query.range.start_ts {
                    let seg = segment_index_for_ts(&point_timestamps, ev.bucket_ts);
                    patch.segment_event_counts[seg] = patch.segment_event_counts[seg].saturating_add(1);
                    if parent_frns.contains(&ev.parent_frn) && !ev.file_name.is_empty() {
                        let file_path = join_level_child_path(&canonical_parent, &ev.file_name);
                        let (d_val, m_val) = if ev.event_kind == FileEventKind::Move { (0, ev.delta_bytes) } else { (ev.delta_bytes, 0) };
                        let rc = builtin_matcher().match_path(&file_path).map(|r| r.id.clone());
                        let sample = BucketSample { dir_frn: ev.frn, delta: d_val, moved: m_val, est: ev.estimate_status, rc_id: &rc };
                        accumulate_patch_item(&mut child_map, (file_path.to_ascii_lowercase(), seg), file_path, seg, LevelEntryKind::DirectFile, sample);
                        if let Some(d_item) = direct_map.get_mut(&(canonical_parent.to_ascii_lowercase(), seg)) {
                            d_item.delta_bytes = d_item.delta_bytes.saturating_sub(d_val);
                            d_item.moved_bytes = d_item.moved_bytes.saturating_sub(m_val);
                        }
                    }
                    if let Some(folder_path) = self.resolve_scoped_parent(volume_id, &drive_letter, &canonical_parent, ev.parent_frn, &in_scope_dirs, &mut resolved_cache)? {
                        if ev.estimate_status == EstimateStatus::Estimated {
                            patch.has_estimated = true;
                        }
                        patch.new_files.push(ScopedFileEvent { folder_path, event: ev });
                    }
                }
            }
        }
        patch.series_updates = child_map.into_values().collect();
        self.fill_patch_current_sizes(volume_id, &drive_letter, cluster_bytes, &mut patch.series_updates)?;
        patch.direct_updates = direct_map.into_values().filter(|d| d.delta_bytes != 0 || d.moved_bytes != 0).collect();
        if !patch.direct_updates.is_empty() {
            let direct_bytes = match parent_frn_opt {
                Some(pf) => {
                    let total = self.direct_file_allocated_clusters(volume_id, pf)?;
                    let notable = self.notable_direct_file_clusters(volume_id, &parent_frns, query.range)?;
                    total.saturating_sub(notable).saturating_mul(cluster_bytes)
                }
                None => 0,
            };
            for item in &mut patch.direct_updates {
                item.dir_frn = parent_frn_opt.unwrap_or(Frn(0));
                item.current_size_bytes = direct_bytes;
            }
        }
        if max_s > query.since_snapshot_id {
            let mut sstmt = self.conn.prepare_cached(
                "SELECT ts, tracked_delta_bytes, hidden_delta_bytes, sync_kind FROM volume_snapshots WHERE volume_id = ?1 AND id > ?2 ORDER BY id ASC",
            )?;
            let srows = sstmt.query_map(params![volume_id, query.since_snapshot_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))
            })?;
            for srow in srows {
                let (s_ts, trk, hid, kind) = srow?;
                if s_ts > query.range.end_ts || kind == "cold_start" {
                    patch.requires_full_reload = true;
                    return Ok(patch);
                }
                if s_ts >= query.range.start_ts {
                    let seg = segment_index_for_ts(&point_timestamps, s_ts);
                    patch.segment_tracked_deltas[seg] = patch.segment_tracked_deltas[seg].saturating_add(trk);
                    patch.segment_hidden_deltas[seg] = patch.segment_hidden_deltas[seg].saturating_add(hid);
                    if kind == "resync_gap" {
                        patch.new_resync_gaps.push(s_ts);
                    }
                }
            }
        }
        Ok(patch)
    }

    fn fill_patch_current_sizes(&self, volume_id: VolumeId, drive_letter: &str, cluster_bytes: u64, items: &mut [FolderPatchItem]) -> Result<()> {
        let root_frn = if items.iter().any(|i| i.entry_kind != LevelEntryKind::DirectFile) { self.find_root_frn(volume_id)? } else { None };
        let norm_drive = normalize_drive_letter(drive_letter);
        for item in items {
            item.current_size_bytes = match item.entry_kind {
                LevelEntryKind::DirectFile => self.file_allocated_clusters(volume_id, item.dir_frn)?.saturating_mul(cluster_bytes),
                LevelEntryKind::Directory | LevelEntryKind::OtherDirectFiles => {
                    let resolved = root_frn.and_then(|rf| self.find_dir_frn_by_path_with_root(volume_id, rf, &norm_drive, &item.path).ok().flatten());
                    match resolved {
                        Some(frn) => {
                            item.dir_frn = frn;
                            self.subtree_allocated_clusters(volume_id, frn)?.saturating_mul(cluster_bytes)
                        }
                        None => 0,
                    }
                }
            };
        }
        Ok(())
    }

    fn populate_series_point_sizes(
        &self,
        volume_id: VolumeId,
        drive_letter: &str,
        cluster_bytes: u64,
        segments: usize,
        items: &mut [FolderSeriesDto],
        post_deltas: &HashMap<String, i128>,
    ) -> Result<u64> {
        if items.is_empty() {
            return Ok(0);
        }
        let root_frn = self.find_root_frn(volume_id)?;
        let norm_drive = normalize_drive_letter(drive_letter);
        let mut direct_file_now_sum = 0u64;
        for entry in items {
            let size_now_bytes = match entry.entry_kind {
                LevelEntryKind::DirectFile => {
                    let sz = self.file_allocated_clusters(volume_id, entry.dir_frn)?.saturating_mul(cluster_bytes);
                    direct_file_now_sum = direct_file_now_sum.saturating_add(sz);
                    sz
                }
                LevelEntryKind::Directory | LevelEntryKind::OtherDirectFiles => {
                    let resolved = match root_frn {
                        Some(rf) => self.find_dir_frn_by_path_with_root(volume_id, rf, &norm_drive, &entry.path)?,
                        None => None,
                    };
                    match resolved {
                        Some(resolved_frn) => {
                            entry.dir_frn = resolved_frn;
                            self.subtree_allocated_clusters(volume_id, resolved_frn)?.saturating_mul(cluster_bytes)
                        }
                        None => 0,
                    }
                }
            };
            let post_adj = *post_deltas.get(&entry.path.to_ascii_lowercase()).unwrap_or(&0);
            reconstruct_point_sizes_into(entry, segments, size_now_bytes, post_adj);
        }
        Ok(direct_file_now_sum)
    }

    fn resolve_level_parent_frns(
        &self,
        volume_id: VolumeId,
        root_frn: Option<Frn>,
        norm_drive: &str,
        canonical_parent: &str,
        in_scope_dirs: &HashMap<u64, String>,
    ) -> Result<Vec<Frn>> {
        let mut out = Vec::new();
        if let Some(rf) = root_frn {
            if let Some(live) = self.find_dir_frn_by_path_with_root(volume_id, rf, norm_drive, canonical_parent)? {
                out.push(live);
            }
        }
        for (&frn_raw, path_hint) in in_scope_dirs {
            if path_hint.eq_ignore_ascii_case(canonical_parent) {
                let f = Frn(frn_raw);
                if !out.contains(&f) {
                    out.push(f);
                }
            }
        }
        if out.is_empty() {
            let mut stmt = self.conn.prepare_cached(
                "SELECT DISTINCT fd.dir_frn FROM folder_deltas fd JOIN path_dict p ON p.path_id = fd.path_id WHERE fd.volume_id = ?1 AND p.path_text = ?2 COLLATE NOCASE LIMIT 16",
            )?;
            let rows = stmt.query_map(params![volume_id, canonical_parent], |r| Ok(Frn(r.get::<_, i64>(0)? as u64)))?;
            for row in rows {
                let f = row?;
                if !out.contains(&f) {
                    out.push(f);
                }
            }
            if out.is_empty() {
                history_store::find_dir_frns_by_path_in_blocks(&self.conn, volume_id, canonical_parent, &mut out)?;
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_direct_file_series(
        &self,
        volume_id: VolumeId,
        parent_frns: &[Frn],
        canonical_parent: &str,
        range: QueryRange,
        point_timestamps: &[i64],
        segments: usize,
        grouped_children: &mut HashMap<String, FolderSeriesDto>,
        post_by_child: &mut HashMap<String, i128>,
        has_estimated: &mut bool,
    ) -> Result<DirectFileSeriesStats> {
        let mut stats = DirectFileSeriesStats::empty(segments);
        let mut stmt = self.conn.prepare_cached(
            "SELECT bucket_ts, id, frn, file_name, delta_bytes, event_kind, is_estimated \
             FROM file_events WHERE volume_id = ?1 AND parent_frn = ?2 AND bucket_ts >= ?3 ORDER BY bucket_ts ASC, id ASC",
        )?;
        let mut collected = Vec::new();
        for &pf in parent_frns {
            let rows = stmt.query_map(params![volume_id, pf.0 as i64, range.start_ts], |row| {
                let kind_str: String = row.get(5)?;
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    Frn(row.get::<_, i64>(2)? as u64),
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    FileEventKind::from_db_str(&kind_str).unwrap_or(FileEventKind::Grow),
                    EstimateStatus::from_flag(row.get(6)?),
                ))
            })?;
            for row in rows {
                collected.push(row?);
            }
        }
        if parent_frns.len() > 1 {
            collected.sort_by_key(|r| (r.0, r.1));
        }
        let mut in_window_keys: HashSet<String> = HashSet::new();
        let mut latest_frns: HashMap<String, Frn> = HashMap::new();
        let mut post_raw: HashMap<String, i128> = HashMap::new();
        for (ts, _id, frn, file_name, delta_bytes, kind, est) in collected {
            if file_name.is_empty() {
                continue;
            }
            let file_path = join_level_child_path(canonical_parent, &file_name);
            let key_lower = file_path.to_ascii_lowercase();
            latest_frns.insert(key_lower.clone(), frn);
            if ts > range.end_ts {
                if kind != FileEventKind::Move {
                    *post_raw.entry(key_lower).or_insert(0) += delta_bytes as i128;
                }
                continue;
            }
            in_window_keys.insert(key_lower.clone());
            let seg_idx = segment_index_for_ts(point_timestamps, ts);
            let (delta, moved) = if kind == FileEventKind::Move { (0, delta_bytes) } else { (delta_bytes, 0) };
            stats.sub_deltas[seg_idx] = stats.sub_deltas[seg_idx].saturating_add(delta);
            stats.sub_moved[seg_idx] = stats.sub_moved[seg_idx].saturating_add(moved);
            if est == EstimateStatus::Estimated {
                *has_estimated = true;
            }
            let rc = builtin_matcher().match_path(&file_path).map(|r| r.id.clone());
            let sample = BucketSample { dir_frn: frn, delta, moved, est, rc_id: &rc };
            accumulate_series_bucket(grouped_children, key_lower, file_path, seg_idx, segments, LevelEntryKind::DirectFile, sample);
        }
        for key in &in_window_keys {
            if let Some(entry) = grouped_children.get_mut(key) {
                if let Some(&latest_frn) = latest_frns.get(key) {
                    entry.dir_frn = latest_frn;
                }
            }
            if let Some(&p_delta) = post_raw.get(key) {
                *post_by_child.entry(key.clone()).or_insert(0) += p_delta;
                stats.post_delta_sum += p_delta;
            }
        }
        Ok(stats)
    }

    fn notable_direct_file_clusters(&self, volume_id: VolumeId, parent_frns: &[Frn], range: QueryRange) -> Result<u64> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT bucket_ts, id, frn, file_name FROM file_events \
             WHERE volume_id = ?1 AND parent_frn = ?2 AND bucket_ts >= ?3 AND bucket_ts <= ?4 ORDER BY bucket_ts ASC, id ASC",
        )?;
        let mut collected = Vec::new();
        for &pf in parent_frns {
            let rows = stmt.query_map(params![volume_id, pf.0 as i64, range.start_ts, range.end_ts], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, Frn(r.get::<_, i64>(2)? as u64), r.get::<_, String>(3)?))
            })?;
            for row in rows {
                collected.push(row?);
            }
        }
        if parent_frns.len() > 1 {
            collected.sort_by_key(|r| (r.0, r.1));
        }
        let mut latest_frns: HashMap<String, Frn> = HashMap::new();
        for (_ts, _id, frn, name) in collected {
            if !name.is_empty() {
                latest_frns.insert(name.to_ascii_lowercase(), frn);
            }
        }
        let mut sum = 0u64;
        for frn in latest_frns.into_values() {
            sum = sum.saturating_add(self.file_allocated_clusters(volume_id, frn)?);
        }
        Ok(sum)
    }

    /// Looks up a tracked volume by drive letter (case-insensitive, e.g. "C:").
    pub fn get_volume_by_drive(&self, drive_letter: &str) -> Result<Option<VolumeInfo>> {
        let drive_upper = normalize_drive_letter(drive_letter);
        let row = self
            .conn
            .query_row(
                "SELECT volume_id, drive_letter, volume_guid, journal_id, last_usn, cluster_size, enabled, last_sync_ts FROM volumes WHERE drive_letter = ?1",
                params![drive_upper],
                map_volume_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Lists all tracked volumes stored in the database.
    pub fn list_volumes(&self) -> Result<Vec<VolumeInfo>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT volume_id, drive_letter, volume_guid, journal_id, last_usn, cluster_size, enabled, last_sync_ts FROM volumes ORDER BY drive_letter ASC",
        )?;
        let rows = stmt.query_map([], map_volume_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Fetches a single FRN entry across `named_frns`, `frn_hot_buffer`, and `frn_chunks`.
    pub fn get_frn(&self, volume_id: VolumeId, frn: Frn) -> Result<Option<FrnEntry>> {
        frn_store::get_frn_cached(&self.conn, &mut self.chunk_cache.borrow_mut(), volume_id, frn)
    }

    /// Lists immediate child directories beneath a directory FRN using the partial `idx_named_frns_dir_lookup` index.
    pub fn list_child_dirs(&self, volume_id: VolumeId, parent_frn: Frn) -> Result<Vec<FrnEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM named_frns WHERE volume_id = ?1 AND parent_frn = ?2 AND is_dir = 1",
        )?;
        let rows = stmt.query_map(params![volume_id, parent_frn.0 as i64], frn_store::map_named_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists all entries currently flagged as estimated for a volume.
    pub fn list_estimated_frns(&self, volume_id: VolumeId) -> Result<Vec<FrnEntry>> {
        frn_store::list_estimated_frns_conn(&self.conn, volume_id)
    }

    /// Loads the full FRN table for a volume (used during MFT reconciliation).
    pub fn load_all_frns(&self, volume_id: VolumeId) -> Result<HashMap<Frn, FrnEntry>> {
        frn_store::load_all_frns_conn(&self.conn, volume_id)
    }

    /// Counts estimated FRN entries in O(1) across `named_frns`, `frn_hot_buffer`, and `frn_chunks`.
    pub fn count_estimated_frns(&self, volume_id: VolumeId) -> Result<u64> {
        frn_store::count_estimated_frns_conn(&self.conn, volume_id)
    }

    /// Reads O(1) cached file/dir/allocated counters plus indexed estimated count (avoids full FRN scans).
    pub fn fast_volume_stats(&self, volume_id: VolumeId) -> Result<(u64, u64, u64, u64)> {
        let (files, dirs, alloc): (i64, i64, i64) = self.conn.query_row(
            "SELECT file_count, dir_count, allocated_bytes FROM volumes WHERE volume_id = ?1",
            params![volume_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let estimated = self.count_estimated_frns(volume_id)?;
        Ok((files.max(0) as u64, dirs.max(0) as u64, alloc.max(0) as u64, estimated))
    }

    /// Computes exact indexed file count, directory count, and total allocated bytes via full scan.
    pub fn volume_index_stats(&self, volume_id: VolumeId, cluster_size: u32) -> Result<(u64, u64, u64, u64)> {
        let all = self.load_all_frns(volume_id)?;
        let mut files = 0u64;
        let mut dirs = 0u64;
        let mut clusters = 0u64;
        let mut estimated = 0u64;
        for entry in all.values() {
            if entry.is_dir {
                dirs += 1;
            } else {
                files += 1;
                clusters = clusters.saturating_add(entry.allocated_clusters.0 as u64);
            }
            if entry.estimate_status == EstimateStatus::Estimated {
                estimated += 1;
            }
        }
        Ok((files, dirs, clusters.saturating_mul(cluster_size as u64), estimated))
    }

    /// Returns the most recent volume snapshot recorded for `volume_id`.
    pub fn latest_snapshot(&self, volume_id: VolumeId) -> Result<Option<VolumeSnapshot>> {
        let row = self
            .conn
            .query_row(
                "SELECT volume_id, ts, total_bytes, free_bytes, tracked_delta_bytes, hidden_delta_bytes, sync_kind FROM volume_snapshots WHERE volume_id = ?1 ORDER BY ts DESC, id DESC LIMIT 1",
                params![volume_id],
                |r| {
                    let kind_str: String = r.get(6)?;
                    Ok(VolumeSnapshot {
                        volume_id: r.get(0)?,
                        ts: r.get(1)?,
                        total_bytes: r.get::<_, i64>(2)? as u64,
                        free_bytes: r.get::<_, i64>(3)? as u64,
                        tracked_delta_bytes: r.get(4)?,
                        hidden_delta_bytes: r.get(5)?,
                        sync_kind: SyncKind::from_db_str(&kind_str).unwrap_or(SyncKind::Scheduled),
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Resolves a normalized directory path (e.g. "C:\\Users\\Dev") in O(depth) via `idx_frn_dir_lookup`.
    pub fn find_dir_frn_by_path(&self, volume_id: VolumeId, drive_letter: &str, target_path: &str) -> Result<Option<Frn>> {
        let norm_drive = normalize_drive_letter(drive_letter);
        let Some(root_frn) = self.find_root_frn(volume_id)? else { return Ok(None); };
        self.find_dir_frn_by_path_with_root(volume_id, root_frn, &norm_drive, target_path)
    }

    fn find_dir_frn_by_path_with_root(&self, volume_id: VolumeId, root_frn: Frn, norm_drive: &str, target_path: &str) -> Result<Option<Frn>> {
        let norm_target = crate::path_filter::normalize_windows_path(target_path);
        let stripped = norm_target
            .strip_prefix(norm_drive)
            .or_else(|| norm_target.strip_prefix(&norm_drive.to_ascii_lowercase()))
            .unwrap_or(&norm_target)
            .trim_matches('\\');
        if stripped.is_empty() {
            return Ok(Some(root_frn));
        }
        let mut lookup_stmt = self.conn.prepare_cached(
            "SELECT frn FROM named_frns WHERE volume_id = ?1 AND parent_frn = ?2 AND is_dir = 1 AND frn != ?2 AND name = ?3 COLLATE NOCASE LIMIT 1",
        )?;
        let mut current = root_frn;
        for segment in stripped.split('\\').filter(|s| !s.is_empty()) {
            let next: Option<i64> = lookup_stmt.query_row(params![volume_id, current.0 as i64, segment], |r| r.get(0)).optional()?;
            let Some(frn_raw) = next else { return Ok(None); };
            current = Frn(frn_raw as u64);
        }
        Ok(Some(current))
    }

    fn find_root_frn(&self, volume_id: VolumeId) -> Result<Option<Frn>> {
        const CANONICAL_NTFS_ROOT_FRN: i64 = (5i64 << 48) | 5i64;
        let fast: Option<i64> = self
            .conn
            .query_row(
                "SELECT frn FROM named_frns WHERE volume_id = ?1 AND frn IN (?2, 5) AND is_dir = 1 LIMIT 1",
                params![volume_id, CANONICAL_NTFS_ROOT_FRN],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(v) = fast {
            return Ok(Some(Frn(v as u64)));
        }
        let row: Option<i64> = self
            .conn
            .query_row(
                "SELECT frn FROM named_frns WHERE volume_id = ?1 AND is_dir = 1 AND (frn = parent_frn OR (frn & 281474976710655) = 5) LIMIT 1",
                params![volume_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(v) = row {
            return Ok(Some(Frn(v as u64)));
        }
        let parent_ref: Option<i64> = self
            .conn
            .query_row(
                "SELECT parent_frn FROM named_frns WHERE volume_id = ?1 AND (parent_frn & 281474976710655) = 5 LIMIT 1",
                params![volume_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(v) = parent_ref {
            return Ok(Some(Frn(v as u64)));
        }
        let dir_size_ref: Option<i64> = self
            .conn
            .query_row(
                "SELECT dir_frn FROM dir_sizes WHERE volume_id = ?1 AND (dir_frn & 281474976710655) = 5 LIMIT 1",
                params![volume_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(dir_size_ref.map(|v| Frn(v as u64)))
    }

    /// Resolves a display path for an FRN by walking parent links inside `frn_index`.
    pub fn resolve_path(&self, volume_id: VolumeId, drive_letter: &str, target: Frn) -> Result<String> {
        let empty = HashMap::new();
        let (path, _) = self.resolve_chain_with_overlay(volume_id, drive_letter, target, &empty)?;
        Ok(path)
    }

    /// Resolves a full display path using an in-memory pre-commit overlay, returning `None` if an ancestor is missing.
    pub fn resolve_path_checked(
        &self,
        volume_id: VolumeId,
        drive_letter: &str,
        target: Frn,
        overlay: &HashMap<Frn, (Frn, String)>,
    ) -> Result<Option<String>> {
        let (path, reached_root) = self.resolve_chain_with_overlay(volume_id, drive_letter, target, overlay)?;
        Ok(if reached_root { Some(path) } else { None })
    }

    /// Looks up the most recent non-root `path_text` stored for `dir_frn` across hot deltas and packed blocks.
    pub fn find_last_known_folder_path(&self, volume_id: VolumeId, drive_letter: &str, dir_frn: Frn) -> Result<Option<String>> {
        let drive_root = format!(r"{}\", normalize_drive_letter(drive_letter));
        let found: Option<String> = self
            .conn
            .query_row(
                "SELECT p.path_text FROM folder_deltas fd JOIN path_dict p ON p.path_id = fd.path_id WHERE fd.volume_id = ?1 AND fd.dir_frn = ?2 AND p.path_text != '' AND p.path_text != ?3 ORDER BY fd.id DESC LIMIT 1",
                params![volume_id, dir_frn.0 as i64, drive_root],
                |r| r.get(0),
            )
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
        history_store::find_last_known_path_in_blocks(&self.conn, volume_id, dir_frn, &drive_root)
    }

    fn resolve_chain_with_overlay(
        &self,
        volume_id: VolumeId,
        drive_letter: &str,
        target: Frn,
        overlay: &HashMap<Frn, (Frn, String)>,
    ) -> Result<(String, bool)> {
        let drive = normalize_drive_letter(drive_letter);
        let mut parts = Vec::new();
        let mut seen = HashSet::new();
        let mut current = target;
        let mut reached_root = false;
        while seen.insert(current) {
            let pair = if let Some((parent, name)) = overlay.get(&current) {
                (*parent, name.clone())
            } else if let Some(entry) = self.get_frn(volume_id, current)? {
                (entry.parent_frn, entry.name)
            } else {
                if current.mft_index() == 5 {
                    reached_root = true;
                }
                break;
            };
            let (parent_frn, name) = pair;
            if !name.is_empty() && name != "." && name != "\\" {
                parts.push(name);
            }
            if parent_frn == current || parent_frn.0 == 0 {
                reached_root = true;
                break;
            }
            current = parent_frn;
        }
        parts.reverse();
        let path = if parts.is_empty() { format!(r"{drive}\") } else { format!(r"{drive}\{}", parts.join(r"\")) };
        Ok((path, reached_root))
    }

    /// Returns exact directory subtree allocated clusters in O(1) from the `dir_sizes` index.
    pub fn subtree_allocated_clusters(&self, volume_id: VolumeId, root_dir: Frn) -> Result<u64> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT subtree_clusters FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2",
        )?;
        let clusters: Option<i64> = stmt.query_row(params![volume_id, root_dir.0 as i64], |r| r.get(0)).optional()?;
        Ok(clusters.unwrap_or(0).max(0) as u64)
    }

    /// Returns allocated clusters for a single file FRN via the hybrid FRN store.
    pub fn file_allocated_clusters(&self, volume_id: VolumeId, file_frn: Frn) -> Result<u64> {
        Ok(self.get_frn(volume_id, file_frn)?.filter(|e| !e.is_dir).map(|e| e.allocated_clusters.0 as u64).unwrap_or(0))
    }

    /// Returns clusters owned by files directly inside `dir_frn` in O(1) from `dir_sizes.direct_clusters`.
    pub fn direct_file_allocated_clusters(&self, volume_id: VolumeId, dir_frn: Frn) -> Result<u64> {
        let mut stmt = self.conn.prepare_cached("SELECT direct_clusters FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2")?;
        let clusters: Option<i64> = stmt.query_row(params![volume_id, dir_frn.0 as i64], |r| r.get(0)).optional()?;
        Ok(clusters.unwrap_or(0).max(0) as u64)
    }

    /// Inserts or updates an alert ignore/mute rule with optional TTL seconds.
    pub fn add_ignore_rule(&mut self, pattern: &str, now_ts: i64, ttl_secs: Option<i64>) -> Result<()> {
        let expires_ts = ttl_secs.map(|ttl| now_ts.saturating_add(ttl));
        self.conn.execute(
            "INSERT INTO ignore_rules (pattern, created_ts, expires_ts) VALUES (?1, ?2, ?3) \
             ON CONFLICT(pattern) DO UPDATE SET created_ts = excluded.created_ts, expires_ts = excluded.expires_ts",
            params![pattern, now_ts, expires_ts],
        )?;
        Ok(())
    }

    /// Removes an alert ignore rule by exact pattern; returns true if a row was deleted.
    pub fn remove_ignore_rule(&mut self, pattern: &str) -> Result<bool> {
        let deleted = self.conn.execute("DELETE FROM ignore_rules WHERE pattern = ?1", params![pattern])?;
        Ok(deleted > 0)
    }

    /// Lists all active (non-expired) ignore/mute rules as of `now_ts`.
    pub fn list_active_ignore_rules(&self, now_ts: i64) -> Result<Vec<IgnoreRule>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, pattern, created_ts, expires_ts FROM ignore_rules WHERE expires_ts IS NULL OR expires_ts > ?1 ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![now_ts], |r| Ok(IgnoreRule { id: r.get(0)?, pattern: r.get(1)?, created_ts: r.get(2)?, expires_ts: r.get(3)? }))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Returns true if an alert for `source_key` was already fired within `cooldown_secs`.
    pub fn is_in_alert_cooldown(&self, volume_id: VolumeId, source_key: &str, now_ts: i64, cooldown_secs: i64) -> Result<bool> {
        let cutoff = now_ts.saturating_sub(cooldown_secs);
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT fired_ts FROM alert_history WHERE volume_id = ?1 AND source_key = ?2 AND fired_ts > ?3 ORDER BY fired_ts DESC LIMIT 1",
                params![volume_id, source_key, cutoff],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Records a fired alert in `alert_history` and returns its unique row id.
    pub fn record_alert(&mut self, volume_id: VolumeId, source_key: &str, now_ts: i64, delta_bytes: i64) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO alert_history (volume_id, source_key, fired_ts, delta_bytes) VALUES (?1, ?2, ?3, ?4)",
            params![volume_id, source_key, now_ts, delta_bytes],
        )?;
        Ok(self.conn.last_insert_rowid())
    }
}

/// Derives a single-level `IntervalReport` for `(x1 -> x2)` in RAM (`None` when `x1 == x2`).
pub fn derive_level_interval_report(level_report: &FolderLevelReport, x1: usize, x2: usize) -> Option<IntervalReport> {
    let (sub_range, lo, hi) = validated_segment_bounds(&level_report.point_timestamps, x1, x2)?;
    let (mut top_folders, mut has_estimated) = collect_folder_deltas_in_slice(&level_report.series, lo, hi);
    if let Some(ds) = &level_report.direct_series {
        let (direct_rows, direct_est) = collect_folder_deltas_in_slice(std::slice::from_ref(ds), lo, hi);
        top_folders.extend(direct_rows);
        has_estimated |= direct_est;
    }
    sort_aggregated_folders(&mut top_folders);
    let mut top_files = files_in_branch_interval(&level_report.window_files, sub_range, &level_report.parent_path, 100);
    finalize_interval_files(&mut top_files, &mut has_estimated);
    let totals = summarize_interval_segments(
        SegmentWindowInput {
            tracked: &level_report.segment_tracked_deltas,
            hidden: &level_report.segment_hidden_deltas,
            added: &level_report.segment_added_bytes,
            removed: &level_report.segment_removed_bytes,
            counts: &level_report.segment_event_counts,
            gaps: &level_report.resync_gaps,
        },
        sub_range,
        lo,
        hi,
    );
    Some(IntervalReport {
        volume_id: level_report.volume_id,
        range: sub_range,
        top_folders,
        top_files,
        tracked_delta_bytes: totals.tracked,
        hidden_delta_bytes: totals.hidden,
        total_added_bytes: totals.added,
        total_removed_bytes: totals.removed,
        monitored_events: totals.events,
        resync_gaps: totals.resync_gaps,
        has_estimated,
    })
}

/// Filters `ScopedFileEvent` entries belonging to `branch_path` (or any descendant) inside `range`.
pub fn files_in_branch_interval(files: &[ScopedFileEvent], range: QueryRange, branch_path: &str, limit: usize) -> Vec<FileEvent> {
    let canonical_branch = branch_path.trim().replace('/', "\\");
    let mut matched: Vec<FileEvent> = files
        .iter()
        .filter(|sf| sf.event.bucket_ts >= range.start_ts && sf.event.bucket_ts <= range.end_ts)
        .filter(|sf| classify_under_parent(&sf.folder_path, &canonical_branch).is_some())
        .map(|sf| sf.event.clone())
        .collect();
    matched.sort_by_key(|ev| std::cmp::Reverse(ev.delta_bytes.unsigned_abs()));
    matched.truncate(limit);
    matched
}

fn validated_segment_bounds(point_timestamps: &[i64], x1: usize, x2: usize) -> Option<(QueryRange, usize, usize)> {
    let sub_range = selection_index_range(point_timestamps, x1, x2)?;
    let segments = point_timestamps.len().saturating_sub(1);
    if segments == 0 {
        return None;
    }
    let lo = x1.min(x2).min(segments - 1);
    let hi = x1.max(x2).min(segments);
    Some((sub_range, lo, hi))
}

fn collect_folder_deltas_in_slice(items: &[FolderSeriesDto], lo: usize, hi: usize) -> (Vec<AggregatedFolderDelta>, bool) {
    let mut out = Vec::new();
    let mut has_estimated = false;
    for f in items {
        if f.bucket_deltas.len() < hi || f.bucket_moved.len() < hi {
            continue;
        }
        let delta = f.bucket_deltas[lo..hi].iter().copied().fold(0i64, i64::saturating_add);
        let moved = f.bucket_moved[lo..hi].iter().copied().fold(0i64, i64::saturating_add);
        if delta == 0 && moved == 0 {
            continue;
        }
        if f.estimate_status == EstimateStatus::Estimated {
            has_estimated = true;
        }
        let size_at_hi = f.point_sizes.get(hi).copied().unwrap_or(f.current_size_bytes);
        out.push(AggregatedFolderDelta {
            dir_frn: f.dir_frn,
            path_hint: f.path.clone(),
            delta_bytes: delta,
            moved_bytes: moved,
            current_size_bytes: size_at_hi,
            estimate_status: f.estimate_status,
            root_cause_id: f.root_cause_id.clone(),
            entry_kind: f.entry_kind,
        });
    }
    (out, has_estimated)
}

fn merge_interval_folder(
    agg: &mut HashMap<u64, AggregatedFolderDelta>,
    dir_frn: Frn,
    path_hint: String,
    delta_bytes: i64,
    moved_bytes: i64,
    est_flag: i32,
    rc: Option<String>,
) {
    agg.entry(dir_frn.0)
        .and_modify(|e| {
            e.delta_bytes = e.delta_bytes.saturating_add(delta_bytes);
            e.moved_bytes = e.moved_bytes.saturating_add(moved_bytes);
            if path_hint > e.path_hint {
                e.path_hint = path_hint.clone();
            }
            if est_flag != 0 {
                e.estimate_status = EstimateStatus::Estimated;
            }
            if e.root_cause_id.is_none() && rc.is_some() {
                e.root_cause_id = rc.clone();
            }
        })
        .or_insert_with(|| AggregatedFolderDelta {
            dir_frn,
            path_hint,
            delta_bytes,
            moved_bytes,
            current_size_bytes: 0,
            estimate_status: EstimateStatus::from_flag(est_flag),
            root_cause_id: rc,
            entry_kind: LevelEntryKind::Directory,
        });
}

#[allow(clippy::too_many_arguments)]
fn apply_timeline_delta(
    buckets: &mut [TimelineBucket],
    start_ts: i64,
    step: i64,
    slots: usize,
    ts: i64,
    delta: i64,
    is_est: bool,
    path_hint: String,
    rc_id: Option<String>,
) {
    let idx = (((ts - start_ts).max(0) / step) as usize).min(slots - 1);
    if delta > 0 {
        buckets[idx].growth_bytes = buckets[idx].growth_bytes.saturating_add(delta);
    } else if delta < 0 {
        buckets[idx].freed_bytes = buckets[idx].freed_bytes.saturating_add(delta.saturating_abs());
    }
    if delta.unsigned_abs() > buckets[idx].peak_delta_bytes.unsigned_abs() {
        buckets[idx].peak_delta_bytes = delta;
        buckets[idx].peak_path = Some(path_hint);
        buckets[idx].peak_root_cause_id = rc_id;
    }
    if is_est {
        buckets[idx].has_estimated = true;
    }
}

fn accumulate_post_delta(
    p_hint: &str,
    d_bytes: i64,
    canonical_parent: &str,
    post_by_child: &mut HashMap<String, i128>,
    post_direct: &mut i128,
) {
    if d_bytes == 0 {
        return;
    }
    match classify_under_parent(p_hint, canonical_parent) {
        Some(LevelChildKind::ImmediateChild(cp)) => {
            *post_by_child.entry(cp.to_ascii_lowercase()).or_insert(0) += d_bytes as i128;
        }
        Some(LevelChildKind::DirectSelf) => {
            *post_direct += d_bytes as i128;
        }
        None => {}
    }
}

fn sort_aggregated_folders(top_folders: &mut [AggregatedFolderDelta]) {
    top_folders.sort_by(|a, b| {
        b.delta_bytes
            .unsigned_abs()
            .cmp(&a.delta_bytes.unsigned_abs())
            .then_with(|| b.moved_bytes.unsigned_abs().cmp(&a.moved_bytes.unsigned_abs()))
            .then_with(|| a.path_hint.cmp(&b.path_hint))
    });
}

fn finalize_interval_files(top_files: &mut [FileEvent], has_estimated: &mut bool) {
    top_files.sort_by_key(|ev| std::cmp::Reverse(ev.delta_bytes.unsigned_abs()));
    if top_files.iter().any(|ev| ev.estimate_status == EstimateStatus::Estimated) {
        *has_estimated = true;
    }
}

struct WindowSnapshots {
    tracked_segments: Vec<i64>,
    hidden_segments: Vec<i64>,
    tracked_total: i64,
    hidden_total: i64,
    resync_gaps: Vec<i64>,
}

struct SegmentWindowInput<'a> {
    tracked: &'a [i64],
    hidden: &'a [i64],
    added: &'a [i64],
    removed: &'a [i64],
    counts: &'a [u64],
    gaps: &'a [i64],
}

struct IntervalSegmentTotals {
    tracked: i64,
    hidden: i64,
    added: i64,
    removed: i64,
    events: u64,
    resync_gaps: Vec<i64>,
}

struct SegmentAccumulatorRef<'a> {
    tracked: &'a mut [i64],
    hidden: &'a mut [i64],
    added: &'a mut [i64],
    removed: &'a mut [i64],
    counts: &'a mut [u64],
    tracked_total: &'a mut i64,
    hidden_total: &'a mut i64,
    gaps: &'a mut Vec<i64>,
    has_estimated: &'a mut bool,
}

fn summarize_interval_segments(input: SegmentWindowInput<'_>, sub_range: QueryRange, lo: usize, hi: usize) -> IntervalSegmentTotals {
    IntervalSegmentTotals {
        tracked: input.tracked.get(lo..hi).unwrap_or(&[]).iter().copied().fold(0i64, i64::saturating_add),
        hidden: input.hidden.get(lo..hi).unwrap_or(&[]).iter().copied().fold(0i64, i64::saturating_add),
        added: input.added.get(lo..hi).unwrap_or(&[]).iter().copied().fold(0i64, i64::saturating_add),
        removed: input.removed.get(lo..hi).unwrap_or(&[]).iter().copied().fold(0i64, i64::saturating_add),
        events: input.counts.get(lo..hi).unwrap_or(&[]).iter().copied().fold(0u64, u64::saturating_add),
        resync_gaps: input.gaps.iter().copied().filter(|&ts| ts >= sub_range.start_ts && ts <= sub_range.end_ts).collect(),
    }
}

/// Applies an incremental `LevelDeltaPatch` in-place for the active drill-down level; returns true if state changed.
pub fn apply_level_patch(base: &mut FolderLevelReport, patch: &LevelDeltaPatch) -> bool {
    base.cursor_delta_id = patch.cursor_delta_id;
    base.cursor_file_id = patch.cursor_file_id;
    base.cursor_snapshot_id = patch.cursor_snapshot_id;
    if patch.is_empty() {
        return false;
    }
    let segments = base.point_timestamps.len().saturating_sub(1);
    if segments == 0 {
        return false;
    }
    merge_folder_patches(&mut base.series, &patch.series_updates, segments, LEVEL_SERIES_LIMIT);
    if !patch.direct_updates.is_empty() {
        let mut single: Vec<FolderSeriesDto> = base.direct_series.take().into_iter().collect();
        merge_folder_patches(&mut single, &patch.direct_updates, segments, 1);
        base.direct_series = single.into_iter().next();
    }
    apply_patch_segment_stats(
        SegmentAccumulatorRef {
            tracked: &mut base.segment_tracked_deltas,
            hidden: &mut base.segment_hidden_deltas,
            added: &mut base.segment_added_bytes,
            removed: &mut base.segment_removed_bytes,
            counts: &mut base.segment_event_counts,
            tracked_total: &mut base.tracked_delta_bytes,
            hidden_total: &mut base.hidden_delta_bytes,
            gaps: &mut base.resync_gaps,
            has_estimated: &mut base.has_estimated,
        },
        SegmentWindowInput {
            tracked: &patch.segment_tracked_deltas,
            hidden: &patch.segment_hidden_deltas,
            added: &patch.segment_added_bytes,
            removed: &patch.segment_removed_bytes,
            counts: &patch.segment_event_counts,
            gaps: &patch.new_resync_gaps,
        },
        patch.has_estimated,
    );
    if !patch.new_files.is_empty() {
        base.window_files.extend(patch.new_files.iter().cloned());
        base.window_files.sort_by_key(|sf| std::cmp::Reverse(sf.event.delta_bytes.unsigned_abs()));
        base.window_files.truncate(200);
    }
    true
}

fn apply_patch_segment_stats(target: SegmentAccumulatorRef<'_>, delta: SegmentWindowInput<'_>, patch_est: bool) {
    for (dst, &src) in target.tracked.iter_mut().zip(delta.tracked.iter()) {
        *dst = dst.saturating_add(src);
        *target.tracked_total = target.tracked_total.saturating_add(src);
    }
    for (dst, &src) in target.hidden.iter_mut().zip(delta.hidden.iter()) {
        *dst = dst.saturating_add(src);
        *target.hidden_total = target.hidden_total.saturating_add(src);
    }
    for (dst, &src) in target.added.iter_mut().zip(delta.added.iter()) {
        *dst = dst.saturating_add(src);
    }
    for (dst, &src) in target.removed.iter_mut().zip(delta.removed.iter()) {
        *dst = dst.saturating_add(src);
    }
    for (dst, &src) in target.counts.iter_mut().zip(delta.counts.iter()) {
        *dst = dst.saturating_add(src);
    }
    if !delta.gaps.is_empty() {
        target.gaps.extend(delta.gaps.iter().copied());
        target.gaps.sort_unstable();
        target.gaps.dedup();
    }
    if patch_est {
        *target.has_estimated = true;
    }
}

fn accumulate_patch_item<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, FolderPatchItem>,
    key: K,
    path: String,
    seg_idx: usize,
    entry_kind: LevelEntryKind,
    sample: BucketSample<'_>,
) {
    let entry = map.entry(key).or_insert_with(|| FolderPatchItem {
        path,
        dir_frn: sample.dir_frn,
        root_cause_id: sample.rc_id.clone(),
        estimate_status: sample.est,
        seg_idx,
        delta_bytes: 0,
        moved_bytes: 0,
        current_size_bytes: 0,
        entry_kind,
    });
    if entry_kind == LevelEntryKind::DirectFile {
        entry.dir_frn = sample.dir_frn;
    }
    entry.delta_bytes = entry.delta_bytes.saturating_add(sample.delta);
    entry.moved_bytes = entry.moved_bytes.saturating_add(sample.moved);
    if sample.est == EstimateStatus::Estimated {
        entry.estimate_status = EstimateStatus::Estimated;
    }
    if entry.root_cause_id.is_none() && sample.rc_id.is_some() {
        entry.root_cause_id = sample.rc_id.clone();
    }
}

fn merge_folder_patches(target: &mut Vec<FolderSeriesDto>, updates: &[FolderPatchItem], segments: usize, limit: usize) {
    if updates.is_empty() {
        return;
    }
    for upd in updates {
        if upd.seg_idx >= segments {
            continue;
        }
        let existing_idx = target.iter().position(|e| e.path.eq_ignore_ascii_case(&upd.path));
        let entry = if let Some(idx) = existing_idx {
            &mut target[idx]
        } else {
            target.push(FolderSeriesDto {
                path: upd.path.clone(),
                dir_frn: upd.dir_frn,
                net_delta_bytes: 0,
                moved_bytes: 0,
                current_size_bytes: upd.current_size_bytes,
                estimate_status: upd.estimate_status,
                root_cause_id: upd.root_cause_id.clone(),
                bucket_deltas: vec![0i64; segments],
                bucket_moved: vec![0i64; segments],
                point_sizes: vec![0u64; segments + 1],
                entry_kind: upd.entry_kind,
            });
            target.last_mut().unwrap()
        };
        if upd.entry_kind == LevelEntryKind::DirectFile {
            entry.dir_frn = upd.dir_frn;
        }
        entry.bucket_deltas[upd.seg_idx] = entry.bucket_deltas[upd.seg_idx].saturating_add(upd.delta_bytes);
        entry.bucket_moved[upd.seg_idx] = entry.bucket_moved[upd.seg_idx].saturating_add(upd.moved_bytes);
        entry.net_delta_bytes = entry.net_delta_bytes.saturating_add(upd.delta_bytes);
        entry.moved_bytes = entry.moved_bytes.saturating_add(upd.moved_bytes);
        if upd.estimate_status == EstimateStatus::Estimated {
            entry.estimate_status = EstimateStatus::Estimated;
        }
        if entry.root_cause_id.is_none() && upd.root_cause_id.is_some() {
            entry.root_cause_id = upd.root_cause_id.clone();
        }
        reconstruct_point_sizes_into(entry, segments, upd.current_size_bytes, 0);
    }
    target.sort_by(|a, b| {
        let act_a: u64 = a.bucket_deltas.iter().map(|d| d.unsigned_abs()).sum::<u64>().saturating_add(a.moved_bytes.unsigned_abs());
        let act_b: u64 = b.bucket_deltas.iter().map(|d| d.unsigned_abs()).sum::<u64>().saturating_add(b.moved_bytes.unsigned_abs());
        act_b.cmp(&act_a).then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
    });
    target.truncate(limit);
}

struct DirectFileSeriesStats {
    sub_deltas: Vec<i64>,
    sub_moved: Vec<i64>,
    post_delta_sum: i128,
}

impl DirectFileSeriesStats {
    fn empty(segments: usize) -> Self {
        Self { sub_deltas: vec![0i64; segments], sub_moved: vec![0i64; segments], post_delta_sum: 0 }
    }
}

fn subtract_direct_files_from_residual(
    grouped_direct: &mut HashMap<String, FolderSeriesDto>,
    acc: &DirectFileSeriesStats,
    has_rollup_direct: bool,
) {
    let had_sub = acc.sub_deltas.iter().any(|&v| v != 0) || acc.sub_moved.iter().any(|&v| v != 0);
    if !had_sub {
        return;
    }
    for entry in grouped_direct.values_mut() {
        for (dst, &sub) in entry.bucket_deltas.iter_mut().zip(acc.sub_deltas.iter()) {
            *dst = dst.saturating_sub(sub);
            entry.net_delta_bytes = entry.net_delta_bytes.saturating_sub(sub);
        }
        for (dst, &sub) in entry.bucket_moved.iter_mut().zip(acc.sub_moved.iter()) {
            *dst = dst.saturating_sub(sub);
            entry.moved_bytes = entry.moved_bytes.saturating_sub(sub);
        }
        if has_rollup_direct && entry.net_delta_bytes == 0 && entry.moved_bytes == 0 {
            entry.bucket_deltas.fill(0);
            entry.bucket_moved.fill(0);
        }
    }
}

fn join_level_child_path(canonical_parent: &str, name: &str) -> String {
    if canonical_parent.ends_with('\\') { format!("{canonical_parent}{name}") } else { format!(r"{canonical_parent}\{name}") }
}

fn builtin_matcher() -> &'static crate::root_cause::RootCauseMatcher {
    static MATCHER: OnceLock<crate::root_cause::RootCauseMatcher> = OnceLock::new();
    MATCHER.get_or_init(crate::root_cause::RootCauseMatcher::builtin)
}

struct BucketSample<'a> {
    dir_frn: Frn,
    delta: i64,
    moved: i64,
    est: EstimateStatus,
    rc_id: &'a Option<String>,
}

fn accumulate_series_bucket(
    grouped: &mut HashMap<String, FolderSeriesDto>,
    key_lower: String,
    display_path: String,
    seg_idx: usize,
    segments: usize,
    entry_kind: LevelEntryKind,
    sample: BucketSample<'_>,
) {
    let entry = grouped.entry(key_lower).or_insert_with(|| FolderSeriesDto {
        path: display_path,
        dir_frn: sample.dir_frn,
        net_delta_bytes: 0,
        moved_bytes: 0,
        current_size_bytes: 0,
        estimate_status: EstimateStatus::Exact,
        root_cause_id: sample.rc_id.clone(),
        bucket_deltas: vec![0i64; segments],
        bucket_moved: vec![0i64; segments],
        point_sizes: Vec::new(),
        entry_kind,
    });
    entry.bucket_deltas[seg_idx] = entry.bucket_deltas[seg_idx].saturating_add(sample.delta);
    entry.bucket_moved[seg_idx] = entry.bucket_moved[seg_idx].saturating_add(sample.moved);
    entry.net_delta_bytes = entry.net_delta_bytes.saturating_add(sample.delta);
    entry.moved_bytes = entry.moved_bytes.saturating_add(sample.moved);
    if sample.est == EstimateStatus::Estimated {
        entry.estimate_status = EstimateStatus::Estimated;
    }
    if entry.root_cause_id.is_none() && sample.rc_id.is_some() {
        entry.root_cause_id = sample.rc_id.clone();
    }
}

fn finalize_top_series<K>(grouped: HashMap<K, FolderSeriesDto>, limit: usize) -> Vec<FolderSeriesDto> {
    let mut list: Vec<FolderSeriesDto> = grouped
        .into_values()
        .filter(|s| s.moved_bytes != 0 || s.bucket_deltas.iter().any(|&v| v != 0))
        .collect();
    list.sort_by(|a, b| {
        let act_a: u64 = a.bucket_deltas.iter().map(|d| d.unsigned_abs()).sum::<u64>().saturating_add(a.moved_bytes.unsigned_abs());
        let act_b: u64 = b.bucket_deltas.iter().map(|d| d.unsigned_abs()).sum::<u64>().saturating_add(b.moved_bytes.unsigned_abs());
        act_b.cmp(&act_a).then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
    });
    list.truncate(limit);
    list
}

fn reconstruct_point_sizes_into(entry: &mut FolderSeriesDto, segments: usize, size_now_bytes: u64, post_adj: i128) {
    let mut raw = vec![0i128; segments + 1];
    raw[segments] = (size_now_bytes as i128) - post_adj;
    for k in (1..=segments).rev() {
        raw[k - 1] = raw[k] - (entry.bucket_deltas[k - 1] as i128);
    }
    let min_raw = raw.iter().copied().min().unwrap_or(0);
    let shift = (-min_raw).max(0);
    entry.point_sizes = raw.into_iter().map(|v| (v + shift).clamp(0, u64::MAX as i128) as u64).collect();
    entry.current_size_bytes = *entry.point_sizes.last().unwrap_or(&0);
}

fn synthesize_root_if_missing(entries: &[FrnEntry]) -> Option<Vec<FrnEntry>> {
    if entries.iter().any(|e| e.parent_frn.mft_index() == 5 && e.parent_frn.0 != 0) && !entries.iter().any(|e| e.is_dir && (e.frn == e.parent_frn || e.frn.mft_index() == 5)) {
        let mut cloned = entries.to_vec();
        crate::ntfs::mft::ensure_root_directory_entry(&mut cloned);
        return Some(cloned);
    }
    None
}

fn ensure_volume_cold_start_columns_tx(tx: &Transaction<'_>) -> Result<()> {
    let cols: Vec<String> = {
        let mut stmt = tx.prepare("PRAGMA table_info(volumes)")?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if !cols.iter().any(|c| c == "cold_start_cutoff_ts") {
        tx.execute_batch("ALTER TABLE volumes ADD COLUMN cold_start_cutoff_ts INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !cols.iter().any(|c| c == "cold_start_done") {
        tx.execute_batch("ALTER TABLE volumes ADD COLUMN cold_start_done INTEGER NOT NULL DEFAULT 0;")?;
    }
    Ok(())
}

fn prune_packed_blocks_before_cutoff_tx(tx: &Transaction<'_>, volume_id: VolumeId, cutoff_ts: i64, cluster_size: u32) -> Result<()> {
    tx.execute("DELETE FROM history_packed_blocks WHERE volume_id = ?1 AND end_ts < ?2", params![volume_id, cutoff_ts])?;
    let straddling: Vec<(i64, u8, Vec<u8>)> = {
        let mut stmt = tx.prepare("SELECT block_id, tier, payload FROM history_packed_blocks WHERE volume_id = ?1 AND start_ts < ?2")?;
        let mapped = stmt.query_map(params![volume_id, cutoff_ts], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u8, r.get::<_, Vec<u8>>(2)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut del = tx.prepare_cached("DELETE FROM history_packed_blocks WHERE block_id = ?1")?;
    let mut upd = tx.prepare_cached("UPDATE history_packed_blocks SET start_ts = ?1, end_ts = ?2, has_estimated = ?3, payload = ?4 WHERE block_id = ?5")?;
    for (block_id, tier, blob) in straddling {
        let block = PackedHistoryBlock::decode(&blob)?;
        let kept: Vec<PackedHistoryRow> = block.rows.into_iter().filter(|r| r.bucket_ts >= cutoff_ts).collect();
        if let Some(rebuilt) = PackedHistoryBlock::from_rows(tier, kept) {
            let new_blob = rebuilt.encode(cluster_size);
            upd.execute(params![rebuilt.start_ts, rebuilt.end_ts, i32::from(rebuilt.has_estimated()), new_blob, block_id])?;
        } else {
            del.execute(params![block_id])?;
        }
    }
    Ok(())
}

struct SubtreeAcc {
    owner: String,
    path: String,
    dir_frn: Frn,
    delta: i64,
    moved: i64,
    est: EstimateStatus,
    rc_id: Option<String>,
}

fn path_is_same_or_descendant(candidate: &str, ancestor: &str) -> bool {
    if candidate.eq_ignore_ascii_case(ancestor) {
        return true;
    }
    path_is_strict_descendant(candidate, ancestor)
}

fn path_is_strict_descendant(candidate: &str, ancestor: &str) -> bool {
    if candidate.len() <= ancestor.len() {
        return false;
    }
    if ancestor.ends_with('\\') {
        candidate.len() > ancestor.len() && candidate[..ancestor.len()].eq_ignore_ascii_case(ancestor)
    } else {
        candidate.as_bytes().get(ancestor.len()) == Some(&b'\\') && candidate[..ancestor.len()].eq_ignore_ascii_case(ancestor)
    }
}

fn baseline_counts(entries: &[FrnEntry], cluster_size: u32) -> (i64, i64, i64) {
    let mut file_count = 0i64;
    let mut dir_count = 0i64;
    let mut total_clusters = 0u64;
    for entry in entries {
        if entry.is_dir {
            dir_count += 1;
        } else {
            file_count += 1;
        }
        total_clusters = total_clusters.saturating_add(entry.allocated_clusters.0 as u64);
    }
    (file_count, dir_count, total_clusters.saturating_mul(cluster_size as u64) as i64)
}

fn rewrite_baseline_frn_tables(tx: &Transaction<'_>, volume_id: VolumeId, entries: &[FrnEntry]) -> Result<()> {
    frn_store::write_baseline_frns_tx(tx, volume_id, entries)?;
    tx.execute("DELETE FROM dir_sizes WHERE volume_id = ?1", params![volume_id])?;
    populate_baseline_dir_sizes(tx, volume_id, entries)?;
    Ok(())
}

fn populate_baseline_dir_sizes(tx: &Transaction<'_>, volume_id: VolumeId, entries: &[FrnEntry]) -> Result<()> {
    let mut dir_parents: HashMap<u64, u64> = HashMap::new();
    let mut direct_clusters: HashMap<u64, u64> = HashMap::new();
    let mut subtree_totals: HashMap<u64, u64> = HashMap::new();
    for entry in entries {
        if entry.is_dir {
            dir_parents.insert(entry.frn.0, entry.parent_frn.0);
            subtree_totals.entry(entry.frn.0).or_insert(0);
        } else if entry.allocated_clusters.0 > 0 {
            *direct_clusters.entry(entry.parent_frn.0).or_insert(0) += entry.allocated_clusters.0 as u64;
        }
    }
    for (&dir_frn, &direct) in &direct_clusters {
        let mut cur = dir_frn;
        let mut hops = 0usize;
        while hops < 64 {
            hops += 1;
            let Some(&parent) = dir_parents.get(&cur) else { break; };
            *subtree_totals.entry(cur).or_insert(0) += direct;
            if parent == cur || parent == 0 {
                break;
            }
            cur = parent;
        }
    }
    let mut ins = tx.prepare_cached("INSERT OR REPLACE INTO dir_sizes (volume_id, dir_frn, direct_clusters, subtree_clusters) VALUES (?1, ?2, ?3, ?4)")?;
    for (dir_frn, total) in subtree_totals {
        let direct = direct_clusters.get(&dir_frn).copied().unwrap_or(0);
        ins.execute(params![volume_id, dir_frn as i64, direct as i64, total as i64])?;
    }
    Ok(())
}

fn migrate_v4_to_v5(tx: &Transaction<'_>) -> Result<()> {
    let matcher = crate::root_cause::RootCauseMatcher::builtin();
    let vols: Vec<(i64, String)> = {
        let mut st = tx.prepare("SELECT volume_id, drive_letter FROM volumes")?;
        let mapped = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (vol_id, drive_letter) in &vols {
        let has_root: Option<i64> = tx
            .query_row(
                "SELECT frn FROM frn_index WHERE volume_id = ?1 AND is_dir = 1 AND (frn = parent_frn OR (frn & 281474976710655) = 5) LIMIT 1",
                params![vol_id],
                |r| r.get(0),
            )
            .optional()?;
        let root_raw_opt = if has_root.is_some() {
            has_root
        } else {
            let inferred: Option<i64> = tx
                .query_row("SELECT parent_frn FROM frn_index WHERE volume_id = ?1 AND (parent_frn & 281474976710655) = 5 LIMIT 1", params![vol_id], |r| r.get(0))
                .optional()?
                .or_else(|| {
                    tx.query_row("SELECT dir_frn FROM dir_sizes WHERE volume_id = ?1 AND (dir_frn & 281474976710655) = 5 LIMIT 1", params![vol_id], |r| r.get(0))
                        .optional()
                        .ok()
                        .flatten()
                });
            if let Some(root_raw) = inferred {
                tx.execute(
                    "INSERT OR REPLACE INTO frn_index (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) VALUES (?1, ?2, ?2, '.', 0, 1, 0, 1)",
                    params![vol_id, root_raw],
                )?;
            }
            inferred
        };
        repair_corrupt_root_deltas_tx(tx, *vol_id, drive_letter, root_raw_opt, &matcher)?;
    }
    tx.execute("DELETE FROM dir_sizes", [])?;
    rebuild_all_dir_sizes_legacy(tx)?;
    tx.execute(
        "UPDATE volumes SET \
            file_count = (SELECT COUNT(*) FROM frn_index f WHERE f.volume_id = volumes.volume_id AND f.is_dir = 0), \
            dir_count = (SELECT COUNT(*) FROM frn_index f WHERE f.volume_id = volumes.volume_id AND f.is_dir = 1), \
            allocated_bytes = COALESCE((SELECT SUM(allocated_clusters) FROM frn_index f WHERE f.volume_id = volumes.volume_id AND f.is_dir = 0), 0) * cluster_size",
        [],
    )?;
    Ok(())
}

fn repair_corrupt_root_deltas_tx(
    tx: &Transaction<'_>,
    volume_id: i64,
    drive_letter: &str,
    root_raw_opt: Option<i64>,
    matcher: &crate::root_cause::RootCauseMatcher,
) -> Result<()> {
    let norm_drive = normalize_drive_letter(drive_letter);
    let root_hint = format!(r"{norm_drive}\");
    let bad_frns: Vec<i64> = {
        let mut st = tx.prepare("SELECT DISTINCT dir_frn FROM folder_deltas WHERE volume_id = ?1 AND path_hint = ?2 AND (dir_frn & 281474976710655) != 5")?;
        let mapped = st.query_map(params![volume_id, root_hint], |r| r.get(0))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut prior_stmt = tx.prepare_cached("SELECT path_hint FROM folder_deltas WHERE volume_id = ?1 AND dir_frn = ?2 AND path_hint != '' AND path_hint != ?3 ORDER BY id DESC LIMIT 1")?;
    let mut upd_stmt = tx.prepare_cached("UPDATE folder_deltas SET path_hint = ?1, root_cause_id = ?2 WHERE volume_id = ?3 AND dir_frn = ?4 AND path_hint = ?5")?;
    for dir_raw in bad_frns {
        if root_raw_opt == Some(dir_raw) {
            continue;
        }
        let recovered = prior_stmt
            .query_row(params![volume_id, dir_raw, root_hint], |r| r.get::<_, String>(0))
            .optional()?
            .or_else(|| resolve_strict_in_tx(tx, volume_id, &norm_drive, dir_raw as u64).ok().flatten());
        match recovered {
            Some(real_path) => {
                let rc = matcher.match_path(&real_path).map(|r| r.id.clone());
                upd_stmt.execute(params![real_path, rc, volume_id, dir_raw, root_hint])?;
            }
            None => {
                upd_stmt.execute(params!["", Option::<String>::None, volume_id, dir_raw, root_hint])?;
            }
        }
    }
    Ok(())
}

fn resolve_strict_in_tx(tx: &Transaction<'_>, volume_id: i64, norm_drive: &str, target: u64) -> Result<Option<String>> {
    let mut stmt = tx.prepare_cached("SELECT parent_frn, name FROM frn_index WHERE volume_id = ?1 AND frn = ?2")?;
    let mut parts = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = target;
    let mut reached_root = false;
    while seen.insert(cur) {
        let row: Option<(i64, String)> = stmt.query_row(params![volume_id, cur as i64], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((p_raw, name)) = row else {
            if (cur & 0x0000_FFFF_FFFF_FFFF) == 5 {
                reached_root = true;
            }
            break;
        };
        let parent = p_raw as u64;
        if !name.is_empty() && name != "." && name != "\\" {
            parts.push(name);
        }
        if parent == cur || parent == 0 {
            reached_root = true;
            break;
        }
        cur = parent;
    }
    if !reached_root || parts.is_empty() {
        return Ok(None);
    }
    parts.reverse();
    Ok(Some(format!(r"{norm_drive}\{}", parts.join(r"\"))))
}

fn rebuild_all_dir_sizes_legacy(tx: &Transaction<'_>) -> Result<()> {
    let vol_ids: Vec<i64> = {
        let mut st = tx.prepare("SELECT volume_id FROM volumes")?;
        let mapped = st.query_map([], |r| r.get(0))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for vol_id in vol_ids {
        rebuild_volume_dir_sizes_legacy(tx, vol_id)?;
    }
    Ok(())
}

fn rebuild_volume_dir_sizes_legacy(tx: &Transaction<'_>, vol_id: VolumeId) -> Result<()> {
    tx.execute("DELETE FROM dir_sizes WHERE volume_id = ?1", params![vol_id])?;
    let mut dir_parents: HashMap<u64, u64> = HashMap::new();
    let mut subtree_totals: HashMap<u64, u64> = HashMap::new();
    {
        let mut dst = tx.prepare("SELECT frn, parent_frn FROM frn_index WHERE volume_id = ?1 AND is_dir = 1")?;
        let drows = dst.query_map(params![vol_id], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)))?;
        for drow in drows {
            let (f, p) = drow?;
            dir_parents.insert(f, p);
            subtree_totals.insert(f, 0);
        }
    }
    let mut direct_clusters: Vec<(u64, u64)> = Vec::new();
    {
        let mut fst = tx.prepare("SELECT parent_frn, COALESCE(SUM(allocated_clusters), 0) FROM frn_index WHERE volume_id = ?1 AND is_dir = 0 GROUP BY parent_frn")?;
        let frows = fst.query_map(params![vol_id], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)?.max(0) as u64)))?;
        for frow in frows {
            direct_clusters.push(frow?);
        }
    }
    for (dir_frn, direct) in direct_clusters {
        if direct == 0 {
            continue;
        }
        let mut cur = dir_frn;
        let mut hops = 0usize;
        while hops < 64 {
            hops += 1;
            let Some(&parent) = dir_parents.get(&cur) else { break; };
            *subtree_totals.entry(cur).or_insert(0) += direct;
            if parent == cur || parent == 0 {
                break;
            }
            cur = parent;
        }
    }
    let mut ins = tx.prepare("INSERT OR REPLACE INTO dir_sizes (volume_id, dir_frn, subtree_clusters) VALUES (?1, ?2, ?3)")?;
    for (dir_frn, total) in subtree_totals {
        ins.execute(params![vol_id, dir_frn as i64, total as i64])?;
    }
    Ok(())
}

fn rebuild_volume_dir_sizes(tx: &Transaction<'_>, vol_id: VolumeId) -> Result<()> {
    tx.execute("DELETE FROM dir_sizes WHERE volume_id = ?1", params![vol_id])?;
    let mut dir_parents: HashMap<u64, u64> = HashMap::new();
    let mut subtree_totals: HashMap<u64, u64> = HashMap::new();
    {
        let mut dst = tx.prepare("SELECT frn, parent_frn FROM named_frns WHERE volume_id = ?1 AND is_dir = 1")?;
        let drows = dst.query_map(params![vol_id], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)))?;
        for drow in drows {
            let (f, p) = drow?;
            dir_parents.insert(f, p);
            subtree_totals.insert(f, 0);
        }
    }
    let direct_clusters = frn_store::collect_direct_clusters_by_parent_tx(tx, vol_id)?;
    for (&dir_frn, &direct) in &direct_clusters {
        if direct == 0 {
            continue;
        }
        let mut cur = dir_frn;
        let mut hops = 0usize;
        while hops < 64 {
            hops += 1;
            let Some(&parent) = dir_parents.get(&cur) else { break; };
            *subtree_totals.entry(cur).or_insert(0) += direct;
            if parent == cur || parent == 0 {
                break;
            }
            cur = parent;
        }
    }
    let mut ins = tx.prepare("INSERT OR REPLACE INTO dir_sizes (volume_id, dir_frn, direct_clusters, subtree_clusters) VALUES (?1, ?2, ?3, ?4)")?;
    for (dir_frn, total) in subtree_totals {
        let direct = direct_clusters.get(&dir_frn).copied().unwrap_or(0);
        ins.execute(params![vol_id, dir_frn as i64, direct as i64, total as i64])?;
    }
    Ok(())
}

struct MutationStats {
    file_delta: i64,
    dir_delta: i64,
    cluster_delta: i64,
}

/// Batches exceeding this mutation count use the bulk in-memory commit path to avoid read amplification.
const LARGE_COMMIT_BATCH_THRESHOLD: usize = 10_000;

/// Computes the post-commit FRN set in memory, applying upserts, deletes, and orphan reparenting.
fn compute_final_entries(
    mut final_map: HashMap<Frn, FrnEntry>,
    upserted_frns: &[FrnEntry],
    deleted_frns: &[Frn],
) -> (Vec<FrnEntry>, usize) {
    for entry in upserted_frns {
        final_map.insert(entry.frn, entry.clone());
    }
    // Capture post-upsert parent chains of deleted dirs to match per-FRN ordering.
    let mut deleted_dir_parents: HashMap<u64, u64> = HashMap::new();
    for &del_frn in deleted_frns {
        if let Some(old) = final_map.get(&del_frn) {
            if old.is_dir {
                deleted_dir_parents.insert(del_frn.0, old.parent_frn.0);
            }
        }
    }
    for &del_frn in deleted_frns {
        final_map.remove(&del_frn);
    }
    let mut reparented = 0usize;
    if !deleted_dir_parents.is_empty() {
        let mut surviving_ancestor: HashMap<u64, u64> = HashMap::with_capacity(deleted_dir_parents.len());
        for &del_dir in deleted_dir_parents.keys() {
            let mut cur = del_dir;
            let mut surviving = 0u64;
            for _ in 0..64 {
                let Some(&parent) = deleted_dir_parents.get(&cur) else { break };
                if parent == cur || parent == 0 {
                    break;
                }
                if !deleted_dir_parents.contains_key(&parent) {
                    if final_map.get(&Frn(parent)).is_some_and(|e| e.is_dir) {
                        surviving = parent;
                    }
                    break;
                }
                cur = parent;
            }
            surviving_ancestor.insert(del_dir, surviving);
        }
        for entry in final_map.values_mut() {
            if let Some(&surviving) = surviving_ancestor.get(&entry.parent_frn.0) {
                if surviving != 0 && surviving != entry.frn.0 {
                    entry.parent_frn = Frn(surviving);
                    reparented += 1;
                }
            }
        }
    }
    let mut entries: Vec<FrnEntry> = final_map.into_values().collect();
    entries.sort_by_key(|e| e.frn.0);
    (entries, reparented)
}

/// Bulk-rewrites FRN tables and `dir_sizes` in memory, returning exact `(file_count, dir_count, allocated_bytes)`.
fn apply_large_sync_batch_tx(
    tx: &Transaction<'_>,
    volume_id: VolumeId,
    cluster_size: u32,
    upserted_frns: &[FrnEntry],
    deleted_frns: &[Frn],
) -> Result<(i64, i64, i64)> {
    let old_map = frn_store::load_all_frns_conn(tx, volume_id)?;
    let (final_entries, _) = compute_final_entries(old_map, upserted_frns, deleted_frns);
    let counts = baseline_counts(&final_entries, cluster_size);
    rewrite_baseline_frn_tables(tx, volume_id, &final_entries)?;
    Ok(counts)
}

fn apply_frn_mutations_and_dir_sizes(
    tx: &Transaction<'_>,
    volume_id: VolumeId,
    upserted_frns: &[FrnEntry],
    deleted_frns: &[Frn],
    force_exact: bool,
) -> Result<MutationStats> {
    let mut stats = MutationStats { file_delta: 0, dir_delta: 0, cluster_delta: 0 };
    let tx_cache_capacity = ((upserted_frns.len() + deleted_frns.len()) / 1024).clamp(64, 1024);
    let mut tx_cache = ChunkCache::new(tx_cache_capacity);
    let mut dirty_est_chunks: HashSet<i64> = HashSet::new();
    let mut moved_dirs: Vec<(u64, u64, u64, i64)> = Vec::new();
    let mut moved_dir_set: HashSet<u64> = HashSet::new();
    let mut direct_deltas: HashMap<u64, i64> = HashMap::new();
    let mut dir_prev_locs: Vec<Option<EntryLoc>> = Vec::new();
    {
        let mut get_sub = tx.prepare_cached("SELECT subtree_clusters FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2")?;
        for entry in upserted_frns.iter().filter(|e| e.is_dir) {
            let old_opt = frn_store::lookup_old_meta_tx(tx, &mut tx_cache, volume_id, entry.frn)?;
            dir_prev_locs.push(old_opt.map(|m| m.loc));
            match old_opt {
                None => stats.dir_delta += 1,
                Some(old) => {
                    if old.loc == EntryLoc::Chunk && old.is_estimated {
                        dirty_est_chunks.insert(frn_chunk_id(entry.frn));
                    }
                    if !old.is_dir {
                        stats.file_delta -= 1;
                        stats.dir_delta += 1;
                        if old.allocated_clusters != 0 {
                            *direct_deltas.entry(old.parent_frn).or_insert(0) -= old.allocated_clusters;
                            stats.cluster_delta -= old.allocated_clusters;
                        }
                    } else if old.parent_frn != entry.parent_frn.0 {
                        let sub_c: i64 = get_sub.query_row(params![volume_id, entry.frn.0 as i64], |r| r.get(0)).optional()?.unwrap_or(0);
                        moved_dir_set.insert(entry.frn.0);
                        moved_dirs.push((entry.frn.0, old.parent_frn, entry.parent_frn.0, sub_c));
                    }
                }
            }
        }
    }
    let has_nested_move = moved_dirs.len() > 1 && moved_dirs.iter().any(|&(_, old_p, new_p, _)| moved_dir_set.contains(&old_p) || moved_dir_set.contains(&new_p));
    let mut ancestor_deltas: HashMap<u64, i64> = HashMap::new();
    if !has_nested_move {
        for &(_, old_parent, _, sub_c) in &moved_dirs {
            if sub_c != 0 {
                propagate_dir_delta(tx, volume_id, old_parent, -sub_c, &mut ancestor_deltas)?;
            }
        }
    }
    {
        let mut init_dir_size = tx.prepare_cached("INSERT OR IGNORE INTO dir_sizes (volume_id, dir_frn, direct_clusters, subtree_clusters) VALUES (?1, ?2, 0, 0)")?;
        for (entry, prev_loc) in upserted_frns.iter().filter(|e| e.is_dir).zip(dir_prev_locs) {
            frn_store::upsert_named_tx(tx, volume_id, entry, force_exact, prev_loc)?;
            init_dir_size.execute(params![volume_id, entry.frn.0 as i64])?;
        }
    }
    if !has_nested_move {
        for &(_, _, new_parent, sub_c) in &moved_dirs {
            if sub_c != 0 {
                propagate_dir_delta(tx, volume_id, new_parent, sub_c, &mut ancestor_deltas)?;
            }
        }
    }
    let mut deleted_dirs: HashSet<u64> = HashSet::new();
    let mut deleted_dir_meta: HashMap<u64, (u64, i64, i64)> = HashMap::new();
    let mut del_locs: Vec<(Frn, Option<EntryLoc>)> = Vec::with_capacity(deleted_frns.len());
    {
        let mut get_dir_sizes = tx.prepare_cached("SELECT direct_clusters, subtree_clusters FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2")?;
        for entry in upserted_frns.iter().filter(|e| !e.is_dir) {
            let old_opt = frn_store::lookup_old_meta_tx(tx, &mut tx_cache, volume_id, entry.frn)?;
            let prev_loc = old_opt.map(|m| m.loc);
            match old_opt {
                None => {
                    stats.file_delta += 1;
                    stats.cluster_delta += entry.allocated_clusters.0 as i64;
                }
                Some(old) => {
                    if old.loc == EntryLoc::Chunk && old.is_estimated {
                        dirty_est_chunks.insert(frn_chunk_id(entry.frn));
                    }
                    if old.is_dir {
                        stats.dir_delta -= 1;
                        stats.file_delta += 1;
                        stats.cluster_delta += entry.allocated_clusters.0 as i64;
                    } else {
                        stats.cluster_delta += (entry.allocated_clusters.0 as i64) - old.allocated_clusters;
                        if old.allocated_clusters != 0 {
                            *direct_deltas.entry(old.parent_frn).or_insert(0) -= old.allocated_clusters;
                        }
                    }
                }
            }
            if entry.allocated_clusters.0 > 0 {
                *direct_deltas.entry(entry.parent_frn.0).or_insert(0) += entry.allocated_clusters.0 as i64;
            }
            if frn_store::is_named_entry(entry) {
                frn_store::upsert_named_tx(tx, volume_id, entry, force_exact, prev_loc)?;
            } else {
                frn_store::upsert_regular_hot_tx(tx, volume_id, entry, force_exact, prev_loc)?;
            }
        }
        let mut seen_del: HashSet<u64> = HashSet::new();
        for &del_frn in deleted_frns {
            if !seen_del.insert(del_frn.0) {
                continue;
            }
            let old_opt = frn_store::lookup_old_meta_tx(tx, &mut tx_cache, volume_id, del_frn)?;
            del_locs.push((del_frn, old_opt.map(|m| m.loc)));
            if let Some(old) = old_opt {
                if old.loc == EntryLoc::Chunk && old.is_estimated {
                    dirty_est_chunks.insert(frn_chunk_id(del_frn));
                }
                if old.is_dir {
                    stats.dir_delta -= 1;
                    deleted_dirs.insert(del_frn.0);
                    let (old_direct, old_sub): (i64, i64) = get_dir_sizes
                        .query_row(params![volume_id, del_frn.0 as i64], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?
                        .unwrap_or((0, 0));
                    deleted_dir_meta.insert(del_frn.0, (old.parent_frn, old_direct, old_sub));
                } else {
                    stats.file_delta -= 1;
                    stats.cluster_delta -= old.allocated_clusters;
                    if old.allocated_clusters != 0 {
                        *direct_deltas.entry(old.parent_frn).or_insert(0) -= old.allocated_clusters;
                    }
                }
            }
        }
    }
    if !has_nested_move {
        for (&dir_frn, &delta) in &direct_deltas {
            if delta != 0 {
                propagate_dir_delta(tx, volume_id, dir_frn, delta, &mut ancestor_deltas)?;
            }
        }
    }
    for (del_frn, prev_loc) in del_locs {
        frn_store::delete_frn_tx(tx, volume_id, del_frn, prev_loc)?;
    }
    if has_nested_move {
        frn_store::maybe_auto_flush_hot_buffer_tx(tx, volume_id, &dirty_est_chunks)?;
        rebuild_volume_dir_sizes(tx, volume_id)?;
        return Ok(stats);
    }
    let mut reparented_under_outer: HashMap<u64, i64> = HashMap::new();
    let mut reparented_direct: HashMap<u64, i64> = HashMap::new();
    if !deleted_dirs.is_empty() {
        reconcile_deleted_dir_orphans(
            tx,
            volume_id,
            &deleted_dirs,
            &deleted_dir_meta,
            &direct_deltas,
            &ancestor_deltas,
            &mut reparented_under_outer,
            &mut reparented_direct,
        )?;
        for (&del_dir, &(old_parent, _old_direct, old_sub)) in &deleted_dir_meta {
            if deleted_dirs.contains(&old_parent) || old_parent == del_dir || old_parent == 0 {
                continue;
            }
            let remaining = old_sub + ancestor_deltas.get(&del_dir).copied().unwrap_or(0) - reparented_under_outer.get(&del_dir).copied().unwrap_or(0);
            if remaining != 0 {
                propagate_dir_delta(tx, volume_id, old_parent, -remaining, &mut ancestor_deltas)?;
            }
        }
        let mut del_dir_size = tx.prepare_cached("DELETE FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2")?;
        for &del_dir in &deleted_dirs {
            del_dir_size.execute(params![volume_id, del_dir as i64])?;
        }
    }
    for (dir_frn, added_direct) in reparented_direct {
        if added_direct != 0 {
            *direct_deltas.entry(dir_frn).or_insert(0) += added_direct;
        }
    }
    let mut touched_dirs: HashSet<u64> = HashSet::with_capacity(ancestor_deltas.len() + direct_deltas.len());
    touched_dirs.extend(ancestor_deltas.keys().copied());
    touched_dirs.extend(direct_deltas.keys().copied());
    if !touched_dirs.is_empty() {
        let mut upd_dir_size = tx.prepare_cached(
            "INSERT INTO dir_sizes (volume_id, dir_frn, direct_clusters, subtree_clusters) VALUES (?1, ?2, MAX(0, ?3), MAX(0, ?4)) \
             ON CONFLICT(volume_id, dir_frn) DO UPDATE SET direct_clusters = MAX(0, direct_clusters + ?3), subtree_clusters = MAX(0, subtree_clusters + ?4)",
        )?;
        for dir_frn in touched_dirs {
            if deleted_dirs.contains(&dir_frn) {
                continue;
            }
            let d_delta = direct_deltas.get(&dir_frn).copied().unwrap_or(0);
            let s_delta = ancestor_deltas.get(&dir_frn).copied().unwrap_or(0);
            if d_delta != 0 || s_delta != 0 {
                upd_dir_size.execute(params![volume_id, dir_frn as i64, d_delta, s_delta])?;
            }
        }
    }
    frn_store::maybe_auto_flush_hot_buffer_tx(tx, volume_id, &dirty_est_chunks)?;
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
fn reconcile_deleted_dir_orphans(
    tx: &Transaction<'_>,
    volume_id: VolumeId,
    deleted_dirs: &HashSet<u64>,
    deleted_dir_meta: &HashMap<u64, (u64, i64, i64)>,
    direct_deltas: &HashMap<u64, i64>,
    ancestor_deltas: &HashMap<u64, i64>,
    reparented_under_outer: &mut HashMap<u64, i64>,
    reparented_direct: &mut HashMap<u64, i64>,
) -> Result<()> {
    let mut child_dirs_stmt = tx.prepare_cached(
        "SELECT f.frn, COALESCE(d.subtree_clusters, 0) FROM named_frns f LEFT JOIN dir_sizes d ON d.volume_id = f.volume_id AND d.dir_frn = f.frn WHERE f.volume_id = ?1 AND f.parent_frn = ?2 AND f.is_dir = 1",
    )?;
    let mut has_named_child = tx.prepare_cached("SELECT 1 FROM named_frns WHERE volume_id = ?1 AND parent_frn = ?2 LIMIT 1")?;
    let mut has_hot_child = tx.prepare_cached("SELECT 1 FROM frn_hot_buffer WHERE volume_id = ?1 AND parent_frn = ?2 AND is_deleted = 0 LIMIT 1")?;
    let mut reparent_dirs = tx.prepare_cached("UPDATE named_frns SET parent_frn = ?1 WHERE volume_id = ?2 AND parent_frn = ?3 AND is_dir = 1")?;
    for &del_dir in deleted_dirs {
        let old_direct = deleted_dir_meta.get(&del_dir).map(|m| m.1).unwrap_or(0);
        let remaining_direct = old_direct + direct_deltas.get(&del_dir).copied().unwrap_or(0);
        let named_present = has_named_child.query_row(params![volume_id, del_dir as i64], |r| r.get::<_, i64>(0)).optional()?.is_some();
        let hot_present = has_hot_child.query_row(params![volume_id, del_dir as i64], |r| r.get::<_, i64>(0)).optional()?.is_some();
        if remaining_direct <= 0 && !named_present && !hot_present {
            continue;
        }
        let mut cur = del_dir;
        let mut outer_del = del_dir;
        let mut hops = 0usize;
        let mut surviving = 0u64;
        while hops < 64 {
            hops += 1;
            let Some(&(next_p, _, _)) = deleted_dir_meta.get(&cur) else { break; };
            if next_p == cur || next_p == 0 {
                break;
            }
            if !deleted_dirs.contains(&next_p) {
                surviving = next_p;
                break;
            }
            outer_del = next_p;
            cur = next_p;
        }
        if surviving != 0 {
            let f_c = frn_store::reparent_direct_files_tx(tx, volume_id, del_dir, surviving, remaining_direct > 0)?;
            let child_rows: Vec<(u64, i64)> = child_dirs_stmt
                .query_map(params![volume_id, del_dir as i64], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let d_c: i64 = child_rows.iter().map(|&(cf, sc)| sc + ancestor_deltas.get(&cf).copied().unwrap_or(0)).sum();
            if !child_rows.is_empty() {
                reparent_dirs.execute(params![surviving as i64, volume_id, del_dir as i64])?;
            }
            *reparented_under_outer.entry(outer_del).or_insert(0) += f_c + d_c;
            if f_c != 0 {
                *reparented_direct.entry(surviving).or_insert(0) += f_c;
            }
        }
    }
    Ok(())
}

fn propagate_dir_delta(
    tx: &Transaction<'_>,
    volume_id: VolumeId,
    start_dir: u64,
    delta: i64,
    ancestor_deltas: &mut HashMap<u64, i64>,
) -> Result<()> {
    let mut parent_stmt = tx.prepare_cached("SELECT parent_frn FROM named_frns WHERE volume_id = ?1 AND frn = ?2 AND is_dir = 1")?;
    let mut cur = start_dir;
    let mut hops = 0usize;
    while hops < 64 {
        hops += 1;
        let next_parent: Option<i64> = parent_stmt.query_row(params![volume_id, cur as i64], |r| r.get(0)).optional()?;
        let Some(p_raw) = next_parent else { break; };
        *ancestor_deltas.entry(cur).or_insert(0) += delta;
        let parent = p_raw as u64;
        if parent == cur || parent == 0 {
            break;
        }
        cur = parent;
    }
    Ok(())
}

/// Builds `segment_count + 1` monotonically spaced Unix timestamps spanning `[range.start_ts, range.end_ts]`.
pub fn build_grid_timestamps(range: QueryRange, segment_count: usize) -> Vec<i64> {
    let segments = segment_count.clamp(1, 120);
    let span = (range.end_ts - range.start_ts).max(0) as i128;
    (0..=segments).map(|i| range.start_ts + ((i as i128 * span) / segments as i128) as i64).collect()
}

/// Maps `(x1, x2)` discrete grid indices into an exact `QueryRange` matching `Size[x2] - Size[x1]` (`None` when `x1 == x2`).
pub fn selection_index_range(point_timestamps: &[i64], x1: usize, x2: usize) -> Option<QueryRange> {
    if point_timestamps.len() < 2 {
        return None;
    }
    let max_idx = point_timestamps.len() - 1;
    let lo = x1.min(x2).min(max_idx);
    let hi = x1.max(x2).min(max_idx);
    if lo == hi {
        return None;
    }
    let t_lo = point_timestamps[lo];
    let t_hi = point_timestamps[hi];
    let start_ts = if lo == 0 { t_lo } else { (t_lo + 1).min(t_hi) };
    Some(QueryRange { start_ts, end_ts: t_hi })
}

fn segment_index_for_ts(point_timestamps: &[i64], ts: i64) -> usize {
    let segments = point_timestamps.len().saturating_sub(1).max(1);
    point_timestamps.partition_point(|&m| m < ts).saturating_sub(1).min(segments - 1)
}

/// Normalizes a drive string such as "c:\\" or "c" into canonical "C:".
pub fn normalize_drive_letter(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches(r"\\.\").trim_end_matches('\\').trim_end_matches('/');
    let upper = trimmed.to_ascii_uppercase();
    if upper.len() == 1 && upper.as_bytes()[0].is_ascii_alphabetic() {
        format!("{upper}:")
    } else {
        upper
    }
}

/// Normalizes a browsed folder path for `drive_letter` (`"C:\\"` for root, `"C:\\Users"` for subfolders).
pub fn normalize_level_path(drive_letter: &str, raw_path: &str) -> String {
    let drive = normalize_drive_letter(drive_letter);
    let replaced = raw_path.trim().replace('/', "\\");
    let mut parts: Vec<&str> = replaced.split('\\').filter(|s| !s.is_empty()).collect();
    if !parts.is_empty() && parts[0].eq_ignore_ascii_case(&drive) {
        parts.remove(0);
    }
    if parts.is_empty() {
        format!(r"{drive}\")
    } else {
        format!(r"{drive}\{}", parts.join(r"\"))
    }
}

/// Returns the parent directory path for `raw_path`, or `None` when already at drive root.
pub fn parent_level_path(drive_letter: &str, raw_path: &str) -> Option<String> {
    let canonical = normalize_level_path(drive_letter, raw_path);
    let drive = normalize_drive_letter(drive_letter);
    let root = format!(r"{drive}\");
    if canonical.eq_ignore_ascii_case(&root) {
        return None;
    }
    let idx = canonical.rfind('\\')?;
    if canonical[..idx].eq_ignore_ascii_case(&drive) { Some(root) } else { Some(canonical[..idx].to_string()) }
}

/// Returns the depth beneath drive root (`0` for `"C:\\"`, `1` for `"C:\\Users"`, ...).
pub fn level_depth(drive_letter: &str, raw_path: &str) -> usize {
    normalize_level_path(drive_letter, raw_path).split('\\').filter(|s| !s.is_empty()).count().saturating_sub(1)
}

/// Classifies `candidate_path` relative to `canonical_parent` (`DirectSelf`, `ImmediateChild`, or outside).
pub fn classify_under_parent(candidate_path: &str, canonical_parent: &str) -> Option<LevelChildKind> {
    let cand_rep = candidate_path.trim().replace('/', "\\");
    let cand_parts: Vec<&str> = cand_rep.split('\\').filter(|s| !s.is_empty()).collect();
    let parent_parts: Vec<&str> = canonical_parent.split('\\').filter(|s| !s.is_empty()).collect();
    if cand_parts.is_empty() || parent_parts.is_empty() || cand_parts.len() < parent_parts.len() {
        return None;
    }
    if !cand_parts.iter().take(parent_parts.len()).zip(parent_parts.iter()).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
        return None;
    }
    if cand_parts.len() == parent_parts.len() {
        return Some(LevelChildKind::DirectSelf);
    }
    let base = canonical_parent.trim().trim_end_matches('\\');
    Some(LevelChildKind::ImmediateChild(format!(r"{base}\{}", cand_parts[parent_parts.len()])))
}

fn map_volume_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VolumeInfo> {
    Ok(VolumeInfo {
        volume_id: row.get(0)?,
        drive_letter: row.get(1)?,
        volume_guid: row.get(2)?,
        journal_id: row.get::<_, i64>(3)? as u64,
        last_usn: row.get(4)?,
        cluster_size: row.get::<_, i64>(5)? as u32,
        enabled: row.get::<_, i32>(6)? != 0,
        last_sync_ts: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ClusterCount;
    use tempfile::tempdir;

    #[test]
    fn migrates_v4_missing_root_corrupt_deltas_drifted_dir_sizes_and_bloated_allocated() {
        use crate::model::ClusterCount;
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("v4_legacy.db");
        let ntfs_root = (5u64 << 48) | 5u64;
        let users_frn = 0x0004_0000_001f_d662u64;
        let plugin_frn = 0x0009_0000_0012_dc31u64;
        let dead_wsl_frn = 0x009b_0000_0004_8b14u64;
        let dead_anon_frn = 0x0001_0000_0000_001du64;
        let file_frn = 0x0007_0000_0000_1111u64;
        let mib = 1_048_576u64;
        let mib_c = (mib / 4096) as i64;
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(SCHEMA_V1_SQL).unwrap();
            conn.execute_batch(
                "ALTER TABLE volumes ADD COLUMN file_count INTEGER NOT NULL DEFAULT 0; \
                 ALTER TABLE volumes ADD COLUMN dir_count INTEGER NOT NULL DEFAULT 0; \
                 ALTER TABLE volumes ADD COLUMN allocated_bytes INTEGER NOT NULL DEFAULT 0; \
                 CREATE TABLE dir_sizes (volume_id INTEGER NOT NULL, dir_frn INTEGER NOT NULL, subtree_clusters INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (volume_id, dir_frn)) WITHOUT ROWID; \
                 CREATE INDEX idx_frn_dir_lookup ON frn_index(volume_id, parent_frn, name COLLATE NOCASE) WHERE is_dir = 1;",
            ).unwrap();
            conn.execute(
                "INSERT INTO volumes (volume_id, drive_letter, volume_guid, journal_id, last_usn, cluster_size, enabled, last_sync_ts, file_count, dir_count, allocated_bytes) VALUES (1, 'C:', 'g1', 1, 100, 4096, 1, 2000, 0, 0, ?1)",
                params![99i64 * 1_073_741_824],
            ).unwrap();
            conn.execute("INSERT INTO frn_index VALUES (1, ?1, ?2, 'Users', 0, 1, 0, 1)", params![users_frn as i64, ntfs_root as i64]).unwrap();
            conn.execute("INSERT INTO frn_index VALUES (1, ?1, ?2, 'plugin', 0, 1, 0, 1)", params![plugin_frn as i64, users_frn as i64]).unwrap();
            conn.execute("INSERT INTO frn_index VALUES (1, ?1, ?2, '', ?3, 0, 0, 1)", params![file_frn as i64, plugin_frn as i64, 150 * mib_c]).unwrap();
            conn.execute("INSERT INTO dir_sizes VALUES (1, ?1, ?2)", params![users_frn as i64, 900 * mib_c]).unwrap();
            conn.execute("INSERT INTO dir_sizes VALUES (1, ?1, ?2)", params![999_999i64, 50 * mib_c]).unwrap();
            conn.execute("INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (1, 1200, 0, ?1, 'C:\\', ?2, 0, 0, NULL)", params![plugin_frn as i64, 10 * mib as i64]).unwrap();
            conn.execute("INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (1, 1300, 0, ?1, 'C:\\Users\\Docker\\wsl', ?2, 0, 0, 'wsl_docker_disk')", params![dead_wsl_frn as i64, -(20 * mib as i64)]).unwrap();
            conn.execute("INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (1, 1600, 0, ?1, 'C:\\', ?2, 0, 0, NULL)", params![dead_wsl_frn as i64, 30 * mib as i64]).unwrap();
            conn.execute("INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (1, 1500, 0, ?1, 'C:\\', ?2, 0, 0, NULL)", params![dead_anon_frn as i64, 40 * mib as i64]).unwrap();
            conn.execute("DROP INDEX IF EXISTS idx_frn_parent", []).unwrap();
            conn.pragma_update(None, "user_version", 4).unwrap();
        }
        let mut storage = Storage::open(&db_path).unwrap();
        let legacy_tbl: i64 = storage.conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'frn_index'", [], |r| r.get(0)).unwrap();
        assert_eq!(legacy_tbl, 0, "schema v9 must drop legacy frn_index");
        let idx_count: i64 = storage.conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_frn_parent'", [], |r| r.get(0)).unwrap();
        assert_eq!(idx_count, 0, "schema v9 must eliminate idx_frn_parent");
        let chunk_count: i64 = storage.conn.query_row("SELECT COUNT(*) FROM frn_chunks WHERE volume_id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(chunk_count, 1);
        assert_eq!(storage.direct_file_allocated_clusters(1, Frn(plugin_frn)).unwrap(), (150 * mib_c) as u64);
        assert_eq!(storage.get_frn(1, Frn(file_frn)).unwrap().unwrap().parent_frn, Frn(plugin_frn));
        let ver: i32 = storage.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        assert!(storage.volume_needs_baseline_refresh("C:").unwrap());
        assert_eq!(storage.find_root_frn(1).unwrap(), Some(Frn(ntfs_root)));
        let (files, dirs, alloc_bytes, _) = storage.fast_volume_stats(1).unwrap();
        assert_eq!((files, dirs, alloc_bytes), (1, 3, 150 * mib));
        let l1 = storage.query_folder_level(1, r"C:\", QueryRange::new(1000, 2000).unwrap(), 4).unwrap();
        assert!(l1.direct_series.is_none());
        assert_eq!(l1.series.len(), 1);
        assert_eq!(l1.series[0].path, r"C:\Users");
        assert_eq!(l1.series[0].current_size_bytes, 150 * mib);
        assert_eq!(l1.series[0].net_delta_bytes, 20 * mib as i64);
        assert_eq!(l1.series[0].point_sizes, vec![130 * mib, 140 * mib, 120 * mib, 150 * mib, 150 * mib]);
        assert_eq!(storage.subtree_allocated_clusters(1, Frn(999_999)).unwrap(), 0);
        let snap_count_before: i64 = storage.conn.query_row("SELECT COUNT(*) FROM folder_deltas WHERE volume_id = 1", [], |r| r.get(0)).unwrap();
        let refreshed = vec![
            FrnEntry { frn: Frn(ntfs_root), parent_frn: Frn(ntfs_root), name: ".".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(users_frn), parent_frn: Frn(ntfs_root), name: "Users".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(file_frn), parent_frn: Frn(users_frn), name: String::new(), allocated_clusters: ClusterCount(100 * mib_c as u32), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
        ];
        storage.refresh_baseline_preserving_history("C:", 1, 150, 4096, &refreshed).unwrap();
        assert!(!storage.volume_needs_baseline_refresh("C:").unwrap());
        assert_eq!(storage.subtree_allocated_clusters(1, Frn(users_frn)).unwrap(), 100 * mib_c as u64);
        let snap_count_after: i64 = storage.conn.query_row("SELECT COUNT(*) FROM folder_deltas WHERE volume_id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(snap_count_after, snap_count_before);
    }

    #[test]
    fn deleted_dir_reparents_surviving_children_and_clears_residual_drift() {
        use crate::model::ClusterCount;
        let mut storage = Storage::open_in_memory().unwrap();
        let mib = 1_048_576u64;
        let mib_c = (mib / 4096) as u32;
        let baseline = vec![
            FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: ".".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(10), parent_frn: Frn(5), name: "Outer".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(11), parent_frn: Frn(10), name: "Sub".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(100), parent_frn: Frn(11), name: "".to_string(), allocated_clusters: ClusterCount(10 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 1 },
            FrnEntry { frn: Frn(101), parent_frn: Frn(11), name: "".to_string(), allocated_clusters: ClusterCount(20 * mib_c), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 2 },
        ];
        let vol_id = storage.replace_baseline(&VolumeInfo { volume_id: 0, drive_letter: "C:".to_string(), volume_guid: "g".to_string(), journal_id: 1, last_usn: 100, cluster_size: 4096, enabled: true, last_sync_ts: 1000 }, &baseline, &VolumeSnapshot { volume_id: 0, ts: 1000, total_bytes: 1_000_000_000, free_bytes: 500_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled }).unwrap();
        storage.conn_mut().execute("UPDATE dir_sizes SET subtree_clusters = subtree_clusters + ?1 WHERE volume_id = ?2 AND dir_frn IN (5, 10, 11)", params![5 * mib_c as i64, vol_id]).unwrap();
        storage.commit_sync_batch(&SyncCommitBatch {
            volume_id: vol_id,
            journal_id: 1,
            new_last_usn: 200,
            sync_ts: 2000,
            upserted_frns: vec![],
            deleted_frns: vec![Frn(100), Frn(11)],
            folder_deltas: vec![],
            file_events: vec![],
            snapshot: VolumeSnapshot { volume_id: vol_id, ts: 2000, total_bytes: 1_000_000_000, free_bytes: 510_000_000, tracked_delta_bytes: -(10 * mib as i64), hidden_delta_bytes: 0, sync_kind: SyncKind::Live },
        }).unwrap();
        assert_eq!(storage.get_frn(vol_id, Frn(101)).unwrap().unwrap().parent_frn, Frn(10));
        assert_eq!(storage.subtree_allocated_clusters(vol_id, Frn(10)).unwrap(), 20 * mib_c as u64);
        assert_eq!(storage.direct_file_allocated_clusters(vol_id, Frn(10)).unwrap(), 20 * mib_c as u64);
        assert_eq!(storage.subtree_allocated_clusters(vol_id, Frn(5)).unwrap(), 20 * mib_c as u64);
        assert_eq!(storage.subtree_allocated_clusters(vol_id, Frn(11)).unwrap(), 0);
        assert_eq!(storage.direct_file_allocated_clusters(vol_id, Frn(11)).unwrap(), 0);
    }

    #[test]
    fn migrates_v8_with_negative_sqlite_frns_and_compacts_db_size_dramatically() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("v8_compact.db");
        let root_frn = (5u64 << 48) | 5u64;
        let dir_frn = (0x8002u64 << 48) | 20u64;
        let watched_frn = (0x9001u64 << 48) | 21u64;
        let file_count = 25_000u64;
        let size_before = {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA page_size = 4096; PRAGMA journal_mode = WAL;").unwrap();
            conn.execute_batch(SCHEMA_V1_SQL).unwrap();
            conn.execute_batch(
                "ALTER TABLE volumes ADD COLUMN file_count INTEGER NOT NULL DEFAULT 0; \
                 ALTER TABLE volumes ADD COLUMN dir_count INTEGER NOT NULL DEFAULT 0; \
                 ALTER TABLE volumes ADD COLUMN allocated_bytes INTEGER NOT NULL DEFAULT 0; \
                 ALTER TABLE volumes ADD COLUMN index_epoch INTEGER NOT NULL DEFAULT 1; \
                 CREATE TABLE dir_sizes (volume_id INTEGER NOT NULL, dir_frn INTEGER NOT NULL, subtree_clusters INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (volume_id, dir_frn)) WITHOUT ROWID; \
                 CREATE INDEX idx_frn_dir_lookup ON frn_index(volume_id, parent_frn, name COLLATE NOCASE) WHERE is_dir = 1;",
            ).unwrap();
            conn.execute(
                "INSERT INTO volumes (volume_id, drive_letter, volume_guid, journal_id, last_usn, cluster_size, enabled, last_sync_ts, file_count, dir_count, allocated_bytes, index_epoch) VALUES (1, 'C:', 'g8', 1, 500, 4096, 1, 2000, ?1, 2, ?2, 1)",
                params![(file_count + 1) as i64, ((file_count * 4) + 100) as i64 * 4096],
            ).unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            tx.execute("INSERT INTO frn_index VALUES (1, ?1, ?1, '.', 0, 1, 0, 1)", params![root_frn as i64]).unwrap();
            tx.execute("INSERT INTO frn_index VALUES (1, ?1, ?2, 'Work', 0, 1, 0, 1)", params![dir_frn as i64, root_frn as i64]).unwrap();
            tx.execute("INSERT INTO frn_index VALUES (1, ?1, ?2, 'ext4.vhdx', 100, 0, 0, 1)", params![watched_frn as i64, dir_frn as i64]).unwrap();
            let mut ins = tx.prepare("INSERT INTO frn_index VALUES (1, ?1, ?2, '', 4, 0, ?3, ?4)").unwrap();
            for i in 0..file_count {
                let seq: u64 = if i % 2 == 0 { 0x8000 + (i % 5) } else { 1 + (i % 4) };
                let frn = (seq << 48) | (1000 + i);
                let est = if i % 500 == 0 { 1 } else { 0 };
                let links = if i == 42 { 250 } else { 1 };
                ins.execute(params![frn as i64, dir_frn as i64, est, links]).unwrap();
            }
            drop(ins);
            tx.execute("INSERT INTO dir_sizes VALUES (1, ?1, ?2)", params![root_frn as i64, (file_count * 4 + 100) as i64]).unwrap();
            tx.execute("INSERT INTO dir_sizes VALUES (1, ?1, ?2)", params![dir_frn as i64, (file_count * 4 + 100) as i64]).unwrap();
            tx.pragma_update(None, "user_version", 8).unwrap();
            tx.commit().unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            std::fs::metadata(&db_path).unwrap().len()
        };
        let storage = Storage::open(&db_path).unwrap();
        let (_, restored_cache, _) = storage.pragma_diagnostics().unwrap();
        assert_eq!(restored_cache, -1500, "temporary migration cache must be restored to -1500 after v8->v9 upgrade");
        let size_after = std::fs::metadata(&db_path).unwrap().len();
        assert!(size_after * 4 < size_before, "expected >=4x main DB shrink on v8->v9 migration: before={size_before}, after={size_after}");
        assert_eq!(storage.direct_file_allocated_clusters(1, Frn(dir_frn)).unwrap(), file_count * 4 + 100);
        assert_eq!(storage.count_estimated_frns(1).unwrap(), file_count / 500);
        assert_eq!(storage.list_estimated_frns(1).unwrap().len() as u64, file_count / 500);
        assert_eq!(storage.get_frn(1, Frn(watched_frn)).unwrap().unwrap().name, "ext4.vhdx");
        let neg_frn = Frn((0x8000u64 << 48) | 1000);
        assert_eq!(storage.get_frn(1, neg_frn).unwrap().unwrap().parent_frn, Frn(dir_frn));
        let link_frn = Frn(((0x8000u64 + (42 % 5)) << 48) | 1042);
        assert_eq!(storage.get_frn(1, link_frn).unwrap().unwrap().hardlink_count, 250);
        let all = storage.load_all_frns(1).unwrap();
        assert_eq!(all.len(), (file_count + 3) as usize);
        assert!(storage.integrity_ok().unwrap());
    }
    fn entry(frn: u64, parent: u64, name: &str, clusters: u32, is_dir: bool) -> FrnEntry {
        FrnEntry {
            frn: Frn(frn),
            parent_frn: Frn(parent),
            name: name.to_string(),
            allocated_clusters: ClusterCount(clusters),
            is_dir,
            estimate_status: EstimateStatus::Exact,
            hardlink_count: 1,
        }
    }

    #[test]
    fn compute_final_entries_reparents_orphans_and_delete_wins() {
        let old: HashMap<Frn, FrnEntry> = [
            entry(5, 5, ".", 0, true),
            entry(10, 5, "Outer", 0, true),
            entry(11, 10, "Mid", 0, true),
            entry(12, 11, "Inner", 0, true),
            entry(100, 12, "", 10, false),
            entry(101, 11, "", 20, false),
            entry(102, 10, "", 30, false),
        ]
        .into_iter()
        .map(|e| (e.frn, e))
        .collect();
        // Move dir 12 under dir 5 via upsert while also deleting dir 12; post-upsert parent must win.
        let upserted = vec![entry(12, 5, "Inner", 0, true), entry(102, 10, "", 99, false), entry(103, 12, "", 40, false)];
        let deleted = vec![Frn(11), Frn(12), Frn(102)];
        let (final_entries, reparented) = compute_final_entries(old, &upserted, &deleted);
        let by_frn: HashMap<Frn, &FrnEntry> = final_entries.iter().map(|e| (e.frn, e)).collect();
        assert_eq!(final_entries.len(), 5);
        assert!(!by_frn.contains_key(&Frn(102)));
        assert_eq!(by_frn[&Frn(100)].parent_frn, Frn(5));
        assert_eq!(by_frn[&Frn(101)].parent_frn, Frn(10));
        assert_eq!(by_frn[&Frn(103)].parent_frn, Frn(5));
        assert_eq!(reparented, 3);
        assert!(final_entries.windows(2).all(|w| w[0].frn.0 < w[1].frn.0), "final entries sorted by FRN");
    }

    #[test]
    fn large_batch_commit_matches_small_batch_path() {
        let mut baseline = vec![
            entry(5, 5, ".", 0, true),
            entry(10, 5, "Outer", 0, true),
            entry(11, 10, "Mid", 0, true),
            entry(12, 11, "Inner", 0, true),
            entry(20_000, 12, "", 50, false),
            entry(20_001, 10, "", 60, false),
        ];
        for i in 0..12_000u64 {
            baseline.push(entry(1_000 + i, 11, "", (i % 7) as u32, false));
        }
        let mut upserted: Vec<FrnEntry> = (0..11_000u64).map(|i| entry(1_000 + i, 11, "", (i % 7) as u32 + 1, false)).collect();
        upserted.push(entry(13, 10, "NewDir", 0, true));
        upserted.push(entry(30_000, 13, "", 70, false));
        let mut deleted: Vec<Frn> = (0..100u64).map(|i| Frn(12_500 + i)).collect();
        deleted.push(Frn(12));
        assert!(upserted.len() + deleted.len() > LARGE_COMMIT_BATCH_THRESHOLD);
        let volume = VolumeInfo {
            volume_id: 0,
            drive_letter: "C:".to_string(),
            volume_guid: "g".to_string(),
            journal_id: 1,
            last_usn: 100,
            cluster_size: 4096,
            enabled: true,
            last_sync_ts: 1000,
        };
        let snapshot = |vol_id: VolumeId, ts: i64, tracked_delta_bytes: i64| VolumeSnapshot {
            volume_id: vol_id,
            ts,
            total_bytes: 1_000_000_000,
            free_bytes: 500_000_000,
            tracked_delta_bytes,
            hidden_delta_bytes: 0,
            sync_kind: SyncKind::Scheduled,
        };
        let batch = |vol_id: VolumeId, ts: i64, up: Vec<FrnEntry>, del: Vec<Frn>, delta: i64| SyncCommitBatch {
            volume_id: vol_id,
            journal_id: 1,
            new_last_usn: ts,
            sync_ts: ts,
            upserted_frns: up,
            deleted_frns: del,
            folder_deltas: vec![],
            file_events: vec![],
            snapshot: snapshot(vol_id, ts, delta),
        };
        let deleted_clusters: i64 = (0..100u64).map(|i| ((11_500 + i) % 7) as i64).sum();
        let total_delta_bytes = (11_000i64 + 70 - deleted_clusters) * 4096;
        let mut bulk = Storage::open_in_memory().unwrap();
        let bulk_vol = bulk.replace_baseline(&volume, &baseline, &snapshot(0, 1000, 0)).unwrap();
        bulk.commit_sync_batch(&batch(bulk_vol, 2000, upserted.clone(), deleted.clone(), 0)).unwrap();
        let mut small = Storage::open_in_memory().unwrap();
        let small_vol = small.replace_baseline(&volume, &baseline, &snapshot(0, 1000, 0)).unwrap();
        for (n, chunk) in upserted.chunks(5_000).enumerate() {
            let chunk_delta = if n == 0 { total_delta_bytes } else { 0 };
            small.commit_sync_batch(&batch(small_vol, 2000 + n as i64, chunk.to_vec(), vec![], chunk_delta)).unwrap();
        }
        small.commit_sync_batch(&batch(small_vol, 3000, vec![], deleted.clone(), 0)).unwrap();
        assert_eq!(bulk.load_all_frns(bulk_vol).unwrap(), small.load_all_frns(small_vol).unwrap());
        for dir in [5u64, 10, 11, 13] {
            assert_eq!(bulk.subtree_allocated_clusters(bulk_vol, Frn(dir)).unwrap(), small.subtree_allocated_clusters(small_vol, Frn(dir)).unwrap(), "subtree mismatch for dir {dir}");
            assert_eq!(bulk.direct_file_allocated_clusters(bulk_vol, Frn(dir)).unwrap(), small.direct_file_allocated_clusters(small_vol, Frn(dir)).unwrap(), "direct mismatch for dir {dir}");
        }
        assert_eq!(bulk.subtree_allocated_clusters(bulk_vol, Frn(12)).unwrap(), 0);
        assert_eq!(bulk.get_frn(bulk_vol, Frn(20_000)).unwrap().unwrap().parent_frn, Frn(11));
        assert_eq!(bulk.fast_volume_stats(bulk_vol).unwrap(), bulk.volume_index_stats(bulk_vol, 4096).unwrap());
        assert_eq!(bulk.fast_volume_stats(bulk_vol).unwrap(), small.fast_volume_stats(small_vol).unwrap());
    }

}
