use crate::engine::coalesce::is_watched_long_lived_file;
use crate::error::{CoreError, Result};
use crate::model::{
    ClusterCount, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, QueryRange, SyncKind,
    VolumeId, VolumeInfo, VolumeSnapshot,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i32 = 4;
const LEVEL_SERIES_LIMIT: usize = 100;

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

/// Aggregated folder delta summed across a queried [T1 -> T2] interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregatedFolderDelta {
    pub dir_frn: Frn,
    pub path_hint: String,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub current_size_bytes: u64,
    pub estimate_status: EstimateStatus,
    pub root_cause_id: Option<String>,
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

/// Single folder storage time-series rolled up to `max_depth` across `N` grid marks.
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
}

/// Unified pre-bucketed window bundle enabling O(1) zero-IPC `(x1 -> x2)` slicing and `L5/L10` switching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSeriesReport {
    pub volume_id: VolumeId,
    pub range: QueryRange,
    pub max_depth: usize,
    pub point_timestamps: Vec<i64>,
    pub series: Vec<FolderSeriesDto>,
    pub series_l5: Vec<FolderSeriesDto>,
    pub all_folders: Vec<FolderSeriesDto>,
    pub segment_tracked_deltas: Vec<i64>,
    pub segment_hidden_deltas: Vec<i64>,
    pub segment_added_bytes: Vec<i64>,
    pub segment_removed_bytes: Vec<i64>,
    pub segment_event_counts: Vec<u64>,
    pub window_files: Vec<FileEvent>,
    pub tracked_delta_bytes: i64,
    pub hidden_delta_bytes: i64,
    pub resync_gaps: Vec<i64>,
    pub has_estimated: bool,
    #[serde(default)]
    pub cursor_delta_id: i64,
    #[serde(default)]
    pub cursor_file_id: i64,
    #[serde(default)]
    pub cursor_snapshot_id: i64,
}

/// Parameters for querying incremental changes since a previously loaded `FolderSeriesReport` cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesPatchQuery {
    pub range: QueryRange,
    pub max_depth: usize,
    pub bucket_count: usize,
    pub since_delta_id: i64,
    pub since_file_id: i64,
    pub since_snapshot_id: i64,
}

/// Single incremental folder update emitted inside a `SeriesDeltaPatch`.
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
}

/// Incremental diff patch carrying only newly recorded deltas/files/snapshots since a client cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesDeltaPatch {
    pub volume_id: VolumeId,
    pub cursor_delta_id: i64,
    pub cursor_file_id: i64,
    pub cursor_snapshot_id: i64,
    pub requires_full_reload: bool,
    pub series_updates: Vec<FolderPatchItem>,
    pub series_l5_updates: Vec<FolderPatchItem>,
    pub leaf_updates: Vec<FolderPatchItem>,
    pub new_files: Vec<FileEvent>,
    pub segment_tracked_deltas: Vec<i64>,
    pub segment_hidden_deltas: Vec<i64>,
    pub segment_added_bytes: Vec<i64>,
    pub segment_removed_bytes: Vec<i64>,
    pub segment_event_counts: Vec<u64>,
    pub new_resync_gaps: Vec<i64>,
    pub has_estimated: bool,
}

impl SeriesDeltaPatch {
    /// Returns true when no folder deltas, files, snapshots, or resync gaps changed since the cursor.
    pub fn is_empty(&self) -> bool {
        !self.requires_full_reload
            && self.series_updates.is_empty()
            && self.series_l5_updates.is_empty()
            && self.leaf_updates.is_empty()
            && self.new_files.is_empty()
            && self.new_resync_gaps.is_empty()
            && self.segment_tracked_deltas.iter().all(|&v| v == 0)
            && self.segment_hidden_deltas.iter().all(|&v| v == 0)
            && self.segment_event_counts.iter().all(|&v| v == 0)
    }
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

/// Atomic SQLite WAL storage backing SpaceMeter's FRN index and delta history.
pub struct Storage {
    conn: Connection,
    db_path: Option<PathBuf>,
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
        let mut storage = Self { conn, db_path: Some(path_ref.to_path_buf()) };
        storage.configure_and_migrate()?;
        Ok(storage)
    }

    /// Opens an ephemeral in-memory SQLite database for unit testing.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut storage = Self { conn, db_path: None };
        storage.configure_and_migrate()?;
        Ok(storage)
    }

    /// Applies WAL, RAM cache cap, incremental vacuum, and schema v1/v2 migrations.
    fn configure_and_migrate(&mut self) -> Result<()> {
        let current_version: i32 = self.conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if current_version == 0 {
            self.conn.execute_batch("PRAGMA page_size = 4096; PRAGMA auto_vacuum = INCREMENTAL;")?;
        }
        self.conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA cache_size = -4000; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
        )?;
        let mut upgraded_from_v3 = false;
        if current_version < SCHEMA_VERSION {
            let tx = self.conn.transaction()?;
            if current_version < 1 {
                tx.execute_batch(SCHEMA_V1_SQL)?;
            }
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
                rebuild_all_dir_sizes(&tx)?;
            }
            if current_version < 4 {
                tx.execute_batch(
                    "DROP INDEX IF EXISTS idx_frn_parent; \
                     UPDATE frn_index SET name = '' \
                     WHERE is_dir = 0 AND name != '' \
                       AND lower(name) NOT LIKE '%.vhdx' \
                       AND lower(name) NOT LIKE '%.vmdk' \
                       AND lower(name) NOT IN ('pagefile.sys', 'hiberfil.sys', 'swapfile.sys');",
                )?;
                upgraded_from_v3 = current_version > 0;
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        if upgraded_from_v3 && self.db_path.is_some() {
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);");
        }
        self.backfill_zero_volume_stats()?;
        Ok(())
    }

    fn backfill_zero_volume_stats(&mut self) -> Result<()> {
        let needs_backfill: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM volumes v WHERE v.file_count = 0 AND v.dir_count = 0 AND EXISTS(SELECT 1 FROM frn_index f WHERE f.volume_id = v.volume_id))",
                [],
                |r| r.get::<_, i64>(0),
            )?
            != 0;
        if !needs_backfill {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE volumes SET \
                file_count = (SELECT COUNT(*) FROM frn_index f WHERE f.volume_id = volumes.volume_id AND f.is_dir = 0), \
                dir_count = (SELECT COUNT(*) FROM frn_index f WHERE f.volume_id = volumes.volume_id AND f.is_dir = 1), \
                allocated_bytes = COALESCE((SELECT SUM(allocated_clusters) FROM frn_index f WHERE f.volume_id = volumes.volume_id AND f.is_dir = 0), 0) * cluster_size \
             WHERE file_count = 0 AND dir_count = 0 AND EXISTS(SELECT 1 FROM frn_index f WHERE f.volume_id = volumes.volume_id)",
            [],
        )?;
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

    /// Returns true when `frn_index` holds at least one indexed baseline entry.
    pub fn has_frn_baseline(&self) -> Result<bool> {
        let found: Option<i64> = self.conn.query_row("SELECT 1 FROM frn_index LIMIT 1", [], |r| r.get(0)).optional()?;
        Ok(found.is_some())
    }

    /// Estimates on-disk bytes consumed solely by history tables (`folder_deltas`, `file_events`, `volume_snapshots`).
    pub fn history_bytes_estimate(&self) -> Result<u64> {
        let fd_bytes: i64 = self.conn.query_row("SELECT COALESCE(SUM(LENGTH(path_hint) + 96), 0) FROM folder_deltas", [], |r| r.get(0))?;
        let fe_bytes: i64 = self.conn.query_row("SELECT COALESCE(SUM(LENGTH(file_name) + 80), 0) FROM file_events", [], |r| r.get(0))?;
        let vs_bytes: i64 = self.conn.query_row("SELECT COUNT(*) * 80 FROM volume_snapshots", [], |r| r.get(0))?;
        Ok((fd_bytes.max(0) as u64).saturating_add(fe_bytes.max(0) as u64).saturating_add(vs_bytes.max(0) as u64))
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
        let tx = self.conn.transaction()?;
        let existing_id: Option<VolumeId> = tx
            .query_row("SELECT volume_id FROM volumes WHERE drive_letter = ?1", params![drive_upper], |r| r.get(0))
            .optional()?;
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
        let allocated_bytes = total_clusters.saturating_mul(volume.cluster_size as u64) as i64;
        let volume_id = if let Some(id) = existing_id {
            tx.execute(
                "UPDATE volumes SET volume_guid = ?1, journal_id = ?2, last_usn = ?3, cluster_size = ?4, enabled = ?5, last_sync_ts = ?6, file_count = ?7, dir_count = ?8, allocated_bytes = ?9 WHERE volume_id = ?10",
                params![volume.volume_guid, volume.journal_id as i64, volume.last_usn, volume.cluster_size as i64, i32::from(volume.enabled), volume.last_sync_ts, file_count, dir_count, allocated_bytes, id],
            )?;
            tx.execute("DELETE FROM frn_index WHERE volume_id = ?1", params![id])?;
            tx.execute("DELETE FROM dir_sizes WHERE volume_id = ?1", params![id])?;
            id
        } else {
            tx.execute(
                "INSERT INTO volumes (drive_letter, volume_guid, journal_id, last_usn, cluster_size, enabled, last_sync_ts, file_count, dir_count, allocated_bytes) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![drive_upper, volume.volume_guid, volume.journal_id as i64, volume.last_usn, volume.cluster_size as i64, i32::from(volume.enabled), volume.last_sync_ts, file_count, dir_count, allocated_bytes],
            )?;
            tx.last_insert_rowid()
        };
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO frn_index (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for entry in entries {
                stmt.execute(params![
                    volume_id,
                    entry.frn.0 as i64,
                    entry.parent_frn.0 as i64,
                    stored_frn_name(entry),
                    entry.allocated_clusters.0 as i64,
                    i32::from(entry.is_dir),
                    entry.estimate_status.as_flag(),
                    entry.hardlink_count as i64,
                ])?;
            }
        }
        populate_baseline_dir_sizes(&tx, volume_id, entries)?;
        tx.execute(
            "INSERT INTO volume_snapshots (volume_id, ts, total_bytes, free_bytes, tracked_delta_bytes, hidden_delta_bytes, sync_kind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![volume_id, snapshot.ts, snapshot.total_bytes as i64, snapshot.free_bytes as i64, snapshot.tracked_delta_bytes, snapshot.hidden_delta_bytes, snapshot.sync_kind.as_str()],
        )?;
        tx.commit()?;
        Ok(volume_id)
    }

    /// Commits USN sync changes, FRN updates, deltas, events, and snapshot atomically.
    pub fn commit_sync_batch(&mut self, batch: &SyncCommitBatch) -> Result<()> {
        let tx = self.conn.transaction()?;
        let updated = tx.execute(
            "UPDATE volumes SET journal_id = ?1, last_usn = ?2, last_sync_ts = ?3, allocated_bytes = MAX(0, allocated_bytes + ?4) WHERE volume_id = ?5",
            params![batch.journal_id as i64, batch.new_last_usn, batch.sync_ts, batch.snapshot.tracked_delta_bytes, batch.volume_id],
        )?;
        if updated != 1 {
            return Err(CoreError::VolumeNotFound(format!("volume_id={}", batch.volume_id)));
        }
        apply_frn_mutations_and_dir_sizes(&tx, batch.volume_id, &batch.upserted_frns, &batch.deleted_frns, false)?;
        {
            let mut ins_folder = tx.prepare_cached(
                "INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for delta in &batch.folder_deltas {
                ins_folder.execute(params![
                    batch.volume_id,
                    delta.bucket_ts,
                    delta.tier as i64,
                    delta.dir_frn.0 as i64,
                    delta.path_hint,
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
        apply_frn_mutations_and_dir_sizes(&tx, volume_id, updated_frns, deleted_frns, true)?;
        if let Some(dirs) = confirmed_dirs {
            let mut upd_folder = tx.prepare_cached("UPDATE folder_deltas SET is_estimated = 0 WHERE volume_id = ?1 AND dir_frn = ?2 AND is_estimated = 1")?;
            let mut upd_file = tx.prepare_cached("UPDATE file_events SET is_estimated = 0 WHERE volume_id = ?1 AND parent_frn = ?2 AND is_estimated = 1")?;
            for dir_frn in dirs {
                upd_folder.execute(params![volume_id, dir_frn.0 as i64])?;
                upd_file.execute(params![volume_id, dir_frn.0 as i64])?;
            }
        } else {
            tx.execute("UPDATE folder_deltas SET is_estimated = 0 WHERE volume_id = ?1 AND is_estimated = 1", params![volume_id])?;
            tx.execute("UPDATE file_events SET is_estimated = 0 WHERE volume_id = ?1 AND is_estimated = 1", params![volume_id])?;
        }
        {
            let mut ins_folder = tx.prepare_cached(
                "INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
            )?;
            for delta in correction_deltas {
                ins_folder.execute(params![
                    volume_id,
                    delta.bucket_ts,
                    delta.tier as i64,
                    delta.dir_frn.0 as i64,
                    delta.path_hint,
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
        Ok(())
    }

    /// Queries aggregated folder deltas, notable file events, and volume reconciliation in [T1 -> T2].
    pub fn query_interval(&self, volume_id: VolumeId, range: QueryRange, folder_limit: usize, file_limit: usize) -> Result<IntervalReport> {
        let cluster_size: i64 = self
            .conn
            .query_row("SELECT cluster_size FROM volumes WHERE volume_id = ?1", params![volume_id], |r| r.get(0))
            .optional()?
            .unwrap_or(4096);
        let mut folder_stmt = self.conn.prepare_cached(
            "SELECT dir_frn, MAX(path_hint) AS path_hint, SUM(delta_bytes) AS net_delta, SUM(moved_bytes) AS net_moved, MAX(is_estimated) AS est, MAX(root_cause_id) AS rc \
             FROM folder_deltas \
             WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3 \
             GROUP BY dir_frn \
             HAVING SUM(delta_bytes) != 0 OR SUM(moved_bytes) != 0 \
             ORDER BY ABS(SUM(delta_bytes)) DESC, ABS(SUM(moved_bytes)) DESC \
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
            })
        })?;
        let mut top_folders = Vec::new();
        let mut has_estimated = false;
        for row in folder_rows {
            let item = row?;
            if item.estimate_status == EstimateStatus::Estimated {
                has_estimated = true;
            }
            top_folders.push(item);
        }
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
        let (total_added_bytes, total_removed_bytes, folder_row_count): (i64, i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(CASE WHEN delta_bytes > 0 THEN delta_bytes ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN delta_bytes < 0 THEN delta_bytes ELSE 0 END), 0), \
                    COUNT(*) \
             FROM folder_deltas WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3",
            params![volume_id, range.start_ts, range.end_ts],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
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
            "SELECT bucket_ts, delta_bytes, is_estimated, path_hint, root_cause_id FROM folder_deltas WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3",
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
            let idx = (((ts - range.start_ts).max(0) / step) as usize).min(slots - 1);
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
            if est != 0 {
                buckets[idx].has_estimated = true;
            }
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

    /// Queries a unified O(1) pre-bucketed window bundle (`L5` + `max_depth` + leaf folders + notable files).
    pub fn query_folder_series(
        &self,
        volume_id: VolumeId,
        range: QueryRange,
        max_depth: usize,
        bucket_count: usize,
    ) -> Result<FolderSeriesReport> {
        let segments = bucket_count.clamp(1, 120);
        let depth_limit = max_depth.clamp(1, 20);
        let point_timestamps = build_grid_timestamps(range, segments);
        let (drive_letter, cluster_size): (String, i64) = self
            .conn
            .query_row("SELECT drive_letter, cluster_size FROM volumes WHERE volume_id = ?1", params![volume_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .unwrap_or_else(|| ("C:".to_string(), 4096));
        let cluster_bytes = cluster_size.max(512) as u64;
        let mut stmt = self.conn.prepare_cached(
            "SELECT bucket_ts, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id \
             FROM folder_deltas \
             WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3 \
             ORDER BY bucket_ts ASC",
        )?;
        let rows = stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                Frn(row.get::<_, i64>(1)? as u64),
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i32>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut grouped_req: HashMap<String, FolderSeriesDto> = HashMap::new();
        let mut grouped_l5: HashMap<String, FolderSeriesDto> = HashMap::new();
        let mut grouped_leaf: HashMap<u64, FolderSeriesDto> = HashMap::new();
        let mut segment_added_bytes = vec![0i64; segments];
        let mut segment_removed_bytes = vec![0i64; segments];
        let mut segment_event_counts = vec![0u64; segments];
        let mut has_estimated = false;
        for row in rows {
            let (ts, dir_frn, path_hint, delta, moved, est_flag, rc_id) = row?;
            let seg_idx = segment_index_for_ts(&point_timestamps, ts);
            segment_event_counts[seg_idx] = segment_event_counts[seg_idx].saturating_add(1);
            if delta > 0 {
                segment_added_bytes[seg_idx] = segment_added_bytes[seg_idx].saturating_add(delta);
            } else if delta < 0 {
                segment_removed_bytes[seg_idx] = segment_removed_bytes[seg_idx].saturating_add(delta);
            }
            if delta == 0 && moved == 0 {
                continue;
            }
            let est = EstimateStatus::from_flag(est_flag);
            if est == EstimateStatus::Estimated {
                has_estimated = true;
            }
            let req_key = truncate_path_to_depth(&path_hint, depth_limit);
            if !req_key.is_empty() {
                accumulate_series_bucket(&mut grouped_req, req_key.to_ascii_lowercase(), req_key, seg_idx, segments, BucketSample { dir_frn, delta, moved, est, rc_id: &rc_id });
            }
            if depth_limit != 5 {
                let l5_key = truncate_path_to_depth(&path_hint, 5);
                if !l5_key.is_empty() {
                    accumulate_series_bucket(&mut grouped_l5, l5_key.to_ascii_lowercase(), l5_key, seg_idx, segments, BucketSample { dir_frn, delta, moved, est, rc_id: &rc_id });
                }
            }
            let leaf_entry = grouped_leaf.entry(dir_frn.0).or_insert_with(|| FolderSeriesDto {
                path: path_hint,
                dir_frn,
                net_delta_bytes: 0,
                moved_bytes: 0,
                current_size_bytes: 0,
                estimate_status: EstimateStatus::Exact,
                root_cause_id: rc_id.clone(),
                bucket_deltas: vec![0i64; segments],
                bucket_moved: vec![0i64; segments],
                point_sizes: Vec::new(),
            });
            leaf_entry.bucket_deltas[seg_idx] = leaf_entry.bucket_deltas[seg_idx].saturating_add(delta);
            leaf_entry.bucket_moved[seg_idx] = leaf_entry.bucket_moved[seg_idx].saturating_add(moved);
            leaf_entry.net_delta_bytes = leaf_entry.net_delta_bytes.saturating_add(delta);
            leaf_entry.moved_bytes = leaf_entry.moved_bytes.saturating_add(moved);
            if est == EstimateStatus::Estimated {
                leaf_entry.estimate_status = EstimateStatus::Estimated;
            }
            if leaf_entry.root_cause_id.is_none() && rc_id.is_some() {
                leaf_entry.root_cause_id = rc_id;
            }
        }
        let mut series = finalize_top_series(grouped_req, 24);
        let mut all_folders = finalize_top_series(grouped_leaf, 250);
        let mut post_by_req: HashMap<String, i128> = HashMap::new();
        let mut post_by_l5: HashMap<String, i128> = HashMap::new();
        let mut post_by_frn: HashMap<u64, i128> = HashMap::new();
        if !all_folders.is_empty() {
            let mut post_stmt = self.conn.prepare_cached(
                "SELECT dir_frn, path_hint, delta_bytes FROM folder_deltas WHERE volume_id = ?1 AND bucket_ts > ?2",
            )?;
            let post_rows = post_stmt.query_map(params![volume_id, range.end_ts], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })?;
            for post_row in post_rows {
                let (d_frn, p_hint, d_bytes) = post_row?;
                if d_bytes != 0 {
                    *post_by_frn.entry(d_frn).or_insert(0) += d_bytes as i128;
                    let k_req = truncate_path_to_depth(&p_hint, depth_limit);
                    if !k_req.is_empty() {
                        *post_by_req.entry(k_req.to_ascii_lowercase()).or_insert(0) += d_bytes as i128;
                    }
                    if depth_limit != 5 {
                        let k_l5 = truncate_path_to_depth(&p_hint, 5);
                        if !k_l5.is_empty() {
                            *post_by_l5.entry(k_l5.to_ascii_lowercase()).or_insert(0) += d_bytes as i128;
                        }
                    }
                }
            }
        }
        self.populate_series_point_sizes(volume_id, &drive_letter, cluster_bytes, segments, &mut series, &post_by_req)?;
        let series_l5 = if depth_limit == 5 {
            series.clone()
        } else {
            let mut s5 = finalize_top_series(grouped_l5, 24);
            self.populate_series_point_sizes(volume_id, &drive_letter, cluster_bytes, segments, &mut s5, &post_by_l5)?;
            s5
        };
        for leaf in &mut all_folders {
            let clusters = self.subtree_allocated_clusters(volume_id, leaf.dir_frn)?;
            let size_now = clusters.saturating_mul(cluster_bytes);
            let post_adj = *post_by_frn.get(&leaf.dir_frn.0).unwrap_or(&0);
            reconstruct_point_sizes_into(leaf, segments, size_now, post_adj);
        }
        let mut ev_count_stmt = self.conn.prepare_cached(
            "SELECT bucket_ts FROM file_events WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3",
        )?;
        let ev_ts_rows = ev_count_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |r| r.get::<_, i64>(0))?;
        for ts_res in ev_ts_rows {
            let seg = segment_index_for_ts(&point_timestamps, ts_res?);
            segment_event_counts[seg] = segment_event_counts[seg].saturating_add(1);
        }
        let mut file_stmt = self.conn.prepare_cached(
            "SELECT bucket_ts, frn, parent_frn, file_name, delta_bytes, event_kind, is_estimated \
             FROM file_events \
             WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3 \
             ORDER BY ABS(delta_bytes) DESC \
             LIMIT 200",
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
        let mut window_files = Vec::new();
        for f_row in file_rows {
            let item = f_row?;
            if item.estimate_status == EstimateStatus::Estimated {
                has_estimated = true;
            }
            window_files.push(item);
        }
        let snaps = self.collect_window_snapshots(volume_id, range, &point_timestamps, segments)?;
        let (cursor_delta_id, cursor_file_id, cursor_snapshot_id) = self.history_cursors(volume_id)?;
        Ok(FolderSeriesReport {
            volume_id,
            range,
            max_depth: depth_limit,
            point_timestamps,
            series,
            series_l5,
            all_folders,
            segment_tracked_deltas: snaps.tracked_segments,
            segment_hidden_deltas: snaps.hidden_segments,
            segment_added_bytes,
            segment_removed_bytes,
            segment_event_counts,
            window_files,
            tracked_delta_bytes: snaps.tracked_total,
            hidden_delta_bytes: snaps.hidden_total,
            resync_gaps: snaps.resync_gaps,
            has_estimated,
            cursor_delta_id,
            cursor_file_id,
            cursor_snapshot_id,
        })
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
            "SELECT bucket_ts, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id \
             FROM folder_deltas WHERE volume_id = ?1 AND bucket_ts >= ?2 AND bucket_ts <= ?3 ORDER BY bucket_ts ASC",
        )?;
        let rows = stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                Frn(row.get::<_, i64>(1)? as u64),
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i32>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut grouped_children: HashMap<String, FolderSeriesDto> = HashMap::new();
        let mut grouped_direct: HashMap<String, FolderSeriesDto> = HashMap::new();
        let mut in_scope_dirs: HashMap<u64, String> = HashMap::new();
        let mut segment_added_bytes = vec![0i64; segments];
        let mut segment_removed_bytes = vec![0i64; segments];
        let mut segment_event_counts = vec![0u64; segments];
        let mut has_estimated = false;
        for row in rows {
            let (ts, dir_frn, path_hint, delta, moved, est_flag, rc_id) = row?;
            let seg_idx = segment_index_for_ts(&point_timestamps, ts);
            segment_event_counts[seg_idx] = segment_event_counts[seg_idx].saturating_add(1);
            if delta > 0 {
                segment_added_bytes[seg_idx] = segment_added_bytes[seg_idx].saturating_add(delta);
            } else if delta < 0 {
                segment_removed_bytes[seg_idx] = segment_removed_bytes[seg_idx].saturating_add(delta);
            }
            let Some(kind) = classify_under_parent(&path_hint, &canonical_parent) else { continue; };
            in_scope_dirs.entry(dir_frn.0).or_insert_with(|| path_hint.clone());
            if delta == 0 && moved == 0 {
                continue;
            }
            let est = EstimateStatus::from_flag(est_flag);
            if est == EstimateStatus::Estimated {
                has_estimated = true;
            }
            let sample = BucketSample { dir_frn, delta, moved, est, rc_id: &rc_id };
            match kind {
                LevelChildKind::ImmediateChild(child_path) => {
                    accumulate_series_bucket(&mut grouped_children, child_path.to_ascii_lowercase(), child_path, seg_idx, segments, sample);
                }
                LevelChildKind::DirectSelf => {
                    accumulate_series_bucket(&mut grouped_direct, canonical_parent.to_ascii_lowercase(), canonical_parent.clone(), seg_idx, segments, sample);
                }
            }
        }
        let mut series = finalize_top_series(grouped_children, LEVEL_SERIES_LIMIT);
        let mut direct_series = finalize_top_series(grouped_direct, 1).into_iter().next();
        let mut post_by_child: HashMap<String, i128> = HashMap::new();
        let mut post_direct = 0i128;
        if !series.is_empty() || direct_series.is_some() {
            let mut post_stmt = self.conn.prepare_cached("SELECT path_hint, delta_bytes FROM folder_deltas WHERE volume_id = ?1 AND bucket_ts > ?2")?;
            let post_rows = post_stmt.query_map(params![volume_id, range.end_ts], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for post_row in post_rows {
                let (p_hint, d_bytes) = post_row?;
                if d_bytes == 0 {
                    continue;
                }
                match classify_under_parent(&p_hint, &canonical_parent) {
                    Some(LevelChildKind::ImmediateChild(cp)) => {
                        *post_by_child.entry(cp.to_ascii_lowercase()).or_insert(0) += d_bytes as i128;
                    }
                    Some(LevelChildKind::DirectSelf) => {
                        post_direct += d_bytes as i128;
                    }
                    None => {}
                }
            }
        }
        self.populate_series_point_sizes(volume_id, &drive_letter, cluster_bytes, segments, &mut series, &post_by_child)?;
        let root_frn = self.find_root_frn(volume_id)?;
        let norm_drive = normalize_drive_letter(&drive_letter);
        let parent_frn_opt = match root_frn {
            Some(rf) => self.find_dir_frn_by_path_with_root(volume_id, rf, &norm_drive, &canonical_parent)?,
            None => None,
        };
        if let Some(pf) = parent_frn_opt {
            in_scope_dirs.entry(pf.0).or_insert_with(|| canonical_parent.clone());
        }
        if let Some(ref mut ds) = direct_series {
            let size_now_bytes = match parent_frn_opt {
                Some(pf) => {
                    ds.dir_frn = pf;
                    self.direct_file_allocated_clusters(volume_id, pf)?.saturating_mul(cluster_bytes)
                }
                None => 0,
            };
            reconstruct_point_sizes_into(ds, segments, size_now_bytes, post_direct);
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
        let resolved = self.resolve_path(volume_id, drive_letter, parent_frn)?;
        let matched = if classify_under_parent(&resolved, canonical_parent).is_some() { Some(resolved) } else { None };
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

    /// Queries only newly recorded rows after `query.since_*_id` to produce a lightweight incremental UI patch.
    pub fn query_series_patch(&self, volume_id: VolumeId, query: SeriesPatchQuery) -> Result<SeriesDeltaPatch> {
        let segments = query.bucket_count.clamp(1, 120);
        let depth_limit = query.max_depth.clamp(1, 20);
        let (max_d, max_f, max_s) = self.history_cursors(volume_id)?;
        let mut patch = SeriesDeltaPatch {
            volume_id,
            cursor_delta_id: max_d,
            cursor_file_id: max_f,
            cursor_snapshot_id: max_s,
            requires_full_reload: false,
            series_updates: Vec::new(),
            series_l5_updates: Vec::new(),
            leaf_updates: Vec::new(),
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
        let mut req_map: HashMap<(String, usize), FolderPatchItem> = HashMap::new();
        let mut l5_map: HashMap<(String, usize), FolderPatchItem> = HashMap::new();
        let mut leaf_map: HashMap<(u64, usize), FolderPatchItem> = HashMap::new();
        if max_d > query.since_delta_id {
            let mut stmt = self.conn.prepare_cached(
                "SELECT bucket_ts, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id \
                 FROM folder_deltas WHERE volume_id = ?1 AND id > ?2 ORDER BY id ASC",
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
                if delta == 0 && moved == 0 {
                    continue;
                }
                let est = EstimateStatus::from_flag(est_flag);
                if est == EstimateStatus::Estimated {
                    patch.has_estimated = true;
                }
                let req_key = truncate_path_to_depth(&path_hint, depth_limit);
                if !req_key.is_empty() {
                    accumulate_patch_item(&mut req_map, (req_key.to_ascii_lowercase(), seg_idx), req_key, seg_idx, BucketSample { dir_frn, delta, moved, est, rc_id: &rc_id });
                }
                if depth_limit != 5 {
                    let l5_key = truncate_path_to_depth(&path_hint, 5);
                    if !l5_key.is_empty() {
                        accumulate_patch_item(&mut l5_map, (l5_key.to_ascii_lowercase(), seg_idx), l5_key, seg_idx, BucketSample { dir_frn, delta, moved, est, rc_id: &rc_id });
                    }
                }
                accumulate_patch_item(&mut leaf_map, (dir_frn.0, seg_idx), path_hint, seg_idx, BucketSample { dir_frn, delta, moved, est, rc_id: &rc_id });
            }
        }
        patch.series_updates = req_map.into_values().collect();
        self.fill_patch_current_sizes(volume_id, &drive_letter, cluster_bytes, &mut patch.series_updates, true)?;
        if depth_limit == 5 {
            patch.series_l5_updates = patch.series_updates.clone();
        } else {
            patch.series_l5_updates = l5_map.into_values().collect();
            self.fill_patch_current_sizes(volume_id, &drive_letter, cluster_bytes, &mut patch.series_l5_updates, true)?;
        }
        patch.leaf_updates = leaf_map.into_values().collect();
        self.fill_patch_current_sizes(volume_id, &drive_letter, cluster_bytes, &mut patch.leaf_updates, false)?;
        if max_f > query.since_file_id {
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
                    if ev.estimate_status == EstimateStatus::Estimated {
                        patch.has_estimated = true;
                    }
                    patch.new_files.push(ev);
                }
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
                if s_ts > query.range.end_ts {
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
                "SELECT bucket_ts, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id \
                 FROM folder_deltas WHERE volume_id = ?1 AND id > ?2 ORDER BY id ASC",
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
                        accumulate_patch_item(&mut child_map, (cp.to_ascii_lowercase(), seg_idx), cp, seg_idx, sample);
                    }
                    LevelChildKind::DirectSelf => {
                        accumulate_patch_item(&mut direct_map, (canonical_parent.to_ascii_lowercase(), seg_idx), canonical_parent.clone(), seg_idx, sample);
                    }
                }
            }
        }
        patch.series_updates = child_map.into_values().collect();
        self.fill_patch_current_sizes(volume_id, &drive_letter, cluster_bytes, &mut patch.series_updates, true)?;
        let root_frn = self.find_root_frn(volume_id)?;
        let norm_drive = normalize_drive_letter(&drive_letter);
        let parent_frn_opt = match root_frn {
            Some(rf) => self.find_dir_frn_by_path_with_root(volume_id, rf, &norm_drive, &canonical_parent)?,
            None => None,
        };
        if let Some(pf) = parent_frn_opt {
            in_scope_dirs.entry(pf.0).or_insert_with(|| canonical_parent.clone());
        }
        patch.direct_updates = direct_map.into_values().collect();
        if !patch.direct_updates.is_empty() {
            let direct_bytes = match parent_frn_opt {
                Some(pf) => self.direct_file_allocated_clusters(volume_id, pf)?.saturating_mul(cluster_bytes),
                None => 0,
            };
            for item in &mut patch.direct_updates {
                item.dir_frn = parent_frn_opt.unwrap_or(Frn(0));
                item.current_size_bytes = direct_bytes;
            }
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
                    if let Some(folder_path) = self.resolve_scoped_parent(volume_id, &drive_letter, &canonical_parent, ev.parent_frn, &in_scope_dirs, &mut resolved_cache)? {
                        if ev.estimate_status == EstimateStatus::Estimated {
                            patch.has_estimated = true;
                        }
                        patch.new_files.push(ScopedFileEvent { folder_path, event: ev });
                    }
                }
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
                if s_ts > query.range.end_ts {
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

    fn fill_patch_current_sizes(&self, volume_id: VolumeId, drive_letter: &str, cluster_bytes: u64, items: &mut [FolderPatchItem], lookup_by_path: bool) -> Result<()> {
        let root_frn = if lookup_by_path && !items.is_empty() { self.find_root_frn(volume_id)? } else { None };
        let norm_drive = normalize_drive_letter(drive_letter);
        for item in items {
            if lookup_by_path {
                let resolved = match root_frn {
                    Some(rf) => self.find_dir_frn_by_path_with_root(volume_id, rf, &norm_drive, &item.path)?,
                    None => None,
                };
                item.current_size_bytes = match resolved {
                    Some(frn) => {
                        item.dir_frn = frn;
                        self.subtree_allocated_clusters(volume_id, frn)?.saturating_mul(cluster_bytes)
                    }
                    None => 0,
                };
            } else {
                item.current_size_bytes = self.subtree_allocated_clusters(volume_id, item.dir_frn)?.saturating_mul(cluster_bytes);
            }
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
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let root_frn = self.find_root_frn(volume_id)?;
        let norm_drive = normalize_drive_letter(drive_letter);
        for entry in items {
            let resolved = match root_frn {
                Some(rf) => self.find_dir_frn_by_path_with_root(volume_id, rf, &norm_drive, &entry.path)?,
                None => None,
            };
            let size_now_bytes = match resolved {
                Some(resolved_frn) => {
                    entry.dir_frn = resolved_frn;
                    self.subtree_allocated_clusters(volume_id, resolved_frn)?.saturating_mul(cluster_bytes)
                }
                None => 0,
            };
            let post_adj = *post_deltas.get(&entry.path.to_ascii_lowercase()).unwrap_or(&0);
            reconstruct_point_sizes_into(entry, segments, size_now_bytes, post_adj);
        }
        Ok(())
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

    /// Fetches a single FRN entry from `frn_index`.
    pub fn get_frn(&self, volume_id: VolumeId, frn: Frn) -> Result<Option<FrnEntry>> {
        let row = self
            .conn
            .query_row(
                "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM frn_index WHERE volume_id = ?1 AND frn = ?2",
                params![volume_id, frn.0 as i64],
                map_frn_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Lists immediate child directories beneath a directory FRN using the partial `idx_frn_dir_lookup` index.
    pub fn list_child_dirs(&self, volume_id: VolumeId, parent_frn: Frn) -> Result<Vec<FrnEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM frn_index WHERE volume_id = ?1 AND parent_frn = ?2 AND is_dir = 1",
        )?;
        let rows = stmt.query_map(params![volume_id, parent_frn.0 as i64], map_frn_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists all entries currently flagged as estimated for a volume.
    pub fn list_estimated_frns(&self, volume_id: VolumeId) -> Result<Vec<FrnEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM frn_index WHERE volume_id = ?1 AND is_estimated = 1",
        )?;
        let rows = stmt.query_map(params![volume_id], map_frn_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Loads the full FRN table for a volume (used during MFT reconciliation).
    pub fn load_all_frns(&self, volume_id: VolumeId) -> Result<HashMap<Frn, FrnEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM frn_index WHERE volume_id = ?1",
        )?;
        let rows = stmt.query_map(params![volume_id], map_frn_row)?;
        let mut map = HashMap::new();
        for row in rows {
            let entry = row?;
            map.insert(entry.frn, entry);
        }
        Ok(map)
    }

    /// Counts estimated FRN entries in O(1) using the partial `idx_frn_estimated` index.
    pub fn count_estimated_frns(&self, volume_id: VolumeId) -> Result<u64> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM frn_index WHERE volume_id = ?1 AND is_estimated = 1",
            params![volume_id],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as u64)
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

    /// Computes exact indexed file count, directory count, and total allocated bytes via scan.
    pub fn volume_index_stats(&self, volume_id: VolumeId, cluster_size: u32) -> Result<(u64, u64, u64, u64)> {
        let (files, dirs, clusters, estimated): (i64, i64, i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(CASE WHEN is_dir = 0 THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN is_dir = 1 THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(allocated_clusters), 0), \
                    COALESCE(SUM(CASE WHEN is_estimated = 1 THEN 1 ELSE 0 END), 0) \
             FROM frn_index WHERE volume_id = ?1",
            params![volume_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        Ok((files as u64, dirs as u64, (clusters as u64) * (cluster_size as u64), estimated as u64))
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
            "SELECT frn FROM frn_index WHERE volume_id = ?1 AND parent_frn = ?2 AND is_dir = 1 AND frn != ?2 AND name = ?3 COLLATE NOCASE LIMIT 1",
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
                "SELECT frn FROM frn_index WHERE volume_id = ?1 AND frn IN (?2, 5) AND is_dir = 1 LIMIT 1",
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
                "SELECT frn FROM frn_index WHERE volume_id = ?1 AND is_dir = 1 AND (frn = parent_frn OR (frn & 281474976710655) = 5) LIMIT 1",
                params![volume_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.map(|v| Frn(v as u64)))
    }

    /// Resolves a display path for an FRN by walking parent links inside `frn_index`.
    pub fn resolve_path(&self, volume_id: VolumeId, drive_letter: &str, target: Frn) -> Result<String> {
        let drive = normalize_drive_letter(drive_letter);
        let mut parts = Vec::new();
        let mut seen = HashSet::new();
        let mut current = target;
        while seen.insert(current) {
            let Some(entry) = self.get_frn(volume_id, current)? else { break; };
            if !entry.name.is_empty() && entry.name != "." && entry.name != "\\" {
                parts.push(entry.name);
            }
            if entry.parent_frn == current || entry.parent_frn.0 == 0 {
                break;
            }
            current = entry.parent_frn;
        }
        parts.reverse();
        if parts.is_empty() {
            Ok(format!(r"{drive}\"))
        } else {
            Ok(format!(r"{drive}\{}", parts.join(r"\")))
        }
    }

    /// Returns exact directory subtree allocated clusters in O(1) from the `dir_sizes` index.
    pub fn subtree_allocated_clusters(&self, volume_id: VolumeId, root_dir: Frn) -> Result<u64> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT subtree_clusters FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2",
        )?;
        let clusters: Option<i64> = stmt.query_row(params![volume_id, root_dir.0 as i64], |r| r.get(0)).optional()?;
        Ok(clusters.unwrap_or(0).max(0) as u64)
    }

    /// Computes clusters owned by files directly inside `dir_frn` via `dir_sizes` subtraction.
    pub fn direct_file_allocated_clusters(&self, volume_id: VolumeId, dir_frn: Frn) -> Result<u64> {
        let total = self.subtree_allocated_clusters(volume_id, dir_frn)?;
        let child_dirs = self.list_child_dirs(volume_id, dir_frn)?;
        let mut sub_sum = 0u64;
        for child in child_dirs {
            if child.frn != dir_frn {
                sub_sum = sub_sum.saturating_add(self.subtree_allocated_clusters(volume_id, child.frn)?);
            }
        }
        Ok(total.saturating_sub(sub_sum))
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

/// Derives an exact `IntervalReport` for `(x1 -> x2)` in O(folders) RAM without any IPC or SQLite query (`None` when `x1 == x2`).
pub fn derive_interval_report(series_report: &FolderSeriesReport, x1: usize, x2: usize) -> Option<IntervalReport> {
    let (sub_range, lo, hi) = validated_segment_bounds(&series_report.point_timestamps, x1, x2)?;
    let (mut top_folders, mut has_estimated) = collect_folder_deltas_in_slice(&series_report.all_folders, lo, hi);
    sort_aggregated_folders(&mut top_folders);
    let mut top_files: Vec<FileEvent> = series_report
        .window_files
        .iter()
        .filter(|ev| ev.bucket_ts >= sub_range.start_ts && ev.bucket_ts <= sub_range.end_ts)
        .take(100)
        .cloned()
        .collect();
    finalize_interval_files(&mut top_files, &mut has_estimated);
    let totals = summarize_interval_segments(
        SegmentWindowInput {
            tracked: &series_report.segment_tracked_deltas,
            hidden: &series_report.segment_hidden_deltas,
            added: &series_report.segment_added_bytes,
            removed: &series_report.segment_removed_bytes,
            counts: &series_report.segment_event_counts,
            gaps: &series_report.resync_gaps,
        },
        sub_range,
        lo,
        hi,
    );
    Some(IntervalReport {
        volume_id: series_report.volume_id,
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
        });
    }
    (out, has_estimated)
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

/// Applies an incremental `SeriesDeltaPatch` in-place (Cubit `copyWith` style); returns true if state changed.
pub fn apply_series_patch(base: &mut FolderSeriesReport, patch: &SeriesDeltaPatch) -> bool {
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
    merge_folder_patches(&mut base.series, &patch.series_updates, segments, 24, false);
    merge_folder_patches(&mut base.series_l5, &patch.series_l5_updates, segments, 24, false);
    merge_folder_patches(&mut base.all_folders, &patch.leaf_updates, segments, 250, true);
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
        base.window_files.sort_by_key(|ev| std::cmp::Reverse(ev.delta_bytes.unsigned_abs()));
        base.window_files.truncate(200);
    }
    true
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
    merge_folder_patches(&mut base.series, &patch.series_updates, segments, LEVEL_SERIES_LIMIT, false);
    if !patch.direct_updates.is_empty() {
        let mut single: Vec<FolderSeriesDto> = base.direct_series.take().into_iter().collect();
        merge_folder_patches(&mut single, &patch.direct_updates, segments, 1, false);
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
    });
    entry.delta_bytes = entry.delta_bytes.saturating_add(sample.delta);
    entry.moved_bytes = entry.moved_bytes.saturating_add(sample.moved);
    if sample.est == EstimateStatus::Estimated {
        entry.estimate_status = EstimateStatus::Estimated;
    }
    if entry.root_cause_id.is_none() && sample.rc_id.is_some() {
        entry.root_cause_id = sample.rc_id.clone();
    }
}

fn merge_folder_patches(target: &mut Vec<FolderSeriesDto>, updates: &[FolderPatchItem], segments: usize, limit: usize, match_by_frn: bool) {
    if updates.is_empty() {
        return;
    }
    for upd in updates {
        if upd.seg_idx >= segments {
            continue;
        }
        let existing_idx = if match_by_frn {
            target.iter().position(|e| e.dir_frn == upd.dir_frn)
        } else {
            target.iter().position(|e| e.path.eq_ignore_ascii_case(&upd.path))
        };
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
            });
            target.last_mut().unwrap()
        };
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
    for (dir_frn, direct) in direct_clusters {
        let mut cur = dir_frn;
        let mut hops = 0usize;
        while hops < 64 {
            hops += 1;
            *subtree_totals.entry(cur).or_insert(0) += direct;
            let Some(&parent) = dir_parents.get(&cur) else { break; };
            if parent == cur || parent == 0 {
                break;
            }
            cur = parent;
        }
    }
    let mut ins = tx.prepare_cached("INSERT OR REPLACE INTO dir_sizes (volume_id, dir_frn, subtree_clusters) VALUES (?1, ?2, ?3)")?;
    for (dir_frn, total) in subtree_totals {
        ins.execute(params![volume_id, dir_frn as i64, total as i64])?;
    }
    Ok(())
}

fn rebuild_all_dir_sizes(tx: &Transaction<'_>) -> Result<()> {
    let vol_ids: Vec<i64> = {
        let mut st = tx.prepare("SELECT volume_id FROM volumes")?;
        let mapped = st.query_map([], |r| r.get(0))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for vol_id in vol_ids {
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
                *subtree_totals.entry(cur).or_insert(0) += direct;
                let Some(&parent) = dir_parents.get(&cur) else { break; };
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
    }
    Ok(())
}

fn apply_frn_mutations_and_dir_sizes(
    tx: &Transaction<'_>,
    volume_id: VolumeId,
    upserted_frns: &[FrnEntry],
    deleted_frns: &[Frn],
    force_exact: bool,
) -> Result<()> {
    let mut moved_dirs: Vec<(u64, u64, i64)> = Vec::new();
    {
        let mut get_old = tx.prepare_cached("SELECT parent_frn, is_dir FROM frn_index WHERE volume_id = ?1 AND frn = ?2")?;
        let mut get_sub = tx.prepare_cached("SELECT subtree_clusters FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2")?;
        for entry in upserted_frns.iter().filter(|e| e.is_dir) {
            let old_row: Option<(i64, i32)> = get_old.query_row(params![volume_id, entry.frn.0 as i64], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            if let Some((old_p, old_is_dir)) = old_row {
                let old_parent = old_p as u64;
                if old_is_dir != 0 && old_parent != entry.parent_frn.0 {
                    let sub_c: i64 = get_sub.query_row(params![volume_id, entry.frn.0 as i64], |r| r.get(0)).optional()?.unwrap_or(0);
                    if sub_c != 0 {
                        moved_dirs.push((old_parent, entry.parent_frn.0, sub_c));
                    }
                }
            }
        }
    }
    let mut ancestor_deltas: HashMap<u64, i64> = HashMap::new();
    for &(old_parent, _, sub_c) in &moved_dirs {
        propagate_dir_delta(tx, volume_id, old_parent, -sub_c, &mut ancestor_deltas)?;
    }
    {
        let mut upsert_dir = tx.prepare_cached(
            "INSERT OR REPLACE INTO frn_index (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7)",
        )?;
        let mut init_dir_size = tx.prepare_cached("INSERT OR IGNORE INTO dir_sizes (volume_id, dir_frn, subtree_clusters) VALUES (?1, ?2, 0)")?;
        for entry in upserted_frns.iter().filter(|e| e.is_dir) {
            let est_flag = if force_exact { 0 } else { entry.estimate_status.as_flag() };
            upsert_dir.execute(params![volume_id, entry.frn.0 as i64, entry.parent_frn.0 as i64, entry.name, entry.allocated_clusters.0 as i64, est_flag, entry.hardlink_count as i64])?;
            init_dir_size.execute(params![volume_id, entry.frn.0 as i64])?;
        }
    }
    for &(_, new_parent, sub_c) in &moved_dirs {
        propagate_dir_delta(tx, volume_id, new_parent, sub_c, &mut ancestor_deltas)?;
    }
    let mut direct_deltas: HashMap<u64, i64> = HashMap::new();
    let mut deleted_dirs: HashSet<u64> = HashSet::new();
    {
        let mut get_old_file = tx.prepare_cached("SELECT parent_frn, allocated_clusters, is_dir FROM frn_index WHERE volume_id = ?1 AND frn = ?2")?;
        let mut upsert_file = tx.prepare_cached(
            "INSERT OR REPLACE INTO frn_index (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7)",
        )?;
        for entry in upserted_frns.iter().filter(|e| !e.is_dir) {
            let old_row: Option<(i64, i64, i32)> = get_old_file.query_row(params![volume_id, entry.frn.0 as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            if let Some((old_p, old_c, old_is_dir)) = old_row {
                if old_is_dir == 0 && old_c != 0 {
                    *direct_deltas.entry(old_p as u64).or_insert(0) -= old_c;
                }
            }
            if entry.allocated_clusters.0 > 0 {
                *direct_deltas.entry(entry.parent_frn.0).or_insert(0) += entry.allocated_clusters.0 as i64;
            }
            let est_flag = if force_exact { 0 } else { entry.estimate_status.as_flag() };
            upsert_file.execute(params![volume_id, entry.frn.0 as i64, entry.parent_frn.0 as i64, stored_frn_name(entry), entry.allocated_clusters.0 as i64, est_flag, entry.hardlink_count as i64])?;
        }
        for &del_frn in deleted_frns {
            let old_row: Option<(i64, i64, i32)> = get_old_file.query_row(params![volume_id, del_frn.0 as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            if let Some((old_p, old_c, old_is_dir)) = old_row {
                if old_is_dir != 0 {
                    deleted_dirs.insert(del_frn.0);
                } else if old_c != 0 {
                    *direct_deltas.entry(old_p as u64).or_insert(0) -= old_c;
                }
            }
        }
    }
    for (dir_frn, delta) in direct_deltas {
        if delta != 0 {
            propagate_dir_delta(tx, volume_id, dir_frn, delta, &mut ancestor_deltas)?;
        }
    }
    {
        let mut del_frn_stmt = tx.prepare_cached("DELETE FROM frn_index WHERE volume_id = ?1 AND frn = ?2")?;
        let mut del_dir_size = tx.prepare_cached("DELETE FROM dir_sizes WHERE volume_id = ?1 AND dir_frn = ?2")?;
        for &del_frn in deleted_frns {
            del_frn_stmt.execute(params![volume_id, del_frn.0 as i64])?;
            if deleted_dirs.contains(&del_frn.0) {
                del_dir_size.execute(params![volume_id, del_frn.0 as i64])?;
            }
        }
    }
    if !ancestor_deltas.is_empty() {
        let mut upd_dir_size = tx.prepare_cached(
            "INSERT INTO dir_sizes (volume_id, dir_frn, subtree_clusters) VALUES (?1, ?2, MAX(0, ?3)) \
             ON CONFLICT(volume_id, dir_frn) DO UPDATE SET subtree_clusters = MAX(0, subtree_clusters + ?3)",
        )?;
        for (dir_frn, delta) in ancestor_deltas {
            if delta != 0 && !deleted_dirs.contains(&dir_frn) {
                upd_dir_size.execute(params![volume_id, dir_frn as i64, delta])?;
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
    let mut parent_stmt = tx.prepare_cached("SELECT parent_frn FROM frn_index WHERE volume_id = ?1 AND frn = ?2")?;
    let mut cur = start_dir;
    let mut hops = 0usize;
    while hops < 64 {
        hops += 1;
        *ancestor_deltas.entry(cur).or_insert(0) += delta;
        let next_parent: Option<i64> = parent_stmt.query_row(params![volume_id, cur as i64], |r| r.get(0)).optional()?;
        let Some(p_raw) = next_parent else { break; };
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

/// Truncates a Windows path to at most `max_depth` folder segments beneath the drive root.
/// Depth 0 = `"C:"`, depth 1 = `"C:\\Users"`, depth 5 = `"C:\\a\\b\\c\\d\\e"`.
pub fn truncate_path_to_depth(raw_path: &str, max_depth: usize) -> String {
    let replaced = raw_path.trim().replace('/', "\\");
    let parts: Vec<&str> = replaced.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return String::new();
    }
    let root = if parts[0].ends_with(':') { parts[0].to_ascii_uppercase() } else { parts[0].to_string() };
    let take_children = max_depth.min(parts.len().saturating_sub(1));
    if take_children == 0 {
        return root;
    }
    let mut out = root;
    for seg in &parts[1..=take_children] {
        out.push('\\');
        out.push_str(seg);
    }
    out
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

fn stored_frn_name(entry: &FrnEntry) -> &str {
    if entry.is_dir || is_watched_long_lived_file(&entry.name) {
        entry.name.as_str()
    } else {
        ""
    }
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

fn map_frn_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FrnEntry> {
    Ok(FrnEntry {
        frn: Frn(row.get::<_, i64>(0)? as u64),
        parent_frn: Frn(row.get::<_, i64>(1)? as u64),
        name: row.get(2)?,
        allocated_clusters: ClusterCount(row.get::<_, i64>(3)? as u32),
        is_dir: row.get::<_, i32>(4)? != 0,
        estimate_status: EstimateStatus::from_flag(row.get(5)?),
        hardlink_count: row.get::<_, i64>(6)? as u16,
    })
}
