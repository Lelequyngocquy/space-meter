use crate::codec::{
    read_bitpacked_bools, read_delta_of_delta_i64, read_delta_u64, read_rle_u16, read_varint_i64, read_varint_u32,
    write_bitpacked_bools, write_delta_of_delta_i64, write_delta_u64, write_rle_u16, write_varint_i64, write_varint_u32,
};
use crate::error::{CoreError, Result};
use std::collections::{HashMap, HashSet};

/// Binary format version stored in the 4-byte `PackedHistoryBlock` header.
pub const HISTORY_BLOCK_VERSION: u8 = 1;
/// Header flag bit indicating delta/moved values are scaled by `cluster_size`.
pub const FLAG_CLUSTER_SCALED: u8 = 1 << 0;

/// Single folder delta record persisted inside a columnar `history_packed_blocks` BLOB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedHistoryRow {
    pub bucket_ts: i64,
    pub path_id: i64,
    pub dir_frn: u64,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub is_estimated: bool,
    pub root_cause_id: Option<String>,
}

/// Columnar compressed time-series block representing rolled-up Tier 2/3 folder deltas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedHistoryBlock {
    pub tier: u8,
    pub start_ts: i64,
    pub end_ts: i64,
    pub rows: Vec<PackedHistoryRow>,
}

impl PackedHistoryBlock {
    /// Builds a packed block from rows, merging duplicates by `(bucket_ts, dir_frn)` and computing exact bounds.
    pub fn from_rows(tier: u8, rows: Vec<PackedHistoryRow>) -> Option<Self> {
        let mut merged: HashMap<(i64, u64), PackedHistoryRow> = HashMap::with_capacity(rows.len());
        for row in rows {
            merged
                .entry((row.bucket_ts, row.dir_frn))
                .and_modify(|existing| {
                    existing.delta_bytes = existing.delta_bytes.saturating_add(row.delta_bytes);
                    existing.moved_bytes = existing.moved_bytes.saturating_add(row.moved_bytes);
                    existing.is_estimated |= row.is_estimated;
                    if existing.path_id == 0 || row.path_id > existing.path_id {
                        existing.path_id = row.path_id;
                    }
                    if existing.root_cause_id.is_none() && row.root_cause_id.is_some() {
                        existing.root_cause_id = row.root_cause_id.clone();
                    }
                })
                .or_insert(row);
        }
        let mut out: Vec<PackedHistoryRow> = merged.into_values().filter(|r| r.delta_bytes != 0 || r.moved_bytes != 0).collect();
        if out.is_empty() {
            return None;
        }
        out.sort_by_key(|r| (r.path_id, r.bucket_ts, r.dir_frn));
        let start_ts = out.iter().map(|r| r.bucket_ts).min().unwrap_or(0);
        let end_ts = out.iter().map(|r| r.bucket_ts).max().unwrap_or(start_ts);
        Some(Self { tier, start_ts, end_ts, rows: out })
    }

    /// Returns true if any row inside this block is still flagged as estimated.
    pub fn has_estimated(&self) -> bool {
        self.rows.iter().any(|r| r.is_estimated)
    }

    /// Encodes the block using columnar Varint/Delta/RLE with adaptive lossless cluster scaling.
    pub fn encode(&self, cluster_size: u32) -> Vec<u8> {
        let cs = cluster_size.max(512) as i64;
        let cluster_scaled = !self.rows.is_empty() && self.rows.iter().all(|r| r.delta_bytes % cs == 0 && r.moved_bytes % cs == 0);
        let scale = if cluster_scaled { cs } else { 1i64 };
        let flags = if cluster_scaled { FLAG_CLUSTER_SCALED } else { 0 };
        let mut rc_table: Vec<&str> = Vec::new();
        let mut rc_map: HashMap<&str, u16> = HashMap::new();
        let mut rc_indices: Vec<u16> = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            match row.root_cause_id.as_deref().filter(|s| !s.is_empty()) {
                Some(rc) => {
                    let idx = if let Some(&existing) = rc_map.get(rc) {
                        existing
                    } else {
                        let next = (rc_table.len() + 1) as u16;
                        rc_table.push(rc);
                        rc_map.insert(rc, next);
                        next
                    };
                    rc_indices.push(idx);
                }
                None => rc_indices.push(0),
            }
        }
        let n = self.rows.len();
        let mut timestamps = Vec::with_capacity(n);
        let mut path_ids = Vec::with_capacity(n);
        let mut dir_mfts = Vec::with_capacity(n);
        let mut dir_seqs = Vec::with_capacity(n);
        let mut est_flags = Vec::with_capacity(n);
        for row in &self.rows {
            timestamps.push(row.bucket_ts);
            path_ids.push(row.path_id as u64);
            dir_mfts.push(row.dir_frn & 0x0000_FFFF_FFFF_FFFF);
            dir_seqs.push((row.dir_frn >> 48) as u16);
            est_flags.push(row.is_estimated);
        }
        let mut buf = Vec::with_capacity(32 + n * 10);
        buf.extend_from_slice(&[HISTORY_BLOCK_VERSION, self.tier, flags, 0]);
        write_varint_i64(&mut buf, self.start_ts);
        write_varint_i64(&mut buf, self.end_ts);
        write_varint_u32(&mut buf, n as u32);
        write_varint_u32(&mut buf, scale as u32);
        write_varint_u32(&mut buf, rc_table.len() as u32);
        for rc in rc_table {
            write_varint_u32(&mut buf, rc.len() as u32);
            buf.extend_from_slice(rc.as_bytes());
        }
        write_delta_of_delta_i64(&mut buf, &timestamps);
        write_delta_u64(&mut buf, &path_ids);
        write_delta_u64(&mut buf, &dir_mfts);
        write_rle_u16(&mut buf, &dir_seqs);
        for row in &self.rows {
            write_varint_i64(&mut buf, row.delta_bytes / scale);
        }
        for row in &self.rows {
            write_varint_i64(&mut buf, row.moved_bytes / scale);
        }
        write_rle_u16(&mut buf, &rc_indices);
        write_bitpacked_bools(&mut buf, &est_flags);
        buf
    }

    /// Decodes a `PackedHistoryBlock` from its serialized SQLite BLOB payload.
    pub fn decode(payload: &[u8]) -> Result<Self> {
        if payload.len() < 4 {
            return Err(CoreError::Storage("truncated packed history block header".to_string()));
        }
        if payload[0] != HISTORY_BLOCK_VERSION {
            return Err(CoreError::Storage(format!("unsupported history block version: {}", payload[0])));
        }
        let tier = payload[1];
        let mut cursor = 4usize;
        let start_ts = read_varint_i64(payload, &mut cursor)?;
        let end_ts = read_varint_i64(payload, &mut cursor)?;
        let count = read_varint_u32(payload, &mut cursor)? as usize;
        let scale = read_varint_u32(payload, &mut cursor)?.max(1) as i64;
        let rc_len = read_varint_u32(payload, &mut cursor)? as usize;
        let mut rc_table = Vec::with_capacity(rc_len);
        for _ in 0..rc_len {
            let slen = read_varint_u32(payload, &mut cursor)? as usize;
            let end = cursor.saturating_add(slen);
            if end > payload.len() {
                return Err(CoreError::Storage("truncated root_cause_id in history block".to_string()));
            }
            let s = std::str::from_utf8(&payload[cursor..end])
                .map_err(|e| CoreError::Storage(format!("invalid utf8 root_cause_id: {e}")))?
                .to_string();
            cursor = end;
            rc_table.push(s);
        }
        let timestamps = read_delta_of_delta_i64(payload, &mut cursor, count)?;
        let path_ids = read_delta_u64(payload, &mut cursor, count)?;
        let dir_mfts = read_delta_u64(payload, &mut cursor, count)?;
        let dir_seqs = read_rle_u16(payload, &mut cursor, count)?;
        let mut deltas = Vec::with_capacity(count);
        for _ in 0..count {
            deltas.push(read_varint_i64(payload, &mut cursor)?.saturating_mul(scale));
        }
        let mut moved = Vec::with_capacity(count);
        for _ in 0..count {
            moved.push(read_varint_i64(payload, &mut cursor)?.saturating_mul(scale));
        }
        let rc_indices = read_rle_u16(payload, &mut cursor, count)?;
        let est_flags = read_bitpacked_bools(payload, &mut cursor, count)?;
        if cursor != payload.len() {
            return Err(CoreError::Storage("trailing bytes in history block".to_string()));
        }
        let mut rows = Vec::with_capacity(count);
        for i in 0..count {
            let rc_idx = rc_indices[i] as usize;
            let root_cause_id = if rc_idx == 0 {
                None
            } else {
                Some(rc_table.get(rc_idx - 1).ok_or_else(|| CoreError::Storage("invalid root_cause_id index".to_string()))?.clone())
            };
            rows.push(PackedHistoryRow {
                bucket_ts: timestamps[i],
                path_id: path_ids[i] as i64,
                dir_frn: ((dir_seqs[i] as u64) << 48) | (dir_mfts[i] & 0x0000_FFFF_FFFF_FFFF),
                delta_bytes: deltas[i],
                moved_bytes: moved[i],
                is_estimated: est_flags[i],
                root_cause_id,
            });
        }
        Ok(Self { tier, start_ts, end_ts, rows })
    }

    /// Clears estimated flags inside a serialized block for matching directories (or all when `dirs` is None).
    pub fn clear_estimated_in_blob(payload: &[u8], dirs: Option<&HashSet<u64>>, cluster_size: u32) -> Result<(Vec<u8>, bool, bool)> {
        Self::clear_estimated_since_in_blob(payload, dirs, 0, cluster_size)
    }

    /// Clears estimated flags for rows with `bucket_ts >= min_ts` and matching directories.
    pub fn clear_estimated_since_in_blob(
        payload: &[u8],
        dirs: Option<&HashSet<u64>>,
        min_ts: i64,
        cluster_size: u32,
    ) -> Result<(Vec<u8>, bool, bool)> {
        let mut block = Self::decode(payload)?;
        let mut changed = false;
        for row in &mut block.rows {
            if row.is_estimated && row.bucket_ts >= min_ts && dirs.is_none_or(|allowed| allowed.contains(&row.dir_frn)) {
                row.is_estimated = false;
                changed = true;
            }
        }
        let still_estimated = block.has_estimated();
        let out = if changed { block.encode(cluster_size) } else { payload.to_vec() };
        Ok((out, changed, still_estimated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_cluster_aligned_and_unaligned_history_blocks_with_root_causes() {
        let mut rows = Vec::new();
        for day in 0..30i64 {
            let ts = 1_700_000_000 + day * 86_400;
            rows.push(PackedHistoryRow {
                bucket_ts: ts,
                path_id: 10 + (day % 5),
                dir_frn: ((day as u64 % 3 + 1) << 48) | (100 + day as u64 % 5),
                delta_bytes: ((day - 12) * 16) * 4096,
                moved_bytes: if day % 7 == 0 { 8 * 4096 } else { 0 },
                is_estimated: day == 4,
                root_cause_id: if day % 2 == 0 { Some("wsl_docker_vhdx".to_string()) } else { None },
            });
        }
        let block = PackedHistoryBlock::from_rows(2, rows).unwrap();
        let blob = block.encode(4096);
        assert_ne!(blob[2] & FLAG_CLUSTER_SCALED, 0, "cluster-aligned rows must enable 4096x scaling");
        assert!(blob.len() < 400, "expected compact 30-row block < 400 bytes, got {}", blob.len());
        let decoded = PackedHistoryBlock::decode(&blob).unwrap();
        assert_eq!(decoded, block);
        let (cleared_blob, changed, still_est) = PackedHistoryBlock::clear_estimated_in_blob(&blob, None, 4096).unwrap();
        assert!(changed && !still_est);
        assert!(!PackedHistoryBlock::decode(&cleared_blob).unwrap().has_estimated());
        let unaligned = PackedHistoryBlock::from_rows(
            2,
            vec![PackedHistoryRow { bucket_ts: 1_700_000_000, path_id: 1, dir_frn: 10, delta_bytes: 1_000_000, moved_bytes: -555, is_estimated: false, root_cause_id: Some("custom_rule".to_string()) }],
        )
        .unwrap();
        let u_blob = unaligned.encode(4096);
        assert_eq!(u_blob[2] & FLAG_CLUSTER_SCALED, 0);
        assert_eq!(PackedHistoryBlock::decode(&u_blob).unwrap(), unaligned);
    }
}
