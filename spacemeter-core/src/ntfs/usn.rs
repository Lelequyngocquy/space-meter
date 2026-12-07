use crate::error::{CoreError, Result};
use crate::model::{Frn, RawUsnRecord, UsnJournalState};
use crate::ntfs::volume::{decode_utf16le_bytes, open_raw_volume_handle};
use crate::storage::normalize_drive_letter;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use windows::Win32::Foundation::{GetLastError, ERROR_HANDLE_EOF, ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V0, USN_RECORD_V2};

const FILETIME_UNIX_EPOCH_DIFF_SECS: i64 = 11_644_473_600;
const USN_READ_BUFFER_BYTES: usize = 64 * 1024;

/// Single source of truth for NTFS USN reason and file attribute bitmasks.
pub mod reasons {
    pub const DATA_OVERWRITE: u32 = 0x0000_0001;
    pub const DATA_EXTEND: u32 = 0x0000_0002;
    pub const DATA_TRUNCATION: u32 = 0x0000_0004;
    pub const NAMED_DATA_EXTEND: u32 = 0x0000_0020;
    pub const NAMED_DATA_TRUNCATION: u32 = 0x0000_0040;
    pub const FILE_CREATE: u32 = 0x0000_0100;
    pub const FILE_DELETE: u32 = 0x0000_0200;
    pub const RENAME_OLD_NAME: u32 = 0x0000_1000;
    pub const RENAME_NEW_NAME: u32 = 0x0000_2000;
    pub const COMPRESSION_CHANGE: u32 = 0x0002_0000;
    pub const HARD_LINK_CHANGE: u32 = 0x0001_0000;
    pub const STREAM_CHANGE: u32 = 0x0020_0000;
    pub const CLOSE: u32 = 0x8000_0000;
    pub const SIZE_MUTATION_MASK: u32 = DATA_OVERWRITE | DATA_EXTEND | DATA_TRUNCATION | NAMED_DATA_EXTEND | NAMED_DATA_TRUNCATION | COMPRESSION_CHANGE | STREAM_CHANGE;
    pub const ATTR_DIRECTORY: u32 = 0x0000_0010;
    pub const ATTR_REPARSE_POINT: u32 = 0x0000_0400;
}

/// Converts a Windows 100-ns FILETIME tick count into Unix epoch seconds.
pub const fn filetime_to_unix_secs(filetime: i64) -> i64 {
    if filetime <= 0 {
        return 0;
    }
    (filetime / 10_000_000) - FILETIME_UNIX_EPOCH_DIFF_SECS
}

/// Parses a raw `FSCTL_READ_USN_JOURNAL` response buffer into `(next_usn, records)`.
pub fn parse_usn_response_buffer(buf: &[u8]) -> (i64, Vec<RawUsnRecord>) {
    if buf.len() < size_of::<i64>() {
        return (0, Vec::new());
    }
    let next_usn = i64::from_le_bytes(buf[0..8].try_into().unwrap_or([0; 8]));
    let mut records = Vec::new();
    let mut offset = size_of::<i64>();
    while offset + 60 <= buf.len() {
        let rec_len = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap_or([0; 4])) as usize;
        if rec_len < 60 || offset + rec_len > buf.len() {
            break;
        }
        let major_ver = u16::from_le_bytes([buf[offset + 4], buf[offset + 5]]);
        if major_ver == 2 {
            let frn = u64::from_le_bytes(buf[offset + 8..offset + 16].try_into().unwrap_or([0; 8]));
            let parent_frn = u64::from_le_bytes(buf[offset + 16..offset + 24].try_into().unwrap_or([0; 8]));
            let usn = i64::from_le_bytes(buf[offset + 24..offset + 32].try_into().unwrap_or([0; 8]));
            let timestamp_ft = i64::from_le_bytes(buf[offset + 32..offset + 40].try_into().unwrap_or([0; 8]));
            let reason = u32::from_le_bytes(buf[offset + 40..offset + 44].try_into().unwrap_or([0; 4]));
            let file_attributes = u32::from_le_bytes(buf[offset + 52..offset + 56].try_into().unwrap_or([0; 4]));
            let name_len = u16::from_le_bytes([buf[offset + 56], buf[offset + 57]]) as usize;
            let name_off = u16::from_le_bytes([buf[offset + 58], buf[offset + 59]]) as usize;
            let name_start = offset + name_off;
            let name_end = name_start + name_len;
            if name_end <= offset + rec_len {
                let file_name = decode_utf16le_bytes(&buf[name_start..name_end]);
                records.push(RawUsnRecord {
                    usn,
                    timestamp_unix: filetime_to_unix_secs(timestamp_ft),
                    frn: Frn(frn),
                    parent_frn: Frn(parent_frn),
                    reason,
                    file_attributes,
                    file_name,
                });
            }
        }
        offset += rec_len;
    }
    (next_usn, records)
}

/// Reads all NTFS USN journal records strictly after `start_usn` (requires Admin).
pub fn read_usn_journal_since(drive_letter: &str, journal_id: u64, start_usn: i64) -> Result<(Vec<RawUsnRecord>, i64)> {
    let handle = open_raw_volume_handle(drive_letter)?;
    let mut read_data = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: start_usn,
        ReasonMask: u32::MAX,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 0,
        UsnJournalID: journal_id,
    };
    let mut out_buf = vec![0u8; USN_READ_BUFFER_BYTES];
    let mut all_records = Vec::new();
    let mut latest_usn = start_usn;
    loop {
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                FSCTL_READ_USN_JOURNAL,
                Some(&read_data as *const _ as *const c_void),
                size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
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
            if err == ERROR_JOURNAL_ENTRY_DELETED || err == ERROR_JOURNAL_DELETE_IN_PROGRESS || err == ERROR_JOURNAL_NOT_ACTIVE {
                return Err(CoreError::UsnJournalWrapped { volume: normalize_drive_letter(drive_letter) });
            }
            return Err(CoreError::Io(std::io::Error::from_raw_os_error(err.0 as i32)));
        }
        let len = returned as usize;
        if len <= size_of::<i64>() {
            break;
        }
        let (next_usn, batch) = parse_usn_response_buffer(&out_buf[..len]);
        let got_any = !batch.is_empty();
        all_records.extend(batch);
        latest_usn = next_usn;
        if !got_any || next_usn <= read_data.StartUsn {
            break;
        }
        read_data.StartUsn = next_usn;
        let _ = size_of::<USN_RECORD_V2>();
    }
    Ok((all_records, latest_usn))
}

/// Pushes `batch` into a bounded ring keeping only the newest `max_records` below `end_usn`.
pub fn push_bounded_cold_start_usn(ring: &mut VecDeque<RawUsnRecord>, batch: Vec<RawUsnRecord>, end_usn: i64, max_records: usize) -> bool {
    let mut reached_end = false;
    for rec in batch {
        if rec.usn >= end_usn {
            reached_end = true;
            break;
        }
        if ring.len() >= max_records {
            ring.pop_front();
        }
        ring.push_back(rec);
    }
    reached_end
}

/// Reads pre-existing USN history `[first_usn .. next_usn)` bounded to the newest `max_records` entries.
pub fn read_usn_journal_cold_start(drive_letter: &str, journal: &UsnJournalState, max_records: usize) -> Result<Vec<RawUsnRecord>> {
    let start_usn = journal.first_usn.max(journal.lowest_valid_usn).max(0);
    if max_records == 0 || journal.next_usn <= start_usn {
        return Ok(Vec::new());
    }
    let handle = open_raw_volume_handle(drive_letter)?;
    let mut read_data = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: start_usn,
        ReasonMask: u32::MAX,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 0,
        UsnJournalID: journal.journal_id,
    };
    let mut out_buf = vec![0u8; USN_READ_BUFFER_BYTES];
    let mut ring: VecDeque<RawUsnRecord> = VecDeque::with_capacity(max_records.min(16_384));
    loop {
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                FSCTL_READ_USN_JOURNAL,
                Some(&read_data as *const _ as *const c_void),
                size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                Some(out_buf.as_mut_ptr() as *mut c_void),
                out_buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        if ok.is_err() {
            let err = unsafe { GetLastError() };
            if err == ERROR_HANDLE_EOF || err == ERROR_JOURNAL_ENTRY_DELETED || err == ERROR_JOURNAL_DELETE_IN_PROGRESS || err == ERROR_JOURNAL_NOT_ACTIVE {
                break;
            }
            return Err(CoreError::Io(std::io::Error::from_raw_os_error(err.0 as i32)));
        }
        let len = returned as usize;
        if len <= size_of::<i64>() {
            break;
        }
        let (next_usn, batch) = parse_usn_response_buffer(&out_buf[..len]);
        let got_any = !batch.is_empty();
        let reached_end = push_bounded_cold_start_usn(&mut ring, batch, journal.next_usn, max_records);
        if reached_end || !got_any || next_usn <= read_data.StartUsn || next_usn >= journal.next_usn {
            break;
        }
        read_data.StartUsn = next_usn;
    }
    Ok(ring.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_windows_filetime_to_unix_seconds() {
        let ft_2025 = (1_735_689_600i64 + FILETIME_UNIX_EPOCH_DIFF_SECS) * 10_000_000;
        assert_eq!(filetime_to_unix_secs(ft_2025), 1_735_689_600);
        assert_eq!(filetime_to_unix_secs(0), 0);
    }

    #[test]
    fn parses_synthetic_usn_v2_buffer() {
        let name_utf16: Vec<u16> = "ext4.vhdx".encode_utf16().collect();
        let name_bytes = name_utf16.len() * 2;
        let rec_len = (60 + name_bytes + 7) & !7;
        let mut buf = vec![0u8; 8 + rec_len];
        buf[0..8].copy_from_slice(&5000i64.to_le_bytes());
        let off = 8;
        buf[off..off + 4].copy_from_slice(&(rec_len as u32).to_le_bytes());
        buf[off + 4..off + 6].copy_from_slice(&2u16.to_le_bytes());
        buf[off + 8..off + 16].copy_from_slice(&777u64.to_le_bytes());
        buf[off + 16..off + 24].copy_from_slice(&5u64.to_le_bytes());
        buf[off + 24..off + 32].copy_from_slice(&4920i64.to_le_bytes());
        let ft = (1_700_000_100i64 + FILETIME_UNIX_EPOCH_DIFF_SECS) * 10_000_000;
        buf[off + 32..off + 40].copy_from_slice(&ft.to_le_bytes());
        buf[off + 40..off + 44].copy_from_slice(&(reasons::DATA_EXTEND | reasons::CLOSE).to_le_bytes());
        buf[off + 52..off + 56].copy_from_slice(&0x20u32.to_le_bytes());
        buf[off + 56..off + 58].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        buf[off + 58..off + 60].copy_from_slice(&60u16.to_le_bytes());
        for (i, code) in name_utf16.iter().enumerate() {
            buf[off + 60 + i * 2..off + 62 + i * 2].copy_from_slice(&code.to_le_bytes());
        }
        let (next_usn, recs) = parse_usn_response_buffer(&buf);
        assert_eq!(next_usn, 5000);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].frn, Frn(777));
        assert_eq!(recs[0].parent_frn, Frn(5));
        assert_eq!(recs[0].file_name, "ext4.vhdx");
        assert_eq!(recs[0].timestamp_unix, 1_700_000_100);
        let mut ring = VecDeque::new();
        let sample = vec![
            RawUsnRecord { usn: 10, timestamp_unix: 1, frn: Frn(1), parent_frn: Frn(5), reason: 1, file_attributes: 0, file_name: "a".to_string() },
            RawUsnRecord { usn: 20, timestamp_unix: 2, frn: Frn(2), parent_frn: Frn(5), reason: 1, file_attributes: 0, file_name: "b".to_string() },
            RawUsnRecord { usn: 30, timestamp_unix: 3, frn: Frn(3), parent_frn: Frn(5), reason: 1, file_attributes: 0, file_name: "c".to_string() },
            RawUsnRecord { usn: 40, timestamp_unix: 4, frn: Frn(4), parent_frn: Frn(5), reason: 1, file_attributes: 0, file_name: "d".to_string() },
        ];
        assert!(push_bounded_cold_start_usn(&mut ring, sample, 35, 2));
        let kept: Vec<i64> = ring.into_iter().map(|r| r.usn).collect();
        assert_eq!(kept, vec![20, 30]);
    }
}
