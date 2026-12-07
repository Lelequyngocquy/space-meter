use crate::error::Result;
use crate::model::{Frn, VolumeId};
use crate::packed_history::{PackedHistoryBlock, PackedHistoryRow};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::{HashMap, HashSet};

/// SQL DDL for `path_dict` and `history_packed_blocks` introduced in Schema v9.
pub const HISTORY_V9_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS path_dict (
    path_id      INTEGER PRIMARY KEY,
    path_text    TEXT NOT NULL UNIQUE COLLATE NOCASE,
    last_seen_ts INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_path_dict_last_seen ON path_dict(last_seen_ts);

CREATE TABLE IF NOT EXISTS history_packed_blocks (
    block_id      INTEGER PRIMARY KEY,
    volume_id     INTEGER NOT NULL,
    tier          INTEGER NOT NULL,
    start_ts      INTEGER NOT NULL,
    end_ts        INTEGER NOT NULL,
    has_estimated INTEGER NOT NULL DEFAULT 0,
    payload       BLOB    NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_hist_blocks_vol_range
    ON history_packed_blocks(volume_id, start_ts, end_ts);
CREATE INDEX IF NOT EXISTS idx_hist_blocks_est
    ON history_packed_blocks(volume_id)
    WHERE has_estimated = 1;
"#;

/// Unified decoded folder-delta row produced across both `folder_deltas` and `history_packed_blocks`.
#[derive(Debug, Clone)]
pub struct HistoryDeltaRow {
    pub bucket_ts: i64,
    pub tier: i64,
    pub dir_frn: Frn,
    pub path_hint: String,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub is_estimated: i32,
    pub root_cause_id: Option<String>,
}

/// Per-transaction cache batching `path_dict` interning and `last_seen_ts` updates.
#[derive(Default)]
pub struct PathInterner {
    cache: HashMap<String, (i64, i64)>,
}

impl PathInterner {
    /// Interns `path_text` case-insensitively and advances `last_seen_ts` to at least `ts`.
    pub fn intern_tx(&mut self, tx: &Transaction<'_>, path_text: &str, ts: i64) -> Result<i64> {
        let key = path_text.to_ascii_lowercase();
        if let Some((path_id, seen_ts)) = self.cache.get_mut(&key) {
            if ts > *seen_ts {
                let mut upd = tx.prepare_cached("UPDATE path_dict SET last_seen_ts = MAX(last_seen_ts, ?1) WHERE path_id = ?2")?;
                upd.execute(params![ts, *path_id])?;
                *seen_ts = ts;
            }
            return Ok(*path_id);
        }
        let mut ins = tx.prepare_cached(
            "INSERT INTO path_dict (path_text, last_seen_ts) VALUES (?1, ?2) \
             ON CONFLICT(path_text) DO UPDATE SET last_seen_ts = MAX(last_seen_ts, excluded.last_seen_ts) \
             RETURNING path_id",
        )?;
        let path_id: i64 = ins.query_row(params![path_text, ts], |r| r.get(0))?;
        self.cache.insert(key, (path_id, ts));
        Ok(path_id)
    }
}

/// Per-query cache resolving `path_id` values from `path_dict` without redundant SQL hits.
#[derive(Default)]
pub struct PathResolver {
    cache: HashMap<i64, String>,
}

impl PathResolver {
    /// Resolves `path_id` to its canonical `path_text` string (empty string if missing).
    pub fn resolve(&mut self, conn: &Connection, path_id: i64) -> Result<String> {
        if let Some(existing) = self.cache.get(&path_id) {
            return Ok(existing.clone());
        }
        let mut stmt = conn.prepare_cached("SELECT path_text FROM path_dict WHERE path_id = ?1")?;
        let text = stmt.query_row(params![path_id], |r| r.get::<_, String>(0)).optional()?.unwrap_or_default();
        self.cache.insert(path_id, text.clone());
        Ok(text)
    }
}

/// Returns true if any packed history block overlaps `[start_ts, end_ts]` for `volume_id`.
pub fn has_overlapping_packed_blocks(conn: &Connection, volume_id: VolumeId, start_ts: i64, end_ts: i64) -> Result<bool> {
    let mut stmt = conn.prepare_cached(
        "SELECT 1 FROM history_packed_blocks WHERE volume_id = ?1 AND start_ts <= ?2 AND end_ts >= ?3 LIMIT 1",
    )?;
    Ok(stmt.query_row(params![volume_id, end_ts, start_ts], |r| r.get::<_, i64>(0)).optional()?.is_some())
}

/// Decodes overlapping `history_packed_blocks` rows within `[min_ts, max_ts]` or `(min_ts, +inf)`.
pub fn collect_packed_rows_in_range(
    conn: &Connection,
    volume_id: VolumeId,
    min_ts: i64,
    min_exclusive: bool,
    max_ts: Option<i64>,
) -> Result<Vec<HistoryDeltaRow>> {
    let payloads: Vec<Vec<u8>> = match max_ts {
        Some(hi) => {
            let mut stmt = conn.prepare_cached(
                "SELECT payload FROM history_packed_blocks WHERE volume_id = ?1 AND start_ts <= ?2 AND end_ts >= ?3 ORDER BY start_ts ASC, block_id ASC",
            )?;
            let mapped = stmt.query_map(params![volume_id, hi, min_ts], |r| r.get::<_, Vec<u8>>(0))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        }
        None => {
            let mut stmt = conn.prepare_cached(
                "SELECT payload FROM history_packed_blocks WHERE volume_id = ?1 AND end_ts > ?2 ORDER BY start_ts ASC, block_id ASC",
            )?;
            let mapped = stmt.query_map(params![volume_id, min_ts], |r| r.get::<_, Vec<u8>>(0))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        }
    };
    if payloads.is_empty() {
        return Ok(Vec::new());
    }
    let mut resolver = PathResolver::default();
    let mut out = Vec::new();
    for blob in payloads {
        let block = PackedHistoryBlock::decode(&blob)?;
        for row in block.rows {
            let ge_ok = if min_exclusive { row.bucket_ts > min_ts } else { row.bucket_ts >= min_ts };
            let le_ok = max_ts.is_none_or(|hi| row.bucket_ts <= hi);
            if !ge_ok || !le_ok {
                continue;
            }
            let path_hint = resolver.resolve(conn, row.path_id)?;
            out.push(HistoryDeltaRow {
                bucket_ts: row.bucket_ts,
                tier: block.tier as i64,
                dir_frn: Frn(row.dir_frn),
                path_hint,
                delta_bytes: row.delta_bytes,
                moved_bytes: row.moved_bytes,
                is_estimated: i32::from(row.is_estimated),
                root_cause_id: row.root_cause_id,
            });
        }
    }
    Ok(out)
}

/// Clears `is_estimated` bits inside packed history blocks on or after `min_ts` (`bucket_ts >= min_ts`).
pub fn clear_packed_estimated_tx(
    tx: &Transaction<'_>,
    volume_id: VolumeId,
    allowed_dirs: Option<&HashSet<u64>>,
    min_ts: i64,
    cluster_size: u32,
) -> Result<()> {
    let blocks: Vec<(i64, Vec<u8>)> = {
        let mut stmt = tx.prepare_cached("SELECT block_id, payload FROM history_packed_blocks WHERE volume_id = ?1 AND has_estimated = 1 AND end_ts >= ?2")?;
        let mapped = stmt.query_map(params![volume_id, min_ts], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if blocks.is_empty() {
        return Ok(());
    }
    let mut upd = tx.prepare_cached("UPDATE history_packed_blocks SET has_estimated = ?1, payload = ?2 WHERE block_id = ?3")?;
    for (block_id, blob) in blocks {
        let (new_blob, changed, still_est) = PackedHistoryBlock::clear_estimated_since_in_blob(&blob, allowed_dirs, min_ts, cluster_size)?;
        if changed {
            upd.execute(params![i32::from(still_est), new_blob, block_id])?;
        }
    }
    Ok(())
}

/// Searches packed history blocks for historical `dir_frn` entries matching `canonical_parent`.
pub fn find_dir_frns_by_path_in_blocks(conn: &Connection, volume_id: VolumeId, canonical_parent: &str, out: &mut Vec<Frn>) -> Result<()> {
    let path_id: Option<i64> = conn
        .query_row("SELECT path_id FROM path_dict WHERE path_text = ?1 COLLATE NOCASE LIMIT 1", params![canonical_parent], |r| r.get(0))
        .optional()?;
    let Some(pid) = path_id else { return Ok(()); };
    let mut stmt = conn.prepare_cached("SELECT payload FROM history_packed_blocks WHERE volume_id = ?1 ORDER BY end_ts DESC")?;
    let rows = stmt.query_map(params![volume_id], |r| r.get::<_, Vec<u8>>(0))?;
    for blob_res in rows {
        let block = PackedHistoryBlock::decode(&blob_res?)?;
        for row in block.rows {
            if row.path_id == pid {
                let f = Frn(row.dir_frn);
                if !out.contains(&f) {
                    out.push(f);
                    if out.len() >= 16 {
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Finds the newest non-root `path_text` recorded for `dir_frn` inside `history_packed_blocks`.
pub fn find_last_known_path_in_blocks(conn: &Connection, volume_id: VolumeId, dir_frn: Frn, drive_root: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare_cached("SELECT payload FROM history_packed_blocks WHERE volume_id = ?1 ORDER BY end_ts DESC")?;
    let rows = stmt.query_map(params![volume_id], |r| r.get::<_, Vec<u8>>(0))?;
    let mut resolver = PathResolver::default();
    let mut best: Option<(i64, String)> = None;
    for blob_res in rows {
        let block = PackedHistoryBlock::decode(&blob_res?)?;
        for row in block.rows {
            if row.dir_frn != dir_frn.0 {
                continue;
            }
            if best.as_ref().is_some_and(|(ts, _)| row.bucket_ts <= *ts) {
                continue;
            }
            let path = resolver.resolve(conn, row.path_id)?;
            if !path.is_empty() && !path.eq_ignore_ascii_case(drive_root) {
                best = Some((row.bucket_ts, path));
            }
        }
    }
    Ok(best.map(|(_, p)| p))
}

/// Merges and packs `rows` into time-windowed `history_packed_blocks` for `(volume_id, tier)`.
pub fn upsert_packed_block_rows_tx(
    tx: &Transaction<'_>,
    volume_id: VolumeId,
    tier: u8,
    window_secs: i64,
    cluster_size: u32,
    rows: Vec<PackedHistoryRow>,
) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let span = window_secs.max(86_400);
    let mut by_window: HashMap<i64, Vec<PackedHistoryRow>> = HashMap::new();
    for row in rows {
        let win_start = row.bucket_ts.div_euclid(span) * span;
        by_window.entry(win_start).or_default().push(row);
    }
    let mut written = 0usize;
    let mut sel_existing = tx.prepare_cached(
        "SELECT block_id, payload FROM history_packed_blocks WHERE volume_id = ?1 AND tier = ?2 AND start_ts >= ?3 AND end_ts < ?4",
    )?;
    let mut del_block = tx.prepare_cached("DELETE FROM history_packed_blocks WHERE block_id = ?1")?;
    let mut ins_block = tx.prepare_cached(
        "INSERT INTO history_packed_blocks (volume_id, tier, start_ts, end_ts, has_estimated, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for (win_start, mut win_rows) in by_window {
        let win_end = win_start + span;
        let existing: Vec<(i64, Vec<u8>)> = sel_existing
            .query_map(params![volume_id, tier as i64, win_start, win_end], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (block_id, blob) in existing {
            let old_block = PackedHistoryBlock::decode(&blob)?;
            win_rows.extend(old_block.rows);
            del_block.execute(params![block_id])?;
        }
        if let Some(block) = PackedHistoryBlock::from_rows(tier, win_rows) {
            let has_est = i32::from(block.has_estimated());
            let blob = block.encode(cluster_size);
            ins_block.execute(params![volume_id, tier as i64, block.start_ts, block.end_ts, has_est, blob])?;
            written += 1;
        }
    }
    Ok(written)
}

/// Collects every `path_id` currently referenced by `folder_deltas` or `history_packed_blocks` for emergency cap GC.
pub fn prune_unreferenced_path_dict_tx(tx: &Transaction<'_>) -> Result<usize> {
    let has_blocks: bool = tx
        .query_row("SELECT EXISTS(SELECT 1 FROM history_packed_blocks LIMIT 1)", [], |r| r.get::<_, i64>(0))?
        != 0;
    if !has_blocks {
        return Ok(tx.execute("DELETE FROM path_dict WHERE path_id NOT IN (SELECT DISTINCT path_id FROM folder_deltas)", [])?);
    }
    let mut live: HashSet<i64> = HashSet::new();
    {
        let mut stmt = tx.prepare("SELECT DISTINCT path_id FROM folder_deltas")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        for r in rows {
            live.insert(r?);
        }
    }
    {
        let mut stmt = tx.prepare("SELECT payload FROM history_packed_blocks")?;
        let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        for blob_res in rows {
            let block = PackedHistoryBlock::decode(&blob_res?)?;
            for row in block.rows {
                live.insert(row.path_id);
            }
        }
    }
    let all_ids: Vec<i64> = {
        let mut stmt = tx.prepare("SELECT path_id FROM path_dict")?;
        let mapped = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut del = tx.prepare_cached("DELETE FROM path_dict WHERE path_id = ?1")?;
    let mut removed = 0usize;
    for pid in all_ids {
        if !live.contains(&pid) {
            removed += del.execute(params![pid])?;
        }
    }
    Ok(removed)
}

/// Migrates legacy `folder_deltas(path_hint TEXT)` to `path_dict` + `folder_deltas(path_id INTEGER)`.
pub fn migrate_folder_deltas_v8_to_v9_tx(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(HISTORY_V9_TABLES_SQL)?;
    let has_path_id: bool = {
        let mut stmt = tx.prepare("PRAGMA table_info(folder_deltas)")?;
        let cols: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.collect::<std::result::Result<Vec<_>, _>>()?;
        cols.iter().any(|c| c == "path_id")
    };
    if has_path_id {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO path_dict (path_text, last_seen_ts) \
         SELECT path_hint, MAX(bucket_ts) FROM folder_deltas GROUP BY path_hint COLLATE NOCASE \
         ON CONFLICT(path_text) DO UPDATE SET last_seen_ts = MAX(last_seen_ts, excluded.last_seen_ts)",
        [],
    )?;
    tx.execute_batch(
        "CREATE TABLE folder_deltas_v9 ( \
             id            INTEGER PRIMARY KEY, \
             volume_id     INTEGER NOT NULL, \
             bucket_ts     INTEGER NOT NULL, \
             tier          INTEGER NOT NULL, \
             dir_frn       INTEGER NOT NULL, \
             path_id       INTEGER NOT NULL, \
             delta_bytes   INTEGER NOT NULL, \
             moved_bytes   INTEGER NOT NULL DEFAULT 0, \
             is_estimated  INTEGER NOT NULL DEFAULT 0, \
             root_cause_id TEXT \
         ); \
         INSERT INTO folder_deltas_v9 (id, volume_id, bucket_ts, tier, dir_frn, path_id, delta_bytes, moved_bytes, is_estimated, root_cause_id) \
         SELECT fd.id, fd.volume_id, fd.bucket_ts, fd.tier, fd.dir_frn, p.path_id, fd.delta_bytes, fd.moved_bytes, fd.is_estimated, fd.root_cause_id \
         FROM folder_deltas fd \
         JOIN path_dict p ON p.path_text = fd.path_hint COLLATE NOCASE; \
         DROP TABLE folder_deltas; \
         ALTER TABLE folder_deltas_v9 RENAME TO folder_deltas; \
         CREATE INDEX IF NOT EXISTS idx_folder_deltas_vol_ts ON folder_deltas(volume_id, bucket_ts, tier); \
         CREATE INDEX IF NOT EXISTS idx_folder_deltas_est ON folder_deltas(volume_id, dir_frn) WHERE is_estimated = 1; \
         CREATE INDEX IF NOT EXISTS idx_folder_deltas_dir ON folder_deltas(volume_id, dir_frn, id);",
    )?;
    Ok(())
}
