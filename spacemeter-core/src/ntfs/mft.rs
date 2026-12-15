use crate::error::{CoreError, Result};
use crate::model::{ClusterCount, ColdStartBaseline, ColdStartFileMeta, EstimateStatus, Frn, FrnEntry, UsnJournalState};
use crate::ntfs::usn::filetime_to_unix_secs;
use crate::ntfs::volume::{decode_utf16le_bytes, open_raw_volume_handle, open_volume_root_handle, query_filesystem_name, root_path, OwnedHandle};
use crate::storage::normalize_drive_letter;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use windows::Win32::Foundation::{GetLastError, ERROR_HANDLE_EOF, ERROR_MORE_DATA, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FileStandardInfo, GetFileInformationByHandleEx, OpenFileById, ReadFile, SetFilePointerEx, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BEGIN, FILE_FLAGS_AND_ATTRIBUTES, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0,
    FILE_ID_TYPE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_QUERY_USN_JOURNAL,
    MFT_ENUM_DATA_V0, NTFS_FILE_RECORD_INPUT_BUFFER, NTFS_FILE_RECORD_OUTPUT_BUFFER, NTFS_VOLUME_DATA_BUFFER,
    USN_JOURNAL_DATA_V0, USN_RECORD_V2,
};

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE_POINT: u32 = 0xC0;
const ATTR_END: u32 = 0xFFFF_FFFF;
const MFT_FLAG_IN_USE: u16 = 0x0001;
const MFT_FLAG_DIRECTORY: u16 = 0x0002;
const ATTR_FLAG_COMPRESSED: u16 = 0x0001;
const ATTR_FLAG_SPARSE: u16 = 0x8000;
const NTFS_RESERVED_MFT_RECORDS: u64 = 24;
const NTFS_ROOT_MFT_INDEX: u64 = 5;
const NTFS_EXTEND_MFT_INDEX: u64 = 11;
const STREAM_CHUNK_BYTES: usize = 1024 * 1024;
type MftVcnChunk = (u64, u64, Vec<(u64, u64)>);

/// Decoded intermediate record parsed from a single NTFS MFT FILE entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMftRecord {
    pub frn: Frn,
    pub base_record_frn: u64,
    pub parent_frn: Frn,
    pub name: String,
    pub allocated_bytes: u64,
    pub is_dir: bool,
    pub is_reparse_point: bool,
    pub hardlink_count: u16,
    pub has_attribute_list: bool,
    pub si_create_ts: i64,
    pub fn_create_ts: i64,
    pub last_write_ts: i64,
    pub data_runs: Vec<(u64, u64)>,
}

/// Applies the NTFS Update Sequence Array (USA) sector fixup in-place.
pub fn apply_usa_fixup(record: &mut [u8]) -> bool {
    if record.len() < 48 || &record[0..4] != b"FILE" {
        return false;
    }
    let usa_offset = u16::from_le_bytes([record[4], record[5]]) as usize;
    let usa_count = u16::from_le_bytes([record[6], record[7]]) as usize;
    if usa_count < 1 || usa_offset + usa_count * 2 > record.len() {
        return false;
    }
    let seq = [record[usa_offset], record[usa_offset + 1]];
    for i in 1..usa_count {
        let sector_end = i * 512;
        if sector_end > record.len() {
            return false;
        }
        let fixup_pos = sector_end - 2;
        if record[fixup_pos..sector_end] != seq {
            return false;
        }
        let orig_offset = usa_offset + i * 2;
        record[fixup_pos] = record[orig_offset];
        record[fixup_pos + 1] = record[orig_offset + 1];
    }
    true
}

/// Decodes NTFS non-resident mapping pairs into `(start_lcn, cluster_count)` extents.
pub fn parse_data_runs(runs: &[u8]) -> Vec<(u64, u64)> {
    parse_data_runs_with_vcn(runs).0
}

/// Decodes NTFS mapping pairs into physical `(start_lcn, cluster_count)` extents plus total VCN cluster span.
fn parse_data_runs_with_vcn(runs: &[u8]) -> (Vec<(u64, u64)>, u64) {
    let mut extents = Vec::new();
    let mut total_vcn_clusters = 0u64;
    let mut pos = 0usize;
    let mut current_lcn = 0i64;
    while pos < runs.len() {
        let header = runs[pos];
        if header == 0 {
            break;
        }
        pos += 1;
        let len_size = (header & 0x0F) as usize;
        let off_size = ((header >> 4) & 0x0F) as usize;
        if len_size == 0 || len_size > 8 || off_size > 8 || pos + len_size + off_size > runs.len() {
            break;
        }
        let mut cluster_count = 0u64;
        for i in 0..len_size {
            cluster_count |= (runs[pos + i] as u64) << (i * 8);
        }
        pos += len_size;
        total_vcn_clusters = total_vcn_clusters.saturating_add(cluster_count);
        if off_size > 0 {
            let mut lcn_delta = 0i64;
            for i in 0..off_size {
                lcn_delta |= (runs[pos + i] as i64) << (i * 8);
            }
            if (runs[pos + off_size - 1] & 0x80) != 0 && off_size < 8 {
                lcn_delta |= !0i64 << (off_size * 8);
            }
            pos += off_size;
            current_lcn = current_lcn.saturating_add(lcn_delta);
            if current_lcn >= 0 && cluster_count > 0 {
                extents.push((current_lcn as u64, cluster_count));
            }
        }
    }
    (extents, total_vcn_clusters)
}

/// Parses a single raw NTFS MFT record buffer into structured metadata.
pub fn parse_mft_record(raw: &[u8], fallback_record_num: u64, decode_runs: bool) -> Option<ParsedMftRecord> {
    if raw.len() < 48 || &raw[0..4] != b"FILE" {
        return None;
    }
    let flags = u16::from_le_bytes([raw[22], raw[23]]);
    if (flags & MFT_FLAG_IN_USE) == 0 {
        return None;
    }
    let mut buf = raw.to_vec();
    parse_mft_record_in_place(&mut buf, fallback_record_num, decode_runs)
}

fn parse_mft_record_in_place(buf: &mut [u8], fallback_record_num: u64, decode_runs: bool) -> Option<ParsedMftRecord> {
    if !apply_usa_fixup(buf) {
        return None;
    }
    let flags = u16::from_le_bytes([buf[22], buf[23]]);
    if (flags & MFT_FLAG_IN_USE) == 0 {
        return None;
    }
    let sequence = u16::from_le_bytes([buf[16], buf[17]]);
    let hardlink_count = u16::from_le_bytes([buf[18], buf[19]]).max(1);
    let first_attr = u16::from_le_bytes([buf[20], buf[21]]) as usize;
    let base_record_frn = u64::from_le_bytes(buf[32..40].try_into().ok()?);
    let rec_num_32 = u32::from_le_bytes(buf[44..48].try_into().ok()?) as u64;
    let record_num = if rec_num_32 == 0 && fallback_record_num != 0 { fallback_record_num } else { rec_num_32 };
    let frn = Frn(((sequence as u64) << 48) | (record_num & 0x0000_FFFF_FFFF_FFFF));
    let is_dir = (flags & MFT_FLAG_DIRECTORY) != 0;
    let mut best_name: Option<(u8, Frn, String, i64)> = None;
    let mut allocated_bytes = 0u64;
    let mut is_reparse_point = false;
    let mut has_attribute_list = false;
    let mut si_create_ts = 0i64;
    let mut last_write_ts = 0i64;
    let mut data_runs = Vec::new();
    let mut offset = first_attr;
    while offset + 8 <= buf.len() {
        let attr_type = u32::from_le_bytes(buf[offset..offset + 4].try_into().ok()?);
        if attr_type == ATTR_END {
            break;
        }
        let attr_len = u32::from_le_bytes(buf[offset + 4..offset + 8].try_into().ok()?) as usize;
        if attr_len < 16 || offset + attr_len > buf.len() {
            break;
        }
        let attr = &buf[offset..offset + attr_len];
        let non_resident = attr[8] != 0;
        let attr_name_len = attr[9];
        match attr_type {
            ATTR_STANDARD_INFORMATION if !non_resident && attr.len() >= 24 => {
                let content_len = u32::from_le_bytes(attr[16..20].try_into().ok()?) as usize;
                let content_off = u16::from_le_bytes([attr[20], attr[21]]) as usize;
                if content_off + 16 <= attr.len() && content_len >= 16 {
                    let body = &attr[content_off..attr.len().min(content_off + content_len)];
                    let create_ft = i64::from_le_bytes(body[0..8].try_into().ok()?);
                    let write_ft = i64::from_le_bytes(body[8..16].try_into().ok()?);
                    si_create_ts = filetime_to_unix_secs(create_ft).max(0);
                    last_write_ts = filetime_to_unix_secs(write_ft).max(0);
                }
            }
            ATTR_ATTRIBUTE_LIST => {
                has_attribute_list = true;
            }
            ATTR_REPARSE_POINT => {
                is_reparse_point = true;
            }
            ATTR_FILE_NAME if !non_resident && attr.len() >= 24 => {
                let content_len = u32::from_le_bytes(attr[16..20].try_into().ok()?) as usize;
                let content_off = u16::from_le_bytes([attr[20], attr[21]]) as usize;
                if content_off + 66 <= attr.len() && content_len >= 66 {
                    let body = &attr[content_off..attr.len().min(content_off + content_len)];
                    let parent_raw = u64::from_le_bytes(body[0..8].try_into().ok()?);
                    let fn_create_ft = i64::from_le_bytes(body[8..16].try_into().ok()?);
                    let fn_create = filetime_to_unix_secs(fn_create_ft).max(0);
                    let fn_flags = u32::from_le_bytes(body[56..60].try_into().ok()?);
                    if (fn_flags & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                        is_reparse_point = true;
                    }
                    let name_chars = body[64] as usize;
                    let namespace = body[65];
                    let name_end = 66 + name_chars * 2;
                    if name_end <= body.len() {
                        let name = decode_utf16le_bytes(&body[66..name_end]);
                        let priority = match namespace {
                            1 | 3 => 3,
                            0 => 2,
                            _ => 1,
                        };
                        if best_name.as_ref().is_none_or(|(p, _, _, _)| priority > *p) {
                            best_name = Some((priority, Frn(parent_raw), name, fn_create));
                        }
                    }
                }
            }
            ATTR_DATA if non_resident && attr.len() >= 64 => {
                let starting_vcn = u64::from_le_bytes(attr[16..24].try_into().ok()?);
                if starting_vcn == 0 {
                    let attr_flags = u16::from_le_bytes([attr[12], attr[13]]);
                    let on_disk = if (attr_flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_SPARSE)) != 0 && attr.len() >= 72 {
                        u64::from_le_bytes(attr[64..72].try_into().ok()?)
                    } else {
                        u64::from_le_bytes(attr[40..48].try_into().ok()?)
                    };
                    allocated_bytes = allocated_bytes.saturating_add(on_disk);
                }
                if decode_runs && attr_name_len == 0 {
                    let run_off = u16::from_le_bytes([attr[32], attr[33]]) as usize;
                    if run_off < attr.len() {
                        data_runs.extend(parse_data_runs(&attr[run_off..]));
                    }
                }
            }
            _ => {}
        }
        offset += attr_len;
    }
    let (parent_frn, name, fn_create_ts) = best_name.map(|(_, p, n, ts)| (p, n, ts)).unwrap_or((Frn(0), String::new(), 0));
    Some(ParsedMftRecord { frn, base_record_frn, parent_frn, name, allocated_bytes, is_dir, is_reparse_point, hardlink_count, has_attribute_list, si_create_ts, fn_create_ts, last_write_ts, data_runs })
}

/// Merges extension MFT records, deduplicates hard links by FRN, and filters directory reparse points.
pub fn finalize_mft_records(records: Vec<ParsedMftRecord>, cluster_size: u32) -> Result<Vec<FrnEntry>> {
    Ok(finalize_mft_cold_start(records, cluster_size, false)?.entries)
}

/// Returns true when an MFT index is a reserved NTFS system metafile (excluding root directory 5).
fn is_ntfs_system_metafile(mft_index: u64) -> bool {
    mft_index < NTFS_RESERVED_MFT_RECORDS && mft_index != NTFS_ROOT_MFT_INDEX
}

fn is_under_ntfs_extend(mft_index: u64, parent_idx_map: &HashMap<u64, u64>, cache: &mut HashMap<u64, bool>) -> bool {
    if let Some(&cached) = cache.get(&mft_index) {
        return cached;
    }
    let mut chain = Vec::new();
    let mut cur = mft_index;
    let mut result = false;
    for _ in 0..64 {
        if let Some(&cached) = cache.get(&cur) {
            result = cached;
            break;
        }
        if cur == NTFS_EXTEND_MFT_INDEX {
            result = true;
            break;
        }
        if cur == NTFS_ROOT_MFT_INDEX || cur == 0 {
            break;
        }
        chain.push(cur);
        let Some(&next) = parent_idx_map.get(&cur) else { break };
        if next == cur {
            break;
        }
        cur = next;
    }
    for idx in chain {
        cache.insert(idx, result);
    }
    result
}

/// Finalizes parsed `$MFT` records into `FrnEntry` rows plus optional `ColdStartFileMeta` timestamps.
pub fn finalize_mft_cold_start(records: Vec<ParsedMftRecord>, cluster_size: u32, collect_timestamps: bool) -> Result<ColdStartBaseline> {
    let mut base_map: HashMap<u64, ParsedMftRecord> = HashMap::with_capacity(records.len());
    let mut ext_records: Vec<ParsedMftRecord> = Vec::new();
    for rec in records {
        if rec.base_record_frn != 0 {
            ext_records.push(rec);
        } else {
            let idx = rec.frn.mft_index();
            base_map.entry(idx).or_insert(rec);
        }
    }
    for ext in ext_records {
        let base_idx = Frn(ext.base_record_frn).mft_index();
        if let Some(base) = base_map.get_mut(&base_idx) {
            base.allocated_bytes = base.allocated_bytes.saturating_add(ext.allocated_bytes);
            base.si_create_ts = base.si_create_ts.max(ext.si_create_ts);
            base.last_write_ts = base.last_write_ts.max(ext.last_write_ts);
            if base.name.is_empty() && !ext.name.is_empty() {
                base.parent_frn = ext.parent_frn;
                base.name = ext.name;
                base.fn_create_ts = ext.fn_create_ts;
            }
        }
    }
    let parent_idx_map: HashMap<u64, u64> = base_map.iter().map(|(&idx, r)| (idx, r.parent_frn.mft_index())).collect();
    let mut extend_cache: HashMap<u64, bool> = HashMap::new();
    let mut entries = Vec::with_capacity(base_map.len());
    let mut file_timestamps = Vec::new();
    for (idx, rec) in base_map {
        // Exclude reserved NTFS metafiles ($MFT, $BadClus, $LogFile, $Extend, etc.) and $Extend descendants.
        if is_ntfs_system_metafile(idx) || is_under_ntfs_extend(idx, &parent_idx_map, &mut extend_cache) {
            continue;
        }
        if rec.is_dir && rec.is_reparse_point && idx != NTFS_ROOT_MFT_INDEX {
            continue;
        }
        if rec.name.is_empty() && idx != NTFS_ROOT_MFT_INDEX {
            continue;
        }
        let clusters = ClusterCount::from_bytes(rec.allocated_bytes, cluster_size)?;
        if collect_timestamps && !rec.is_dir && clusters.0 > 0 && (rec.si_create_ts > 0 || rec.fn_create_ts > 0 || rec.last_write_ts > 0) {
            file_timestamps.push(ColdStartFileMeta { frn: rec.frn, si_create_ts: rec.si_create_ts, fn_create_ts: rec.fn_create_ts, last_write_ts: rec.last_write_ts });
        }
        entries.push(FrnEntry {
            frn: rec.frn,
            parent_frn: rec.parent_frn,
            name: rec.name,
            allocated_clusters: clusters,
            is_dir: rec.is_dir,
            estimate_status: EstimateStatus::Exact,
            hardlink_count: rec.hardlink_count,
        });
    }
    Ok(ColdStartBaseline { entries, file_timestamps })
}

/// Queries active NTFS USN journal metadata for a volume (requires Admin).
pub fn query_usn_journal_state(drive_letter: &str) -> Result<UsnJournalState> {
    let handle = open_raw_volume_handle(drive_letter)?;
    let mut journal = USN_JOURNAL_DATA_V0::default();
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle.0,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut journal as *mut _ as *mut c_void),
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            Some(&mut returned),
            None,
        )
        .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
    }
    Ok(UsnJournalState {
        journal_id: journal.UsnJournalID,
        first_usn: journal.FirstUsn,
        next_usn: journal.NextUsn,
        lowest_valid_usn: journal.LowestValidUsn,
    })
}

#[allow(clippy::too_many_arguments)]
fn try_scan_via_mft_stream(
    handle: HANDLE,
    mft_zero: &[u8],
    source_label: &str,
    drive_letter: &str,
    cluster_size: u32,
    rec_size: usize,
    mft_valid_len: u64,
    collect_timestamps: bool,
) -> std::result::Result<ColdStartBaseline, String> {
    let runs = collect_mft_data_runs(handle, mft_zero, cluster_size, rec_size, mft_valid_len).map_err(|e| {
        let msg = format!("{source_label} run collection failed ({e})");
        eprintln!("spacemeter-core: $MFT {msg} on {drive_letter}");
        msg
    })?;
    if runs.is_empty() {
        return Err(format!("{source_label} produced empty $MFT data runs"));
    }
    let records = stream_mft_extents(handle, &runs, cluster_size, rec_size, mft_valid_len).map_err(|e| {
        let msg = format!("{source_label} stream failed ({e})");
        eprintln!("spacemeter-core: $MFT {msg} on {drive_letter}");
        msg
    })?;
    finalize_mft_cold_start(records, cluster_size, collect_timestamps).map_err(|e| format!("finalize error ({e})"))
}

/// Scans an NTFS volume baseline by streaming `$MFT` extents sequentially (with USN fallback).
pub fn scan_ntfs_mft_baseline(drive_letter: &str) -> Result<Vec<FrnEntry>> {
    Ok(scan_ntfs_mft_internal(drive_letter, false)?.entries)
}

/// Scans an NTFS volume baseline along with `$STANDARD_INFORMATION` and `$FILE_NAME` timestamps in one `$MFT` pass.
pub fn scan_ntfs_mft_cold_start(drive_letter: &str) -> Result<ColdStartBaseline> {
    scan_ntfs_mft_internal(drive_letter, true)
}

fn scan_ntfs_mft_internal(drive_letter: &str, collect_timestamps: bool) -> Result<ColdStartBaseline> {
    let fs_name = query_filesystem_name(&root_path(drive_letter))?;
    if !fs_name.eq_ignore_ascii_case("NTFS") {
        return Err(CoreError::UnsupportedFilesystem { volume: normalize_drive_letter(drive_letter), fs_name });
    }
    let vol_handle = open_raw_volume_handle(drive_letter)?;
    let vol_data = query_ntfs_volume_data(vol_handle.0)?;
    let cluster_size = vol_data.BytesPerCluster;
    let rec_size = (vol_data.BytesPerFileRecordSegment as usize).max(1024);
    let mft_valid_len = vol_data.MftValidDataLength.max(0) as u64;
    let fallback_reason = match read_single_mft_record(vol_handle.0, 0, rec_size) {
        Ok(mft_zero) => match try_scan_via_mft_stream(vol_handle.0, &mft_zero, "FSCTL record 0", drive_letter, cluster_size, rec_size, mft_valid_len, collect_timestamps) {
            Ok(baseline) => return Ok(baseline),
            Err(reason) => reason,
        },
        Err(e) => {
            let reason = format!("FSCTL record 0 read error ({e})");
            eprintln!("spacemeter-core: $MFT {reason} on {drive_letter}");
            reason
        }
    };
    let final_reason = match read_raw_mft_record_zero(vol_handle.0, &vol_data, rec_size) {
        Ok(raw_zero) => match try_scan_via_mft_stream(vol_handle.0, &raw_zero, "raw MftStartLcn record 0", drive_letter, cluster_size, rec_size, mft_valid_len, collect_timestamps) {
            Ok(baseline) => return Ok(baseline),
            Err(reason) => reason,
        },
        Err(e) => format!("{fallback_reason}; raw MftStartLcn failed ({e})"),
    };
    eprintln!("spacemeter-core: using fallback USN baseline on {drive_letter} ({final_reason})");
    let entries = fallback_enum_usn_baseline(drive_letter, vol_handle.0, cluster_size)?;
    Ok(ColdStartBaseline { entries, file_timestamps: Vec::new() })
}

/// Queries allocated bytes and hardlink count for a single file via `OpenFileById`.
pub fn query_file_allocated_by_frn(drive_letter: &str, frn: Frn) -> Result<Option<(u64, u16)>> {
    let root_handle = open_volume_root_handle(drive_letter)?;
    query_file_allocated_with_root(root_handle.0, frn)
}

/// Queries allocated bytes and hardlink counts across `frns` while holding one root handle.
pub fn query_files_allocated_batch(drive_letter: &str, frns: &[Frn]) -> Result<Vec<Option<(u64, u16)>>> {
    if frns.is_empty() {
        return Ok(Vec::new());
    }
    let root_handle = open_volume_root_handle(drive_letter)?;
    let mut out = Vec::with_capacity(frns.len());
    for &frn in frns {
        out.push(query_file_allocated_with_root(root_handle.0, frn)?);
    }
    Ok(out)
}

/// Queries allocated bytes and hardlink count using an already-opened volume root handle.
pub fn query_file_allocated_with_root(root_handle: HANDLE, frn: Frn) -> Result<Option<(u64, u16)>> {
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FILE_ID_TYPE(0),
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: frn.0 as i64 },
    };
    let opened = unsafe {
        OpenFileById(root_handle, &desc, FILE_READ_ATTRIBUTES.0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, None, FILE_FLAGS_AND_ATTRIBUTES(0))
    };
    let Ok(file_handle) = opened else { return Ok(None); };
    let _guard = OwnedHandle(file_handle);
    let mut info = FILE_STANDARD_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(file_handle, FileStandardInfo, &mut info as *mut _ as *mut c_void, size_of::<FILE_STANDARD_INFO>() as u32).is_ok()
    };
    if !ok {
        return Ok(None);
    }
    let alloc = info.AllocationSize.max(0) as u64;
    let links = info.NumberOfLinks.clamp(1, u16::MAX as u32) as u16;
    Ok(Some((alloc, links)))
}

fn query_ntfs_volume_data(handle: HANDLE) -> Result<NTFS_VOLUME_DATA_BUFFER> {
    let mut data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_NTFS_VOLUME_DATA,
            None,
            0,
            Some(&mut data as *mut _ as *mut c_void),
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            Some(&mut returned),
            None,
        )
        .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
    }
    Ok(data)
}

fn read_single_mft_record(handle: HANDLE, record_num: u64, rec_size: usize) -> Result<Vec<u8>> {
    let input = NTFS_FILE_RECORD_INPUT_BUFFER { FileReferenceNumber: record_num as i64 };
    let out_size = size_of::<NTFS_FILE_RECORD_OUTPUT_BUFFER>() + rec_size + 64;
    let mut out_buf = vec![0u8; out_size];
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_NTFS_FILE_RECORD,
            Some(&input as *const _ as *const c_void),
            size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
            Some(out_buf.as_mut_ptr() as *mut c_void),
            out_buf.len() as u32,
            Some(&mut returned),
            None,
        )
        .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
    }
    let header_offset = std::mem::offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
    if (returned as usize) < header_offset + 48 {
        return Err(CoreError::Storage("short MFT record response".to_string()));
    }
    let returned_rec_num = u64::from_le_bytes(out_buf[0..8].try_into().unwrap_or([0; 8])) & 0x0000_FFFF_FFFF_FFFF;
    if returned_rec_num != (record_num & 0x0000_FFFF_FFFF_FFFF) {
        return Err(CoreError::Storage(format!("MFT record mismatch: requested {record_num}, got {returned_rec_num}")));
    }
    let file_rec_len = u32::from_le_bytes(out_buf[8..12].try_into().unwrap_or([0; 4])) as usize;
    let copy_len = if file_rec_len == 0 { rec_size } else { file_rec_len.min(rec_size) };
    if copy_len < 48 || (returned as usize) < header_offset + copy_len {
        return Err(CoreError::Storage("short MFT record payload".to_string()));
    }
    Ok(out_buf[header_offset..header_offset + copy_len].to_vec())
}

fn read_raw_mft_record_zero(handle: HANDLE, vol_data: &NTFS_VOLUME_DATA_BUFFER, rec_size: usize) -> Result<Vec<u8>> {
    if vol_data.MftStartLcn <= 0 {
        return Err(CoreError::Storage("invalid $MFT start LCN".to_string()));
    }
    let cluster_size = vol_data.BytesPerCluster.max(512);
    let clusters_needed = (rec_size as u64).div_ceil(cluster_size as u64).max(1);
    let raw = read_raw_extents(handle, &[(vol_data.MftStartLcn as u64, clusters_needed)], cluster_size, rec_size)?;
    if raw.len() < rec_size {
        return Err(CoreError::Storage("short raw $MFT record 0 read".to_string()));
    }
    Ok(raw)
}

fn extract_attr_data_vcn_runs(fixed_record: &[u8]) -> Vec<MftVcnChunk> {
    if fixed_record.len() < 48 || &fixed_record[0..4] != b"FILE" {
        return Vec::new();
    }
    let first_attr = u16::from_le_bytes([fixed_record[20], fixed_record[21]]) as usize;
    let mut out = Vec::new();
    let mut offset = first_attr;
    while offset + 8 <= fixed_record.len() {
        let attr_type = u32::from_le_bytes(fixed_record[offset..offset + 4].try_into().unwrap_or([0; 4]));
        if attr_type == ATTR_END {
            break;
        }
        let attr_len = u32::from_le_bytes(fixed_record[offset + 4..offset + 8].try_into().unwrap_or([0; 4])) as usize;
        if attr_len < 16 || offset + attr_len > fixed_record.len() {
            break;
        }
        let attr = &fixed_record[offset..offset + attr_len];
        // Non-resident extension $DATA headers (starting_vcn > 0) may start runs at offset 40.
        if attr_type == ATTR_DATA && attr[8] != 0 && attr[9] == 0 && attr.len() >= 40 {
            let starting_vcn = u64::from_le_bytes(attr[16..24].try_into().unwrap_or([0; 8]));
            let run_off = u16::from_le_bytes([attr[32], attr[33]]) as usize;
            if run_off < attr.len() {
                let (runs, vcn_span) = parse_data_runs_with_vcn(&attr[run_off..]);
                if vcn_span > 0 {
                    out.push((starting_vcn, vcn_span, runs));
                }
            }
        }
        offset += attr_len;
    }
    out
}

fn parse_attribute_list_data_ext_records(bytes: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 24 <= bytes.len() {
        let entry_type = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap_or([0; 4]));
        let entry_len = u16::from_le_bytes([bytes[off + 4], bytes[off + 5]]) as usize;
        let name_len = bytes[off + 6];
        if entry_len < 24 || off + entry_len > bytes.len() {
            break;
        }
        if entry_type == ATTR_DATA && name_len == 0 {
            let file_ref = u64::from_le_bytes(bytes[off + 16..off + 24].try_into().unwrap_or([0; 8]));
            let rec_num = file_ref & 0x0000_FFFF_FFFF_FFFF;
            if rec_num != 0 && !out.contains(&rec_num) {
                out.push(rec_num);
            }
        }
        off += entry_len;
    }
    out
}

fn read_raw_extents(handle: HANDLE, extents: &[(u64, u64)], cluster_size: u32, max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(max_bytes);
    let align = (cluster_size as usize).max(512);
    let mut chunk_buf = vec![0u8; STREAM_CHUNK_BYTES.max(align)];
    for &(start_lcn, clusters) in extents {
        if out.len() >= max_bytes {
            break;
        }
        let mut disk_offset = start_lcn.saturating_mul(cluster_size as u64);
        let mut remaining = clusters.saturating_mul(cluster_size as u64);
        while remaining > 0 && out.len() < max_bytes {
            let mut new_pos = 0i64;
            unsafe {
                SetFilePointerEx(handle, disk_offset as i64, Some(&mut new_pos), FILE_BEGIN)
                    .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
            }
            let aligned_max = (chunk_buf.len() / align) * align;
            let want = (remaining as usize).min(aligned_max);
            let mut read_bytes = 0u32;
            unsafe {
                ReadFile(handle, Some(&mut chunk_buf[..want]), Some(&mut read_bytes), None)
                    .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
            }
            if read_bytes == 0 {
                break;
            }
            let take = (read_bytes as usize).min(max_bytes - out.len());
            out.extend_from_slice(&chunk_buf[..take]);
            disk_offset += read_bytes as u64;
            remaining = remaining.saturating_sub(read_bytes as u64);
        }
    }
    Ok(out)
}

fn has_valid_mft_attribute_chain(record: &[u8]) -> bool {
    if record.len() < 48 || &record[0..4] != b"FILE" {
        return false;
    }
    let usa_offset = u16::from_le_bytes([record[4], record[5]]) as usize;
    let usa_count = u16::from_le_bytes([record[6], record[7]]) as usize;
    let flags = u16::from_le_bytes([record[22], record[23]]);
    if usa_count < 1 || usa_offset < 42 || usa_offset + usa_count * 2 > record.len() || (flags & MFT_FLAG_IN_USE) == 0 {
        return false;
    }
    let first_attr = u16::from_le_bytes([record[20], record[21]]) as usize;
    if first_attr < 42 || first_attr + 4 > record.len() {
        return false;
    }
    let bytes_in_use = u32::from_le_bytes(record[24..28].try_into().unwrap_or([0; 4])) as usize;
    if bytes_in_use != 0 && (bytes_in_use < first_attr || bytes_in_use > record.len()) {
        return false;
    }
    let limit = if bytes_in_use == 0 { record.len() } else { bytes_in_use };
    let mut offset = first_attr;
    let mut attr_count = 0usize;
    while offset + 4 <= limit {
        let attr_type = u32::from_le_bytes(record[offset..offset + 4].try_into().unwrap_or([0; 4]));
        if attr_type == ATTR_END {
            return attr_count > 0;
        }
        if offset + 8 > limit {
            return false;
        }
        let attr_len = u32::from_le_bytes(record[offset + 4..offset + 8].try_into().unwrap_or([0; 4])) as usize;
        if attr_len < 16 || (attr_len & 3) != 0 || offset + attr_len > limit {
            return false;
        }
        attr_count += 1;
        offset += attr_len;
    }
    false
}

/// Validates a single MFT record from `FSCTL_GET_NTFS_FILE_RECORD`, applying USA fixup only if unapplied.
fn prepare_fsctl_mft_record(record: &mut [u8]) -> std::result::Result<(), String> {
    if record.len() < 48 {
        return Err(format!("short MFT record ({} bytes)", record.len()));
    }
    if &record[0..4] != b"FILE" {
        return Err(format!("unexpected MFT signature {:?}", &record[0..4]));
    }
    if apply_usa_fixup(record) {
        return Ok(());
    }
    // Windows `FSCTL_GET_NTFS_FILE_RECORD` commonly returns cached records with USA fixups already applied.
    if has_valid_mft_attribute_chain(record) {
        return Ok(());
    }
    let usa_off = u16::from_le_bytes([record[4], record[5]]);
    let usa_cnt = u16::from_le_bytes([record[6], record[7]]);
    let first_attr = u16::from_le_bytes([record[20], record[21]]);
    let bytes_in_use = u32::from_le_bytes(record[24..28].try_into().unwrap_or([0; 4]));
    Err(format!("corrupt USA fixup/attr layout (len={}, usa_off={usa_off}, usa_cnt={usa_cnt}, first_attr={first_attr}, in_use={bytes_in_use})", record.len()))
}

fn collect_mft_data_runs(handle: HANDLE, mft_zero_raw: &[u8], cluster_size: u32, rec_size: usize, mft_valid_len: u64) -> Result<Vec<(u64, u64)>> {
    let mut buf = mft_zero_raw.to_vec();
    prepare_fsctl_mft_record(&mut buf).map_err(|reason| CoreError::Storage(format!("invalid $MFT record 0 ({reason})")))?;
    let mut chunks = extract_attr_data_vcn_runs(&buf);
    let first_attr = u16::from_le_bytes([buf[20], buf[21]]) as usize;
    let mut offset = first_attr;
    let mut ext_recs = Vec::new();
    while offset + 8 <= buf.len() {
        let attr_type = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap_or([0; 4]));
        if attr_type == ATTR_END {
            break;
        }
        let attr_len = u32::from_le_bytes(buf[offset + 4..offset + 8].try_into().unwrap_or([0; 4])) as usize;
        if attr_len < 16 || offset + attr_len > buf.len() {
            break;
        }
        let attr = &buf[offset..offset + attr_len];
        if attr_type == ATTR_ATTRIBUTE_LIST {
            let al_bytes = if attr[8] == 0 && attr.len() >= 24 {
                let clen = u32::from_le_bytes(attr[16..20].try_into().unwrap_or([0; 4])) as usize;
                let coff = u16::from_le_bytes([attr[20], attr[21]]) as usize;
                if coff + clen <= attr.len() { attr[coff..coff + clen].to_vec() } else { Vec::new() }
            } else if attr[8] != 0 && attr.len() >= 64 {
                let dlen = u64::from_le_bytes(attr[48..56].try_into().unwrap_or([0; 8])) as usize;
                let roff = u16::from_le_bytes([attr[32], attr[33]]) as usize;
                if roff < attr.len() && dlen > 0 {
                    let runs = parse_data_runs(&attr[roff..]);
                    read_raw_extents(handle, &runs, cluster_size, dlen.min(1024 * 1024))?
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            for rec_num in parse_attribute_list_data_ext_records(&al_bytes) {
                if !ext_recs.contains(&rec_num) {
                    ext_recs.push(rec_num);
                }
            }
        }
        offset += attr_len;
    }
    for ext_rec in ext_recs {
        let mut raw_ext = read_single_mft_record(handle, ext_rec, rec_size)?;
        prepare_fsctl_mft_record(&mut raw_ext).map_err(|reason| CoreError::Storage(format!("invalid $MFT ext record {ext_rec} ({reason})")))?;
        chunks.extend(extract_attr_data_vcn_runs(&raw_ext));
    }
    validate_mft_vcn_chunks_with_spans(chunks, cluster_size, rec_size, mft_valid_len)
}

/// Hard cap on bytes a single `$MFT` stream may cover, accommodating preallocated MFT tails.
pub fn mft_stream_byte_bound(mft_valid_len: u64, cluster_size: u32, rec_size: usize) -> u64 {
    let align = (cluster_size as u64).max(rec_size as u64).max(512);
    let rounded = mft_valid_len.div_ceil(align).saturating_mul(align);
    let slack = rounded.max(256 * 1024 * 1024);
    rounded.saturating_add(slack)
}

/// Validates contiguous `$DATA` VCN chunks and bounds total extent bytes against `mft_valid_len`.
pub fn validate_mft_vcn_chunks(chunks: Vec<(u64, Vec<(u64, u64)>)>, cluster_size: u32, mft_valid_len: u64) -> Result<Vec<(u64, u64)>> {
    let spanned = chunks
        .into_iter()
        .map(|(vcn, runs)| {
            let span: u64 = runs.iter().map(|&(_, c)| c).sum();
            (vcn, span, runs)
        })
        .collect();
    validate_mft_vcn_chunks_with_spans(spanned, cluster_size, 1024, mft_valid_len)
}

fn validate_mft_vcn_chunks_with_spans(
    mut chunks: Vec<MftVcnChunk>,
    cluster_size: u32,
    rec_size: usize,
    mft_valid_len: u64,
) -> Result<Vec<(u64, u64)>> {
    if mft_valid_len == 0 {
        return Err(CoreError::Storage("$MFT valid data length is 0; refusing unbounded stream".to_string()));
    }
    chunks.sort_by_key(|(vcn, _, _)| *vcn);
    chunks.dedup();
    let mut extents: Vec<(u64, u64)> = Vec::new();
    let mut expected_vcn: u64 = 0;
    let mut total_bytes: u64 = 0;
    for (starting_vcn, vcn_span, runs) in chunks {
        if starting_vcn != expected_vcn {
            return Err(CoreError::Storage(format!(
                "$MFT data-run VCN coverage broken: expected chunk at VCN {expected_vcn}, got {starting_vcn} (overlap or gap; refusing to stream)"
            )));
        }
        if vcn_span == 0 {
            return Err(CoreError::Storage("$MFT data run chunk with zero clusters".to_string()));
        }
        for &(start_lcn, clusters) in &runs {
            if clusters == 0 {
                return Err(CoreError::Storage("$MFT data run with zero clusters".to_string()));
            }
            total_bytes = total_bytes.saturating_add(clusters.saturating_mul(cluster_size as u64));
            extents.push((start_lcn, clusters));
        }
        expected_vcn = expected_vcn.saturating_add(vcn_span);
    }
    let bound = mft_stream_byte_bound(mft_valid_len, cluster_size, rec_size);
    if total_bytes > bound {
        return Err(CoreError::Storage(format!(
            "$MFT extents total {total_bytes} bytes exceeds bound {bound} (mft_valid_len={mft_valid_len}); runlist likely misparsed, refusing to stream"
        )));
    }
    Ok(extents)
}

/// Returns true when an enumeration cursor strictly advanced; a stalled cursor would
/// otherwise re-read the same page forever.
pub fn enum_cursor_advanced(previous: u64, next: u64) -> bool {
    next > previous
}

fn stream_mft_extents(
    handle: HANDLE,
    extents: &[(u64, u64)],
    cluster_size: u32,
    rec_size: usize,
    mft_valid_len: u64,
) -> Result<Vec<ParsedMftRecord>> {
    let mut records = Vec::new();
    let align = (cluster_size as usize).max(rec_size).max(512);
    let chunk_aligned = (STREAM_CHUNK_BYTES / align).max(1) * align;
    let mut buf = vec![0u8; chunk_aligned];
    let mut scratch = vec![0u8; rec_size];
    if mft_valid_len == 0 {
        return Err(CoreError::Storage("$MFT valid data length is 0; refusing unbounded stream".to_string()));
    }
    let valid_records_cap = mft_valid_len / rec_size as u64;
    let byte_bound = mft_stream_byte_bound(mft_valid_len, cluster_size, rec_size);
    let mut total_read: u64 = 0;
    let mut record_index = 0u64;
    for &(start_lcn, clusters) in extents {
        if record_index >= valid_records_cap {
            break;
        }
        let mut disk_offset = start_lcn.saturating_mul(cluster_size as u64);
        let mut extent_remaining = clusters.saturating_mul(cluster_size as u64);
        while extent_remaining >= rec_size as u64 && record_index < valid_records_cap {
            let mut new_pos = 0i64;
            unsafe {
                SetFilePointerEx(handle, disk_offset as i64, Some(&mut new_pos), FILE_BEGIN)
                    .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
            }
            let recs_left = valid_records_cap - record_index;
            let needed_aligned = recs_left
                .saturating_mul(rec_size as u64)
                .div_ceil(align as u64)
                .saturating_mul(align as u64)
                .min(extent_remaining);
            let want = ((needed_aligned as usize).min(buf.len()) / align) * align;
            if want == 0 {
                break;
            }
            let mut read_bytes = 0u32;
            unsafe {
                ReadFile(handle, Some(&mut buf[..want]), Some(&mut read_bytes), None)
                    .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
            }
            total_read = total_read.saturating_add(read_bytes as u64);
            if total_read > byte_bound {
                return Err(CoreError::Storage(format!(
                    "$MFT stream read {total_read} bytes exceeding bound {byte_bound} (mft_valid_len={mft_valid_len}); aborting scan"
                )));
            }
            let recs_read = ((read_bytes as usize) / rec_size).min((valid_records_cap - record_index) as usize);
            if recs_read == 0 {
                break;
            }
            for chunk in buf[..recs_read * rec_size].chunks_exact(rec_size) {
                if &chunk[0..4] == b"FILE" && (u16::from_le_bytes([chunk[22], chunk[23]]) & MFT_FLAG_IN_USE) != 0 {
                    scratch.copy_from_slice(chunk);
                    if let Some(parsed) = parse_mft_record_in_place(&mut scratch, record_index, false) {
                        records.push(parsed);
                    }
                }
                record_index += 1;
            }
            disk_offset += read_bytes as u64;
            extent_remaining = extent_remaining.saturating_sub(read_bytes as u64);
        }
    }
    Ok(records)
}

fn fallback_enum_usn_baseline(drive_letter: &str, vol_handle: HANDLE, cluster_size: u32) -> Result<Vec<FrnEntry>> {
    let root_handle = open_volume_root_handle(drive_letter)?;
    let mut enum_data = MFT_ENUM_DATA_V0 { StartFileReferenceNumber: 0, LowUsn: 0, HighUsn: i64::MAX };
    let mut out_buf = vec![0u8; 64 * 1024];
    let mut entries = Vec::new();
    loop {
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                vol_handle,
                FSCTL_ENUM_USN_DATA,
                Some(&enum_data as *const _ as *const c_void),
                size_of::<MFT_ENUM_DATA_V0>() as u32,
                Some(out_buf.as_mut_ptr() as *mut c_void),
                out_buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        if ok.is_err() {
            let err = unsafe { GetLastError() };
            if err == ERROR_HANDLE_EOF {
                break;
            }
            if err != ERROR_MORE_DATA {
                return Err(CoreError::Io(std::io::Error::from_raw_os_error(err.0 as i32)));
            }
        }
        if (returned as usize) <= size_of::<i64>() {
            break;
        }
        let next_frn = i64::from_le_bytes(out_buf[0..8].try_into().unwrap_or([0; 8])) as u64;
        if !enum_cursor_advanced(enum_data.StartFileReferenceNumber, next_frn) {
            return Err(CoreError::Storage(format!(
                "FSCTL_ENUM_USN_DATA cursor did not advance on {drive_letter} (stuck at FRN {next_frn} after {} entries); aborting enum",
                entries.len()
            )));
        }
        enum_data.StartFileReferenceNumber = next_frn;
        let mut offset = size_of::<i64>();
        while offset + size_of::<USN_RECORD_V2>() <= returned as usize {
            let rec_len = u32::from_le_bytes(out_buf[offset..offset + 4].try_into().unwrap_or([0; 4])) as usize;
            if rec_len == 0 || offset + rec_len > returned as usize {
                break;
            }
            let rec = unsafe { &*(out_buf.as_ptr().add(offset) as *const USN_RECORD_V2) };
            let is_dir = (rec.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let is_reparse = (rec.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
            let frn = Frn(rec.FileReferenceNumber);
            if !is_ntfs_system_metafile(frn.mft_index()) && !(is_dir && is_reparse && frn.mft_index() != 5) {
                let name_start = offset + rec.FileNameOffset as usize;
                let name_end = name_start + rec.FileNameLength as usize;
                if name_end <= offset + rec_len {
                    let name = decode_utf16le_bytes(&out_buf[name_start..name_end]);
                    let (alloc_bytes, links) = if is_dir {
                        (0, 1)
                    } else {
                        query_file_allocated_with_root(root_handle.0, frn)?.unwrap_or((0, 1))
                    };
                    entries.push(FrnEntry {
                        frn,
                        parent_frn: Frn(rec.ParentFileReferenceNumber),
                        name,
                        allocated_clusters: ClusterCount::from_ntfs_allocation(alloc_bytes, cluster_size)?,
                        is_dir,
                        estimate_status: EstimateStatus::Exact,
                        hardlink_count: links,
                    });
                }
            }
            offset += rec_len;
        }
    }
    if !ensure_root_directory_entry(&mut entries) && !entries.iter().any(|e| e.is_dir && e.frn.mft_index() == 5) {
        let canonical_root = Frn((5u64 << 48) | 5u64);
        entries.push(FrnEntry { frn: canonical_root, parent_frn: canonical_root, name: ".".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 });
    }
    Ok(entries)
}

/// Inserts a canonical NTFS root directory entry when child entries reference FRN index 5 without a root row.
pub fn ensure_root_directory_entry(entries: &mut Vec<FrnEntry>) -> bool {
    if entries.iter().any(|e| e.is_dir && (e.frn == e.parent_frn || e.frn.mft_index() == 5)) {
        return false;
    }
    let Some(inferred_root) = entries.iter().find(|e| e.parent_frn.mft_index() == 5 && e.parent_frn.0 != 0).map(|e| e.parent_frn) else {
        return false;
    };
    entries.push(FrnEntry { frn: inferred_root, parent_frn: inferred_root, name: ".".to_string(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn build_synthetic_mft_record(
        rec_num: u32,
        seq: u16,
        hardlinks: u16,
        is_dir: bool,
        base_frn: u64,
        parent_frn: u64,
        name: Option<(&str, u8)>,
        non_resident_alloc: Option<(u64, bool, Option<u64>)>,
        is_reparse: bool,
    ) -> Vec<u8> {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        let usa_off = 48u16;
        let usa_cnt = 3u16;
        rec[4..6].copy_from_slice(&usa_off.to_le_bytes());
        rec[6..8].copy_from_slice(&usa_cnt.to_le_bytes());
        rec[16..18].copy_from_slice(&seq.to_le_bytes());
        rec[18..20].copy_from_slice(&hardlinks.to_le_bytes());
        let first_attr = 56u16;
        rec[20..22].copy_from_slice(&first_attr.to_le_bytes());
        let flags = MFT_FLAG_IN_USE | if is_dir { MFT_FLAG_DIRECTORY } else { 0 };
        rec[22..24].copy_from_slice(&flags.to_le_bytes());
        rec[32..40].copy_from_slice(&base_frn.to_le_bytes());
        rec[44..48].copy_from_slice(&rec_num.to_le_bytes());
        let mut off = first_attr as usize;
        if let Some((fname, ns)) = name {
            let utf16: Vec<u16> = fname.encode_utf16().collect();
            let content_len = 66 + utf16.len() * 2;
            let attr_len = (24 + content_len + 7) & !7;
            rec[off..off + 4].copy_from_slice(&ATTR_FILE_NAME.to_le_bytes());
            rec[off + 4..off + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            rec[off + 8] = 0;
            rec[off + 16..off + 20].copy_from_slice(&(content_len as u32).to_le_bytes());
            rec[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
            let body = off + 24;
            rec[body..body + 8].copy_from_slice(&parent_frn.to_le_bytes());
            rec[body + 64] = utf16.len() as u8;
            rec[body + 65] = ns;
            for (idx, code) in utf16.iter().enumerate() {
                rec[body + 66 + idx * 2..body + 68 + idx * 2].copy_from_slice(&code.to_le_bytes());
            }
            off += attr_len;
        }
        if let Some((alloc, sparse, comp_size)) = non_resident_alloc {
            let attr_len = 72usize;
            rec[off..off + 4].copy_from_slice(&ATTR_DATA.to_le_bytes());
            rec[off + 4..off + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            rec[off + 8] = 1;
            let attr_flags = if sparse { ATTR_FLAG_SPARSE } else { 0 };
            rec[off + 12..off + 14].copy_from_slice(&attr_flags.to_le_bytes());
            rec[off + 40..off + 48].copy_from_slice(&alloc.to_le_bytes());
            if let Some(cs) = comp_size {
                rec[off + 64..off + 72].copy_from_slice(&cs.to_le_bytes());
            }
            off += attr_len;
        }
        if is_reparse {
            let attr_len = 24usize;
            rec[off..off + 4].copy_from_slice(&ATTR_REPARSE_POINT.to_le_bytes());
            rec[off + 4..off + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            off += attr_len;
        }
        rec[off..off + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        let fixup_seq = [0xAB, 0x00];
        let s1 = [rec[510], rec[511]];
        let s2 = [rec[1022], rec[1023]];
        rec[48..50].copy_from_slice(&fixup_seq);
        rec[50..52].copy_from_slice(&s1);
        rec[510..512].copy_from_slice(&fixup_seq);
        rec[52..54].copy_from_slice(&s2);
        rec[1022..1024].copy_from_slice(&fixup_seq);
        rec
    }

    #[test]
    fn parses_sparse_vhdx_hardlinks_extension_records_and_skips_junctions() {
        let vhdx_raw = build_synthetic_mft_record(100, 2, 1, false, 0, 5, Some(("ext4.vhdx", 1)), Some((100 * 1024 * 1024, true, Some(8 * 1024 * 1024))), false);
        let ext_raw = build_synthetic_mft_record(101, 1, 1, false, (2u64 << 48) | 100, 5, None, Some((4 * 1024 * 1024, false, None)), false);
        let hardlink_raw = build_synthetic_mft_record(200, 3, 4, false, 0, 5, Some(("shared.dll", 3)), Some((65_536, false, None)), false);
        let junction_raw = build_synthetic_mft_record(300, 1, 1, true, 0, 5, Some(("MyJunction", 1)), None, true);
        let parsed = vec![
            parse_mft_record(&vhdx_raw, 100, false).unwrap(),
            parse_mft_record(&ext_raw, 101, false).unwrap(),
            parse_mft_record(&hardlink_raw, 200, false).unwrap(),
            parse_mft_record(&junction_raw, 300, false).unwrap(),
        ];
        let entries = finalize_mft_records(parsed, 4096).unwrap();
        assert_eq!(entries.len(), 2);
        let vhdx = entries.iter().find(|e| e.name == "ext4.vhdx").unwrap();
        assert_eq!(vhdx.allocated_clusters.to_bytes(4096), 12 * 1024 * 1024);
        let dll = entries.iter().find(|e| e.name == "shared.dll").unwrap();
        assert_eq!(dll.hardlink_count, 4);
        assert_eq!(dll.allocated_clusters.to_bytes(4096), 65_536);
    }

    #[test]
    fn decodes_ntfs_mapping_pairs_with_signed_offsets() {
        let runs = [0x31, 0x10, 0x00, 0x01, 0x00, 0x11, 0x08, 0xF0, 0x00];
        let extents = parse_data_runs(&runs);
        assert_eq!(extents, vec![(256, 16), (240, 8)]);
    }

    #[test]
    fn rejects_torn_usa_sector_fixup() {
        let mut raw = build_synthetic_mft_record(10, 1, 1, false, 0, 5, Some(("bad.bin", 1)), None, false);
        raw[510] ^= 0xFF;
        assert!(parse_mft_record(&raw, 10, false).is_none());
    }

    #[test]
    fn parses_attribute_list_entries_and_sorts_vcn_data_runs() {
        let mut al = Vec::new();
        for (attr_type, name_len, ref_idx) in [(0x30u32, 0u8, 12u64), (0x80u32, 0u8, 88u64), (0x80u32, 4u8, 99u64), (0x80u32, 0u8, 42u64)] {
            let start = al.len();
            al.resize(start + 24, 0);
            al[start..start + 4].copy_from_slice(&attr_type.to_le_bytes());
            al[start + 4..start + 6].copy_from_slice(&24u16.to_le_bytes());
            al[start + 6] = name_len;
            al[start + 16..start + 24].copy_from_slice(&((1u64 << 48) | ref_idx).to_le_bytes());
        }
        assert_eq!(parse_attribute_list_data_ext_records(&al), vec![88, 42]);
        let mut ext = build_synthetic_mft_record(42, 1, 1, false, 0, 5, None, Some((4096, false, None)), false);
        assert!(apply_usa_fixup(&mut ext));
        let mut chunks = extract_attr_data_vcn_runs(&ext);
        chunks.push((100, 10, vec![(500, 10)]));
        chunks.sort_by_key(|(vcn, _, _)| *vcn);
        assert_eq!(chunks.last().unwrap().0, 100);
    }

    #[test]
    fn accepts_pre_fixed_fsctl_mft_record_and_rejects_broken_attr_chain() {
        let mut pre_fixed = build_synthetic_mft_record(0, 1, 1, false, 0, 5, Some(("$MFT", 3)), Some((4096, false, None)), false);
        assert!(apply_usa_fixup(&mut pre_fixed));
        pre_fixed[510..512].copy_from_slice(&[0x12, 0x34]);
        assert!(!apply_usa_fixup(&mut pre_fixed));
        assert!(prepare_fsctl_mft_record(&mut pre_fixed).is_ok());
        let mut broken = pre_fixed.clone();
        broken[56 + 4..56 + 8].copy_from_slice(&4u32.to_le_bytes());
        assert!(prepare_fsctl_mft_record(&mut broken).is_err());
    }

    #[test]
    fn extracts_standard_information_and_file_name_timestamps_for_cold_start() {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        rec[16..18].copy_from_slice(&2u16.to_le_bytes());
        rec[18..20].copy_from_slice(&1u16.to_le_bytes());
        rec[20..22].copy_from_slice(&56u16.to_le_bytes());
        rec[22..24].copy_from_slice(&MFT_FLAG_IN_USE.to_le_bytes());
        rec[44..48].copy_from_slice(&77u32.to_le_bytes());
        let mut off = 56usize;
        let si_len = 72usize;
        rec[off..off + 4].copy_from_slice(&ATTR_STANDARD_INFORMATION.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&(si_len as u32).to_le_bytes());
        rec[off + 16..off + 20].copy_from_slice(&48u32.to_le_bytes());
        rec[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
        let si_create_ft = (1_700_000_000i64 + 11_644_473_600) * 10_000_000;
        let si_write_ft = (1_705_000_000i64 + 11_644_473_600) * 10_000_000;
        rec[off + 24..off + 32].copy_from_slice(&si_create_ft.to_le_bytes());
        rec[off + 32..off + 40].copy_from_slice(&si_write_ft.to_le_bytes());
        off += si_len;
        let utf16: Vec<u16> = "archive.zip".encode_utf16().collect();
        let fn_content = 66 + utf16.len() * 2;
        let fn_len = (24 + fn_content + 7) & !7;
        rec[off..off + 4].copy_from_slice(&ATTR_FILE_NAME.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&(fn_len as u32).to_le_bytes());
        rec[off + 16..off + 20].copy_from_slice(&(fn_content as u32).to_le_bytes());
        rec[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
        let fn_body = off + 24;
        rec[fn_body..fn_body + 8].copy_from_slice(&5u64.to_le_bytes());
        let fn_create_ft = (1_730_000_000i64 + 11_644_473_600) * 10_000_000;
        rec[fn_body + 8..fn_body + 16].copy_from_slice(&fn_create_ft.to_le_bytes());
        rec[fn_body + 64] = utf16.len() as u8;
        rec[fn_body + 65] = 1;
        for (idx, code) in utf16.iter().enumerate() {
            rec[fn_body + 66 + idx * 2..fn_body + 68 + idx * 2].copy_from_slice(&code.to_le_bytes());
        }
        off += fn_len;
        rec[off..off + 4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&72u32.to_le_bytes());
        rec[off + 8] = 1;
        rec[off + 40..off + 48].copy_from_slice(&(64 * 1024u64).to_le_bytes());
        off += 72;
        rec[off..off + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        let seq = [0xCD, 0x00];
        let s1 = [rec[510], rec[511]];
        let s2 = [rec[1022], rec[1023]];
        rec[48..50].copy_from_slice(&seq);
        rec[50..52].copy_from_slice(&s1);
        rec[52..54].copy_from_slice(&s2);
        rec[510..512].copy_from_slice(&seq);
        rec[1022..1024].copy_from_slice(&seq);
        let parsed = parse_mft_record(&rec, 77, false).unwrap();
        assert_eq!(parsed.si_create_ts, 1_700_000_000);
        assert_eq!(parsed.fn_create_ts, 1_730_000_000);
        assert_eq!(parsed.last_write_ts, 1_705_000_000);
        let cs = finalize_mft_cold_start(vec![parsed], 4096, true).unwrap();
        assert_eq!(cs.file_timestamps.len(), 1);
        assert_eq!(cs.file_timestamps[0].fn_create_ts, 1_730_000_000);
    }

    #[test]
    fn validates_contiguous_mft_vcn_chunks_and_dedups_identical() {
        // Chunk at VCN 0 covers 100 clusters, chunk at VCN 100 covers 50; the first
        // chunk is duplicated identically (record 0 + extension record) and deduped.
        let chunks = vec![(100, vec![(5000, 50)]), (0, vec![(1000, 100)]), (0, vec![(1000, 100)])];
        let extents = validate_mft_vcn_chunks(chunks, 4096, 150 * 4096).unwrap();
        assert_eq!(extents, vec![(1000, 100), (5000, 50)]);
    }

    #[test]
    fn rejects_overlapping_or_gapped_mft_vcn_chunks() {
        // Overlap: second chunk starts before the first one ends.
        let overlap = vec![(0, vec![(1000, 100)]), (50, vec![(5000, 50)])];
        assert!(validate_mft_vcn_chunks(overlap, 4096, 150 * 4096).is_err());
        // Gap: VCN 100..200 missing.
        let gap = vec![(0, vec![(1000, 100)]), (200, vec![(5000, 50)])];
        assert!(validate_mft_vcn_chunks(gap, 4096, 250 * 4096).is_err());
        // Does not start at VCN 0.
        let no_head = vec![(100, vec![(5000, 50)])];
        assert!(validate_mft_vcn_chunks(no_head, 4096, 150 * 4096).is_err());
    }

    #[test]
    fn rejects_mft_extents_far_beyond_valid_length() {
        // 10 million clusters = ~41 GB of extents against a 600 KiB valid length:
        // a misparsed runlist must error instead of streaming the whole volume.
        let chunks = vec![(0, vec![(1000, 10_000_000)])];
        assert!(validate_mft_vcn_chunks(chunks, 4096, 150 * 4096).is_err());
        // Zero valid length never streams unbounded.
        let chunks = vec![(0, vec![(1000, 100)])];
        assert!(validate_mft_vcn_chunks(chunks, 4096, 0).is_err());
    }

    #[test]
    fn mft_stream_byte_bound_rounds_up_with_slack() {
        let bound = mft_stream_byte_bound(150 * 4096, 4096, 1024);
        assert!(bound >= 150 * 4096);
        assert!(bound <= 150 * 4096 + 256 * 1024 * 1024 + 4096);
        let big = mft_stream_byte_bound(4 * 1024 * 1024 * 1024, 4096, 1024);
        assert!(big >= 4 * 1024 * 1024 * 1024);
        assert!(big <= 8 * 1024 * 1024 * 1024);
    }

    #[test]
    fn enum_cursor_must_strictly_advance() {
        assert!(enum_cursor_advanced(0, 100));
        assert!(enum_cursor_advanced(100, 101));
        assert!(!enum_cursor_advanced(100, 100));
        assert!(!enum_cursor_advanced(100, 99));
    }

    #[test]
    fn filters_ntfs_system_metafiles_and_extend_descendants_while_keeping_root() {
        let root_raw = build_synthetic_mft_record(5, 5, 1, true, 0, 5, Some((".", 3)), None, false);
        let mft_raw = build_synthetic_mft_record(0, 1, 1, false, 0, 5, Some(("$MFT", 3)), Some((2 * 1024 * 1024 * 1024, false, None)), false);
        let badclus_raw = build_synthetic_mft_record(8, 8, 1, false, 0, 5, Some(("$BadClus", 3)), Some((400 * 1024 * 1024 * 1024, false, None)), false);
        let extend_raw = build_synthetic_mft_record(11, 11, 1, true, 0, 5, Some(("$Extend", 3)), None, false);
        let usnjrnl_raw = build_synthetic_mft_record(40, 1, 1, false, 0, (11u64 << 48) | 11, Some(("$UsnJrnl", 3)), Some((32 * 1024 * 1024, false, None)), false);
        let user_raw = build_synthetic_mft_record(50, 1, 1, false, 0, 5, Some(("$Recycle.Bin.txt", 3)), Some((8192, false, None)), false);
        let parsed = vec![
            parse_mft_record(&root_raw, 5, false).unwrap(),
            parse_mft_record(&mft_raw, 0, false).unwrap(),
            parse_mft_record(&badclus_raw, 8, false).unwrap(),
            parse_mft_record(&extend_raw, 11, false).unwrap(),
            parse_mft_record(&usnjrnl_raw, 40, false).unwrap(),
            parse_mft_record(&user_raw, 50, false).unwrap(),
        ];
        let entries = finalize_mft_records(parsed, 4096).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(entries.len(), 2);
        assert!(names.contains(&"."));
        assert!(names.contains(&"$Recycle.Bin.txt"));
    }

    #[test]
    fn accepts_short_extension_data_attr_and_sparse_vcn_span() {
        let mut ext = vec![0u8; 1024];
        ext[0..4].copy_from_slice(b"FILE");
        ext[20..22].copy_from_slice(&56u16.to_le_bytes());
        let off = 56usize;
        let attr_len = 48usize;
        ext[off..off + 4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        ext[off + 4..off + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
        ext[off + 8] = 1;
        ext[off + 16..off + 24].copy_from_slice(&100u64.to_le_bytes());
        ext[off + 32..off + 34].copy_from_slice(&40u16.to_le_bytes());
        ext[off + 40..off + 44].copy_from_slice(&[0x11, 0x10, 0x05, 0x00]);
        ext[off + attr_len..off + attr_len + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        let chunks = extract_attr_data_vcn_runs(&ext);
        assert_eq!(chunks, vec![(100, 16, vec![(5, 16)])]);
        let (extents, span) = parse_data_runs_with_vcn(&[0x11, 0x10, 0x05, 0x01, 0x04, 0x00]);
        assert_eq!(extents, vec![(5, 16)]);
        assert_eq!(span, 20);
        let validated = validate_mft_vcn_chunks_with_spans(vec![(0, 20, vec![(5, 16)]), (20, 10, vec![(50, 10)])], 4096, 1024, 30 * 4096).unwrap();
        assert_eq!(validated, vec![(5, 16), (50, 10)]);
    }
}
