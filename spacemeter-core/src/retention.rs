use crate::error::Result;
use crate::storage::Storage;
use rusqlite::{params, Transaction};
use serde::{Deserialize, Serialize};

/// Single source of truth for tiered history rollup windows and DB size ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub tier0_retention_secs: i64,
    pub tier1_retention_secs: i64,
    pub tier2_retention_secs: i64,
    pub tier1_bucket_secs: i64,
    pub tier2_bucket_secs: i64,
    pub notable_file_threshold_bytes: u64,
    pub max_db_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            tier0_retention_secs: 86_400,
            tier1_retention_secs: 7 * 86_400,
            tier2_retention_secs: 90 * 86_400,
            tier1_bucket_secs: 3600,
            tier2_bucket_secs: 86_400,
            notable_file_threshold_bytes: 1_048_576,
            max_db_bytes: 150 * 1024 * 1024,
        }
    }
}

/// Summary of rows rolled up, pruned, and disk space reclaimed during retention.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionReport {
    pub tier0_rolled_rows: usize,
    pub tier1_rolled_rows: usize,
    pub expired_folder_rows: usize,
    pub pruned_file_events: usize,
    pub rolled_snapshots: usize,
    pub cap_pruned_rows: usize,
    pub db_size_before: u64,
    pub db_size_after: u64,
}

/// Executes tiered rollup (10m -> 1h -> 1d), expiry pruning, and hard DB size cap enforcement.
pub fn apply_retention(storage: &mut Storage, now_ts: i64, policy: &RetentionPolicy) -> Result<RetentionReport> {
    let db_size_before = storage.db_size_bytes()?;
    let tier0_cutoff = now_ts - policy.tier0_retention_secs;
    let tier1_cutoff = now_ts - policy.tier1_retention_secs;
    let tier2_cutoff = now_ts - policy.tier2_retention_secs;
    let (tier0_rolled, tier1_rolled, expired_folders, pruned_files, rolled_snaps) = {
        let tx = storage.conn_mut().transaction()?;
        let t0 = rollup_folder_tier(&tx, 0, 1, tier0_cutoff, policy.tier1_bucket_secs)?;
        let t1 = rollup_folder_tier(&tx, 1, 2, tier1_cutoff, policy.tier2_bucket_secs)?;
        let exp_f = tx.execute("DELETE FROM folder_deltas WHERE bucket_ts < ?1", params![tier2_cutoff])?;
        let pr_files = tx.execute(
            "DELETE FROM file_events WHERE bucket_ts < ?1 OR (bucket_ts < ?2 AND ABS(delta_bytes) < ?3)",
            params![tier2_cutoff, tier0_cutoff, policy.notable_file_threshold_bytes as i64],
        )?;
        let rs1 = rollup_snapshots_window(&tx, tier1_cutoff, tier0_cutoff, policy.tier1_bucket_secs)?;
        let rs2 = rollup_snapshots_window(&tx, tier2_cutoff, tier1_cutoff, policy.tier2_bucket_secs)?;
        let _ = tx.execute(
            "DELETE FROM volume_snapshots WHERE ts < ?1 AND id NOT IN (SELECT MAX(id) FROM volume_snapshots GROUP BY volume_id)",
            params![tier2_cutoff],
        )?;
        tx.commit()?;
        (t0, t1, exp_f, pr_files, rs1 + rs2)
    };
    reclaim_free_pages(storage, false)?;
    let mut cap_pruned_rows = 0usize;
    if storage.db_path().is_some() {
        while exceeds_history_cap(storage, policy)? {
            let deleted = prune_oldest_history_chunk(storage)?;
            if deleted == 0 {
                break;
            }
            cap_pruned_rows += deleted;
            reclaim_free_pages(storage, false)?;
        }
        if cap_pruned_rows > 0 && exceeds_history_cap(storage, policy)? {
            reclaim_free_pages(storage, true)?;
        }
    }
    let db_size_after = storage.db_size_bytes()?;
    Ok(RetentionReport {
        tier0_rolled_rows: tier0_rolled,
        tier1_rolled_rows: tier1_rolled,
        expired_folder_rows: expired_folders,
        pruned_file_events: pruned_files,
        rolled_snapshots: rolled_snaps,
        cap_pruned_rows,
        db_size_before,
        db_size_after,
    })
}

struct RolledFolderRow {
    volume_id: i64,
    bucket_ts: i64,
    dir_frn: i64,
    path_hint: String,
    delta_bytes: i64,
    moved_bytes: i64,
    is_estimated: i32,
    root_cause_id: Option<String>,
}

fn rollup_folder_tier(tx: &Transaction<'_>, src_tier: i64, dst_tier: i64, cutoff_ts: i64, bucket_secs: i64) -> Result<usize> {
    let bucket_span = bucket_secs.max(1);
    let src_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM folder_deltas WHERE tier = ?1 AND bucket_ts < ?2",
        params![src_tier, cutoff_ts],
        |r| r.get(0),
    )?;
    if src_count == 0 {
        return Ok(0);
    }
    let rows: Vec<RolledFolderRow> = {
        let mut stmt = tx.prepare(
            "SELECT volume_id, (bucket_ts / ?1) * ?1 AS bkt, dir_frn, MAX(path_hint), SUM(delta_bytes), SUM(moved_bytes), MAX(is_estimated), MAX(root_cause_id) \
             FROM folder_deltas \
             WHERE (tier = ?2 AND bucket_ts < ?3) \
                OR (tier = ?4 AND bucket_ts IN (SELECT DISTINCT (bucket_ts / ?1) * ?1 FROM folder_deltas WHERE tier = ?2 AND bucket_ts < ?3)) \
             GROUP BY volume_id, bkt, dir_frn",
        )?;
        let mapped = stmt.query_map(params![bucket_span, src_tier, cutoff_ts, dst_tier], |r| {
            Ok(RolledFolderRow {
                volume_id: r.get(0)?,
                bucket_ts: r.get(1)?,
                dir_frn: r.get(2)?,
                path_hint: r.get(3)?,
                delta_bytes: r.get(4)?,
                moved_bytes: r.get(5)?,
                is_estimated: r.get(6)?,
                root_cause_id: r.get(7)?,
            })
        })?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    tx.execute(
        "DELETE FROM folder_deltas \
         WHERE (tier = ?1 AND bucket_ts < ?2) \
            OR (tier = ?3 AND bucket_ts IN (SELECT DISTINCT (bucket_ts / ?4) * ?4 FROM folder_deltas WHERE tier = ?1 AND bucket_ts < ?2))",
        params![src_tier, cutoff_ts, dst_tier, bucket_span],
    )?;
    {
        let mut ins = tx.prepare_cached(
            "INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_hint, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for row in rows {
            if row.delta_bytes == 0 && row.moved_bytes == 0 {
                continue;
            }
            ins.execute(params![row.volume_id, row.bucket_ts, dst_tier, row.dir_frn, row.path_hint, row.delta_bytes, row.moved_bytes, row.is_estimated, row.root_cause_id])?;
        }
    }
    Ok(src_count as usize)
}

fn rollup_snapshots_window(tx: &Transaction<'_>, start_ts: i64, end_ts: i64, bucket_secs: i64) -> Result<usize> {
    let bucket_span = bucket_secs.max(1);
    let candidates: Vec<(i64, i64, i64, i64, i64, i64, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT volume_id, (ts / ?1) * ?1 AS bkt, MAX(total_bytes), MIN(free_bytes), SUM(tracked_delta_bytes), SUM(hidden_delta_bytes), COUNT(*) \
             FROM volume_snapshots \
             WHERE ts >= ?2 AND ts < ?3 AND sync_kind != 'resync_gap' \
             GROUP BY volume_id, bkt \
             HAVING COUNT(*) > 1",
        )?;
        let mapped = stmt.query_map(params![bucket_span, start_ts, end_ts], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if candidates.is_empty() {
        return Ok(0);
    }
    let mut rolled = 0usize;
    let mut del = tx.prepare_cached(
        "DELETE FROM volume_snapshots WHERE volume_id = ?1 AND (ts / ?2) * ?2 = ?3 AND ts >= ?4 AND ts < ?5 AND sync_kind != 'resync_gap'",
    )?;
    let mut ins = tx.prepare_cached(
        "INSERT INTO volume_snapshots (volume_id, ts, total_bytes, free_bytes, tracked_delta_bytes, hidden_delta_bytes, sync_kind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'scheduled')",
    )?;
    for (vol_id, bkt, total_bytes, free_bytes, tracked, hidden, count) in candidates {
        del.execute(params![vol_id, bucket_span, bkt, start_ts, end_ts])?;
        ins.execute(params![vol_id, bkt, total_bytes, free_bytes, tracked, hidden])?;
        rolled += (count as usize).saturating_sub(1);
    }
    Ok(rolled)
}

fn prune_oldest_history_chunk(storage: &mut Storage) -> Result<usize> {
    let tx = storage.conn_mut().transaction()?;
    let deleted_files = tx.execute(
        "DELETE FROM file_events WHERE id IN (SELECT id FROM file_events ORDER BY bucket_ts ASC, id ASC LIMIT (SELECT MAX(200, COUNT(*) / 5) FROM file_events))",
        [],
    )?;
    let deleted = if deleted_files > 0 {
        deleted_files
    } else {
        let deleted_folders = tx.execute(
            "DELETE FROM folder_deltas WHERE id IN (SELECT id FROM folder_deltas ORDER BY tier DESC, bucket_ts ASC, id ASC LIMIT (SELECT MAX(500, COUNT(*) / 5) FROM folder_deltas))",
            [],
        )?;
        let deleted_snaps = tx.execute(
            "DELETE FROM volume_snapshots WHERE id IN (SELECT id FROM volume_snapshots WHERE id NOT IN (SELECT MAX(id) FROM volume_snapshots GROUP BY volume_id) ORDER BY ts ASC, id ASC LIMIT (SELECT MAX(200, COUNT(*) / 5) FROM volume_snapshots))",
            [],
        )?;
        deleted_folders + deleted_snaps
    };
    tx.commit()?;
    Ok(deleted)
}

fn exceeds_history_cap(storage: &Storage, policy: &RetentionPolicy) -> Result<bool> {
    if storage.db_size_bytes()? <= policy.max_db_bytes {
        return Ok(false);
    }
    if !storage.has_frn_baseline()? {
        return Ok(true);
    }
    Ok(storage.history_bytes_estimate()? > policy.max_db_bytes)
}

fn reclaim_free_pages(storage: &mut Storage, hard_compact: bool) -> Result<()> {
    let conn = storage.conn_mut();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA incremental_vacuum;")?;
    if hard_compact {
        conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    Ok(())
}
