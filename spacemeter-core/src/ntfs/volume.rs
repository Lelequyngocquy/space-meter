use crate::error::{CoreError, Result};
use crate::model::VolumeSpaceInfo;
use crate::storage::normalize_drive_letter;
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetDriveTypeW, GetLogicalDriveStringsW,
    GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

const DRIVE_FIXED: u32 = 3;
const GENERIC_READ_ACCESS: u32 = 0x8000_0000;

/// Metadata for an active local fixed NTFS volume discovered on Windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedNtfsVolume {
    pub drive_letter: String,
    pub volume_guid: String,
    pub filesystem: String,
    pub space: VolumeSpaceInfo,
}

/// RAII wrapper around a Win32 HANDLE that closes automatically on drop.
pub struct OwnedHandle(pub HANDLE);

// Safety: Win32 kernel HANDLEs are process-wide descriptors safe to move across threads.
unsafe impl Send for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Encodes a Rust string slice as a null-terminated UTF-16 vector.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decodes little-endian UTF-16 byte slice into a Rust string.
pub fn decode_utf16le_bytes(bytes: &[u8]) -> String {
    let utf16: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
    String::from_utf16_lossy(&utf16)
}

/// Formats root path like "C:\\" from a drive string.
pub fn root_path(drive_letter: &str) -> String {
    format!(r"{}\", normalize_drive_letter(drive_letter))
}

/// Formats raw device path like "\\\\.\\C:" from a drive string.
pub fn raw_volume_path(drive_letter: &str) -> String {
    format!(r"\\.\{}", normalize_drive_letter(drive_letter))
}

/// Enumerates all local fixed NTFS drives (skipping removable/USB/network/non-NTFS drives).
pub fn enumerate_fixed_ntfs_volumes() -> Result<Vec<FixedNtfsVolume>> {
    let mut buf = vec![0u16; 512];
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
    if len == 0 {
        return Err(CoreError::Io(std::io::Error::last_os_error()));
    }
    let mut result = Vec::new();
    for slice in buf[..len.min(buf.len())].split(|&c| c == 0) {
        if slice.is_empty() {
            continue;
        }
        let root = String::from_utf16_lossy(slice);
        let root_w = to_wide_null(&root);
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };
        if drive_type != DRIVE_FIXED {
            continue;
        }
        let Ok(fs_name) = query_filesystem_name(&root) else { continue; };
        if !fs_name.eq_ignore_ascii_case("NTFS") {
            continue;
        }
        let drive_letter = normalize_drive_letter(&root);
        let volume_guid = query_volume_guid(&drive_letter).unwrap_or_else(|_| root.clone());
        let Ok(space) = query_volume_space(&drive_letter) else { continue; };
        result.push(FixedNtfsVolume { drive_letter, volume_guid, filesystem: fs_name, space });
    }
    Ok(result)
}

/// Queries the filesystem type name (e.g. "NTFS") for a volume root path.
pub fn query_filesystem_name(root: &str) -> Result<String> {
    let root_w = to_wide_null(root);
    let mut fs_buf = [0u16; 64];
    let mut max_comp = 0u32;
    let mut flags = 0u32;
    unsafe {
        GetVolumeInformationW(PCWSTR(root_w.as_ptr()), None, None, Some(&mut max_comp), Some(&mut flags), Some(&mut fs_buf))
            .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
    }
    let end = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
    Ok(String::from_utf16_lossy(&fs_buf[..end]))
}

/// Queries the unique volume GUID path for a drive letter.
pub fn query_volume_guid(drive_letter: &str) -> Result<String> {
    let root_w = to_wide_null(&root_path(drive_letter));
    let mut guid_buf = [0u16; 128];
    unsafe {
        GetVolumeNameForVolumeMountPointW(PCWSTR(root_w.as_ptr()), &mut guid_buf)
            .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
    }
    let end = guid_buf.iter().position(|&c| c == 0).unwrap_or(guid_buf.len());
    Ok(String::from_utf16_lossy(&guid_buf[..end]))
}

/// Queries total capacity, free bytes, and cluster size via O(1) Win32 calls.
pub fn query_volume_space(drive_letter: &str) -> Result<VolumeSpaceInfo> {
    let root = root_path(drive_letter);
    let root_w = to_wide_null(&root);
    let mut free_available = 0u64;
    let mut total_bytes = 0u64;
    let mut total_free = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(PCWSTR(root_w.as_ptr()), Some(&mut free_available), Some(&mut total_bytes), Some(&mut total_free))
            .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
    }
    let mut sectors_per_cluster = 0u32;
    let mut bytes_per_sector = 0u32;
    let mut free_clusters = 0u32;
    let mut total_clusters = 0u32;
    unsafe {
        GetDiskFreeSpaceW(
            PCWSTR(root_w.as_ptr()),
            Some(&mut sectors_per_cluster),
            Some(&mut bytes_per_sector),
            Some(&mut free_clusters),
            Some(&mut total_clusters),
        )
        .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
    }
    let cluster_size = sectors_per_cluster.saturating_mul(bytes_per_sector).max(512);
    Ok(VolumeSpaceInfo { total_bytes, free_bytes: total_free, cluster_size })
}

/// Opens a raw NTFS volume handle (`\\.\C:`) for MFT and USN IOCTLs (requires Admin).
pub fn open_raw_volume_handle(drive_letter: &str) -> Result<OwnedHandle> {
    let dev = raw_volume_path(drive_letter);
    let dev_w = to_wide_null(&dev);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(dev_w.as_ptr()),
            GENERIC_READ_ACCESS,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    match handle {
        Ok(h) => Ok(OwnedHandle(h)),
        Err(_) => {
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED {
                Err(CoreError::AccessDenied { volume: normalize_drive_letter(drive_letter) })
            } else {
                Err(CoreError::Io(std::io::Error::from_raw_os_error(err.0 as i32)))
            }
        }
    }
}

/// Opens a lightweight root directory handle on `C:\` suitable for `OpenFileById`.
pub fn open_volume_root_handle(drive_letter: &str) -> Result<OwnedHandle> {
    let root = root_path(drive_letter);
    let root_w = to_wide_null(&root);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(root_w.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    match handle {
        Ok(h) => Ok(OwnedHandle(h)),
        Err(_) => {
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED {
                Err(CoreError::AccessDenied { volume: normalize_drive_letter(drive_letter) })
            } else {
                Err(CoreError::Io(std::io::Error::from_raw_os_error(err.0 as i32)))
            }
        }
    }
}

/// Returns `(working_set_bytes, peak_working_set_bytes)` for the current process.
pub fn current_process_memory_bytes() -> (u64, u64) {
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size).is_ok() };
    if ok {
        (counters.WorkingSetSize as u64, counters.PeakWorkingSetSize as u64)
    } else {
        (0, 0)
    }
}

/// Returns the current Win32 kernel handle count held by this process for leak detection.
pub fn current_process_handle_count() -> u32 {
    let mut count = 0u32;
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count).is_ok() };
    if ok { count } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_local_fixed_ntfs_volumes_and_memory() {
        let volumes = enumerate_fixed_ntfs_volumes().unwrap();
        assert!(!volumes.is_empty(), "expected at least one fixed NTFS volume");
        let first = &volumes[0];
        assert!(first.filesystem.eq_ignore_ascii_case("NTFS"));
        assert!(first.space.total_bytes > 0);
        assert!(first.space.cluster_size >= 512);
        let (ws, peak) = current_process_memory_bytes();
        assert!(ws > 0 && peak >= ws);
    }
}
