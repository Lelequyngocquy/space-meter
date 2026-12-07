use crate::error::Result;
use crate::frn_store;
use crate::history_store;
use crate::packed_history::{PackedHistoryBlock, PackedHistoryRow};
use crate::storage::Storage;
use rusqlite::{params, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const TIER2_BLOCK_WINDOW_SECS: i64 = 7 * 86_400;
pub const TIER3_BLOCK_WINDOW_SECS: i64 = 30 * 86_400;

/// Single source of truth for 4-tier 365-day history rollup windows and DB size ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub tier0_retention_secs: i64,
    pub tier1_retention_secs: i64,
    pub tier2_retention_secs: i64,
    pub tier3_retention_secs: i64,
    pub tier1_bucket_secs: i64,
    pub tier2_bucket_secs: i64,
    pub tier3_bucket_secs: i64,
    pub notable_file_threshold_bytes: u64,
    pub tier2_file_threshold_bytes: u64,
    pub tier3_file_threshold_bytes: u64,
    pub max_db_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            tier0_retention_secs: 86_400,
            tier1_retention_secs: 7 * 86_400,
            tier2_retention_secs: 30 * 86_400,
            tier3_retention_secs: 365 * 86_400,
            tier1_bucket_secs: 3600,
            tier2_bucket_secs: 86_400,
            tier3_bucket_secs: 86_400,
            notable_file_threshold_bytes: 1_048_576,
            tier2_file_threshold_bytes: 10 * 1_048_576,
            tier3_file_threshold_bytes: 50 * 1_048_576,
            max_db_bytes: 150 * 1024 * 1024,
        }
    }
}

/// Summary of rows flushed, rolled up, packed, expired, and disk space reclaimed during retention.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionReport {
    pub tier0_rolled_rows: usize,
    pub tier1_rolled_rows: usize,
    pub tier2_packed_blocks: usize,
    pub tier3_packed_blocks: usize,
    pub expired_folder_rows: usize,
    pub pruned_file_events: usize,
    pub pruned_path_dict: usize,
    pub flushed_hot_frns: usize,
    pub rolled_snapshots: usize,
    pub cap_pruned_rows: usize,
    pub db_size_before: u64,
    pub db_size_after: u64,
}

/// Executes hot-buffer flush, 4-tier rollup (15m -> 1h -> 1d packed blocks), 365d expiry, path_dict GC, and hard DB cap.
pub fn apply_retention(storage: &mut Storage, now_ts: i64, policy: &RetentionPolicy) -> Result<RetentionReport> {
    let db_size_before = storage.db_size_bytes()?;
    let tier0_cutoff = now_ts - policy.tier0_retention_secs;
    let tier1_cutoff = now_ts - policy.tier1_retention_secs;
    let tier2_cutoff = now_ts - policy.tier2_retention_secs;
    let tier3_cutoff = now_ts - policy.tier3_retention_secs;
    let (flushed_hot, t0, t1, t2_blocks, t3_blocks, expired_folders, pruned_files, pruned_paths, rolled_snaps) = {
        let tx = storage.conn_mut().transaction()?;
        let flushed = frn_store::flush_hot_buffer_tx(&tx, None, false, None)?;
        let vol_clusters = load_volume_cluster_sizes(&tx)?;
        let exp_hot = tx.execute("DELETE FROM folder_deltas WHERE bucket_ts < ?1", params![tier3_cutoff])?;
        let t0 = rollup_folder_tier_in_table(&tx, 0, 1, tier0_cutoff, policy.tier1_bucket_secs)?;
        let (t1, packed_t2_a, packed_t3_a) = pack_old_folder_deltas_tx(
            &tx,
            &vol_clusters,
            tier1_cutoff,
            tier2_cutoff,
            tier3_cutoff,
            policy.tier2_bucket_secs,
            policy.tier3_bucket_secs,
        )?;
        let packed_t3_b = promote_tier2_blocks_to_tier3_tx(&tx, &vol_clusters, tier2_cutoff, tier3_cutoff, policy.tier3_bucket_secs)?;
        let exp_packed = expire_packed_blocks_tx(&tx, &vol_clusters, tier3_cutoff)?;
        let pr_files = tx.execute(
            "DELETE FROM file_events WHERE bucket_ts < ?1 \
             OR (bucket_ts < ?2 AND ABS(delta_bytes) < ?3) \
             OR (bucket_ts < ?4 AND ABS(delta_bytes) < ?5) \
             OR (bucket_ts < ?6 AND ABS(delta_bytes) < ?7 AND NOT (event_kind = 'delete' AND delta_bytes = 0 AND is_estimated = 1))",
            params![
                tier3_cutoff,
                tier2_cutoff,
                policy.tier3_file_threshold_bytes as i64,
                tier1_cutoff,
                policy.tier2_file_threshold_bytes as i64,
                tier0_cutoff,
                policy.notable_file_threshold_bytes as i64,
            ],
        )?;
        let rs1 = rollup_snapshots_window(&tx, tier1_cutoff, tier0_cutoff, policy.tier1_bucket_secs)?;
        let rs2 = rollup_snapshots_window(&tx, tier3_cutoff, tier1_cutoff, policy.tier2_bucket_secs)?;
        let _ = tx.execute(
            "DELETE FROM volume_snapshots WHERE ts < ?1 AND id NOT IN (SELECT MAX(id) FROM volume_snapshots GROUP BY volume_id)",
            params![tier3_cutoff],
        )?;
        let pr_paths = tx.execute("DELETE FROM path_dict WHERE last_seen_ts < ?1", params![tier3_cutoff])?;
        tx.commit()?;
        (flushed, t0, t1, packed_t2_a, packed_t3_a + packed_t3_b, exp_hot + exp_packed, pr_files, pr_paths, rs1 + rs2)
    };
    storage.clear_chunk_cache();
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
        tier0_rolled_rows: t0,
        tier1_rolled_rows: t1,
        tier2_packed_blocks: t2_blocks,
        tier3_packed_blocks: t3_blocks,
        expired_folder_rows: expired_folders,
        pruned_file_events: pruned_files,
        pruned_path_dict: pruned_paths,
        flushed_hot_frns: flushed_hot,
        rolled_snapshots: rolled_snaps,
        cap_pruned_rows,
        db_size_before,
        db_size_after,
    })
}

fn load_volume_cluster_sizes(tx: &Transaction<'_>) -> Result<HashMap<i64, u32>> {
    let mut stmt = tx.prepare("SELECT volume_id, cluster_size FROM volumes")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(512) as u32)))?;
    let mut map = HashMap::new();
    for row in rows {
        let (vid, cs) = row?;
        map.insert(vid, cs);
    }
    Ok(map)
}

struct RolledFolderRow {
    volume_id: i64,
    bucket_ts: i64,
    dir_frn: i64,
    path_id: i64,
    delta_bytes: i64,
    moved_bytes: i64,
    is_estimated: i32,
    root_cause_id: Option<String>,
}

fn rollup_folder_tier_in_table(tx: &Transaction<'_>, src_tier: i64, dst_tier: i64, cutoff_ts: i64, bucket_secs: i64) -> Result<usize> {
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
            "SELECT volume_id, (bucket_ts / ?1) * ?1 AS bkt, dir_frn, MAX(path_id), SUM(delta_bytes), SUM(moved_bytes), MAX(is_estimated), MAX(root_cause_id) \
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
                path_id: r.get(3)?,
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
            "INSERT INTO folder_deltas (volume_id, bucket_ts, tier, dir_frn, path_id, delta_bytes, moved_bytes, is_estimated, root_cause_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for row in rows {
            if row.delta_bytes == 0 && row.moved_bytes == 0 {
                continue;
            }
            ins.execute(params![row.volume_id, row.bucket_ts, dst_tier, row.dir_frn, row.path_id, row.delta_bytes, row.moved_bytes, row.is_estimated, row.root_cause_id])?;
        }
    }
    Ok(src_count as usize)
}

fn pack_old_folder_deltas_tx(
    tx: &Transaction<'_>,
    vol_clusters: &HashMap<i64, u32>,
    tier1_cutoff: i64,
    tier2_cutoff: i64,
    tier3_cutoff: i64,
    tier2_bucket_secs: i64,
    tier3_bucket_secs: i64,
) -> Result<(usize, usize, usize)> {
    let raw_count: i64 = tx.query_row("SELECT COUNT(*) FROM folder_deltas WHERE bucket_ts < ?1", params![tier1_cutoff], |r| r.get(0))?;
    if raw_count == 0 {
        return Ok((0, 0, 0));
    }
    let t2_span = tier2_bucket_secs.max(1);
    let t3_span = tier3_bucket_secs.max(1);
    let mut tier2_by_vol: HashMap<i64, Vec<PackedHistoryRow>> = HashMap::new();
    let mut tier3_by_vol: HashMap<i64, Vec<PackedHistoryRow>> = HashMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT volume_id, bucket_ts, dir_frn, path_id, delta_bytes, moved_bytes, is_estimated, root_cause_id \
             FROM folder_deltas WHERE bucket_ts < ?1",
        )?;
        let rows = stmt.query_map(params![tier1_cutoff], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)? as u64,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i32>(6)? != 0,
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        for row_res in rows {
            let (vid, ts, dir_frn, path_id, delta_bytes, moved_bytes, is_estimated, root_cause_id) = row_res?;
            if ts < tier3_cutoff {
                continue;
            }
            if ts >= tier2_cutoff {
                let bkt = (ts / t2_span) * t2_span;
                tier2_by_vol.entry(vid).or_default().push(PackedHistoryRow { bucket_ts: bkt, path_id, dir_frn, delta_bytes, moved_bytes, is_estimated, root_cause_id });
            } else {
                let bkt = (ts / t3_span) * t3_span;
                tier3_by_vol.entry(vid).or_default().push(PackedHistoryRow { bucket_ts: bkt, path_id, dir_frn, delta_bytes, moved_bytes, is_estimated, root_cause_id });
            }
        }
    }
    tx.execute("DELETE FROM folder_deltas WHERE bucket_ts < ?1", params![tier1_cutoff])?;
    let mut t2_blocks = 0usize;
    for (vid, rows) in tier2_by_vol {
        let cs = vol_clusters.get(&vid).copied().unwrap_or(4096);
        t2_blocks += history_store::upsert_packed_block_rows_tx(tx, vid, 2, TIER2_BLOCK_WINDOW_SECS, cs, rows)?;
    }
    let mut t3_blocks = 0usize;
    for (vid, rows) in tier3_by_vol {
        let cs = vol_clusters.get(&vid).copied().unwrap_or(4096);
        t3_blocks += history_store::upsert_packed_block_rows_tx(tx, vid, 3, TIER3_BLOCK_WINDOW_SECS, cs, rows)?;
    }
    Ok((raw_count as usize, t2_blocks, t3_blocks))
}

fn promote_tier2_blocks_to_tier3_tx(
    tx: &Transaction<'_>,
    vol_clusters: &HashMap<i64, u32>,
    tier2_cutoff: i64,
    tier3_cutoff: i64,
    tier3_bucket_secs: i64,
) -> Result<usize> {
    let candidates: Vec<(i64, i64, Vec<u8>)> = {
        let mut stmt = tx.prepare("SELECT block_id, volume_id, payload FROM history_packed_blocks WHERE tier = 2 AND start_ts < ?1")?;
        let mapped = stmt.query_map(params![tier2_cutoff], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if candidates.is_empty() {
        return Ok(0);
    }
    let t3_span = tier3_bucket_secs.max(1);
    let mut promoted_by_vol: HashMap<i64, Vec<PackedHistoryRow>> = HashMap::new();
    let mut del = tx.prepare_cached("DELETE FROM history_packed_blocks WHERE block_id = ?1")?;
    let mut upd = tx.prepare_cached("UPDATE history_packed_blocks SET start_ts = ?1, end_ts = ?2, has_estimated = ?3, payload = ?4 WHERE block_id = ?5")?;
    for (block_id, vid, blob) in candidates {
        let block = PackedHistoryBlock::decode(&blob)?;
        let mut keep_t2 = Vec::new();
        for mut row in block.rows {
            if row.bucket_ts >= tier2_cutoff {
                keep_t2.push(row);
            } else if row.bucket_ts >= tier3_cutoff {
                row.bucket_ts = (row.bucket_ts / t3_span) * t3_span;
                promoted_by_vol.entry(vid).or_default().push(row);
            }
        }
        if let Some(updated_t2) = PackedHistoryBlock::from_rows(2, keep_t2) {
            let cs = vol_clusters.get(&vid).copied().unwrap_or(4096);
            let new_blob = updated_t2.encode(cs);
            upd.execute(params![updated_t2.start_ts, updated_t2.end_ts, i32::from(updated_t2.has_estimated()), new_blob, block_id])?;
        } else {
            del.execute(params![block_id])?;
        }
    }
    let mut written = 0usize;
    for (vid, rows) in promoted_by_vol {
        let cs = vol_clusters.get(&vid).copied().unwrap_or(4096);
        written += history_store::upsert_packed_block_rows_tx(tx, vid, 3, TIER3_BLOCK_WINDOW_SECS, cs, rows)?;
    }
    Ok(written)
}

fn expire_packed_blocks_tx(tx: &Transaction<'_>, vol_clusters: &HashMap<i64, u32>, tier3_cutoff: i64) -> Result<usize> {
    let candidates: Vec<(i64, i64, u8, i64, Vec<u8>)> = {
        let mut stmt = tx.prepare("SELECT block_id, volume_id, tier, end_ts, payload FROM history_packed_blocks WHERE start_ts < ?1")?;
        let mapped = stmt.query_map(params![tier3_cutoff], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)? as u8, r.get::<_, i64>(3)?, r.get::<_, Vec<u8>>(4)?))
        })?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut expired_rows = 0usize;
    let mut del = tx.prepare_cached("DELETE FROM history_packed_blocks WHERE block_id = ?1")?;
    let mut upd = tx.prepare_cached("UPDATE history_packed_blocks SET start_ts = ?1, end_ts = ?2, has_estimated = ?3, payload = ?4 WHERE block_id = ?5")?;
    for (block_id, vid, tier, end_ts, blob) in candidates {
        let block = PackedHistoryBlock::decode(&blob)?;
        if end_ts < tier3_cutoff {
            expired_rows += block.rows.len();
            del.execute(params![block_id])?;
            continue;
        }
        let orig_len = block.rows.len();
        let kept: Vec<PackedHistoryRow> = block.rows.into_iter().filter(|r| r.bucket_ts >= tier3_cutoff).collect();
        expired_rows += orig_len.saturating_sub(kept.len());
        if let Some(rebuilt) = PackedHistoryBlock::from_rows(tier, kept) {
            let cs = vol_clusters.get(&vid).copied().unwrap_or(4096);
            let new_blob = rebuilt.encode(cs);
            upd.execute(params![rebuilt.start_ts, rebuilt.end_ts, i32::from(rebuilt.has_estimated()), new_blob, block_id])?;
        } else {
            del.execute(params![block_id])?;
        }
    }
    Ok(expired_rows)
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
        let deleted_blocks = tx.execute(
            "DELETE FROM history_packed_blocks WHERE block_id IN (SELECT block_id FROM history_packed_blocks ORDER BY tier DESC, end_ts ASC, block_id ASC LIMIT (SELECT MAX(2, COUNT(*) / 5) FROM history_packed_blocks))",
            [],
        )?;
        let deleted_folders = if deleted_blocks > 0 {
            0
        } else {
            tx.execute(
                "DELETE FROM folder_deltas WHERE id IN (SELECT id FROM folder_deltas ORDER BY tier DESC, bucket_ts ASC, id ASC LIMIT (SELECT MAX(500, COUNT(*) / 5) FROM folder_deltas))",
                [],
            )?
        };
        let deleted_snaps = tx.execute(
            "DELETE FROM volume_snapshots WHERE id IN (SELECT id FROM volume_snapshots WHERE id NOT IN (SELECT MAX(id) FROM volume_snapshots GROUP BY volume_id) ORDER BY ts ASC, id ASC LIMIT (SELECT MAX(200, COUNT(*) / 5) FROM volume_snapshots))",
            [],
        )?;
        if deleted_blocks > 0 || deleted_folders > 0 {
            let _ = history_store::prune_unreferenced_path_dict_tx(&tx)?;
        }
        deleted_blocks + deleted_folders + deleted_snaps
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
