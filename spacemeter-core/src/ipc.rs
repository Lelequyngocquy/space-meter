use crate::alerts::AlertEvent;
use crate::config::{AppConfig, SystemSettings, UserSettings};
use crate::engine::{ConfirmSummary, SyncSummary};
use crate::error::{CoreError, Result};
use crate::model::QueryRange;
use crate::ntfs::volume::{to_wide_null, OwnedHandle};
use crate::storage::{
    ExportContextPayload, ExportContextQuery, FolderLevelReport, IgnoreRule, IntervalReport, LevelDeltaPatch,
    LevelPatchQuery, TimelineBucket,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, ERROR_BROKEN_PIPE, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, HANDLE,
};
use windows::Win32::Storage::FileSystem::{CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING};
use windows::Win32::System::Pipes::{PeekNamedPipe, WaitNamedPipeW};

/// Canonical Windows Named Pipe endpoint served by `spacemeter-service`.
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\SpaceMeterService";
/// Hard upper bound on a single IPC message frame to prevent unbounded allocations.
pub const MAX_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
const GENERIC_READ_WRITE: u32 = 0x8000_0000 | 0x4000_0000;

/// Per-volume status summary returned over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeStatusDto {
    pub drive_letter: String,
    pub last_usn: i64,
    pub last_sync_ts: i64,
    pub files: u64,
    pub directories: u64,
    pub estimated_entries: u64,
    pub allocated_bytes: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub last_hidden_delta_bytes: i64,
    #[serde(default)]
    pub last_delta_id: i64,
}

/// Overall background service health and tracked volume summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatusDto {
    pub paused: bool,
    pub db_size_bytes: u64,
    pub working_set_bytes: u64,
    pub peak_ram_bytes: u64,
    pub volumes: Vec<VolumeStatusDto>,
    #[serde(default)]
    pub config_rev: u64,
    #[serde(default)]
    pub ignore_rev: u64,
}

/// IPC request envelope sent from CLI, Tray, or UI clients to `spacemeter-service`.
/// Wire rule: always append new variants at the end to preserve postcard discriminant compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    GetStatus,
    QueryInterval { drive: String, range: QueryRange, folder_limit: usize, file_limit: usize },
    TriggerSync { drive: String, exact: bool },
    TriggerConfirm { drive: String, path: Option<String> },
    SetPaused { paused: bool },
    ListIgnoreRules,
    AddIgnoreRule { pattern: String, ttl_secs: Option<i64> },
    RemoveIgnoreRule { pattern: String },
    GetConfig,
    UpdateUserConfig { settings: UserSettings },
    UpdateSystemConfig { settings: SystemSettings },
    PollAlerts { since_id: i64 },
    QueryTimeline { drive: String, range: QueryRange, bucket_count: usize },
    QueryFolderLevel { drive: String, parent_path: String, range: QueryRange, bucket_count: usize },
    QueryLevelPatch { drive: String, query: LevelPatchQuery },
    QueryExportContext { drive: String, query: ExportContextQuery },
}

impl IpcRequest {
    /// Single source of truth defining which IPC operations require elevated Administrator rights.
    pub const fn requires_admin(&self) -> bool {
        matches!(self, Self::UpdateSystemConfig { .. })
    }
}

/// IPC response envelope returned by `spacemeter-service`.
/// Wire rule: always append new variants at the end to preserve postcard discriminant compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcResponse {
    Pong { version: String },
    Status(ServiceStatusDto),
    Interval(IntervalReport),
    SyncDone(SyncSummary),
    ConfirmDone(ConfirmSummary),
    IgnoreRules(Vec<IgnoreRule>),
    Config(AppConfig),
    Alerts(Vec<AlertEvent>),
    Ok,
    AccessDenied(String),
    Error(String),
    Timeline(Vec<TimelineBucket>),
    FolderLevel(Box<FolderLevelReport>),
    LevelPatch(LevelDeltaPatch),
    ExportContext(Box<ExportContextPayload>),
}

/// Encodes a serializable message into a 4-byte LE length-prefixed postcard frame.
pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let payload = postcard::to_allocvec(msg).map_err(|e| CoreError::Storage(format!("ipc encode error: {e}")))?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(CoreError::Storage(format!("ipc frame exceeds {} bytes", MAX_IPC_FRAME_BYTES)));
    }
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Decodes a postcard payload slice into `T`.
pub fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    postcard::from_bytes(payload).map_err(|e| CoreError::Storage(format!("ipc decode error: {e}")))
}

/// Writes an entire length-prefixed postcard frame to a Windows pipe HANDLE.
pub fn write_frame_handle<T: Serialize>(handle: HANDLE, msg: &T) -> Result<()> {
    let frame = encode_frame(msg)?;
    write_all_handle(handle, &frame)?;
    unsafe {
        let _ = FlushFileBuffers(handle);
    }
    Ok(())
}

/// Reads a single length-prefixed postcard frame from a Windows pipe HANDLE.
pub fn read_frame_handle<T: DeserializeOwned>(handle: HANDLE) -> Result<T> {
    let mut len_buf = [0u8; 4];
    read_exact_handle(handle, &mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        return Err(CoreError::Storage(format!("invalid ipc frame length: {len}")));
    }
    let mut payload = vec![0u8; len];
    read_exact_handle(handle, &mut payload)?;
    decode_payload(&payload)
}

fn write_all_handle(handle: HANDLE, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        let mut written = 0u32;
        unsafe {
            WriteFile(handle, Some(data), Some(&mut written), None)
                .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
        }
        if written == 0 {
            return Err(CoreError::Io(std::io::Error::new(std::io::ErrorKind::WriteZero, "pipe write zero")));
        }
        data = &data[written as usize..];
    }
    Ok(())
}

fn read_exact_handle(handle: HANDLE, mut buf: &mut [u8]) -> Result<()> {
    while !buf.is_empty() {
        let mut read = 0u32;
        unsafe {
            ReadFile(handle, Some(buf), Some(&mut read), None)
                .map_err(|e| CoreError::Io(std::io::Error::from_raw_os_error(e.code().0)))?;
        }
        if read == 0 {
            return Err(CoreError::Io(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "pipe eof")));
        }
        buf = &mut buf[read as usize..];
    }
    Ok(())
}

fn wait_pipe_readable(handle: HANDLE, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut avail = 0u32;
        let ok = unsafe { PeekNamedPipe(handle, None, 0, None, Some(&mut avail), None) };
        match ok {
            Ok(()) if avail > 0 => return Ok(()),
            Ok(()) => {}
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED {
                    return Err(CoreError::Io(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "pipe eof")));
                }
                return Err(CoreError::Io(std::io::Error::from_raw_os_error(err.0 as i32)));
            }
        }
        if Instant::now() >= deadline {
            return Err(CoreError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "named pipe response timeout")));
        }
        thread::sleep(Duration::from_millis(8));
    }
}

/// Lightweight synchronous Windows Named Pipe client shared by Tray, CLI, and GUI.
pub struct IpcClient {
    handle: OwnedHandle,
}

impl IpcClient {
    /// Connects to a SpaceMeter Named Pipe server, retrying briefly when busy.
    pub fn connect(pipe_name: &str) -> Result<Self> {
        let wide = to_wide_null(pipe_name);
        for _ in 0..10 {
            let opened = unsafe {
                CreateFileW(PCWSTR(wide.as_ptr()), GENERIC_READ_WRITE, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0), None)
            };
            match opened {
                Ok(h) => return Ok(Self { handle: OwnedHandle(h) }),
                Err(_) => {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_PIPE_BUSY {
                        let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 500) };
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    return Err(CoreError::Io(std::io::Error::from_raw_os_error(err.0 as i32)));
                }
            }
        }
        Err(CoreError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "named pipe busy timeout")))
    }

    /// Sends one request over the connected pipe and reads the matching response with bounded wait.
    pub fn send(&self, req: &IpcRequest) -> Result<IpcResponse> {
        write_frame_handle(self.handle.0, req)?;
        let timeout_ms = match req {
            IpcRequest::TriggerSync { .. } | IpcRequest::TriggerConfirm { .. } => 120_000,
            _ => 30_000,
        };
        wait_pipe_readable(self.handle.0, Duration::from_millis(timeout_ms))?;
        read_frame_handle(self.handle.0)
    }

    /// Opens a fresh connection, sends a single request, and closes the pipe cleanly.
    pub fn send_oneshot(pipe_name: &str, req: &IpcRequest) -> Result<IpcResponse> {
        let client = Self::connect(pipe_name)?;
        client.send(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_postcard_frames_and_checks_admin_policy() {
        let req = IpcRequest::UpdateSystemConfig { settings: SystemSettings::default() };
        assert!(req.requires_admin());
        assert!(!IpcRequest::GetStatus.requires_admin());
        assert!(!IpcRequest::TriggerSync { drive: "C:".to_string(), exact: false }.requires_admin());
        assert!(!IpcRequest::AddIgnoreRule { pattern: "*".to_string(), ttl_secs: Some(3600) }.requires_admin());
        let frame = encode_frame(&req).unwrap();
        let len = u32::from_le_bytes(frame[0..4].try_into().unwrap()) as usize;
        assert_eq!(len, frame.len() - 4);
        let decoded: IpcRequest = decode_payload(&frame[4..]).unwrap();
        assert_eq!(decoded, req);
    }
}
