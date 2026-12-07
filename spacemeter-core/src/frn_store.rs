use crate::engine::coalesce::is_watched_long_lived_file;
use crate::error::Result;
use crate::model::{ClusterCount, EstimateStatus, Frn, FrnEntry, VolumeId};
use crate::packed_frn::{
    frn_chunk_id, PackedFrnChunk, PackedFrnRecord, HARDLINK_OVERFLOW_SENTINEL, MAX_INLINE_HARDLINKS,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::{HashMap, HashSet};

/// Flushes exact and tombstone hot-buffer rows into `frn_chunks` once this count is reached.
pub const HOT_BUFFER_FLUSH_THRESHOLD: usize = 2_000;
/// Safety ceiling for keeping unconfirmed estimated rows in `frn_hot_buffer` before spilling to chunks.
pub const HOT_BUFFER_ESTIMATED_FLUSH_CAP: usize = 50_000;
/// Default number of decoded chunks retained ephemerally during a sync cycle.
pub const CHUNK_CACHE_CAPACITY: usize = 32;

/// SQL DDL creating only the Schema v9 hybrid FRN tables (indexes are created after bulk migration).
const FRN_V9_TABLES_ONLY_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS named_frns (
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

CREATE TABLE IF NOT EXISTS frn_hot_buffer (
    volume_id          INTEGER NOT NULL,
    frn                INTEGER NOT NULL,
    parent_frn         INTEGER NOT NULL,
    allocated_clusters INTEGER NOT NULL,
    is_estimated       INTEGER NOT NULL DEFAULT 0,
    hardlink_count     INTEGER NOT NULL DEFAULT 1,
    is_deleted         INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (volume_id, frn)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS frn_chunks (
    volume_id       INTEGER NOT NULL,
    chunk_id        INTEGER NOT NULL,
    codec           INTEGER NOT NULL,
    active_count    INTEGER NOT NULL,
    estimated_count INTEGER NOT NULL DEFAULT 0,
    payload         BLOB    NOT NULL,
    PRIMARY KEY (volume_id, chunk_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS frn_extra_links (
    volume_id      INTEGER NOT NULL,
    frn            INTEGER NOT NULL,
    hardlink_count INTEGER NOT NULL,
    PRIMARY KEY (volume_id, frn)
) WITHOUT ROWID;
"#;

/// SQL DDL creating the secondary partial indexes for the Schema v9 hybrid FRN tables.
const FRN_V9_INDEXES_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_named_frns_dir_lookup
    ON named_frns(volume_id, parent_frn, name COLLATE NOCASE)
    WHERE is_dir = 1;
CREATE INDEX IF NOT EXISTS idx_named_frns_est
    ON named_frns(volume_id, frn)
    WHERE is_estimated = 1;
CREATE INDEX IF NOT EXISTS idx_hot_buf_est
    ON frn_hot_buffer(volume_id, frn)
    WHERE is_estimated = 1 AND is_deleted = 0;
CREATE INDEX IF NOT EXISTS idx_frn_chunks_est
    ON frn_chunks(volume_id, chunk_id)
    WHERE estimated_count > 0;
"#;

/// SQL DDL defining the Schema v9 hybrid FRN tables (`named_frns`, `frn_hot_buffer`, `frn_chunks`, `frn_extra_links`).
pub const FRN_V9_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS named_frns (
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

CREATE INDEX IF NOT EXISTS idx_named_frns_dir_lookup
    ON named_frns(volume_id, parent_frn, name COLLATE NOCASE)
    WHERE is_dir = 1;
CREATE INDEX IF NOT EXISTS idx_named_frns_est
    ON named_frns(volume_id, frn)
    WHERE is_estimated = 1;

CREATE TABLE IF NOT EXISTS frn_hot_buffer (
    volume_id          INTEGER NOT NULL,
    frn                INTEGER NOT NULL,
    parent_frn         INTEGER NOT NULL,
    allocated_clusters INTEGER NOT NULL,
    is_estimated       INTEGER NOT NULL DEFAULT 0,
    hardlink_count     INTEGER NOT NULL DEFAULT 1,
    is_deleted         INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (volume_id, frn)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_hot_buf_est
    ON frn_hot_buffer(volume_id, frn)
    WHERE is_estimated = 1 AND is_deleted = 0;

CREATE TABLE IF NOT EXISTS frn_chunks (
    volume_id       INTEGER NOT NULL,
    chunk_id        INTEGER NOT NULL,
    codec           INTEGER NOT NULL,
    active_count    INTEGER NOT NULL,
    estimated_count INTEGER NOT NULL DEFAULT 0,
    payload         BLOB    NOT NULL,
    PRIMARY KEY (volume_id, chunk_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_frn_chunks_est
    ON frn_chunks(volume_id, chunk_id)
    WHERE estimated_count > 0;

CREATE TABLE IF NOT EXISTS frn_extra_links (
    volume_id      INTEGER NOT NULL,
    frn            INTEGER NOT NULL,
    hardlink_count INTEGER NOT NULL,
    PRIMARY KEY (volume_id, frn)
) WITHOUT ROWID;
"#;

/// Indicates which tier of the hybrid FRN store currently owns an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryLoc {
    Named,
    HotBuffer,
    Chunk,
}

/// Minimal pre-mutation metadata needed to update `dir_sizes` and volume counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OldFrnMeta {
    pub parent_frn: u64,
    pub allocated_clusters: i64,
    pub is_dir: bool,
    pub is_estimated: bool,
    pub loc: EntryLoc,
}

/// Bounded ephemeral LRU cache of decoded `PackedFrnChunk` objects used within a sync cycle.
#[derive(Debug, Default)]
pub struct ChunkCache {
    capacity: usize,
    entries: Vec<((VolumeId, i64), PackedFrnChunk)>,
}

impl ChunkCache {
    /// Creates an empty cache capped at `capacity` chunks (`0` disables caching).
    pub fn new(capacity: usize) -> Self {
        Self { capacity, entries: Vec::with_capacity(capacity.min(64)) }
    }

    /// Returns true when caching is enabled.
    pub const fn enabled(&self) -> bool {
        self.capacity > 0
    }

    /// Looks up a cached chunk and promotes it to most-recently-used.
    pub fn get(&mut self, volume_id: VolumeId, chunk_id: i64) -> Option<&PackedFrnChunk> {
        let pos = self.entries.iter().position(|(k, _)| *k == (volume_id, chunk_id))?;
        let last = self.entries.len() - 1;
        if pos != last {
            let item = self.entries.remove(pos);
            self.entries.push(item);
        }
        self.entries.last().map(|(_, c)| c)
    }

    /// Inserts or replaces a decoded chunk, evicting the oldest entry if full.
    pub fn insert(&mut self, volume_id: VolumeId, chunk_id: i64, chunk: PackedFrnChunk) {
        if self.capacity == 0 {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == (volume_id, chunk_id)) {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.capacity {
            self.entries.remove(0);
        }
        self.entries.push(((volume_id, chunk_id), chunk));
    }

    /// Clears all cached chunks so idle memory remains zero.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Returns true when an entry belongs in `named_frns` rather than packed regular-file chunks.
pub fn is_named_entry(entry: &FrnEntry) -> bool {
    entry.is_dir || is_watched_long_lived_file(&entry.name) || entry.parent_frn.mft_index() > (u32::MAX as u64)
}

/// Returns the stored name for `named_frns` rows (directories and watched long-lived files keep their name).
pub fn stored_named_frn_name(entry: &FrnEntry) -> &str {
    if entry.is_dir || is_watched_long_lived_file(&entry.name) {
        entry.name.as_str()
    } else {
        ""
    }
}

/// Looks up a single FRN across `named_frns` -> `frn_hot_buffer` -> `frn_chunks` (with optional ephemeral cache).
pub fn get_frn_cached(conn: &Connection, cache: &mut ChunkCache, volume_id: VolumeId, frn: Frn) -> Result<Option<FrnEntry>> {
    let mut named_stmt = conn.prepare_cached(
        "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM named_frns WHERE volume_id = ?1 AND frn = ?2",
    )?;
    if let Some(entry) = named_stmt.query_row(params![volume_id, frn.0 as i64], map_named_row).optional()? {
        return Ok(Some(entry));
    }
    let mut hot_stmt = conn.prepare_cached(
        "SELECT parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted FROM frn_hot_buffer WHERE volume_id = ?1 AND frn = ?2",
    )?;
    if let Some((parent_raw, clusters, est, links, deleted)) = hot_stmt
        .query_row(params![volume_id, frn.0 as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i32>(2)?, r.get::<_, i64>(3)?, r.get::<_, i32>(4)?))
        })
        .optional()?
    {
        if deleted != 0 {
            return Ok(None);
        }
        return Ok(Some(FrnEntry {
            frn,
            parent_frn: Frn(parent_raw as u64),
            name: String::new(),
            allocated_clusters: ClusterCount(clusters.max(0) as u32),
            is_dir: false,
            estimate_status: EstimateStatus::from_flag(est),
            hardlink_count: links.max(0) as u16,
        }));
    }
    let chunk_id = frn_chunk_id(frn);
    let rec_opt = if let Some(cached) = cache.get(volume_id, chunk_id) {
        cached.get_exact(frn)
    } else {
        let mut chunk_stmt = conn.prepare_cached("SELECT codec, payload FROM frn_chunks WHERE volume_id = ?1 AND chunk_id = ?2")?;
        let Some((codec_i64, payload)) = chunk_stmt
            .query_row(params![volume_id, chunk_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .optional()?
        else {
            return Ok(None);
        };
        let codec = codec_i64 as u8;
        if cache.enabled() {
            let decoded = PackedFrnChunk::decode(codec, &payload)?;
            let found = decoded.get_exact(frn);
            cache.insert(volume_id, chunk_id, decoded);
            found
        } else {
            PackedFrnChunk::lookup_in_blob(codec, &payload, frn)?
        }
    };
    let Some(rec) = rec_opt else { return Ok(None); };
    let extra = if rec.needs_extra_hardlink_lookup() {
        query_extra_hardlinks(conn, volume_id, frn)?
    } else {
        None
    };
    Ok(Some(rec.into_entry(chunk_id, extra)))
}

/// Fetches pre-mutation metadata inside a write transaction following tier precedence with a tx-local chunk cache.
pub fn lookup_old_meta_tx(tx: &Transaction<'_>, cache: &mut ChunkCache, volume_id: VolumeId, frn: Frn) -> Result<Option<OldFrnMeta>> {
    let mut named_stmt = tx.prepare_cached("SELECT parent_frn, allocated_clusters, is_dir, is_estimated FROM named_frns WHERE volume_id = ?1 AND frn = ?2")?;
    if let Some((p, c, d, est)) = named_stmt
        .query_row(params![volume_id, frn.0 as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i32>(2)?, r.get::<_, i32>(3)?)))
        .optional()?
    {
        return Ok(Some(OldFrnMeta { parent_frn: p as u64, allocated_clusters: c, is_dir: d != 0, is_estimated: est != 0, loc: EntryLoc::Named }));
    }
    let mut hot_stmt = tx.prepare_cached("SELECT parent_frn, allocated_clusters, is_estimated, is_deleted FROM frn_hot_buffer WHERE volume_id = ?1 AND frn = ?2")?;
    if let Some((p, c, est, del)) = hot_stmt
        .query_row(params![volume_id, frn.0 as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i32>(2)?, r.get::<_, i32>(3)?)))
        .optional()?
    {
        if del != 0 {
            return Ok(None);
        }
        return Ok(Some(OldFrnMeta { parent_frn: p as u64, allocated_clusters: c, is_dir: false, is_estimated: est != 0, loc: EntryLoc::HotBuffer }));
    }
    let chunk_id = frn_chunk_id(frn);
    let rec_opt = if let Some(cached) = cache.get(volume_id, chunk_id) {
        cached.get_exact(frn)
    } else {
        let mut chunk_stmt = tx.prepare_cached("SELECT codec, payload FROM frn_chunks WHERE volume_id = ?1 AND chunk_id = ?2")?;
        let Some((codec_i64, payload)) = chunk_stmt
            .query_row(params![volume_id, chunk_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .optional()?
        else {
            return Ok(None);
        };
        let decoded = PackedFrnChunk::decode(codec_i64 as u8, &payload)?;
        let found = decoded.get_exact(frn);
        cache.insert(volume_id, chunk_id, decoded);
        found
    };
    let Some(rec) = rec_opt else {
        return Ok(None);
    };
    let parent_frn = ((rec.parent_seq as u64) << 48) | (rec.parent_mft as u64);
    Ok(Some(OldFrnMeta { parent_frn, allocated_clusters: rec.clusters as i64, is_dir: false, is_estimated: rec.is_estimated, loc: EntryLoc::Chunk }))
}

/// Replaces all FRN tables (`named_frns`, `frn_hot_buffer`, `frn_chunks`, `frn_extra_links`) for `volume_id`.
pub fn write_baseline_frns_tx(tx: &Transaction<'_>, volume_id: VolumeId, entries: &[FrnEntry]) -> Result<()> {
    tx.execute("DELETE FROM named_frns WHERE volume_id = ?1", params![volume_id])?;
    tx.execute("DELETE FROM frn_hot_buffer WHERE volume_id = ?1", params![volume_id])?;
    tx.execute("DELETE FROM frn_chunks WHERE volume_id = ?1", params![volume_id])?;
    tx.execute("DELETE FROM frn_extra_links WHERE volume_id = ?1", params![volume_id])?;
    let mut grouped: HashMap<i64, Vec<PackedFrnRecord>> = HashMap::new();
    {
        let mut ins_named = tx.prepare_cached(
            "INSERT OR REPLACE INTO named_frns (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut ins_extra = tx.prepare_cached("INSERT OR REPLACE INTO frn_extra_links (volume_id, frn, hardlink_count) VALUES (?1, ?2, ?3)")?;
        for entry in entries {
            if is_named_entry(entry) {
                ins_named.execute(params![
                    volume_id,
                    entry.frn.0 as i64,
                    entry.parent_frn.0 as i64,
                    stored_named_frn_name(entry),
                    entry.allocated_clusters.0 as i64,
                    i32::from(entry.is_dir),
                    entry.estimate_status.as_flag(),
                    entry.hardlink_count as i64,
                ])?;
            } else if let Some(rec) = PackedFrnRecord::from_entry(entry) {
                grouped.entry(frn_chunk_id(entry.frn)).or_default().push(rec);
                if entry.hardlink_count > MAX_INLINE_HARDLINKS {
                    ins_extra.execute(params![volume_id, entry.frn.0 as i64, entry.hardlink_count as i64])?;
                }
            }
        }
    }
    let mut ins_chunk = tx.prepare_cached(
        "INSERT OR REPLACE INTO frn_chunks (volume_id, chunk_id, codec, active_count, estimated_count, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for (chunk_id, mut recs) in grouped {
        recs.sort_by_key(|r| r.slot);
        let chunk = PackedFrnChunk::from_sorted_records(&recs);
        let (codec, payload) = chunk.encode_auto();
        ins_chunk.execute(params![volume_id, chunk_id, codec as i64, chunk.active_count() as i64, chunk.estimated_count() as i64, payload])?;
    }
    Ok(())
}

/// Upserts a named entry (dir, watched file, or u32-overflow parent) and tombstones any shadowed chunk slot.
pub fn upsert_named_tx(tx: &Transaction<'_>, volume_id: VolumeId, entry: &FrnEntry, force_exact: bool, prev_loc: Option<EntryLoc>) -> Result<()> {
    let est_flag = if force_exact { 0 } else { entry.estimate_status.as_flag() };
    let mut ins_named = tx.prepare_cached(
        "INSERT OR REPLACE INTO named_frns (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    ins_named.execute(params![
        volume_id,
        entry.frn.0 as i64,
        entry.parent_frn.0 as i64,
        stored_named_frn_name(entry),
        entry.allocated_clusters.0 as i64,
        i32::from(entry.is_dir),
        est_flag,
        entry.hardlink_count as i64,
    ])?;
    if matches!(prev_loc, Some(EntryLoc::HotBuffer | EntryLoc::Chunk)) {
        write_hot_tombstone_tx(tx, volume_id, entry.frn)?;
    }
    Ok(())
}

/// Upserts a packable regular file into `frn_hot_buffer` and removes any prior `named_frns` row.
pub fn upsert_regular_hot_tx(tx: &Transaction<'_>, volume_id: VolumeId, entry: &FrnEntry, force_exact: bool, prev_loc: Option<EntryLoc>) -> Result<()> {
    if prev_loc == Some(EntryLoc::Named) {
        let mut del_named = tx.prepare_cached("DELETE FROM named_frns WHERE volume_id = ?1 AND frn = ?2")?;
        del_named.execute(params![volume_id, entry.frn.0 as i64])?;
    }
    let est_flag = if force_exact { 0 } else { entry.estimate_status.as_flag() };
    let mut ins_hot = tx.prepare_cached(
        "INSERT OR REPLACE INTO frn_hot_buffer (volume_id, frn, parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
    )?;
    ins_hot.execute(params![volume_id, entry.frn.0 as i64, entry.parent_frn.0 as i64, entry.allocated_clusters.0 as i64, est_flag, entry.hardlink_count as i64])?;
    Ok(())
}

/// Marks a regular-file FRN as deleted via tombstone inside `frn_hot_buffer`.
pub fn write_hot_tombstone_tx(tx: &Transaction<'_>, volume_id: VolumeId, frn: Frn) -> Result<()> {
    let mut ins_tomb = tx.prepare_cached(
        "INSERT OR REPLACE INTO frn_hot_buffer (volume_id, frn, parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted) VALUES (?1, ?2, 0, 0, 0, 0, 1)",
    )?;
    ins_tomb.execute(params![volume_id, frn.0 as i64])?;
    Ok(())
}

/// Deletes an FRN from whichever tier owns it (removing `named_frns` or writing a hot tombstone).
pub fn delete_frn_tx(tx: &Transaction<'_>, volume_id: VolumeId, frn: Frn, prev_loc: Option<EntryLoc>) -> Result<()> {
    match prev_loc {
        Some(EntryLoc::Named) => {
            let mut del_named = tx.prepare_cached("DELETE FROM named_frns WHERE volume_id = ?1 AND frn = ?2")?;
            del_named.execute(params![volume_id, frn.0 as i64])?;
        }
        Some(EntryLoc::HotBuffer | EntryLoc::Chunk) => {
            write_hot_tombstone_tx(tx, volume_id, frn)?;
        }
        None => {
            let mut del_named = tx.prepare_cached("DELETE FROM named_frns WHERE volume_id = ?1 AND frn = ?2")?;
            del_named.execute(params![volume_id, frn.0 as i64])?;
        }
    }
    let mut del_extra = tx.prepare_cached("DELETE FROM frn_extra_links WHERE volume_id = ?1 AND frn = ?2")?;
    del_extra.execute(params![volume_id, frn.0 as i64])?;
    Ok(())
}

struct HotBufferRow {
    volume_id: VolumeId,
    frn: Frn,
    parent_frn: Frn,
    clusters: u32,
    is_estimated: bool,
    hardlink_count: u16,
    is_deleted: bool,
}

/// Flushes matching `frn_hot_buffer` rows into `frn_chunks` in batch, returning flushed row count.
pub fn flush_hot_buffer_tx(
    tx: &Transaction<'_>,
    volume_filter: Option<VolumeId>,
    include_estimated: bool,
    only_chunks: Option<&HashSet<(VolumeId, i64)>>,
) -> Result<usize> {
    let rows: Vec<HotBufferRow> = {
        let sql = match (volume_filter.is_some(), include_estimated) {
            (true, true) => "SELECT volume_id, frn, parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted FROM frn_hot_buffer WHERE volume_id = ?1",
            (true, false) => "SELECT volume_id, frn, parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted FROM frn_hot_buffer WHERE volume_id = ?1 AND (is_estimated = 0 OR is_deleted = 1)",
            (false, true) => "SELECT volume_id, frn, parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted FROM frn_hot_buffer",
            (false, false) => "SELECT volume_id, frn, parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted FROM frn_hot_buffer WHERE is_estimated = 0 OR is_deleted = 1",
        };
        let mut stmt = tx.prepare(sql)?;
        let mapper = |r: &rusqlite::Row<'_>| {
            Ok(HotBufferRow {
                volume_id: r.get::<_, i64>(0)?,
                frn: Frn(r.get::<_, i64>(1)? as u64),
                parent_frn: Frn(r.get::<_, i64>(2)? as u64),
                clusters: r.get::<_, i64>(3)?.max(0) as u32,
                is_estimated: r.get::<_, i32>(4)? != 0,
                hardlink_count: r.get::<_, i64>(5)?.max(0) as u16,
                is_deleted: r.get::<_, i32>(6)? != 0,
            })
        };
        if let Some(vid) = volume_filter {
            stmt.query_map(params![vid], mapper)?.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            stmt.query_map([], mapper)?.collect::<std::result::Result<Vec<_>, _>>()?
        }
    };
    if rows.is_empty() {
        return Ok(0);
    }
    let mut grouped: HashMap<(VolumeId, i64), Vec<HotBufferRow>> = HashMap::new();
    let mut flushed = 0usize;
    for row in rows {
        let cid = frn_chunk_id(row.frn);
        if let Some(filter) = only_chunks {
            if !filter.contains(&(row.volume_id, cid)) {
                continue;
            }
        }
        flushed += 1;
        grouped.entry((row.volume_id, cid)).or_default().push(row);
    }
    if grouped.is_empty() {
        return Ok(0);
    }
    let mut sel_chunk = tx.prepare_cached("SELECT codec, payload FROM frn_chunks WHERE volume_id = ?1 AND chunk_id = ?2")?;
    let mut put_chunk = tx.prepare_cached(
        "INSERT OR REPLACE INTO frn_chunks (volume_id, chunk_id, codec, active_count, estimated_count, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut del_chunk = tx.prepare_cached("DELETE FROM frn_chunks WHERE volume_id = ?1 AND chunk_id = ?2")?;
    let mut del_hot = tx.prepare_cached("DELETE FROM frn_hot_buffer WHERE volume_id = ?1 AND frn = ?2")?;
    let mut put_extra = tx.prepare_cached("INSERT OR REPLACE INTO frn_extra_links (volume_id, frn, hardlink_count) VALUES (?1, ?2, ?3)")?;
    let mut del_extra = tx.prepare_cached("DELETE FROM frn_extra_links WHERE volume_id = ?1 AND frn = ?2")?;
    for ((vid, cid), batch) in grouped {
        let mut chunk = match sel_chunk
            .query_row(params![vid, cid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .optional()?
        {
            Some((codec_i64, payload)) => PackedFrnChunk::decode(codec_i64 as u8, &payload)?,
            None => PackedFrnChunk::default(),
        };
        for row in &batch {
            if row.is_deleted {
                let _ = chunk.remove_exact(row.frn);
                del_extra.execute(params![vid, row.frn.0 as i64])?;
            } else {
                let entry = FrnEntry {
                    frn: row.frn,
                    parent_frn: row.parent_frn,
                    name: String::new(),
                    allocated_clusters: ClusterCount(row.clusters),
                    is_dir: false,
                    estimate_status: if row.is_estimated { EstimateStatus::Estimated } else { EstimateStatus::Exact },
                    hardlink_count: row.hardlink_count,
                };
                if let Some(rec) = PackedFrnRecord::from_entry(&entry) {
                    chunk.upsert(rec);
                }
                if row.hardlink_count > MAX_INLINE_HARDLINKS {
                    put_extra.execute(params![vid, row.frn.0 as i64, row.hardlink_count as i64])?;
                } else {
                    del_extra.execute(params![vid, row.frn.0 as i64])?;
                }
            }
            del_hot.execute(params![vid, row.frn.0 as i64])?;
        }
        if chunk.is_empty() {
            del_chunk.execute(params![vid, cid])?;
        } else {
            let (codec, payload) = chunk.encode_auto();
            put_chunk.execute(params![vid, cid, codec as i64, chunk.active_count() as i64, chunk.estimated_count() as i64, payload])?;
        }
    }
    Ok(flushed)
}

/// Automatically flushes touched estimated chunks and enforces hot-buffer size bounds inside a transaction.
pub fn maybe_auto_flush_hot_buffer_tx(tx: &Transaction<'_>, volume_id: VolumeId, dirty_est_chunks: &HashSet<i64>) -> Result<()> {
    if !dirty_est_chunks.is_empty() {
        let targets: HashSet<(VolumeId, i64)> = dirty_est_chunks.iter().map(|&cid| (volume_id, cid)).collect();
        let _ = flush_hot_buffer_tx(tx, Some(volume_id), true, Some(&targets))?;
    }
    let exact_or_del: i64 = tx.query_row(
        "SELECT COUNT(*) FROM frn_hot_buffer WHERE volume_id = ?1 AND (is_estimated = 0 OR is_deleted = 1)",
        params![volume_id],
        |r| r.get(0),
    )?;
    if exact_or_del as usize >= HOT_BUFFER_FLUSH_THRESHOLD {
        let _ = flush_hot_buffer_tx(tx, Some(volume_id), false, None)?;
    }
    let est_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM frn_hot_buffer WHERE volume_id = ?1 AND is_estimated = 1 AND is_deleted = 0",
        params![volume_id],
        |r| r.get(0),
    )?;
    if est_count as usize > HOT_BUFFER_ESTIMATED_FLUSH_CAP {
        let _ = flush_hot_buffer_tx(tx, Some(volume_id), true, None)?;
    }
    Ok(())
}

/// Counts all estimated FRNs in O(1) using partial indexes across `named_frns`, `frn_hot_buffer`, and `frn_chunks`.
pub fn count_estimated_frns_conn(conn: &Connection, volume_id: VolumeId) -> Result<u64> {
    let named_est: i64 = conn.query_row("SELECT COUNT(*) FROM named_frns WHERE volume_id = ?1 AND is_estimated = 1", params![volume_id], |r| r.get(0))?;
    let hot_est: i64 = conn.query_row("SELECT COUNT(*) FROM frn_hot_buffer WHERE volume_id = ?1 AND is_estimated = 1 AND is_deleted = 0", params![volume_id], |r| r.get(0))?;
    let chunk_est: i64 = conn.query_row("SELECT COALESCE(SUM(estimated_count), 0) FROM frn_chunks WHERE volume_id = ?1 AND estimated_count > 0", params![volume_id], |r| r.get(0))?;
    Ok((named_est.max(0) + hot_est.max(0) + chunk_est.max(0)) as u64)
}

/// Lists all estimated FRNs without scanning clean `frn_chunks` (`estimated_count = 0`).
pub fn list_estimated_frns_conn(conn: &Connection, volume_id: VolumeId) -> Result<Vec<FrnEntry>> {
    let mut out = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM named_frns WHERE volume_id = ?1 AND is_estimated = 1",
        )?;
        let rows = stmt.query_map(params![volume_id], map_named_row)?;
        for row in rows {
            let entry = row?;
            seen.insert(entry.frn.0);
            out.push(entry);
        }
    }
    let mut hot_all: HashSet<u64> = HashSet::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT frn, parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted FROM frn_hot_buffer WHERE volume_id = ?1",
        )?;
        let rows = stmt.query_map(params![volume_id], |r| {
            Ok((
                Frn(r.get::<_, i64>(0)? as u64),
                Frn(r.get::<_, i64>(1)? as u64),
                r.get::<_, i64>(2)?.max(0) as u32,
                r.get::<_, i32>(3)? != 0,
                r.get::<_, i64>(4)?.max(0) as u16,
                r.get::<_, i32>(5)? != 0,
            ))
        })?;
        for row in rows {
            let (frn, parent_frn, clusters, is_est, links, is_del) = row?;
            hot_all.insert(frn.0);
            if !is_del && is_est && seen.insert(frn.0) {
                out.push(FrnEntry { frn, parent_frn, name: String::new(), allocated_clusters: ClusterCount(clusters), is_dir: false, estimate_status: EstimateStatus::Estimated, hardlink_count: links });
            }
        }
    }
    let extra_links = load_extra_links_map(conn, volume_id)?;
    let mut chunk_stmt = conn.prepare_cached("SELECT chunk_id, codec, payload FROM frn_chunks WHERE volume_id = ?1 AND estimated_count > 0")?;
    let chunks = chunk_stmt.query_map(params![volume_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?)))?;
    for row in chunks {
        let (chunk_id, codec_i64, payload) = row?;
        let chunk = PackedFrnChunk::decode(codec_i64 as u8, &payload)?;
        for rec in chunk.iter_records() {
            if !rec.is_estimated {
                continue;
            }
            let entry = rec.into_entry(chunk_id, extra_links.get(&(((rec.seq as u64) << 48) | ((chunk_id as u64) << 10) | (rec.slot as u64))).copied());
            if !hot_all.contains(&entry.frn.0) && seen.insert(entry.frn.0) {
                out.push(entry);
            }
        }
    }
    Ok(out)
}

/// Reconstructs the complete `HashMap<Frn, FrnEntry>` for a volume across chunks, hot buffer, and `named_frns`.
pub fn load_all_frns_conn(conn: &Connection, volume_id: VolumeId) -> Result<HashMap<Frn, FrnEntry>> {
    let extra_links = load_extra_links_map(conn, volume_id)?;
    let mut map = HashMap::new();
    {
        let mut stmt = conn.prepare_cached("SELECT chunk_id, codec, payload FROM frn_chunks WHERE volume_id = ?1")?;
        let rows = stmt.query_map(params![volume_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?)))?;
        for row in rows {
            let (chunk_id, codec_i64, payload) = row?;
            let chunk = PackedFrnChunk::decode(codec_i64 as u8, &payload)?;
            for rec in chunk.iter_records() {
                let extra = if rec.hardlink_raw == HARDLINK_OVERFLOW_SENTINEL {
                    let full_frn = ((rec.seq as u64) << 48) | ((chunk_id as u64) << 10) | (rec.slot as u64);
                    extra_links.get(&full_frn).copied()
                } else {
                    None
                };
                let entry = rec.into_entry(chunk_id, extra);
                map.insert(entry.frn, entry);
            }
        }
    }
    {
        let mut stmt = conn.prepare_cached(
            "SELECT frn, parent_frn, allocated_clusters, is_estimated, hardlink_count, is_deleted FROM frn_hot_buffer WHERE volume_id = ?1",
        )?;
        let rows = stmt.query_map(params![volume_id], |r| {
            Ok((
                Frn(r.get::<_, i64>(0)? as u64),
                Frn(r.get::<_, i64>(1)? as u64),
                r.get::<_, i64>(2)?.max(0) as u32,
                r.get::<_, i32>(3)? != 0,
                r.get::<_, i64>(4)?.max(0) as u16,
                r.get::<_, i32>(5)? != 0,
            ))
        })?;
        for row in rows {
            let (frn, parent_frn, clusters, is_est, links, is_del) = row?;
            if is_del {
                map.remove(&frn);
            } else {
                map.insert(
                    frn,
                    FrnEntry {
                        frn,
                        parent_frn,
                        name: String::new(),
                        allocated_clusters: ClusterCount(clusters),
                        is_dir: false,
                        estimate_status: if is_est { EstimateStatus::Estimated } else { EstimateStatus::Exact },
                        hardlink_count: links,
                    },
                );
            }
        }
    }
    {
        let mut stmt = conn.prepare_cached(
            "SELECT frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count FROM named_frns WHERE volume_id = ?1",
        )?;
        let rows = stmt.query_map(params![volume_id], map_named_row)?;
        for row in rows {
            let entry = row?;
            map.insert(entry.frn, entry);
        }
    }
    Ok(map)
}

/// Returns true when any FRN table holds at least one active baseline entry.
pub fn has_any_frn_baseline(conn: &Connection) -> Result<bool> {
    if conn.query_row("SELECT 1 FROM named_frns LIMIT 1", [], |r| r.get::<_, i64>(0)).optional()?.is_some() {
        return Ok(true);
    }
    if conn.query_row("SELECT 1 FROM frn_chunks LIMIT 1", [], |r| r.get::<_, i64>(0)).optional()?.is_some() {
        return Ok(true);
    }
    Ok(conn.query_row("SELECT 1 FROM frn_hot_buffer WHERE is_deleted = 0 LIMIT 1", [], |r| r.get::<_, i64>(0)).optional()?.is_some())
}

/// Aggregates direct file clusters per `parent_frn` across `named_frns`, `frn_hot_buffer`, and `frn_chunks`.
pub fn collect_direct_clusters_by_parent_tx(tx: &Transaction<'_>, volume_id: VolumeId) -> Result<HashMap<u64, u64>> {
    let all = load_all_frns_conn(tx, volume_id)?;
    let mut direct: HashMap<u64, u64> = HashMap::new();
    for entry in all.values() {
        if !entry.is_dir && entry.allocated_clusters.0 > 0 {
            *direct.entry(entry.parent_frn.0).or_insert(0) += entry.allocated_clusters.0 as u64;
        }
    }
    Ok(direct)
}

/// Reparents surviving direct files beneath `del_dir` to `surviving`, skipping `frn_chunks` scan when `scan_chunks` is false.
pub fn reparent_direct_files_tx(
    tx: &Transaction<'_>,
    volume_id: VolumeId,
    del_dir: u64,
    surviving: u64,
    scan_chunks: bool,
) -> Result<i64> {
    let mut moved_clusters = 0i64;
    let named_sum: i64 = tx.query_row(
        "SELECT COALESCE(SUM(allocated_clusters), 0) FROM named_frns WHERE volume_id = ?1 AND parent_frn = ?2 AND is_dir = 0",
        params![volume_id, del_dir as i64],
        |r| r.get(0),
    )?;
    if named_sum > 0 {
        moved_clusters += named_sum;
    }
    tx.execute(
        "UPDATE named_frns SET parent_frn = ?1 WHERE volume_id = ?2 AND parent_frn = ?3 AND is_dir = 0",
        params![surviving as i64, volume_id, del_dir as i64],
    )?;
    if scan_chunks {
        let _ = flush_hot_buffer_tx(tx, Some(volume_id), true, None)?;
        let chunks: Vec<(i64, u8, Vec<u8>)> = {
            let mut stmt = tx.prepare("SELECT chunk_id, codec, payload FROM frn_chunks WHERE volume_id = ?1")?;
            let mapped = stmt.query_map(params![volume_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u8, r.get::<_, Vec<u8>>(2)?)))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut put_chunk = tx.prepare_cached(
            "INSERT OR REPLACE INTO frn_chunks (volume_id, chunk_id, codec, active_count, estimated_count, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (cid, codec, payload) in chunks {
            let mut chunk = PackedFrnChunk::decode(codec, &payload)?;
            let (moved_cnt, clusters) = chunk.reparent_matching(Frn(del_dir), Frn(surviving));
            if moved_cnt > 0 {
                moved_clusters += clusters;
                let (new_codec, new_payload) = chunk.encode_auto();
                put_chunk.execute(params![volume_id, cid, new_codec as i64, chunk.active_count() as i64, chunk.estimated_count() as i64, new_payload])?;
            }
        }
    } else {
        let hot_sum: i64 = tx.query_row(
            "SELECT COALESCE(SUM(allocated_clusters), 0) FROM frn_hot_buffer WHERE volume_id = ?1 AND parent_frn = ?2 AND is_deleted = 0",
            params![volume_id, del_dir as i64],
            |r| r.get(0),
        )?;
        moved_clusters += hot_sum;
        tx.execute(
            "UPDATE frn_hot_buffer SET parent_frn = ?1 WHERE volume_id = ?2 AND parent_frn = ?3 AND is_deleted = 0",
            params![surviving as i64, volume_id, del_dir as i64],
        )?;
    }
    Ok(moved_clusters)
}

/// Single-pass O(N) migration of legacy `frn_index` (Schema v8) into `named_frns`, `frn_chunks`, `frn_extra_links`, and `dir_sizes.direct_clusters`.
pub fn migrate_frn_index_v8_to_v9_tx(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(FRN_V9_TABLES_ONLY_SQL)?;
    let has_direct_col: bool = {
        let mut stmt = tx.prepare("PRAGMA table_info(dir_sizes)")?;
        let cols: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.collect::<std::result::Result<Vec<_>, _>>()?;
        cols.iter().any(|c| c == "direct_clusters")
    };
    if !has_direct_col {
        tx.execute_batch("ALTER TABLE dir_sizes ADD COLUMN direct_clusters INTEGER NOT NULL DEFAULT 0;")?;
    }
    let has_legacy: bool = tx
        .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'frn_index')", [], |r| r.get::<_, i64>(0))?
        != 0;
    if !has_legacy {
        tx.execute_batch(FRN_V9_INDEXES_SQL)?;
        return Ok(());
    }
    tx.execute(
        "INSERT OR REPLACE INTO named_frns (volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count) \
         SELECT volume_id, frn, parent_frn, name, allocated_clusters, is_dir, is_estimated, hardlink_count \
         FROM frn_index \
         WHERE is_dir = 1 OR name != '' OR (parent_frn & 281474976710655) > 4294967295",
        [],
    )?;
    let mut grouped_chunks: HashMap<(VolumeId, i64), Vec<PackedFrnRecord>> = HashMap::new();
    let mut direct_by_parent: HashMap<(VolumeId, u64), i64> = HashMap::new();
    {
        let mut named_files = tx.prepare("SELECT volume_id, parent_frn, allocated_clusters FROM named_frns WHERE is_dir = 0 AND allocated_clusters > 0")?;
        let mut nf_rows = named_files.query([])?;
        while let Some(row) = nf_rows.next()? {
            let vid: VolumeId = row.get(0)?;
            let parent_u64 = row.get::<_, i64>(1)? as u64;
            let clusters: i64 = row.get(2)?;
            *direct_by_parent.entry((vid, parent_u64)).or_insert(0) += clusters;
        }
    }
    {
        let mut sel = tx.prepare(
            "SELECT volume_id, frn, parent_frn, allocated_clusters, is_estimated, hardlink_count \
             FROM frn_index \
             WHERE is_dir = 0 AND name = '' AND (parent_frn & 281474976710655) <= 4294967295",
        )?;
        let mut ins_extra = tx.prepare_cached("INSERT OR REPLACE INTO frn_extra_links (volume_id, frn, hardlink_count) VALUES (?1, ?2, ?3)")?;
        let mut rows = sel.query([])?;
        while let Some(row) = rows.next()? {
            let vid: VolumeId = row.get(0)?;
            let frn_i64: i64 = row.get(1)?;
            let parent_i64: i64 = row.get(2)?;
            let clusters_i64: i64 = row.get(3)?;
            let est_i32: i32 = row.get(4)?;
            let links_i64: i64 = row.get(5)?;
            let frn = Frn(frn_i64 as u64);
            let parent_frn = Frn(parent_i64 as u64);
            let clusters = clusters_i64.max(0) as u32;
            if clusters > 0 {
                *direct_by_parent.entry((vid, parent_frn.0)).or_insert(0) += clusters as i64;
            }
            let links = links_i64.max(0) as u16;
            let rec = PackedFrnRecord {
                slot: crate::packed_frn::frn_slot(frn),
                seq: frn.sequence_number(),
                parent_mft: parent_frn.mft_index() as u32,
                parent_seq: parent_frn.sequence_number(),
                clusters,
                is_estimated: est_i32 != 0,
                hardlink_raw: if links > MAX_INLINE_HARDLINKS { HARDLINK_OVERFLOW_SENTINEL } else { links as u8 },
            };
            grouped_chunks.entry((vid, frn_chunk_id(frn))).or_default().push(rec);
            if links > MAX_INLINE_HARDLINKS {
                ins_extra.execute(params![vid, frn_i64, links as i64])?;
            }
        }
    }
    tx.execute("DROP TABLE frn_index", [])?;
    {
        let mut ins_chunk = tx.prepare_cached(
            "INSERT OR REPLACE INTO frn_chunks (volume_id, chunk_id, codec, active_count, estimated_count, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for ((vid, cid), mut recs) in grouped_chunks {
            recs.sort_unstable_by_key(|r| r.slot);
            flush_migration_chunk(&mut ins_chunk, vid, cid, &recs)?;
        }
    }
    {
        let mut upd_dir = tx.prepare_cached("UPDATE dir_sizes SET direct_clusters = ?1 WHERE volume_id = ?2 AND dir_frn = ?3")?;
        for ((vid, dir_frn), direct) in direct_by_parent {
            upd_dir.execute(params![direct, vid, dir_frn as i64])?;
        }
    }
    tx.execute_batch(FRN_V9_INDEXES_SQL)?;
    Ok(())
}

fn flush_migration_chunk(ins_chunk: &mut rusqlite::CachedStatement<'_>, vid: VolumeId, cid: i64, recs: &[PackedFrnRecord]) -> Result<()> {
    if recs.is_empty() {
        return Ok(());
    }
    let chunk = PackedFrnChunk::from_sorted_records(recs);
    let (codec, payload) = chunk.encode_auto();
    ins_chunk.execute(params![vid, cid, codec as i64, chunk.active_count() as i64, chunk.estimated_count() as i64, payload])?;
    Ok(())
}

fn query_extra_hardlinks(conn: &Connection, volume_id: VolumeId, frn: Frn) -> Result<Option<u16>> {
    let val: Option<i64> = conn
        .query_row("SELECT hardlink_count FROM frn_extra_links WHERE volume_id = ?1 AND frn = ?2", params![volume_id, frn.0 as i64], |r| r.get(0))
        .optional()?;
    Ok(val.map(|v| v.clamp(0, u16::MAX as i64) as u16))
}

fn load_extra_links_map(conn: &Connection, volume_id: VolumeId) -> Result<HashMap<u64, u16>> {
    let mut stmt = conn.prepare_cached("SELECT frn, hardlink_count FROM frn_extra_links WHERE volume_id = ?1")?;
    let rows = stmt.query_map(params![volume_id], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)?.clamp(0, u16::MAX as i64) as u16)))?;
    let mut map = HashMap::new();
    for row in rows {
        let (frn_raw, links) = row?;
        map.insert(frn_raw, links);
    }
    Ok(map)
}

/// Maps a row from `named_frns` into a domain `FrnEntry`.
pub fn map_named_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FrnEntry> {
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
