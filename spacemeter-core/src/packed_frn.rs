use crate::codec::{
    read_delta_u32, read_rle_u16, read_rle_u8, read_varint_u32, write_delta_u32, write_rle_u16, write_rle_u8,
    write_varint_u32, PresenceBitmap, BITMAP_BYTES, CHUNK_SHIFT, CHUNK_SIZE, CHUNK_SLOT_MASK,
};
use crate::error::{CoreError, Result};
use crate::model::{ClusterCount, EstimateStatus, Frn, FrnEntry};

/// Binary format version stored in the 4-byte `PackedFrnChunk` header.
pub const PACKED_CHUNK_VERSION: u8 = 1;
/// Uncompressed columnar SoA codec supporting direct O(1) POPCNT offset lookup.
pub const CODEC_RAW_SOA: u8 = 0;
/// Compact columnar Varint + Delta + RLE codec (pure Rust, zero external crates).
pub const CODEC_VARINT_RLE: u8 = 1;
/// Minimum active entries before switching from Raw SoA to Varint/RLE.
pub const RAW_SOA_THRESHOLD: usize = 32;
/// Fixed header byte size preceding the 128-byte presence bitmap.
pub const CHUNK_HEADER_BYTES: usize = 4;
/// Maximum hardlink count stored inline inside the 7-bit meta field.
pub const MAX_INLINE_HARDLINKS: u16 = 126;
/// Sentinel value in the 7-bit meta field indicating lookup in `frn_extra_links`.
pub const HARDLINK_OVERFLOW_SENTINEL: u8 = 127;

/// Computes the SQLite `chunk_id` (`mft_index >> 10`) for an NTFS FRN.
pub const fn frn_chunk_id(frn: Frn) -> i64 {
    (frn.mft_index() >> CHUNK_SHIFT) as i64
}

/// Computes the intra-chunk slot index (`mft_index & 0x03FF`) for an NTFS FRN.
pub const fn frn_slot(frn: Frn) -> u16 {
    (frn.mft_index() & CHUNK_SLOT_MASK) as u16
}

/// Reconstructs a full 64-bit NTFS FRN from chunk id, slot, and 16-bit sequence number.
pub const fn frn_from_parts(chunk_id: i64, slot: u16, seq: u16) -> Frn {
    let mft_index = ((chunk_id as u64) << CHUNK_SHIFT) | (slot as u64);
    Frn(((seq as u64) << 48) | (mft_index & 0x0000_FFFF_FFFF_FFFF))
}

/// Reconstructs a full 64-bit parent FRN from 32-bit MFT index and 16-bit sequence number.
pub const fn parent_frn_from_parts(parent_mft: u32, parent_seq: u16) -> Frn {
    Frn(((parent_seq as u64) << 48) | (parent_mft as u64))
}

/// Packs `is_estimated` (bit 0) and clamped `hardlink_count` (bits 1..7) into one byte.
pub const fn pack_meta(is_estimated: bool, hardlink_count: u16) -> u8 {
    let links = if hardlink_count > MAX_INLINE_HARDLINKS {
        HARDLINK_OVERFLOW_SENTINEL
    } else {
        hardlink_count as u8
    };
    (links << 1) | (is_estimated as u8)
}

/// Unpacks `(is_estimated, raw_hardlink_field)` from a single meta byte.
pub const fn unpack_meta(meta: u8) -> (bool, u8) {
    ((meta & 1) != 0, meta >> 1)
}

/// Returns true when a regular file entry fits inside `PackedFrnChunk` without loss.
pub const fn can_pack_regular_file(entry: &FrnEntry, keep_name: bool) -> bool {
    !entry.is_dir && !keep_name && entry.parent_frn.mft_index() <= (u32::MAX as u64)
}

/// Decoded metadata for a single regular-file slot inside a `PackedFrnChunk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackedFrnRecord {
    pub slot: u16,
    pub seq: u16,
    pub parent_mft: u32,
    pub parent_seq: u16,
    pub clusters: u32,
    pub is_estimated: bool,
    pub hardlink_raw: u8,
}

impl PackedFrnRecord {
    /// Converts a packable regular-file `FrnEntry` into a `PackedFrnRecord`.
    pub fn from_entry(entry: &FrnEntry) -> Option<Self> {
        let parent_mft = u32::try_from(entry.parent_frn.mft_index()).ok()?;
        let meta = pack_meta(entry.estimate_status == EstimateStatus::Estimated, entry.hardlink_count);
        let (is_estimated, hardlink_raw) = unpack_meta(meta);
        Some(Self {
            slot: frn_slot(entry.frn),
            seq: entry.frn.sequence_number(),
            parent_mft,
            parent_seq: entry.parent_frn.sequence_number(),
            clusters: entry.allocated_clusters.0,
            is_estimated,
            hardlink_raw,
        })
    }

    /// Returns true if the true `u16` hardlink count overflows inline storage (`>= 127`).
    pub const fn needs_extra_hardlink_lookup(&self) -> bool {
        self.hardlink_raw == HARDLINK_OVERFLOW_SENTINEL
    }

    /// Restores the full `FrnEntry` (with exact 64-bit `frn` and `parent_frn`).
    pub fn into_entry(self, chunk_id: i64, extra_hardlinks: Option<u16>) -> FrnEntry {
        let hardlink_count = if self.needs_extra_hardlink_lookup() {
            extra_hardlinks.unwrap_or(HARDLINK_OVERFLOW_SENTINEL as u16)
        } else {
            self.hardlink_raw as u16
        };
        FrnEntry {
            frn: frn_from_parts(chunk_id, self.slot, self.seq),
            parent_frn: parent_frn_from_parts(self.parent_mft, self.parent_seq),
            name: String::new(),
            allocated_clusters: ClusterCount(self.clusters),
            is_dir: false,
            estimate_status: if self.is_estimated { EstimateStatus::Estimated } else { EstimateStatus::Exact },
            hardlink_count,
        }
    }
}

/// Columnar Structure-of-Arrays container holding up to 1024 regular-file FRN records.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PackedFrnChunk {
    pub bitmap: PresenceBitmap,
    pub seq: Vec<u16>,
    pub parent_mft: Vec<u32>,
    pub parent_seq: Vec<u16>,
    pub clusters: Vec<u32>,
    pub meta: Vec<u8>,
}

impl PackedFrnChunk {
    /// Builds a chunk directly in O(N) from records sorted strictly by ascending `slot`.
    pub fn from_sorted_records(records: &[PackedFrnRecord]) -> Self {
        let cap = records.len();
        let mut chunk = Self {
            bitmap: PresenceBitmap::default(),
            seq: Vec::with_capacity(cap),
            parent_mft: Vec::with_capacity(cap),
            parent_seq: Vec::with_capacity(cap),
            clusters: Vec::with_capacity(cap),
            meta: Vec::with_capacity(cap),
        };
        for &rec in records {
            if chunk.bitmap.set(rec.slot) {
                let idx = chunk.bitmap.rank(rec.slot);
                chunk.seq[idx] = rec.seq;
                chunk.parent_mft[idx] = rec.parent_mft;
                chunk.parent_seq[idx] = rec.parent_seq;
                chunk.clusters[idx] = rec.clusters;
                chunk.meta[idx] = (rec.hardlink_raw << 1) | (rec.is_estimated as u8);
            } else {
                chunk.seq.push(rec.seq);
                chunk.parent_mft.push(rec.parent_mft);
                chunk.parent_seq.push(rec.parent_seq);
                chunk.clusters.push(rec.clusters);
                chunk.meta.push((rec.hardlink_raw << 1) | (rec.is_estimated as u8));
            }
        }
        chunk
    }

    /// Returns the number of live regular-file entries stored in this chunk.
    pub fn active_count(&self) -> usize {
        self.seq.len()
    }

    /// Returns true when the chunk holds zero active entries.
    pub fn is_empty(&self) -> bool {
        self.seq.is_empty()
    }

    /// Counts entries flagged as estimated inside this chunk.
    pub fn estimated_count(&self) -> usize {
        self.meta.iter().filter(|&&m| (m & 1) != 0).count()
    }

    /// Performs an O(1) POPCNT lookup verifying exact 16-bit sequence match.
    pub fn get_exact(&self, frn: Frn) -> Option<PackedFrnRecord> {
        let slot = frn_slot(frn);
        if !self.bitmap.is_set(slot) {
            return None;
        }
        let idx = self.bitmap.rank(slot);
        if self.seq[idx] != frn.sequence_number() {
            return None;
        }
        let (is_estimated, hardlink_raw) = unpack_meta(self.meta[idx]);
        Some(PackedFrnRecord {
            slot,
            seq: self.seq[idx],
            parent_mft: self.parent_mft[idx],
            parent_seq: self.parent_seq[idx],
            clusters: self.clusters[idx],
            is_estimated,
            hardlink_raw,
        })
    }

    /// Inserts or replaces a slot record while keeping columnar vectors slot-ordered.
    pub fn upsert(&mut self, rec: PackedFrnRecord) {
        let meta = (rec.hardlink_raw << 1) | (rec.is_estimated as u8);
        let idx = self.bitmap.rank(rec.slot);
        if self.bitmap.set(rec.slot) {
            self.seq[idx] = rec.seq;
            self.parent_mft[idx] = rec.parent_mft;
            self.parent_seq[idx] = rec.parent_seq;
            self.clusters[idx] = rec.clusters;
            self.meta[idx] = meta;
        } else {
            self.seq.insert(idx, rec.seq);
            self.parent_mft.insert(idx, rec.parent_mft);
            self.parent_seq.insert(idx, rec.parent_seq);
            self.clusters.insert(idx, rec.clusters);
            self.meta.insert(idx, meta);
        }
    }

    /// Removes the slot only if both `slot` and 16-bit `sequence_number` match `frn`.
    pub fn remove_exact(&mut self, frn: Frn) -> Option<PackedFrnRecord> {
        let slot = frn_slot(frn);
        if !self.bitmap.is_set(slot) {
            return None;
        }
        let idx = self.bitmap.rank(slot);
        if self.seq[idx] != frn.sequence_number() {
            return None;
        }
        self.bitmap.clear(slot);
        let seq = self.seq.remove(idx);
        let parent_mft = self.parent_mft.remove(idx);
        let parent_seq = self.parent_seq.remove(idx);
        let clusters = self.clusters.remove(idx);
        let meta = self.meta.remove(idx);
        let (is_estimated, hardlink_raw) = unpack_meta(meta);
        Some(PackedFrnRecord { slot, seq, parent_mft, parent_seq, clusters, is_estimated, hardlink_raw })
    }

    /// Reparents every entry matching `old_parent` to `new_parent`, returning `(moved_count, moved_clusters)`.
    pub fn reparent_matching(&mut self, old_parent: Frn, new_parent: Frn) -> (usize, i64) {
        let Ok(old_mft) = u32::try_from(old_parent.mft_index()) else { return (0, 0); };
        let Ok(new_mft) = u32::try_from(new_parent.mft_index()) else { return (0, 0); };
        let old_seq = old_parent.sequence_number();
        let new_seq = new_parent.sequence_number();
        let mut count = 0usize;
        let mut clusters = 0i64;
        for i in 0..self.seq.len() {
            if self.parent_mft[i] == old_mft && self.parent_seq[i] == old_seq {
                self.parent_mft[i] = new_mft;
                self.parent_seq[i] = new_seq;
                count += 1;
                clusters += self.clusters[i] as i64;
            }
        }
        (count, clusters)
    }

    /// Sums allocated clusters for every entry whose parent equals `parent_frn`.
    pub fn sum_clusters_for_parent(&self, parent_frn: Frn) -> i64 {
        let Ok(target_mft) = u32::try_from(parent_frn.mft_index()) else { return 0; };
        let target_seq = parent_frn.sequence_number();
        let mut total = 0i64;
        for i in 0..self.seq.len() {
            if self.parent_mft[i] == target_mft && self.parent_seq[i] == target_seq {
                total += self.clusters[i] as i64;
            }
        }
        total
    }

    /// Iterates all stored records in strictly ascending slot order.
    pub fn iter_records(&self) -> impl Iterator<Item = PackedFrnRecord> + '_ {
        self.bitmap.iter_set_slots().enumerate().map(|(i, slot)| {
            let (is_estimated, hardlink_raw) = unpack_meta(self.meta[i]);
            PackedFrnRecord {
                slot,
                seq: self.seq[i],
                parent_mft: self.parent_mft[i],
                parent_seq: self.parent_seq[i],
                clusters: self.clusters[i],
                is_estimated,
                hardlink_raw,
            }
        })
    }

    /// Encodes the chunk automatically choosing Raw SoA for tiny chunks and Varint/RLE otherwise.
    pub fn encode_auto(&self) -> (u8, Vec<u8>) {
        let codec = if self.active_count() < RAW_SOA_THRESHOLD { CODEC_RAW_SOA } else { CODEC_VARINT_RLE };
        (codec, self.encode_with_codec(codec))
    }

    /// Serializes the chunk using the requested `codec` (`CODEC_RAW_SOA` or `CODEC_VARINT_RLE`).
    pub fn encode_with_codec(&self, codec: u8) -> Vec<u8> {
        let count = self.seq.len();
        let cap = CHUNK_HEADER_BYTES + BITMAP_BYTES + if codec == CODEC_RAW_SOA { count * 13 } else { count * 6 };
        let mut buf = Vec::with_capacity(cap);
        buf.extend_from_slice(&[PACKED_CHUNK_VERSION, 0, 0, 0]);
        self.bitmap.write_to(&mut buf);
        match codec {
            CODEC_RAW_SOA => {
                for &v in &self.seq {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                for &v in &self.parent_mft {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                for &v in &self.parent_seq {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                for &v in &self.clusters {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                buf.extend_from_slice(&self.meta);
            }
            _ => {
                write_rle_u16(&mut buf, &self.seq);
                write_delta_u32(&mut buf, &self.parent_mft);
                write_rle_u16(&mut buf, &self.parent_seq);
                for &c in &self.clusters {
                    write_varint_u32(&mut buf, c);
                }
                write_rle_u8(&mut buf, &self.meta);
            }
        }
        buf
    }

    /// Deserializes a complete `PackedFrnChunk` from its SQLite BLOB payload.
    pub fn decode(codec: u8, payload: &[u8]) -> Result<Self> {
        let (bitmap, count) = decode_header_and_bitmap(payload)?;
        let mut cursor = CHUNK_HEADER_BYTES + BITMAP_BYTES;
        match codec {
            CODEC_RAW_SOA => {
                let expected = cursor + count * 13;
                if payload.len() != expected {
                    return Err(CoreError::Storage(format!("invalid raw chunk size: expected {expected}, got {}", payload.len())));
                }
                let mut seq = Vec::with_capacity(count);
                for _ in 0..count {
                    seq.push(u16::from_le_bytes([payload[cursor], payload[cursor + 1]]));
                    cursor += 2;
                }
                let mut parent_mft = Vec::with_capacity(count);
                for _ in 0..count {
                    parent_mft.push(u32::from_le_bytes([payload[cursor], payload[cursor + 1], payload[cursor + 2], payload[cursor + 3]]));
                    cursor += 4;
                }
                let mut parent_seq = Vec::with_capacity(count);
                for _ in 0..count {
                    parent_seq.push(u16::from_le_bytes([payload[cursor], payload[cursor + 1]]));
                    cursor += 2;
                }
                let mut clusters = Vec::with_capacity(count);
                for _ in 0..count {
                    clusters.push(u32::from_le_bytes([payload[cursor], payload[cursor + 1], payload[cursor + 2], payload[cursor + 3]]));
                    cursor += 4;
                }
                let meta = payload[cursor..cursor + count].to_vec();
                Ok(Self { bitmap, seq, parent_mft, parent_seq, clusters, meta })
            }
            CODEC_VARINT_RLE => {
                let seq = read_rle_u16(payload, &mut cursor, count)?;
                let parent_mft = read_delta_u32(payload, &mut cursor, count)?;
                let parent_seq = read_rle_u16(payload, &mut cursor, count)?;
                let mut clusters = Vec::with_capacity(count);
                for _ in 0..count {
                    clusters.push(read_varint_u32(payload, &mut cursor)?);
                }
                let meta = read_rle_u8(payload, &mut cursor, count)?;
                if cursor != payload.len() {
                    return Err(CoreError::Storage("trailing bytes in varint frn chunk".to_string()));
                }
                Ok(Self { bitmap, seq, parent_mft, parent_seq, clusters, meta })
            }
            other => Err(CoreError::Storage(format!("unsupported frn chunk codec: {other}"))),
        }
    }

    /// Performs a fast point lookup directly on a serialized BLOB (O(1) zero-alloc on Raw SoA and bitmap misses).
    pub fn lookup_in_blob(codec: u8, payload: &[u8], frn: Frn) -> Result<Option<PackedFrnRecord>> {
        let (bitmap, count) = decode_header_and_bitmap(payload)?;
        let slot = frn_slot(frn);
        if !bitmap.is_set(slot) {
            return Ok(None);
        }
        if codec == CODEC_RAW_SOA {
            let base = CHUNK_HEADER_BYTES + BITMAP_BYTES;
            let expected = base + count * 13;
            if payload.len() != expected {
                return Err(CoreError::Storage("invalid raw chunk size".to_string()));
            }
            let idx = bitmap.rank(slot);
            let seq_off = base + idx * 2;
            let seq = u16::from_le_bytes([payload[seq_off], payload[seq_off + 1]]);
            if seq != frn.sequence_number() {
                return Ok(None);
            }
            let pmft_off = base + count * 2 + idx * 4;
            let parent_mft = u32::from_le_bytes([payload[pmft_off], payload[pmft_off + 1], payload[pmft_off + 2], payload[pmft_off + 3]]);
            let pseq_off = base + count * 6 + idx * 2;
            let parent_seq = u16::from_le_bytes([payload[pseq_off], payload[pseq_off + 1]]);
            let clus_off = base + count * 8 + idx * 4;
            let clusters = u32::from_le_bytes([payload[clus_off], payload[clus_off + 1], payload[clus_off + 2], payload[clus_off + 3]]);
            let meta = payload[base + count * 12 + idx];
            let (is_estimated, hardlink_raw) = unpack_meta(meta);
            return Ok(Some(PackedFrnRecord { slot, seq, parent_mft, parent_seq, clusters, is_estimated, hardlink_raw }));
        }
        let decoded = Self::decode(codec, payload)?;
        Ok(decoded.get_exact(frn))
    }
}

fn decode_header_and_bitmap(payload: &[u8]) -> Result<(PresenceBitmap, usize)> {
    if payload.len() < CHUNK_HEADER_BYTES + BITMAP_BYTES {
        return Err(CoreError::Storage("truncated frn chunk header/bitmap".to_string()));
    }
    if payload[0] != PACKED_CHUNK_VERSION {
        return Err(CoreError::Storage(format!("unsupported frn chunk version: {}", payload[0])));
    }
    let bitmap = PresenceBitmap::read_from(&payload[CHUNK_HEADER_BYTES..CHUNK_HEADER_BYTES + BITMAP_BYTES])?;
    let count = bitmap.count_ones();
    if count > CHUNK_SIZE {
        return Err(CoreError::Storage("invalid active_count in frn chunk".to_string()));
    }
    Ok((bitmap, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn roundtrips_100k_random_frns_preserving_parent_seq_sparse_holes_and_hardlinks() {
        let mut by_chunk: HashMap<i64, Vec<FrnEntry>> = HashMap::new();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_rand = || -> u64 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut expected_entries = Vec::with_capacity(100_000);
        for i in 0..100_000u64 {
            let mft = if i < 200 {
                (i * 50_000) + (i % 7)
            } else {
                10_000_000 + i + (i / 400) * 19
            };
            let seq = ((next_rand() % 5) + 1) as u16;
            let parent_mft = 500 + ((i / 25) as u32);
            let parent_seq = (((i / 50) % 7) + 1) as u16;
            let clusters = if i % 4 == 0 { 0 } else { (next_rand() % 2048) as u32 };
            let is_est = i % 97 == 0;
            let hardlink_count = if i % 5000 == 0 { 300 } else { ((i % 3) + 1) as u16 };
            let entry = FrnEntry {
                frn: Frn(((seq as u64) << 48) | mft),
                parent_frn: Frn(((parent_seq as u64) << 48) | (parent_mft as u64)),
                name: String::new(),
                allocated_clusters: ClusterCount(clusters),
                is_dir: false,
                estimate_status: if is_est { EstimateStatus::Estimated } else { EstimateStatus::Exact },
                hardlink_count,
            };
            by_chunk.entry(frn_chunk_id(entry.frn)).or_default().push(entry.clone());
            expected_entries.push(entry);
        }
        let mut total_encoded_bytes = 0usize;
        let mut encoded_chunks: HashMap<i64, (u8, Vec<u8>)> = HashMap::new();
        for (&cid, list) in &by_chunk {
            let mut recs: Vec<PackedFrnRecord> = list.iter().map(|e| PackedFrnRecord::from_entry(e).unwrap()).collect();
            recs.sort_by_key(|r| r.slot);
            let chunk = PackedFrnChunk::from_sorted_records(&recs);
            for codec in [CODEC_RAW_SOA, CODEC_VARINT_RLE] {
                let blob = chunk.encode_with_codec(codec);
                let decoded = PackedFrnChunk::decode(codec, &blob).unwrap();
                assert_eq!(decoded, chunk);
                for e in list.iter().take(3) {
                    let hit = PackedFrnChunk::lookup_in_blob(codec, &blob, e.frn).unwrap().unwrap();
                    let extra = if e.hardlink_count > MAX_INLINE_HARDLINKS { Some(e.hardlink_count) } else { None };
                    assert_eq!(hit.into_entry(cid, extra), *e);
                }
            }
            let (auto_codec, blob) = chunk.encode_auto();
            total_encoded_bytes += blob.len();
            encoded_chunks.insert(cid, (auto_codec, blob));
        }
        let bytes_per_entry = total_encoded_bytes as f64 / expected_entries.len() as f64;
        assert!(bytes_per_entry < 8.5, "expected compact < 8.5 B/entry, got {bytes_per_entry:.2}");
        for e in expected_entries.iter().step_by(37) {
            let cid = frn_chunk_id(e.frn);
            let (codec, blob) = &encoded_chunks[&cid];
            let rec = PackedFrnChunk::lookup_in_blob(*codec, blob, e.frn).unwrap().unwrap();
            let extra = if e.hardlink_count > MAX_INLINE_HARDLINKS { Some(e.hardlink_count) } else { None };
            assert_eq!(rec.into_entry(cid, extra), *e);
            let wrong_seq_frn = Frn((((e.frn.sequence_number().wrapping_add(1)) as u64) << 48) | e.frn.mft_index());
            assert!(PackedFrnChunk::lookup_in_blob(*codec, blob, wrong_seq_frn).unwrap().is_none());
        }
    }

    #[test]
    fn upsert_remove_and_reparent_preserve_sequence_numbers() {
        let mut chunk = PackedFrnChunk::default();
        let parent_old = Frn((3u64 << 48) | 40);
        let parent_new = Frn((9u64 << 48) | 12);
        let f1 = FrnEntry { frn: Frn((2u64 << 48) | 10), parent_frn: parent_old, name: String::new(), allocated_clusters: ClusterCount(100), is_dir: false, estimate_status: EstimateStatus::Estimated, hardlink_count: 1 };
        let f2 = FrnEntry { frn: Frn((5u64 << 48) | 20), parent_frn: parent_old, name: String::new(), allocated_clusters: ClusterCount(50), is_dir: false, estimate_status: EstimateStatus::Exact, hardlink_count: 2 };
        chunk.upsert(PackedFrnRecord::from_entry(&f1).unwrap());
        chunk.upsert(PackedFrnRecord::from_entry(&f2).unwrap());
        assert_eq!(chunk.estimated_count(), 1);
        assert_eq!(chunk.sum_clusters_for_parent(parent_old), 150);
        assert_eq!(chunk.sum_clusters_for_parent(Frn(40)), 0, "must match full 64-bit parent_frn including seq");
        assert_eq!(chunk.reparent_matching(parent_old, parent_new), (2, 150));
        assert_eq!(chunk.get_exact(f1.frn).unwrap().into_entry(0, None).parent_frn, parent_new);
        assert!(chunk.remove_exact(Frn((99u64 << 48) | 10)).is_none(), "stale sequence must not delete active slot");
        assert!(chunk.remove_exact(f1.frn).is_some());
        assert_eq!(chunk.active_count(), 1);
        assert_eq!(chunk.estimated_count(), 0);
    }
}
