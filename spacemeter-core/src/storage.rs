use crate::error::{CoreError, Result};
use crate::model::{
    ClusterCount, EstimateStatus, FileEvent, FileEventKind, FolderDelta, Frn, FrnEntry, QueryRange, SyncKind,
    VolumeId, VolumeInfo, VolumeSnapshot,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i32 = 2;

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

CREATE INDEX IF NOT EXISTS idx_frn_parent ON frn_index(volume_id, parent_frn);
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
    pub point_sizes: Vec<u64>,
}

/// Multi-series folder storage report across `N` discrete time marks (`N - 1` segments) at `max_depth`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSeriesReport {
    pub volume_id: VolumeId,
    pub range: QueryRange,
    pub max_depth: usize,
    pub point_timestamps: Vec<i64>,
    pub series: Vec<FolderSeriesDto>,
    pub tracked_delta_bytes: i64,
    pub hidden_delta_bytes: i64,
    pub resync_gaps: Vec<i64>,
    pub has_estimated: bool,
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
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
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
                    entry.name,
                    entry.allocated_clusters.0 as i64,
                    i32::from(entry.is_dir),
                    entry.estimate_status.as_flag(),
                    entry.hardlink_count as i64,
                ])?;
            }
        }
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
        {
            let mut upsert_frn = tx.prepare_cached(
                "INSERT OR REPLACE INTO frn_index (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for entry in &batch.upserted_frns {
                upsert_frn.execute(params![
                    batch.volume_id,
                    entry.frn.0 as i64,
                    entry.parent_frn.0 as i64,
                    entry.name,
                    entry.allocated_clusters.0 as i64,
                    i32::from(entry.is_dir),
                    entry.estimate_status.as_flag(),
                    entry.hardlink_count as i64,
                ])?;
            }
        }
        {
            let mut del_frn = tx.prepare_cached("DELETE FROM frn_index WHERE volume_id = ?1 AND frn = ?2")?;
            for frn in &batch.deleted_frns {
                del_frn.execute(params![batch.volume_id, frn.0 as i64])?;
            }
        }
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
        {
            let mut upsert_frn = tx.prepare_cached(
                "INSERT OR REPLACE INTO frn_index (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            )?;
            for entry in updated_frns {
                upsert_frn.execute(params![
                    volume_id,
                    entry.frn.0 as i64,
                    entry.parent_frn.0 as i64,
                    entry.name,
                    entry.allocated_clusters.0 as i64,
                    i32::from(entry.is_dir),
                    entry.hardlink_count as i64,
                ])?;
            }
        }
        {
            let mut del_frn = tx.prepare_cached("DELETE FROM frn_index WHERE volume_id = ?1 AND frn = ?2")?;
            for frn in deleted_frns {
                del_frn.execute(params![volume_id, frn.0 as i64])?;
            }
        }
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
            "SELECT COALESCE(SUM(allocated_clusters), 0) FROM frn_index WHERE volume_id = ?1 AND parent_frn = ?2",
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

    /// Queries per-folder real stored-size trajectories across `bucket_count + 1` time marks at `max_depth`.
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
        let mut grouped: HashMap<String, FolderSeriesDto> = HashMap::new();
        let mut has_estimated = false;
        for row in rows {
            let (ts, dir_frn, path_hint, delta, moved, est_flag, rc_id) = row?;
            if delta == 0 && moved == 0 {
                continue;
            }
            let parent_key = truncate_path_to_depth(&path_hint, depth_limit);
            if parent_key.is_empty() {
                continue;
            }
            let est = EstimateStatus::from_flag(est_flag);
            if est == EstimateStatus::Estimated {
                has_estimated = true;
            }
            let seg_idx = segment_index_for_ts(&point_timestamps, ts);
            let entry = grouped.entry(parent_key.clone()).or_insert_with(|| FolderSeriesDto {
                path: parent_key,
                dir_frn,
                net_delta_bytes: 0,
                moved_bytes: 0,
                current_size_bytes: 0,
                estimate_status: EstimateStatus::Exact,
                root_cause_id: rc_id.clone(),
                bucket_deltas: vec![0i64; segments],
                point_sizes: Vec::new(),
            });
            entry.bucket_deltas[seg_idx] = entry.bucket_deltas[seg_idx].saturating_add(delta);
            entry.net_delta_bytes = entry.net_delta_bytes.saturating_add(delta);
            entry.moved_bytes = entry.moved_bytes.saturating_add(moved);
            if est == EstimateStatus::Estimated {
                entry.estimate_status = EstimateStatus::Estimated;
            }
            if entry.root_cause_id.is_none() && rc_id.is_some() {
                entry.root_cause_id = rc_id;
            }
        }
        let mut series: Vec<FolderSeriesDto> = grouped
            .into_values()
            .filter(|s| s.moved_bytes != 0 || s.bucket_deltas.iter().any(|&v| v != 0))
            .collect();
        series.sort_by(|a, b| {
            let act_a: u64 = a.bucket_deltas.iter().map(|d| d.unsigned_abs()).sum();
            let act_b: u64 = b.bucket_deltas.iter().map(|d| d.unsigned_abs()).sum();
            act_b.cmp(&act_a).then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
        });
        series.truncate(24);
        let mut post_deltas: HashMap<String, i128> = HashMap::new();
        if !series.is_empty() {
            let mut post_stmt = self.conn.prepare_cached(
                "SELECT path_hint, delta_bytes FROM folder_deltas WHERE volume_id = ?1 AND bucket_ts > ?2",
            )?;
            let post_rows = post_stmt.query_map(params![volume_id, range.end_ts], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for post_row in post_rows {
                let (p_hint, d_bytes) = post_row?;
                if d_bytes != 0 {
                    let p_key = truncate_path_to_depth(&p_hint, depth_limit);
                    if !p_key.is_empty() {
                        *post_deltas.entry(p_key).or_insert(0) += d_bytes as i128;
                    }
                }
            }
        }
        for entry in &mut series {
            let size_now_bytes = match self.find_dir_frn_by_path(volume_id, &drive_letter, &entry.path)? {
                Some(resolved_frn) => {
                    entry.dir_frn = resolved_frn;
                    self.subtree_allocated_clusters(volume_id, resolved_frn)?.saturating_mul(cluster_bytes)
                }
                None => 0,
            };
            let post_adj = *post_deltas.get(&entry.path).unwrap_or(&0);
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
        let (tracked_delta_bytes, hidden_delta_bytes): (i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(tracked_delta_bytes), 0), COALESCE(SUM(hidden_delta_bytes), 0) FROM volume_snapshots WHERE volume_id = ?1 AND ts >= ?2 AND ts <= ?3",
            params![volume_id, range.start_ts, range.end_ts],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut gap_stmt = self.conn.prepare_cached(
            "SELECT ts FROM volume_snapshots WHERE volume_id = ?1 AND ts >= ?2 AND ts <= ?3 AND sync_kind = 'resync_gap' ORDER BY ts ASC",
        )?;
        let resync_gaps = gap_stmt.query_map(params![volume_id, range.start_ts, range.end_ts], |r| r.get(0))?.collect::<std::result::Result<Vec<i64>, _>>()?;
        Ok(FolderSeriesReport {
            volume_id,
            range,
            max_depth: depth_limit,
            point_timestamps,
            series,
            tracked_delta_bytes,
            hidden_delta_bytes,
            resync_gaps,
            has_estimated,
        })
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

    /// Lists immediate child entries beneath a directory FRN.
    pub fn list_children(&self, volume_id: VolumeId, parent_frn: Frn) -> Result<Vec<FrnEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM frn_index WHERE volume_id = ?1 AND parent_frn = ?2",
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

    /// Resolves a normalized directory path (e.g. "C:\\Users\\Dev") to its directory FRN.
    pub fn find_dir_frn_by_path(&self, volume_id: VolumeId, drive_letter: &str, target_path: &str) -> Result<Option<Frn>> {
        let norm_drive = normalize_drive_letter(drive_letter);
        let norm_target = crate::path_filter::normalize_windows_path(target_path);
        let Some(root_frn) = self.find_root_frn(volume_id)? else { return Ok(None); };
        let stripped = norm_target
            .strip_prefix(&norm_drive)
            .or_else(|| norm_target.strip_prefix(&norm_drive.to_ascii_lowercase()))
            .unwrap_or(&norm_target)
            .trim_matches('\\');
        if stripped.is_empty() {
            return Ok(Some(root_frn));
        }
        let mut current = root_frn;
        for segment in stripped.split('\\').filter(|s| !s.is_empty()) {
            let children = self.list_children(volume_id, current)?;
            let found = children.into_iter().find(|c| c.is_dir && c.name.eq_ignore_ascii_case(segment));
            let Some(next) = found else { return Ok(None); };
            current = next.frn;
        }
        Ok(Some(current))
    }

    fn find_root_frn(&self, volume_id: VolumeId) -> Result<Option<Frn>> {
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

    /// Sums allocated clusters across an entire directory subtree via indexed recursive SQLite CTE.
    pub fn subtree_allocated_clusters(&self, volume_id: VolumeId, root_dir: Frn) -> Result<u64> {
        let mut stmt = self.conn.prepare_cached(
            "WITH RECURSIVE sub(frn, clusters, is_dir) AS ( \
                 SELECT frn, allocated_clusters, is_dir FROM frn_index WHERE volume_id = ?1 AND parent_frn = ?2 AND frn != ?2 \
                 UNION \
                 SELECT f.frn, f.allocated_clusters, f.is_dir FROM frn_index f \
                 INNER JOIN sub s ON f.volume_id = ?1 AND f.parent_frn = s.frn AND f.frn != s.frn \
                 WHERE s.is_dir = 1 \
             ) \
             SELECT COALESCE(SUM(clusters), 0) FROM sub",
        )?;
        let clusters: i64 = stmt.query_row(params![volume_id, root_dir.0 as i64], |r| r.get(0))?;
        Ok(clusters.max(0) as u64)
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
