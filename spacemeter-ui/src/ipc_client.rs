use spacemeter_core::ipc::{IpcClient, IpcRequest, IpcResponse, ServiceStatusDto, DEFAULT_PIPE_NAME};
use spacemeter_core::{
    AppConfig, ConfirmSummary, FolderLevelReport, FolderSeriesReport, IgnoreRule, IntervalReport, LevelDeltaPatch,
    LevelPatchQuery, QueryRange, SeriesDeltaPatch, SeriesPatchQuery, SyncSummary, SystemSettings, TimelineBucket,
    UserSettings,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;

/// Typed IPC failure distinguishing offline service, ACL denial, and runtime errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcError {
    Offline(String),
    AccessDenied(String),
    Protocol(String),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline(msg) | Self::AccessDenied(msg) | Self::Protocol(msg) => write!(f, "{msg}"),
        }
    }
}

/// High-level UI connection health derived from Named Pipe probes and tracked volume state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    InitialScanning,
    ServiceOffline(String),
    Error(String),
}

/// Bundled startup/refresh snapshot pulled from `SpaceMeterService`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSnapshot {
    pub status: ServiceStatusDto,
    pub config: AppConfig,
    pub ignore_rules: Vec<IgnoreRule>,
}

/// Dependency-inverted client contract for communicating with `SpaceMeterService`.
pub trait ServiceClient: Send + Sync {
    fn fetch_status(&self) -> Result<ServiceStatusDto, IpcError>;
    fn fetch_snapshot(&self) -> Result<ServiceSnapshot, IpcError>;
    fn query_interval(&self, drive: &str, range: QueryRange, folder_limit: usize, file_limit: usize) -> Result<IntervalReport, IpcError>;
    fn query_timeline(&self, drive: &str, range: QueryRange, bucket_count: usize) -> Result<Vec<TimelineBucket>, IpcError>;
    fn query_folder_series(&self, drive: &str, range: QueryRange, max_depth: usize, bucket_count: usize) -> Result<FolderSeriesReport, IpcError>;
    fn query_series_patch(&self, drive: &str, query: SeriesPatchQuery) -> Result<SeriesDeltaPatch, IpcError>;
    fn query_folder_level(&self, drive: &str, parent_path: &str, range: QueryRange, bucket_count: usize) -> Result<FolderLevelReport, IpcError>;
    fn query_level_patch(&self, drive: &str, query: LevelPatchQuery) -> Result<LevelDeltaPatch, IpcError>;
    fn trigger_sync(&self, drive: &str, exact: bool) -> Result<SyncSummary, IpcError>;
    fn trigger_confirm(&self, drive: &str, path: Option<String>) -> Result<ConfirmSummary, IpcError>;
    fn update_user_config(&self, settings: UserSettings) -> Result<(), IpcError>;
    fn update_system_config(&self, settings: SystemSettings) -> Result<(), IpcError>;
    fn add_ignore_rule(&self, pattern: String, ttl_secs: Option<i64>) -> Result<(), IpcError>;
    fn remove_ignore_rule(&self, pattern: String) -> Result<(), IpcError>;
}

/// Native Windows Named Pipe implementation of `ServiceClient`.
#[derive(Debug, Clone)]
pub struct NamedPipeClient {
    pipe_name: String,
}

impl Default for NamedPipeClient {
    fn default() -> Self {
        Self::new(DEFAULT_PIPE_NAME)
    }
}

impl NamedPipeClient {
    /// Creates a client bound to `pipe_name` (defaults to `\\.\pipe\SpaceMeterService`).
    pub fn new(pipe_name: impl Into<String>) -> Self {
        Self { pipe_name: pipe_name.into() }
    }

    /// Returns the configured Named Pipe endpoint path.
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    fn call(&self, req: &IpcRequest) -> Result<IpcResponse, IpcError> {
        let resp = IpcClient::send_oneshot(&self.pipe_name, req).map_err(classify_core_error)?;
        match resp {
            IpcResponse::AccessDenied(msg) => Err(IpcError::AccessDenied(msg)),
            IpcResponse::Error(msg) => Err(IpcError::Protocol(msg)),
            other => Ok(other),
        }
    }
}

impl ServiceClient for NamedPipeClient {
    fn fetch_status(&self) -> Result<ServiceStatusDto, IpcError> {
        match self.call(&IpcRequest::GetStatus)? {
            IpcResponse::Status(st) => Ok(st),
            other => Err(IpcError::Protocol(format!("unexpected status response: {other:?}"))),
        }
    }

    fn fetch_snapshot(&self) -> Result<ServiceSnapshot, IpcError> {
        let status = self.fetch_status()?;
        let config = match self.call(&IpcRequest::GetConfig)? {
            IpcResponse::Config(cfg) => cfg,
            other => return Err(IpcError::Protocol(format!("unexpected config response: {other:?}"))),
        };
        let ignore_rules = match self.call(&IpcRequest::ListIgnoreRules)? {
            IpcResponse::IgnoreRules(rules) => rules,
            other => return Err(IpcError::Protocol(format!("unexpected ignore rules response: {other:?}"))),
        };
        Ok(ServiceSnapshot { status, config, ignore_rules })
    }

    fn query_interval(&self, drive: &str, range: QueryRange, folder_limit: usize, file_limit: usize) -> Result<IntervalReport, IpcError> {
        let req = IpcRequest::QueryInterval { drive: drive.to_string(), range, folder_limit, file_limit };
        match self.call(&req)? {
            IpcResponse::Interval(report) => Ok(report),
            other => Err(IpcError::Protocol(format!("unexpected interval response: {other:?}"))),
        }
    }

    fn query_timeline(&self, drive: &str, range: QueryRange, bucket_count: usize) -> Result<Vec<TimelineBucket>, IpcError> {
        let req = IpcRequest::QueryTimeline { drive: drive.to_string(), range, bucket_count };
        match self.call(&req)? {
            IpcResponse::Timeline(buckets) => Ok(buckets),
            other => Err(IpcError::Protocol(format!("unexpected timeline response: {other:?}"))),
        }
    }

    fn query_folder_series(&self, drive: &str, range: QueryRange, max_depth: usize, bucket_count: usize) -> Result<FolderSeriesReport, IpcError> {
        let req = IpcRequest::QueryFolderSeries { drive: drive.to_string(), range, max_depth, bucket_count };
        match self.call(&req)? {
            IpcResponse::FolderSeries(report) => Ok(report),
            other => Err(IpcError::Protocol(format!("unexpected folder series response: {other:?}"))),
        }
    }

    fn query_series_patch(&self, drive: &str, query: SeriesPatchQuery) -> Result<SeriesDeltaPatch, IpcError> {
        let req = IpcRequest::QuerySeriesPatch { drive: drive.to_string(), query };
        match self.call(&req)? {
            IpcResponse::SeriesPatch(patch) => Ok(patch),
            other => Err(IpcError::Protocol(format!("unexpected series patch response: {other:?}"))),
        }
    }

    fn query_folder_level(&self, drive: &str, parent_path: &str, range: QueryRange, bucket_count: usize) -> Result<FolderLevelReport, IpcError> {
        let req = IpcRequest::QueryFolderLevel { drive: drive.to_string(), parent_path: parent_path.to_string(), range, bucket_count };
        match self.call(&req)? {
            IpcResponse::FolderLevel(report) => Ok(report),
            other => Err(IpcError::Protocol(format!("unexpected folder level response: {other:?}"))),
        }
    }

    fn query_level_patch(&self, drive: &str, query: LevelPatchQuery) -> Result<LevelDeltaPatch, IpcError> {
        let req = IpcRequest::QueryLevelPatch { drive: drive.to_string(), query };
        match self.call(&req)? {
            IpcResponse::LevelPatch(patch) => Ok(patch),
            other => Err(IpcError::Protocol(format!("unexpected level patch response: {other:?}"))),
        }
    }

    fn trigger_sync(&self, drive: &str, exact: bool) -> Result<SyncSummary, IpcError> {
        let req = IpcRequest::TriggerSync { drive: drive.to_string(), exact };
        match self.call(&req)? {
            IpcResponse::SyncDone(summary) => Ok(summary),
            other => Err(IpcError::Protocol(format!("unexpected sync response: {other:?}"))),
        }
    }

    fn trigger_confirm(&self, drive: &str, path: Option<String>) -> Result<ConfirmSummary, IpcError> {
        let req = IpcRequest::TriggerConfirm { drive: drive.to_string(), path };
        match self.call(&req)? {
            IpcResponse::ConfirmDone(summary) => Ok(summary),
            other => Err(IpcError::Protocol(format!("unexpected confirm response: {other:?}"))),
        }
    }

    fn update_user_config(&self, settings: UserSettings) -> Result<(), IpcError> {
        match self.call(&IpcRequest::UpdateUserConfig { settings })? {
            IpcResponse::Ok => Ok(()),
            other => Err(IpcError::Protocol(format!("unexpected update response: {other:?}"))),
        }
    }

    fn update_system_config(&self, settings: SystemSettings) -> Result<(), IpcError> {
        match self.call(&IpcRequest::UpdateSystemConfig { settings })? {
            IpcResponse::Ok => Ok(()),
            other => Err(IpcError::Protocol(format!("unexpected system update response: {other:?}"))),
        }
    }

    fn add_ignore_rule(&self, pattern: String, ttl_secs: Option<i64>) -> Result<(), IpcError> {
        match self.call(&IpcRequest::AddIgnoreRule { pattern, ttl_secs })? {
            IpcResponse::Ok => Ok(()),
            other => Err(IpcError::Protocol(format!("unexpected ignore response: {other:?}"))),
        }
    }

    fn remove_ignore_rule(&self, pattern: String) -> Result<(), IpcError> {
        match self.call(&IpcRequest::RemoveIgnoreRule { pattern })? {
            IpcResponse::Ok => Ok(()),
            other => Err(IpcError::Protocol(format!("unexpected remove ignore response: {other:?}"))),
        }
    }
}

fn classify_core_error(err: spacemeter_core::CoreError) -> IpcError {
    match err {
        spacemeter_core::CoreError::Io(io_err) => {
            let code = io_err.raw_os_error();
            if io_err.kind() == std::io::ErrorKind::NotFound || code == Some(2) || code == Some(232) {
                IpcError::Offline(io_err.to_string())
            } else {
                IpcError::Protocol(io_err.to_string())
            }
        }
        other => IpcError::Protocol(other.to_string()),
    }
}

/// Runs a blocking Win32 IPC closure on a background OS thread without stalling the UI executor.
pub fn spawn_blocking<T, F>(work: F) -> BlockingFuture<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let state: Arc<Mutex<(Option<T>, Option<Waker>)>> = Arc::new(Mutex::new((None, None)));
    let worker_state = state.clone();
    thread::spawn(move || {
        let value = work();
        let mut guard = worker_state.lock().unwrap();
        guard.0 = Some(value);
        if let Some(waker) = guard.1.take() {
            waker.wake();
        }
    });
    BlockingFuture { state }
}

/// Minimal zero-dependency future resolving when `spawn_blocking` completes.
pub struct BlockingFuture<T> {
    state: Arc<Mutex<(Option<T>, Option<Waker>)>>,
}

impl<T> Future for BlockingFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut guard = self.state.lock().unwrap();
        if let Some(value) = guard.0.take() {
            Poll::Ready(value)
        } else {
            guard.1 = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

/// Derives UI connection state from a lightweight status poll result.
pub fn classify_status_result(result: &Result<ServiceStatusDto, IpcError>) -> ConnectionState {
    match result {
        Ok(status) if status.volumes.is_empty() => ConnectionState::InitialScanning,
        Ok(_) => ConnectionState::Connected,
        Err(IpcError::Offline(msg)) => ConnectionState::ServiceOffline(msg.clone()),
        Err(err) => ConnectionState::Error(err.to_string()),
    }
}

/// Derives UI connection state from a snapshot fetch result.
pub fn classify_snapshot_result(result: &Result<ServiceSnapshot, IpcError>) -> ConnectionState {
    match result {
        Ok(snap) if snap.status.volumes.is_empty() => ConnectionState::InitialScanning,
        Ok(_) => ConnectionState::Connected,
        Err(IpcError::Offline(msg)) => ConnectionState::ServiceOffline(msg.clone()),
        Err(err) => ConnectionState::Error(err.to_string()),
    }
}
