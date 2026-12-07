use crate::error::{CoreError, Result};

/// Bit shift defining chunk slot capacity (`1 << 10 = 1024` MFT slots per chunk).
pub const CHUNK_SHIFT: u32 = 10;
/// Number of MFT slots covered by a single packed FRN chunk.
pub const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
/// Bitmask extracting the intra-chunk slot index from a 48-bit MFT index.
pub const CHUNK_SLOT_MASK: u64 = (CHUNK_SIZE as u64) - 1;
/// Number of 64-bit words in a `PresenceBitmap` (`1024 / 64 = 16`).
pub const BITMAP_WORDS: usize = CHUNK_SIZE / 64;
/// Fixed byte length of a serialized `PresenceBitmap` (`128` bytes).
pub const BITMAP_BYTES: usize = BITMAP_WORDS * 8;

/// Encodes a signed 64-bit integer into an unsigned ZigZag representation.
pub const fn zigzag_encode_i64(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// Decodes an unsigned ZigZag integer back into a signed 64-bit integer.
pub const fn zigzag_decode_i64(encoded: u64) -> i64 {
    ((encoded >> 1) as i64) ^ -((encoded & 1) as i64)
}

/// Encodes a signed 32-bit integer into an unsigned ZigZag representation.
pub const fn zigzag_encode_i32(value: i32) -> u32 {
    ((value << 1) ^ (value >> 31)) as u32
}

/// Decodes an unsigned ZigZag integer back into a signed 32-bit integer.
pub const fn zigzag_decode_i32(encoded: u32) -> i32 {
    ((encoded >> 1) as i32) ^ -((encoded & 1) as i32)
}

/// Appends an unsigned 64-bit LEB128 varint into `buf`.
pub fn write_varint_u64(buf: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Reads an unsigned 64-bit LEB128 varint from `data` advancing `cursor`.
pub fn read_varint_u64(data: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let Some(&byte) = data.get(*cursor) else {
            return Err(CoreError::Storage("truncated varint_u64 payload".to_string()));
        };
        *cursor += 1;
        if shift == 63 && (byte & 0xFE) != 0 {
            return Err(CoreError::Storage("varint_u64 overflow".to_string()));
        }
        result |= ((byte & 0x7F) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(CoreError::Storage("varint_u64 exceeded 10 bytes".to_string()))
}

/// Appends an unsigned 32-bit LEB128 varint into `buf`.
pub fn write_varint_u32(buf: &mut Vec<u8>, value: u32) {
    write_varint_u64(buf, value as u64);
}

/// Reads an unsigned 32-bit LEB128 varint from `data` advancing `cursor`.
pub fn read_varint_u32(data: &[u8], cursor: &mut usize) -> Result<u32> {
    let val = read_varint_u64(data, cursor)?;
    u32::try_from(val).map_err(|_| CoreError::Storage("varint_u32 overflow".to_string()))
}

/// Appends a signed 64-bit ZigZag + LEB128 varint into `buf`.
pub fn write_varint_i64(buf: &mut Vec<u8>, value: i64) {
    write_varint_u64(buf, zigzag_encode_i64(value));
}

/// Reads a signed 64-bit ZigZag + LEB128 varint from `data` advancing `cursor`.
pub fn read_varint_i64(data: &[u8], cursor: &mut usize) -> Result<i64> {
    Ok(zigzag_decode_i64(read_varint_u64(data, cursor)?))
}

/// Encodes a slice of `u16` values using run-length + varint coding.
pub fn write_rle_u16(buf: &mut Vec<u8>, values: &[u16]) {
    let mut idx = 0usize;
    while idx < values.len() {
        let val = values[idx];
        let mut run = 1usize;
        while idx + run < values.len() && values[idx + run] == val {
            run += 1;
        }
        write_varint_u32(buf, run as u32);
        write_varint_u32(buf, val as u32);
        idx += run;
    }
}

/// Decodes `count` run-length encoded `u16` values from `data`.
pub fn read_rle_u16(data: &[u8], cursor: &mut usize, count: usize) -> Result<Vec<u16>> {
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        let run = read_varint_u32(data, cursor)? as usize;
        if run == 0 || out.len().saturating_add(run) > count {
            return Err(CoreError::Storage("invalid rle_u16 run length".to_string()));
        }
        let raw_val = read_varint_u32(data, cursor)?;
        let val = u16::try_from(raw_val).map_err(|_| CoreError::Storage("rle_u16 value overflow".to_string()))?;
        out.resize(out.len() + run, val);
    }
    Ok(out)
}

/// Encodes a slice of `u8` values using run-length coding.
pub fn write_rle_u8(buf: &mut Vec<u8>, values: &[u8]) {
    let mut idx = 0usize;
    while idx < values.len() {
        let val = values[idx];
        let mut run = 1usize;
        while idx + run < values.len() && values[idx + run] == val {
            run += 1;
        }
        write_varint_u32(buf, run as u32);
        buf.push(val);
        idx += run;
    }
}

/// Decodes `count` run-length encoded `u8` values from `data`.
pub fn read_rle_u8(data: &[u8], cursor: &mut usize, count: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        let run = read_varint_u32(data, cursor)? as usize;
        if run == 0 || out.len().saturating_add(run) > count {
            return Err(CoreError::Storage("invalid rle_u8 run length".to_string()));
        }
        let Some(&val) = data.get(*cursor) else {
            return Err(CoreError::Storage("truncated rle_u8 value".to_string()));
        };
        *cursor += 1;
        out.resize(out.len() + run, val);
    }
    Ok(out)
}

/// Encodes a `u32` sequence via wrapping signed delta + ZigZag varint coding.
pub fn write_delta_u32(buf: &mut Vec<u8>, values: &[u32]) {
    let mut prev = 0u32;
    for &val in values {
        let delta = val.wrapping_sub(prev) as i32;
        write_varint_u32(buf, zigzag_encode_i32(delta));
        prev = val;
    }
}

/// Decodes `count` delta-encoded `u32` values from `data`.
pub fn read_delta_u32(data: &[u8], cursor: &mut usize, count: usize) -> Result<Vec<u32>> {
    let mut out = Vec::with_capacity(count);
    let mut prev = 0u32;
    for _ in 0..count {
        let delta = zigzag_decode_i32(read_varint_u32(data, cursor)?);
        prev = prev.wrapping_add(delta as u32);
        out.push(prev);
    }
    Ok(out)
}

/// Encodes a `u64` sequence via wrapping signed delta + ZigZag varint coding.
pub fn write_delta_u64(buf: &mut Vec<u8>, values: &[u64]) {
    let mut prev = 0u64;
    for &val in values {
        let delta = val.wrapping_sub(prev) as i64;
        write_varint_i64(buf, delta);
        prev = val;
    }
}

/// Decodes `count` delta-encoded `u64` values from `data`.
pub fn read_delta_u64(data: &[u8], cursor: &mut usize, count: usize) -> Result<Vec<u64>> {
    let mut out = Vec::with_capacity(count);
    let mut prev = 0u64;
    for _ in 0..count {
        let delta = read_varint_i64(data, cursor)?;
        prev = prev.wrapping_add(delta as u64);
        out.push(prev);
    }
    Ok(out)
}

/// Encodes monotonic or stepped `i64` timestamps using delta-of-delta ZigZag varints.
pub fn write_delta_of_delta_i64(buf: &mut Vec<u8>, values: &[i64]) {
    if values.is_empty() {
        return;
    }
    write_varint_i64(buf, values[0]);
    if values.len() == 1 {
        return;
    }
    let mut prev = values[1];
    let mut prev_delta = prev.wrapping_sub(values[0]);
    write_varint_i64(buf, prev_delta);
    for &val in &values[2..] {
        let delta = val.wrapping_sub(prev);
        let dod = delta.wrapping_sub(prev_delta);
        write_varint_i64(buf, dod);
        prev = val;
        prev_delta = delta;
    }
}

/// Decodes `count` delta-of-delta encoded `i64` timestamps from `data`.
pub fn read_delta_of_delta_i64(data: &[u8], cursor: &mut usize, count: usize) -> Result<Vec<i64>> {
    let mut out = Vec::with_capacity(count);
    if count == 0 {
        return Ok(out);
    }
    let first = read_varint_i64(data, cursor)?;
    out.push(first);
    if count == 1 {
        return Ok(out);
    }
    let mut prev_delta = read_varint_i64(data, cursor)?;
    let mut prev = first.wrapping_add(prev_delta);
    out.push(prev);
    for _ in 2..count {
        let dod = read_varint_i64(data, cursor)?;
        prev_delta = prev_delta.wrapping_add(dod);
        prev = prev.wrapping_add(prev_delta);
        out.push(prev);
    }
    Ok(out)
}

/// Packs boolean flags tightly into little-endian bytes (`ceil(len / 8)` bytes).
pub fn write_bitpacked_bools(buf: &mut Vec<u8>, flags: &[bool]) {
    let byte_len = flags.len().div_ceil(8);
    let start = buf.len();
    buf.resize(start + byte_len, 0u8);
    for (i, &flag) in flags.iter().enumerate() {
        if flag {
            buf[start + (i >> 3)] |= 1u8 << (i & 7);
        }
    }
}

/// Unpacks `count` bitpacked boolean flags from `data`.
pub fn read_bitpacked_bools(data: &[u8], cursor: &mut usize, count: usize) -> Result<Vec<bool>> {
    let byte_len = count.div_ceil(8);
    let end = cursor.saturating_add(byte_len);
    if end > data.len() {
        return Err(CoreError::Storage("truncated bitpacked bools".to_string()));
    }
    let slice = &data[*cursor..end];
    *cursor = end;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        out.push((slice[i >> 3] & (1u8 << (i & 7))) != 0);
    }
    Ok(out)
}

/// Fixed 1024-bit presence bitmap supporting O(1) hardware POPCNT rank lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PresenceBitmap {
    words: [u64; BITMAP_WORDS],
}

impl PresenceBitmap {
    /// Returns true when bit `slot` (`0..1024`) is present.
    pub const fn is_set(&self, slot: u16) -> bool {
        let idx = slot as usize;
        if idx >= CHUNK_SIZE {
            return false;
        }
        (self.words[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    /// Sets bit `slot` (`0..1024`) and returns its previous state.
    pub fn set(&mut self, slot: u16) -> bool {
        let idx = slot as usize;
        debug_assert!(idx < CHUNK_SIZE);
        let mask = 1u64 << (idx & 63);
        let prev = (self.words[idx >> 6] & mask) != 0;
        self.words[idx >> 6] |= mask;
        prev
    }

    /// Clears bit `slot` (`0..1024`) and returns its previous state.
    pub fn clear(&mut self, slot: u16) -> bool {
        let idx = slot as usize;
        debug_assert!(idx < CHUNK_SIZE);
        let mask = 1u64 << (idx & 63);
        let prev = (self.words[idx >> 6] & mask) != 0;
        self.words[idx >> 6] &= !mask;
        prev
    }

    /// Counts set bits strictly preceding `slot` using POPCNT (`.count_ones()`).
    pub const fn rank(&self, slot: u16) -> usize {
        let idx = slot as usize;
        let word_idx = idx >> 6;
        let bit_idx = idx & 63;
        let mut total = 0usize;
        let mut i = 0usize;
        while i < word_idx {
            total += self.words[i].count_ones() as usize;
            i += 1;
        }
        let low_mask = (1u64 << bit_idx) - 1;
        total + (self.words[word_idx] & low_mask).count_ones() as usize
    }

    /// Returns total number of active slots in the bitmap.
    pub const fn count_ones(&self) -> usize {
        let mut total = 0usize;
        let mut i = 0usize;
        while i < BITMAP_WORDS {
            total += self.words[i].count_ones() as usize;
            i += 1;
        }
        total
    }

    /// Serializes the 128-byte little-endian bitmap into `buf`.
    pub fn write_to(&self, buf: &mut Vec<u8>) {
        for word in self.words {
            buf.extend_from_slice(&word.to_le_bytes());
        }
    }

    /// Deserializes a 128-byte little-endian bitmap from the head of `data`.
    pub fn read_from(data: &[u8]) -> Result<Self> {
        if data.len() < BITMAP_BYTES {
            return Err(CoreError::Storage("truncated presence bitmap".to_string()));
        }
        let mut words = [0u64; BITMAP_WORDS];
        for (i, word) in words.iter_mut().enumerate() {
            let off = i * 8;
            *word = u64::from_le_bytes([
                data[off],
                data[off + 1],
                data[off + 2],
                data[off + 3],
                data[off + 4],
                data[off + 5],
                data[off + 6],
                data[off + 7],
            ]);
        }
        Ok(Self { words })
    }

    /// Iterates every active slot index in strictly ascending order.
    pub fn iter_set_slots(&self) -> impl Iterator<Item = u16> + '_ {
        BitmapSetIter { words: &self.words, word_idx: 0, cur: self.words[0] }
    }
}

struct BitmapSetIter<'a> {
    words: &'a [u64; BITMAP_WORDS],
    word_idx: usize,
    cur: u64,
}

impl Iterator for BitmapSetIter<'_> {
    type Item = u16;

    fn next(&mut self) -> Option<Self::Item> {
        while self.cur == 0 {
            self.word_idx += 1;
            if self.word_idx >= BITMAP_WORDS {
                return None;
            }
            self.cur = self.words[self.word_idx];
        }
        let tz = self.cur.trailing_zeros() as usize;
        self.cur &= self.cur - 1;
        Some(((self.word_idx << 6) + tz) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_zigzag_varint_rle_delta_dod_and_bools() {
        for v in [0i64, 1, -1, 63, -64, 127, -128, 1_000_000, -1_000_000, i64::MAX, i64::MIN] {
            assert_eq!(zigzag_decode_i64(zigzag_encode_i64(v)), v);
            let mut buf = Vec::new();
            write_varint_i64(&mut buf, v);
            let mut cur = 0;
            assert_eq!(read_varint_i64(&buf, &mut cur).unwrap(), v);
            assert_eq!(cur, buf.len());
        }
        for v in [0i32, 1, -1, i32::MAX, i32::MIN] {
            assert_eq!(zigzag_decode_i32(zigzag_encode_i32(v)), v);
        }
        let rle16 = vec![1u16, 1, 1, 2, 2, 65535, 0, 0, 0, 7];
        let mut buf = Vec::new();
        write_rle_u16(&mut buf, &rle16);
        let mut cur = 0;
        assert_eq!(read_rle_u16(&buf, &mut cur, rle16.len()).unwrap(), rle16);
        assert_eq!(cur, buf.len());
        let rle8 = vec![2u8, 2, 2, 3, 255, 255, 0];
        buf.clear();
        write_rle_u8(&mut buf, &rle8);
        cur = 0;
        assert_eq!(read_rle_u8(&buf, &mut cur, rle8.len()).unwrap(), rle8);
        let du32 = vec![5u32, 5, 5, 1000, 998, u32::MAX, 0, 42];
        buf.clear();
        write_delta_u32(&mut buf, &du32);
        cur = 0;
        assert_eq!(read_delta_u32(&buf, &mut cur, du32.len()).unwrap(), du32);
        let du64 = vec![5u64, (5u64 << 48) | 5, u64::MAX, 0, (0x9b00u64 << 48) | 12345];
        buf.clear();
        write_delta_u64(&mut buf, &du64);
        cur = 0;
        assert_eq!(read_delta_u64(&buf, &mut cur, du64.len()).unwrap(), du64);
        let ts = vec![1_700_000_000i64, 1_700_086_400, 1_700_172_800, 1_700_259_200, 1_700_345_600];
        buf.clear();
        write_delta_of_delta_i64(&mut buf, &ts);
        assert!(buf.len() < 16, "stepped timestamps must compress tightly, got {} bytes", buf.len());
        cur = 0;
        assert_eq!(read_delta_of_delta_i64(&buf, &mut cur, ts.len()).unwrap(), ts);
        let flags = vec![true, false, true, true, false, false, false, false, true, true];
        buf.clear();
        write_bitpacked_bools(&mut buf, &flags);
        assert_eq!(buf.len(), 2);
        cur = 0;
        assert_eq!(read_bitpacked_bools(&buf, &mut cur, flags.len()).unwrap(), flags);
    }

    #[test]
    fn presence_bitmap_rank_and_iter_match_sorted_slots() {
        let mut bm = PresenceBitmap::default();
        let slots = [0u16, 1, 63, 64, 65, 511, 512, 1022, 1023];
        for &s in &slots {
            assert!(!bm.set(s));
            assert!(bm.is_set(s));
        }
        assert_eq!(bm.count_ones(), slots.len());
        for (expected_rank, &s) in slots.iter().enumerate() {
            assert_eq!(bm.rank(s), expected_rank);
        }
        let mut raw = Vec::new();
        bm.write_to(&mut raw);
        assert_eq!(raw.len(), BITMAP_BYTES);
        let decoded = PresenceBitmap::read_from(&raw).unwrap();
        assert_eq!(decoded, bm);
        let collected: Vec<u16> = decoded.iter_set_slots().collect();
        assert_eq!(collected, slots);
        assert!(bm.clear(64));
        assert!(!bm.is_set(64));
        assert_eq!(bm.rank(65), 3);
    }
}
