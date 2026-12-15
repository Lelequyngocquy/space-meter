use crate::elevation::{save_system_settings_selective, ApplyOutcome, WindowsUacElevator};
use crate::export_log::{
    build_export_context_query, build_export_document, can_export_visible_log, default_export_filename,
    render_and_write_export, ExportBuildInput, LogSaveTarget, WindowsLogSaveTarget,
};
use crate::format::{
    format_12h_datetime, format_bytes, format_count_commas, format_interval_header, format_relative_ts,
    format_signed_bytes,
};
use crate::i18n::{strings, toggle_language};
use crate::ipc_client::{
    classify_snapshot_result, classify_status_result, spawn_blocking, ConnectionState, IpcError, NamedPipeClient,
    ServiceClient, ServiceSnapshot,
};
use crate::loading::{advance_loading_phase, view_fixed_status_strip, view_state_card as render_state_card, StateCardProps, StatusStripProps};
use crate::root_cause_view::{
    resolve_root_cause_detail, view_root_cause_drawer, InspectedTarget, SafeOsActions, WindowsSafeActions,
};
use crate::settings_view::{validate_rules_toml, view_gear_icon, view_settings_modal, SettingsDraft, SettingsViewProps};
use crate::theme::{
    divider_style, fluent_menu, fluent_pick_list, nav_button, panel_style, primary_button, spacemeter_theme, GROWTH_RED,
    INK_MUTED, INK_PRIMARY, REDUCTION_GREEN, SELECTION_BLUE,
};
use crate::timeline::{
    all_level_series_paths, hide_all_series, is_series_hidden, toggle_isolate_series, toggle_series_visibility,
    view_timeline_panel, IndexSelection, TimelinePanelProps, TimelinePreset, YScaleMode,
};
use crate::tree_view::{view_delta_tree_panel, DeltaTreeProps, TreeSortMode};
use crate::treemap::{view_delta_treemap_panel, DeltaTreemapProps};
use crate::window_chrome::apply_native_window_chrome;
use iced::clipboard;
use iced::widget::{button, column, container, pick_list, row, space, stack, text, tooltip};
use iced::{Alignment, Element, Font, Length, Subscription, Task, Theme};
use spacemeter_core::ipc::{ServiceStatusDto, VolumeStatusDto, DEFAULT_PIPE_NAME};
use spacemeter_core::{
    apply_level_patch, build_grid_timestamps, default_rules_path, derive_level_interval_report,
    enumerate_fixed_ntfs_volumes, normalize_drive_letter, normalize_level_path, parent_level_path,
    selection_index_range, AppConfig, AppLanguage, AutoUpdateMode, ConfirmSummary, ExportContextPayload,
    FolderLevelReport, IgnoreRule, IntervalReport, LevelDeltaPatch, LevelPatchQuery, QueryRange, RootCauseMatcher,
    SyncSummary,
};
use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Startup parameters passed via CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOptions {
    pub pipe_name: String,
    pub open_settings: bool,
    pub focus_drive: Option<String>,
    pub focus_path: Option<String>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self { pipe_name: DEFAULT_PIPE_NAME.to_string(), open_settings: false, focus_drive: None, focus_path: None }
    }
}

/// Top-level minimalist views: main Fluent Dashboard and Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Dashboard,
    Settings,
}

/// Display wrapper for the Top Bar `Drives` Fluent dropdown (`C:\ (375.2 GB)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveChoice {
    pub drive_letter: String,
    pub total_bytes: u64,
}

impl fmt::Display for DriveChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.total_bytes > 0 {
            write!(f, "{}\\ NTFS ({})", self.drive_letter, format_bytes(self.total_bytes))
        } else {
            write!(f, "{}\\ NTFS", self.drive_letter)
        }
    }
}

/// Elm messages driving `SpaceMeterApp` state transitions.
#[derive(Debug, Clone)]
pub enum Message {
    WindowOpened(iced::window::Id),
    RefreshNow,
    AutoPollTick,
    LoadingTick,
    StatusPolled(Result<ServiceStatusDto, IpcError>),
    SnapshotLoaded(Result<ServiceSnapshot, IpcError>),
    IntervalLoaded(Result<IntervalReport, IpcError>),
    FolderLevelLoaded(Result<Box<FolderLevelReport>, IpcError>),
    LevelPatchLoaded(Result<LevelDeltaPatch, IpcError>),
    SwitchView(ActiveView),
    SelectDrive(DriveChoice),
    SelectPreset(TimelinePreset),
    ChartSelectionChanged(IndexSelection),
    DrillDownFolder(String),
    NavigateBreadcrumb(String),
    NavigateUp,
    SetChartScale(YScaleMode),
    ToggleSeriesVisibility(String),
    IsolateSeriesVisibility(String),
    ShowAllSeries,
    HideAllSeries,
    ExportVisibleLog,
    ExportPathChosen(Option<PathBuf>),
    ExportContextLoaded(PathBuf, Result<Box<ExportContextPayload>, IpcError>),
    ExportFinished(Result<(PathBuf, usize), String>),
    SearchQueryChanged(String),
    SelectInspectFolder { drive: String, path: String },
    CloseInspectDrawer,
    TriggerLiveScan,
    LiveScanDone(Result<SyncSummary, IpcError>),
    TriggerConfirm { drive: String, path: Option<String> },
    ConfirmDone(Result<ConfirmSummary, IpcError>),
    OpenInExplorer(String),
    CopyPath(String),
    IgnorePath(String),
    IgnoreSaved(Result<(), IpcError>),
    SettingsSyncMinutes(String),
    SettingsIdleConfirm(bool),
    SettingsLanguage(AppLanguage),
    SettingsAutoUpdate(AutoUpdateMode),
    SettingsSpikeGb(String),
    SettingsLowPct(String),
    SettingsLowGb(String),
    SettingsCooldownMinutes(String),
    SettingsNewIgnoreInput(String),
    SettingsAddIgnoreRule,
    RemoveIgnoreRule(String),
    SettingsToggleDrive(String),
    SettingsMaxDbMb(String),
    SaveUserSettings,
    UserSettingsSaved(Result<(), IpcError>),
    SaveSystemSettings,
    SystemSettingsSaved(Result<ApplyOutcome, IpcError>),
    OpenRulesToml,
    ValidateRulesToml,
    ToggleLanguage,
    LanguagePersisted(Result<(), IpcError>),
}

/// Fingerprint of a volume's latest persisted USN state used to skip idle 30s reloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveSyncSig {
    pub drive: String,
    pub last_usn: i64,
    pub last_sync_ts: i64,
    pub estimated_entries: u64,
    pub last_delta_id: i64,
}

const MAX_CACHED_LEVELS: usize = 12;

/// Root `iced` application state matching the Fluent Dark SpaceMeter dashboard.
pub struct SpaceMeterApp {
    client: NamedPipeClient,
    pub matcher: RootCauseMatcher,
    pub language: AppLanguage,
    pub active_view: ActiveView,
    pub connection: ConnectionState,
    pub status: Option<ServiceStatusDto>,
    pub config: AppConfig,
    pub ignore_rules: Vec<IgnoreRule>,
    pub selected_drive: Option<String>,
    pub current_path: String,
    pub loaded_drive_sig: Option<DriveSyncSig>,
    pub loaded_config_rev: u64,
    pub loaded_ignore_rev: u64,
    pub force_next_reload: bool,
    pub search_query: String,
    pub inspected_target: Option<InspectedTarget>,
    pub timeline_preset: TimelinePreset,
    pub overview_range: QueryRange,
    pub chart_selection: IndexSelection,
    pub chart_scale_mode: YScaleMode,
    pub hidden_series: HashSet<String>,
    pub selected_range: QueryRange,
    pub expected_interval_range: Option<QueryRange>,
    pub interval_report: Option<IntervalReport>,
    pub folder_level: Option<FolderLevelReport>,
    level_cache: Vec<((String, String, QueryRange, usize), FolderLevelReport)>,
    pub settings_draft: SettingsDraft,
    pub available_drives: Vec<String>,
    pub saving_system_settings: bool,
    pub settings_hydrated: bool,
    pub is_loading_interval: bool,
    pub is_loading_timeline: bool,
    pub is_syncing: bool,
    pub is_confirming: bool,
    pub is_exporting_log: bool,
    pub loading_phase: f32,
    pub now_ts: i64,
    pub status_notice: Option<String>,
}

impl SpaceMeterApp {
    /// Initializes app state from `LaunchOptions` and triggers an immediate non-blocking IPC connect.
    pub fn boot(options: LaunchOptions) -> (Self, Task<Message>) {
        let client = NamedPipeClient::new(options.pipe_name);
        let active_view = if options.open_settings { ActiveView::Settings } else { ActiveView::Dashboard };
        let selected_drive = options.focus_drive.map(|d| normalize_drive_letter(&d));
        let inspected_target = match (&selected_drive, options.focus_path) {
            (Some(drv), Some(p)) => Some(InspectedTarget::Folder { drive: drv.clone(), path: p }),
            (None, Some(p)) => Some(InspectedTarget::Folder { drive: normalize_drive_letter(&p[..2.min(p.len())]), path: p }),
            _ => None,
        };
        let initial_drive = selected_drive.as_deref().unwrap_or("C:");
        let current_path = match &inspected_target {
            Some(InspectedTarget::Folder { drive, path }) => parent_level_path(drive, path).unwrap_or_else(|| normalize_level_path(drive, "")),
            None => normalize_level_path(initial_drive, ""),
        };
        let now_ts = unix_now();
        let preset = TimelinePreset::Last24h;
        let (matcher, _) = RootCauseMatcher::load_with_user_toml(&default_rules_path());
        let default_cfg = AppConfig::default();
        let mut available_drives: Vec<String> = enumerate_fixed_ntfs_volumes().unwrap_or_default().into_iter().map(|v| normalize_drive_letter(&v.drive_letter)).collect();
        available_drives.sort();
        available_drives.dedup();
        let app = Self {
            client: client.clone(),
            matcher,
            language: AppLanguage::Vi,
            active_view,
            connection: ConnectionState::Connecting,
            status: None,
            settings_draft: SettingsDraft::from_config(&default_cfg),
            config: default_cfg,
            ignore_rules: Vec::new(),
            selected_drive,
            current_path,
            loaded_drive_sig: None,
            loaded_config_rev: 0,
            loaded_ignore_rev: 0,
            force_next_reload: false,
            search_query: String::new(),
            inspected_target,
            timeline_preset: preset,
            overview_range: preset.chart_range(now_ts),
            chart_selection: IndexSelection::full(preset.point_count()),
            chart_scale_mode: YScaleMode::Linear,
            hidden_series: HashSet::new(),
            selected_range: preset.chart_range(now_ts),
            expected_interval_range: None,
            interval_report: None,
            folder_level: None,
            level_cache: Vec::new(),
            available_drives,
            saving_system_settings: false,
            settings_hydrated: false,
            is_loading_interval: false,
            is_loading_timeline: false,
            is_syncing: false,
            is_confirming: false,
            is_exporting_log: false,
            loading_phase: 0.0,
            now_ts,
            status_notice: None,
        };
        let chrome_task = iced::window::oldest().then(|id| match id {
            Some(win_id) => iced::window::run(win_id, |w| apply_native_window_chrome(w)).discard(),
            None => Task::none(),
        });
        let task = Task::batch([chrome_task, fetch_snapshot_task(client)]);
        (app, task)
    }

    /// Returns the canonical window title for SpaceMeter.
    pub fn title(&self) -> String {
        strings(self.language).app_title.to_string()
    }

    /// Returns the Fluent Dark `#0D1117` / `#161B22` theme.
    pub fn theme(&self) -> Theme {
        spacemeter_theme()
    }

    /// Single source of truth indicating whether any initial connect, query, sync, or confirm is in flight.
    pub fn is_loading_any(&self) -> bool {
        matches!(self.connection, ConnectionState::Connecting | ConnectionState::InitialScanning)
            || self.is_loading_interval
            || self.is_loading_timeline
            || self.is_syncing
            || self.is_confirming
    }

    /// Returns a concise localized status description while any background request is in flight.
    pub fn loading_message(&self) -> Option<&'static str> {
        let s = strings(self.language);
        if self.connection == ConnectionState::Connecting {
            Some(s.status_connecting)
        } else if self.connection == ConnectionState::InitialScanning {
            Some(s.status_initial_scan_title)
        } else if self.is_confirming {
            Some(s.loading_confirming)
        } else if self.is_syncing {
            Some(s.loading_syncing)
        } else if self.is_loading_interval {
            Some(s.loading_data)
        } else if self.is_loading_timeline {
            Some(s.loading_timeline)
        } else {
            None
        }
    }

    /// Subscribes to status refresh plus an 80ms animation tick ONLY while loading (0% idle CPU).
    pub fn subscription(&self) -> Subscription<Message> {
        let poll_secs = match self.connection {
            ConnectionState::Connected => 30,
            ConnectionState::InitialScanning | ConnectionState::Connecting | ConnectionState::ServiceOffline(_) => 2,
            ConnectionState::Error(_) => 5,
        };
        let poll = iced::time::every(Duration::from_secs(poll_secs)).map(|_| Message::AutoPollTick);
        let opened = iced::window::open_events().map(Message::WindowOpened);
        if self.is_loading_any() {
            let anim = iced::time::every(Duration::from_millis(80)).map(|_| Message::LoadingTick);
            Subscription::batch([opened, poll, anim])
        } else {
            Subscription::batch([opened, poll])
        }
    }

    /// Applies an incoming snapshot response deterministically (testable without GPU runtime).
    pub fn apply_snapshot(&mut self, result: Result<ServiceSnapshot, IpcError>) {
        self.now_ts = unix_now();
        self.connection = classify_snapshot_result(&result);
        match result {
            Ok(snap) => {
                self.language = snap.config.user.language;
                if self.selected_drive.is_none() || !snap.status.volumes.iter().any(|v| Some(&v.drive_letter) == self.selected_drive.as_ref()) {
                    self.selected_drive = snap.status.volumes.first().map(|v| v.drive_letter.clone());
                }
                self.ensure_valid_current_path();
                if self.folder_level.is_none() && self.timeline_preset != TimelinePreset::Custom {
                    let chart_r = self.timeline_preset.chart_range(self.now_ts);
                    self.overview_range = chart_r;
                    self.selected_range = chart_r;
                    self.chart_selection = IndexSelection::full(self.timeline_preset.point_count());
                }
                for vol in &snap.status.volumes {
                    let norm = normalize_drive_letter(&vol.drive_letter);
                    if !self.available_drives.contains(&norm) {
                        self.available_drives.push(norm);
                    }
                }
                self.available_drives.sort();
                if !self.settings_hydrated || self.active_view != ActiveView::Settings {
                    self.settings_draft = SettingsDraft::from_config(&snap.config);
                    self.settings_hydrated = true;
                }
                self.loaded_config_rev = snap.status.config_rev;
                self.loaded_ignore_rev = snap.status.ignore_rev;
                self.status = Some(snap.status);
                self.config = snap.config;
                self.ignore_rules = snap.ignore_rules;
                self.status_notice = None;
            }
            Err(err) => {
                self.status_notice = Some(err.to_string());
            }
        }
    }

    /// Returns whether the currently selected drive or interval contains unconfirmed `~Est` data.
    pub fn has_unconfirmed_estimates(&self) -> bool {
        if self.chart_selection.is_single_point() {
            return false;
        }
        if self.interval_report.as_ref().is_some_and(|r| r.has_estimated) {
            return true;
        }
        self.active_volume().is_some_and(|v| v.estimated_entries > 0)
    }

    /// Returns true when the active drive has pending post-install file-storm FRNs eligible for exact confirmation.
    pub fn has_pending_storm_frns(&self) -> bool {
        !self.chart_selection.is_single_point() && self.active_volume().is_some_and(|v| v.estimated_entries > 0)
    }

    /// Returns the active discrete X-axis time marks (`N` points) for the Hero chart.
    pub fn active_point_timestamps(&self) -> Vec<i64> {
        self.folder_level
            .as_ref()
            .map(|r| r.point_timestamps.clone())
            .filter(|v| v.len() >= 2)
            .unwrap_or_else(|| build_grid_timestamps(self.overview_range, self.active_segment_count()))
    }

    /// Computes the exact `QueryRange` for `(x1 -> x2)` (`None` when `x1 == x2` single-point fallback).
    pub fn active_interval_range(&self) -> Option<QueryRange> {
        let points = self.active_point_timestamps();
        selection_index_range(&points, self.chart_selection.x1, self.chart_selection.x2)
    }

    fn active_segment_count(&self) -> usize {
        if self.timeline_preset == TimelinePreset::Custom {
            self.folder_level
                .as_ref()
                .map(|r| r.point_timestamps.len().saturating_sub(1).max(1))
                .unwrap_or_else(|| self.timeline_preset.segment_count())
        } else {
            self.timeline_preset.segment_count()
        }
    }

    fn ensure_valid_current_path(&mut self) {
        let Some(drive) = self.selected_drive.as_deref() else { return; };
        let norm_drive = normalize_drive_letter(drive);
        let cur_prefix_ok = self.current_path.len() >= 2 && self.current_path[..2].eq_ignore_ascii_case(&norm_drive);
        self.current_path = if cur_prefix_ok { normalize_level_path(&norm_drive, &self.current_path) } else { normalize_level_path(&norm_drive, "") };
    }

    fn level_cache_key(&self, drive: &str, parent_path: &str, range: QueryRange, segments: usize) -> (String, String, QueryRange, usize) {
        (normalize_drive_letter(drive), normalize_level_path(drive, parent_path).to_ascii_lowercase(), range, segments)
    }

    fn store_level_cache(&mut self, drive: &str, report: &FolderLevelReport) {
        let segments = report.point_timestamps.len().saturating_sub(1).max(1);
        let key = self.level_cache_key(drive, &report.parent_path, report.range, segments);
        self.level_cache.retain(|(k, _)| k != &key);
        self.level_cache.push((key, report.clone()));
        if self.level_cache.len() > MAX_CACHED_LEVELS {
            self.level_cache.remove(0);
        }
    }

    fn find_cached_level(&self, drive: &str, parent_path: &str, range: QueryRange, segments: usize) -> Option<FolderLevelReport> {
        let key = self.level_cache_key(drive, parent_path, range, segments);
        self.level_cache.iter().find(|(k, _)| k == &key).map(|(_, rep)| rep.clone())
    }

    fn prune_hidden_inspected_target(&mut self) {
        if let Some(InspectedTarget::Folder { path, .. }) = &self.inspected_target {
            if is_series_hidden(&self.hidden_series, path) {
                self.inspected_target = None;
            }
        }
    }

    fn active_volume(&self) -> Option<&VolumeStatusDto> {
        let drive = self.selected_drive.as_deref()?;
        self.status.as_ref()?.volumes.iter().find(|v| v.drive_letter == drive)
    }

    fn current_drive_sync_sig(&self) -> Option<DriveSyncSig> {
        let vol = self.active_volume()?;
        Some(DriveSyncSig {
            drive: vol.drive_letter.clone(),
            last_usn: vol.last_usn,
            last_sync_ts: vol.last_sync_ts,
            estimated_entries: vol.estimated_entries,
            last_delta_id: vol.last_delta_id,
        })
    }

    fn reload_active_drive_data(&mut self, show_loading: bool) -> Task<Message> {
        let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
        self.ensure_valid_current_path();
        self.loaded_drive_sig = self.current_drive_sync_sig();
        self.force_next_reload = false;
        let segments = self.active_segment_count();
        if show_loading || self.folder_level.is_none() {
            self.is_loading_timeline = true;
            if show_loading || (self.interval_report.is_none() && !self.chart_selection.is_single_point()) {
                self.is_loading_interval = true;
            }
        }
        self.expected_interval_range = None;
        fetch_folder_level_task(self.client.clone(), drive, self.current_path.clone(), self.overview_range, segments)
    }

    fn navigate_to_level(&mut self, target_path: String) -> Task<Message> {
        let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
        let canonical = normalize_level_path(&drive, &target_path);
        if canonical.eq_ignore_ascii_case(&self.current_path) {
            return Task::none();
        }
        self.current_path = canonical.clone();
        self.inspected_target = None;
        self.hidden_series.clear();
        self.expected_interval_range = None;
        self.search_query.clear();
        let segments = self.active_segment_count();
        if let Some(cached) = self.find_cached_level(&drive, &canonical, self.overview_range, segments) {
            let pt_len = cached.point_timestamps.len().max(2);
            let sel = IndexSelection::new(self.chart_selection.x1, self.chart_selection.x2, pt_len);
            self.chart_selection = sel;
            self.selected_range = selection_index_range(&cached.point_timestamps, sel.x1, sel.x2)
                .unwrap_or(QueryRange { start_ts: self.overview_range.end_ts, end_ts: self.overview_range.end_ts });
            self.interval_report = derive_level_interval_report(&cached, sel.x1, sel.x2);
            self.is_loading_timeline = false;
            self.is_loading_interval = false;
            let stale = self.active_volume().is_some_and(|v| v.last_delta_id > cached.cursor_delta_id);
            let query = LevelPatchQuery {
                range: cached.range,
                parent_path: cached.parent_path.clone(),
                bucket_count: segments,
                since_delta_id: cached.cursor_delta_id,
                since_file_id: cached.cursor_file_id,
                since_snapshot_id: cached.cursor_snapshot_id,
            };
            self.folder_level = Some(cached);
            self.loaded_drive_sig = self.current_drive_sync_sig();
            if stale && self.connection == ConnectionState::Connected {
                return fetch_level_patch_task(self.client.clone(), drive, query);
            }
            return Task::none();
        }
        self.folder_level = None;
        self.interval_report = None;
        if self.connection == ConnectionState::Connected {
            self.reload_active_drive_data(true)
        } else {
            Task::none()
        }
    }

    fn apply_status_only(&mut self, status: ServiceStatusDto) {
        if self.selected_drive.is_none() || !status.volumes.iter().any(|v| Some(&v.drive_letter) == self.selected_drive.as_ref()) {
            self.selected_drive = status.volumes.first().map(|v| v.drive_letter.clone());
        }
        self.ensure_valid_current_path();
        for vol in &status.volumes {
            let norm = normalize_drive_letter(&vol.drive_letter);
            if !self.available_drives.contains(&norm) {
                self.available_drives.push(norm);
            }
        }
        self.available_drives.sort();
        self.status = Some(status);
    }

    /// Handles UI events and async IPC completions.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowOpened(id) => iced::window::run(id, |w| apply_native_window_chrome(w)).discard(),
            Message::RefreshNow => {
                self.force_next_reload = true;
                self.level_cache.clear();
                if matches!(self.connection, ConnectionState::ServiceOffline(_) | ConnectionState::Error(_)) {
                    self.connection = ConnectionState::Connecting;
                } else {
                    self.is_loading_timeline = true;
                    if !self.chart_selection.is_single_point() {
                        self.is_loading_interval = true;
                    }
                }
                fetch_snapshot_task(self.client.clone())
            }
            Message::AutoPollTick => {
                if self.connection == ConnectionState::Connected && self.status.is_some() {
                    fetch_status_task(self.client.clone())
                } else {
                    fetch_snapshot_task(self.client.clone())
                }
            }
            Message::LoadingTick => {
                self.loading_phase = advance_loading_phase(self.loading_phase);
                Task::none()
            }
            Message::StatusPolled(result) => {
                self.now_ts = unix_now();
                self.connection = classify_status_result(&result);
                let Ok(status) = result else { return Task::none(); };
                let meta_changed = status.config_rev != self.loaded_config_rev || status.ignore_rev != self.loaded_ignore_rev;
                self.apply_status_only(status);
                if meta_changed {
                    self.level_cache.clear();
                    return fetch_snapshot_task(self.client.clone());
                }
                if self.connection != ConnectionState::Connected {
                    return Task::none();
                }
                let sig = self.current_drive_sync_sig();
                if self.folder_level.is_none() {
                    return self.reload_active_drive_data(false);
                }
                if sig == self.loaded_drive_sig {
                    return Task::none();
                }
                self.loaded_drive_sig = sig;
                let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
                let Some(level) = self.folder_level.as_ref() else { return Task::none(); };
                let query = LevelPatchQuery {
                    range: level.range,
                    parent_path: level.parent_path.clone(),
                    bucket_count: level.point_timestamps.len().saturating_sub(1).max(1),
                    since_delta_id: level.cursor_delta_id,
                    since_file_id: level.cursor_file_id,
                    since_snapshot_id: level.cursor_snapshot_id,
                };
                fetch_level_patch_task(self.client.clone(), drive, query)
            }
            Message::SnapshotLoaded(result) => {
                self.apply_snapshot(result);
                if self.connection == ConnectionState::Connected {
                    let sig = self.current_drive_sync_sig();
                    let manual_or_initial = self.force_next_reload || self.folder_level.is_none();
                    let needs_reload = manual_or_initial || sig != self.loaded_drive_sig;
                    if needs_reload {
                        if self.folder_level.is_some() && self.timeline_preset != TimelinePreset::Custom {
                            let chart_r = self.timeline_preset.chart_range(self.now_ts);
                            self.overview_range = chart_r;
                        }
                        self.reload_active_drive_data(manual_or_initial)
                    } else {
                        self.is_loading_interval = false;
                        self.is_loading_timeline = false;
                        Task::none()
                    }
                } else {
                    self.is_loading_interval = false;
                    self.is_loading_timeline = false;
                    Task::none()
                }
            }
            Message::IntervalLoaded(res) => {
                if self.chart_selection.is_single_point() {
                    self.is_loading_interval = false;
                    self.interval_report = None;
                    return Task::none();
                }
                match res {
                    Ok(report) => {
                        if let Some(expected) = self.expected_interval_range {
                            if report.range != expected {
                                return Task::none();
                            }
                        }
                        self.is_loading_interval = false;
                        self.expected_interval_range = None;
                        self.interval_report = Some(report);
                    }
                    Err(err) => {
                        self.is_loading_interval = false;
                        self.expected_interval_range = None;
                        self.status_notice = Some(err.to_string());
                    }
                }
                Task::none()
            }
            Message::FolderLevelLoaded(res) => {
                self.is_loading_timeline = false;
                self.is_loading_interval = false;
                self.expected_interval_range = None;
                match res {
                    Ok(report_box) => {
                        let report = *report_box;
                        if let Some(drv) = self.selected_drive.clone() {
                            self.store_level_cache(&drv, &report);
                        }
                        if !report.parent_path.eq_ignore_ascii_case(&self.current_path) {
                            return Task::none();
                        }
                        let pt_len = report.point_timestamps.len().max(2);
                        let sel = IndexSelection::new(self.chart_selection.x1, self.chart_selection.x2, pt_len);
                        self.chart_selection = sel;
                        if let Some(sub_range) = selection_index_range(&report.point_timestamps, sel.x1, sel.x2) {
                            self.selected_range = sub_range;
                        } else {
                            let t_slice = report.point_timestamps.get(sel.x1).copied().unwrap_or(self.overview_range.end_ts);
                            self.selected_range = QueryRange { start_ts: t_slice, end_ts: t_slice };
                        }
                        self.interval_report = derive_level_interval_report(&report, sel.x1, sel.x2);
                        self.folder_level = Some(report);
                    }
                    Err(err) => self.status_notice = Some(err.to_string()),
                }
                Task::none()
            }
            Message::LevelPatchLoaded(res) => {
                let Ok(patch) = res else { return Task::none(); };
                if patch.requires_full_reload {
                    self.level_cache.clear();
                    if self.timeline_preset != TimelinePreset::Custom {
                        self.overview_range = self.timeline_preset.chart_range(self.now_ts);
                    }
                    return self.reload_active_drive_data(false);
                }
                let mut applied_report: Option<FolderLevelReport> = None;
                if let Some(level) = self.folder_level.as_mut() {
                    if apply_level_patch(level, &patch) {
                        self.interval_report = derive_level_interval_report(level, self.chart_selection.x1, self.chart_selection.x2);
                    }
                    applied_report = Some(level.clone());
                }
                if let (Some(drv), Some(rep)) = (self.selected_drive.clone(), applied_report.as_ref()) {
                    self.store_level_cache(&drv, rep);
                }
                Task::none()
            }
            Message::SwitchView(view) => {
                self.active_view = view;
                Task::none()
            }
            Message::SelectDrive(choice) => {
                let norm = normalize_drive_letter(&choice.drive_letter);
                self.selected_drive = Some(norm.clone());
                self.current_path = normalize_level_path(&norm, "");
                self.level_cache.clear();
                self.inspected_target = None;
                self.interval_report = None;
                self.folder_level = None;
                self.expected_interval_range = None;
                self.hidden_series.clear();
                self.search_query.clear();
                let pt_count = self.active_segment_count() + 1;
                self.chart_selection = IndexSelection::full(pt_count);
                self.reload_active_drive_data(true)
            }
            Message::SelectPreset(preset) => {
                self.now_ts = unix_now();
                self.timeline_preset = preset;
                let chart_r = preset.chart_range(self.now_ts);
                self.overview_range = chart_r;
                self.selected_range = chart_r;
                self.level_cache.clear();
                self.inspected_target = None;
                self.folder_level = None;
                self.interval_report = None;
                self.chart_selection = IndexSelection::full(preset.point_count());
                self.reload_active_drive_data(true)
            }
            Message::ChartSelectionChanged(sel) => {
                let points = self.active_point_timestamps();
                let normalized = IndexSelection::new(sel.x1, sel.x2, points.len());
                if normalized == self.chart_selection && (normalized.is_single_point() || self.interval_report.is_some() || self.is_loading_interval) {
                    return Task::none();
                }
                self.chart_selection = normalized;
                if normalized != IndexSelection::full(points.len()) {
                    self.timeline_preset = TimelinePreset::Custom;
                }
                if normalized.is_single_point() {
                    self.inspected_target = None;
                }
                if let Some(level_rep) = &self.folder_level {
                    if let Some(sub_range) = selection_index_range(&level_rep.point_timestamps, normalized.x1, normalized.x2) {
                        self.selected_range = sub_range;
                    } else {
                        let t_slice = level_rep.point_timestamps.get(normalized.x1).copied().unwrap_or(self.overview_range.end_ts);
                        self.selected_range = QueryRange { start_ts: t_slice, end_ts: t_slice };
                    }
                    self.expected_interval_range = None;
                    self.is_loading_interval = false;
                    self.interval_report = derive_level_interval_report(level_rep, normalized.x1, normalized.x2);
                    return Task::none();
                }
                self.interval_report = None;
                match selection_index_range(&points, normalized.x1, normalized.x2) {
                    Some(sub_range) => {
                        self.selected_range = sub_range;
                        self.expected_interval_range = Some(sub_range);
                        let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
                        self.is_loading_interval = true;
                        fetch_interval_task(self.client.clone(), drive, sub_range)
                    }
                    None => {
                        let t_slice = points.get(normalized.x1).copied().unwrap_or(self.overview_range.end_ts);
                        self.selected_range = QueryRange { start_ts: t_slice, end_ts: t_slice };
                        self.expected_interval_range = None;
                        self.is_loading_interval = false;
                        Task::none()
                    }
                }
            }
            Message::DrillDownFolder(path) | Message::NavigateBreadcrumb(path) => self.navigate_to_level(path),
            Message::NavigateUp => {
                let drv = self.selected_drive.as_deref().unwrap_or("C:");
                match parent_level_path(drv, &self.current_path) {
                    Some(parent) => self.navigate_to_level(parent),
                    None => Task::none(),
                }
            }
            Message::SetChartScale(mode) => {
                self.chart_scale_mode = mode;
                Task::none()
            }
            Message::ToggleSeriesVisibility(path) => {
                toggle_series_visibility(&mut self.hidden_series, &path);
                self.prune_hidden_inspected_target();
                Task::none()
            }
            Message::IsolateSeriesVisibility(path) => {
                let all_paths = all_level_series_paths(self.folder_level.as_ref());
                toggle_isolate_series(&mut self.hidden_series, &all_paths, &path);
                self.prune_hidden_inspected_target();
                Task::none()
            }
            Message::ShowAllSeries => {
                self.hidden_series.clear();
                Task::none()
            }
            Message::HideAllSeries => {
                let all_paths = all_level_series_paths(self.folder_level.as_ref());
                hide_all_series(&mut self.hidden_series, &all_paths);
                self.prune_hidden_inspected_target();
                Task::none()
            }
            Message::SearchQueryChanged(q) => {
                self.search_query = q;
                Task::none()
            }
            Message::SelectInspectFolder { drive, path } => {
                self.inspected_target = Some(InspectedTarget::Folder { drive, path });
                Task::none()
            }
            Message::CloseInspectDrawer => {
                self.inspected_target = None;
                Task::none()
            }
            Message::TriggerLiveScan => {
                let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
                self.is_syncing = true;
                let client = self.client.clone();
                Task::perform(spawn_blocking(move || client.trigger_sync(&drive, false)), Message::LiveScanDone)
            }
            Message::LiveScanDone(res) => {
                self.is_syncing = false;
                self.force_next_reload = true;
                self.level_cache.clear();
                if let Err(err) = res {
                    self.status_notice = Some(err.to_string());
                }
                fetch_snapshot_task(self.client.clone())
            }
            Message::TriggerConfirm { drive, path } => {
                self.is_confirming = true;
                let client = self.client.clone();
                Task::perform(spawn_blocking(move || client.trigger_confirm(&drive, path)), Message::ConfirmDone)
            }
            Message::ConfirmDone(res) => {
                self.is_confirming = false;
                self.force_next_reload = true;
                self.level_cache.clear();
                if let Err(err) = res {
                    self.status_notice = Some(err.to_string());
                }
                fetch_snapshot_task(self.client.clone())
            }
            Message::OpenInExplorer(path) => {
                if let Err(err) = WindowsSafeActions.open_in_explorer(&path) {
                    self.status_notice = Some(err.to_string());
                }
                Task::none()
            }
            Message::CopyPath(path) => {
                self.status_notice = Some(strings(self.language).settings_copied_ok.to_string());
                clipboard::write(path)
            }
            Message::IgnorePath(pattern) => {
                if pattern.is_empty() {
                    return Task::none();
                }
                let client = self.client.clone();
                Task::perform(spawn_blocking(move || client.add_ignore_rule(pattern, None)), Message::IgnoreSaved)
            }
            Message::IgnoreSaved(res) => {
                match res {
                    Ok(()) => self.status_notice = Some(strings(self.language).settings_saved_ok.to_string()),
                    Err(err) => self.status_notice = Some(err.to_string()),
                }
                fetch_snapshot_task(self.client.clone())
            }
            Message::SettingsSyncMinutes(v) => {
                self.settings_draft.sync_minutes = v;
                Task::none()
            }
            Message::SettingsIdleConfirm(v) => {
                self.settings_draft.idle_confirm_enabled = v;
                Task::none()
            }
            Message::SettingsLanguage(lang) => {
                self.settings_draft.language = lang;
                self.language = lang;
                self.config.user.language = lang;
                if matches!(self.connection, ConnectionState::Connected | ConnectionState::InitialScanning) {
                    let client = self.client.clone();
                    let user_cfg = self.config.user.clone();
                    Task::perform(spawn_blocking(move || client.update_user_config(user_cfg)), Message::LanguagePersisted)
                } else {
                    Task::none()
                }
            }
            Message::SettingsAutoUpdate(mode) => {
                self.settings_draft.auto_update_mode = mode;
                Task::none()
            }
            Message::SettingsSpikeGb(v) => {
                self.settings_draft.spike_gb = v;
                Task::none()
            }
            Message::SettingsLowPct(v) => {
                self.settings_draft.low_free_pct = v;
                Task::none()
            }
            Message::SettingsLowGb(v) => {
                self.settings_draft.low_free_gb = v;
                Task::none()
            }
            Message::SettingsCooldownMinutes(v) => {
                self.settings_draft.cooldown_minutes = v;
                Task::none()
            }
            Message::SettingsNewIgnoreInput(v) => {
                self.settings_draft.new_ignore_pattern = v;
                Task::none()
            }
            Message::SettingsAddIgnoreRule => {
                let pat = self.settings_draft.new_ignore_pattern.trim().to_string();
                if pat.is_empty() {
                    return Task::none();
                }
                self.settings_draft.new_ignore_pattern.clear();
                let client = self.client.clone();
                Task::perform(spawn_blocking(move || client.add_ignore_rule(pat, None)), Message::IgnoreSaved)
            }
            Message::RemoveIgnoreRule(pattern) => {
                let client = self.client.clone();
                Task::perform(spawn_blocking(move || client.remove_ignore_rule(pattern)), Message::IgnoreSaved)
            }
            Message::SettingsToggleDrive(drive) => {
                self.settings_draft.toggle_drive(&drive);
                Task::none()
            }
            Message::SettingsMaxDbMb(v) => {
                self.settings_draft.max_db_mb = v;
                Task::none()
            }
            Message::SaveUserSettings => match self.settings_draft.to_user_settings(&self.config.user) {
                Ok(user_cfg) => {
                    self.language = user_cfg.language;
                    self.config.user = user_cfg.clone();
                    let client = self.client.clone();
                    Task::perform(spawn_blocking(move || client.update_user_config(user_cfg)), Message::UserSettingsSaved)
                }
                Err(msg) => {
                    self.status_notice = Some(msg);
                    Task::none()
                }
            },
            Message::UserSettingsSaved(res) => {
                match res {
                    Ok(()) => self.status_notice = Some(strings(self.language).settings_saved_ok.to_string()),
                    Err(err) => self.status_notice = Some(err.to_string()),
                }
                self.settings_hydrated = false;
                fetch_snapshot_task(self.client.clone())
            }
            Message::SaveSystemSettings => match self.settings_draft.to_system_settings(&self.config.system) {
                Ok(sys_cfg) => {
                    self.saving_system_settings = true;
                    let client = self.client.clone();
                    let pipe = client.pipe_name().to_string();
                    Task::perform(
                        spawn_blocking(move || save_system_settings_selective(&client, &pipe, &sys_cfg, &WindowsUacElevator)),
                        Message::SystemSettingsSaved,
                    )
                }
                Err(msg) => {
                    self.status_notice = Some(msg);
                    Task::none()
                }
            },
            Message::SystemSettingsSaved(res) => {
                self.saving_system_settings = false;
                match res {
                    Ok(_) => {
                        self.status_notice = Some(strings(self.language).settings_saved_ok.to_string());
                        self.settings_hydrated = false;
                        fetch_snapshot_task(self.client.clone())
                    }
                    Err(err) => {
                        self.status_notice = Some(err.to_string());
                        Task::none()
                    }
                }
            }
            Message::OpenRulesToml => {
                let path = default_rules_path();
                if let Err(err) = WindowsSafeActions.open_in_explorer(&path.to_string_lossy()) {
                    self.status_notice = Some(err.to_string());
                }
                Task::none()
            }
            Message::ValidateRulesToml => {
                let (ok, msg, reloaded) = validate_rules_toml(&default_rules_path());
                self.matcher = reloaded;
                self.settings_draft.rules_validation = Some((ok, msg));
                Task::none()
            }
            Message::ToggleLanguage => {
                self.language = toggle_language(self.language);
                self.config.user.language = self.language;
                self.settings_draft.language = self.language;
                if matches!(self.connection, ConnectionState::Connected | ConnectionState::InitialScanning) {
                    let client = self.client.clone();
                    let user_cfg = self.config.user.clone();
                    Task::perform(spawn_blocking(move || client.update_user_config(user_cfg)), Message::LanguagePersisted)
                } else {
                    Task::none()
                }
            }
            Message::LanguagePersisted(res) => {
                if let Err(err) = res {
                    self.status_notice = Some(err.to_string());
                }
                Task::none()
            }
            Message::ExportVisibleLog => {
                let eligibility = can_export_visible_log(
                    matches!(self.connection, ConnectionState::Connected),
                    self.is_syncing,
                    self.is_exporting_log,
                    self.folder_level.as_ref(),
                    &self.hidden_series,
                    self.chart_selection,
                );
                if !eligibility.is_enabled() {
                    return Task::none();
                }
                let drive = self.selected_drive.as_deref().unwrap_or("C:");
                let default_name = default_export_filename(drive, &self.current_path, self.selected_range.start_ts, self.selected_range.end_ts);
                let lang = self.language;
                self.is_exporting_log = true;
                Task::perform(spawn_blocking(move || WindowsLogSaveTarget.pick_save_path(&default_name, lang)), Message::ExportPathChosen)
            }
            Message::ExportPathChosen(path_opt) => {
                let Some(path) = path_opt else {
                    self.is_exporting_log = false;
                    return Task::none();
                };
                let s = strings(self.language);
                let eligibility = can_export_visible_log(
                    matches!(self.connection, ConnectionState::Connected),
                    self.is_syncing,
                    false,
                    self.folder_level.as_ref(),
                    &self.hidden_series,
                    self.chart_selection,
                );
                let Some(level) = self.folder_level.as_ref() else {
                    self.is_exporting_log = false;
                    self.status_notice = Some(s.export_tooltip_no_data.to_string());
                    return Task::none();
                };
                if !eligibility.is_enabled() {
                    self.is_exporting_log = false;
                    self.status_notice = Some(s.export_err_all_hidden.to_string());
                    return Task::none();
                }
                let drive = self.selected_drive.clone().unwrap_or_else(|| "C:".to_string());
                let query = build_export_context_query(&self.current_path, self.selected_range, level, &self.hidden_series);
                let client = self.client.clone();
                Task::perform(
                    spawn_blocking(move || (path, client.query_export_context(&drive, query).map(Box::new))),
                    |(p, res)| Message::ExportContextLoaded(p, res),
                )
            }
            Message::ExportContextLoaded(path, ctx_res) => {
                let s = strings(self.language);
                let Some(level) = self.folder_level.as_ref() else {
                    self.is_exporting_log = false;
                    self.status_notice = Some(s.export_tooltip_no_data.to_string());
                    return Task::none();
                };
                let drive = self.selected_drive.as_deref().unwrap_or("C:");
                let inspected_path = self.inspected_target.as_ref().map(|InspectedTarget::Folder { path, .. }| path.as_str());
                let (total_fb, free_fb) = self.active_volume().map(|v| (v.total_bytes, v.free_bytes)).unwrap_or((0, 0));
                let ctx_ref = ctx_res.as_deref().ok();
                let Some(doc) = build_export_document(&ExportBuildInput {
                    drive,
                    current_path: &self.current_path,
                    range: self.selected_range,
                    preset: self.timeline_preset,
                    selection: self.chart_selection,
                    level_report: level,
                    interval_report: self.interval_report.as_ref(),
                    hidden_series: &self.hidden_series,
                    search_query: &self.search_query,
                    inspected_path,
                    ignore_rules: &self.ignore_rules,
                    matcher: &self.matcher,
                    total_bytes_fallback: total_fb,
                    free_bytes_fallback: free_fb,
                    backend_context: ctx_ref,
                }) else {
                    self.is_exporting_log = false;
                    self.status_notice = Some(s.export_err_all_hidden.to_string());
                    return Task::none();
                };
                Task::perform(
                    spawn_blocking(move || render_and_write_export(&WindowsLogSaveTarget, &path, &doc).map(|bytes| (path, bytes))),
                    Message::ExportFinished,
                )
            }
            Message::ExportFinished(res) => {
                self.is_exporting_log = false;
                let s = strings(self.language);
                match res {
                    Ok((path, bytes)) => {
                        self.status_notice = Some(format!("{}: {} ({})", s.export_saved_ok, path.display(), format_bytes(bytes as u64)));
                    }
                    Err(err) => {
                        self.status_notice = Some(format!("{}: {err}", s.export_err_prefix));
                    }
                }
                Task::none()
            }
        }
    }

    /// Renders the Fluent Dark SpaceMeter layout with an optional 70% Settings modal overlay.
    pub fn view(&self) -> Element<'_, Message> {
        let s = strings(self.language);
        let main_area = match &self.connection {
            ConnectionState::Connecting => self.view_state_card(s.status_connecting, s.status_initial_scan_body, None, false, true),
            ConnectionState::ServiceOffline(detail) => self.view_state_card(s.status_offline_title, s.status_offline_body, Some(format!("{}\n({detail})", s.status_offline_hint)), true, false),
            ConnectionState::InitialScanning => self.view_state_card(s.status_initial_scan_title, s.status_initial_scan_body, None, false, true),
            ConnectionState::Error(detail) => self.view_state_card(s.status_error_prefix, detail, None, true, false),
            ConnectionState::Connected => self.view_connected_dashboard(s),
        };
        let footer = self.view_bottom_status_bar(s);
        let layout = column![main_area, footer].spacing(6).padding([8, 14]).width(Length::Fill).height(Length::Fill);
        let base_page = container(layout).width(Length::Fill).height(Length::Fill);
        if self.active_view == ActiveView::Settings && matches!(self.connection, ConnectionState::Connected) && self.status.is_some() {
            let modal = view_settings_modal(SettingsViewProps {
                draft: &self.settings_draft,
                available_drives: &self.available_drives,
                ignore_rules: &self.ignore_rules,
                lang: self.language,
                notice: self.status_notice.as_deref(),
                saving_system: self.saving_system_settings,
            });
            return stack![base_page, modal].width(Length::Fill).height(Length::Fill).into();
        }
        base_page.into()
    }

    fn view_state_card<'a>(&'a self, title: &'a str, body: &'a str, hint: Option<String>, show_retry: bool, show_spinner: bool) -> Element<'a, Message> {
        render_state_card(StateCardProps { title, body, hint, show_retry, show_spinner, phase: self.loading_phase, lang: self.language })
    }

    fn view_connected_dashboard<'a>(&'a self, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let Some(status) = &self.status else {
            return self.view_state_card(s.status_connecting, s.status_initial_scan_body, None, false, true);
        };
        let top_bar = self.view_top_bar(status, s);
        let drive = self.selected_drive.as_deref().unwrap_or("C:");
        let has_gap = self.folder_level.as_ref().is_some_and(|r| !r.resync_gaps.is_empty())
            || self.interval_report.as_ref().is_some_and(|r| !r.resync_gaps.is_empty());
        let is_single_point = self.chart_selection.is_single_point();
        let export_eligibility = can_export_visible_log(
            matches!(self.connection, ConnectionState::Connected),
            self.is_syncing,
            self.is_exporting_log,
            self.folder_level.as_ref(),
            &self.hidden_series,
            self.chart_selection,
        );
        let line_chart = view_timeline_panel(TimelinePanelProps {
            drive,
            current_path: &self.current_path,
            level_report: self.folder_level.as_ref(),
            fallback_range: self.overview_range,
            fallback_segments: self.active_segment_count(),
            selection: self.chart_selection,
            scale_mode: self.chart_scale_mode,
            hidden_series: &self.hidden_series,
            has_resync_gap: has_gap,
            is_loading: self.is_loading_timeline || self.is_syncing,
            loading_phase: self.loading_phase,
            export_eligibility,
            lang: self.language,
        });
        let selected_path = self.inspected_target.as_ref().map(|InspectedTarget::Folder { path, .. }| path.as_str());
        let tree_panel = view_delta_tree_panel(DeltaTreeProps {
            drive,
            current_path: &self.current_path,
            report: self.interval_report.as_ref(),
            is_single_point,
            is_loading: self.is_loading_interval || self.is_syncing,
            loading_phase: self.loading_phase,
            search_query: &self.search_query,
            sort_mode: TreeSortMode::Magnitude,
            selected_path,
            hidden_series: &self.hidden_series,
            matcher: &self.matcher,
            lang: self.language,
        });
        let can_confirm = self.has_pending_storm_frns();
        let right_lower_panel: Element<'a, Message> = if let Some(target) = &self.inspected_target {
            let scoped = self.folder_level.as_ref().map(|r| r.window_files.as_slice());
            let detail = resolve_root_cause_detail(target, self.interval_report.as_ref(), scoped, &self.matcher, self.language);
            let can_drill = match target {
                InspectedTarget::Folder { path, .. } => !detail.is_file && !path.eq_ignore_ascii_case(&self.current_path),
            };
            view_root_cause_drawer(detail, can_drill, can_confirm, self.is_confirming, self.language)
        } else {
            view_delta_treemap_panel(DeltaTreemapProps {
                drive,
                current_path: &self.current_path,
                report: self.interval_report.as_ref(),
                is_single_point,
                is_loading: self.is_loading_interval || self.is_syncing,
                loading_phase: self.loading_phase,
                selected_path,
                hidden_series: &self.hidden_series,
                lang: self.language,
            })
        };
        let split_lower = row![tree_panel, right_lower_panel].spacing(10).width(Length::Fill).height(Length::FillPortion(44));
        let sync_ts = self.active_volume().map(|v| v.last_sync_ts).unwrap_or(0);
        let sync_info = format!("({}: {})", s.label_last_sync, format_relative_ts(sync_ts, self.now_ts, self.language));
        let confirm_drive = can_confirm.then(|| drive.to_string());
        let has_cold_start_history = !can_confirm && self.has_unconfirmed_estimates();
        let status_strip = view_fixed_status_strip(StatusStripProps {
            loading_label: self.loading_message(),
            confirm_drive,
            has_cold_start_history,
            is_confirming: self.is_confirming,
            last_sync_info: sync_info,
            phase: self.loading_phase,
            lang: self.language,
        });
        column![top_bar, status_strip, line_chart, split_lower].spacing(8).width(Length::Fill).height(Length::Fill).into()
    }

    fn view_top_bar<'a>(&'a self, status: &'a ServiceStatusDto, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let drive_choices: Vec<DriveChoice> = status.volumes.iter().map(|v| DriveChoice { drive_letter: v.drive_letter.clone(), total_bytes: v.total_bytes }).collect();
        let active_choice = drive_choices.iter().find(|c| Some(&c.drive_letter) == self.selected_drive.as_ref()).cloned();
        let drives_col = column![
            text(s.top_drives).size(11).color(INK_MUTED),
            pick_list(drive_choices, active_choice, Message::SelectDrive)
                .width(Length::Fixed(188.0))
                .padding([6, 10])
                .text_size(12)
                .style(fluent_pick_list)
                .menu_style(fluent_menu),
        ]
        .spacing(4);
        let preset_col = column![
            text(s.top_quick_preset).size(11).color(INK_MUTED),
            pick_list(TimelinePreset::ALL.as_slice(), Some(self.timeline_preset), Message::SelectPreset)
                .width(Length::Fixed(132.0))
                .padding([6, 10])
                .text_size(12)
                .style(fluent_pick_list)
                .menu_style(fluent_menu),
        ]
        .spacing(4);
        let header_str = if self.chart_selection.is_single_point() {
            format!("{} (x1 = x2)", format_12h_datetime(self.selected_range.start_ts))
        } else {
            format_interval_header(self.selected_range.start_ts, self.selected_range.end_ts)
        };
        let interval_text = container(text(header_str).size(12).color(INK_PRIMARY))
            .padding(iced::Padding { top: 16.0, right: 4.0, bottom: 0.0, left: 4.0 });
        let (net_change, total_added, total_removed, monitored_events) = if self.chart_selection.is_single_point() {
            (0, 0, 0, 0)
        } else {
            match &self.interval_report {
                Some(r) => {
                    let events = if r.monitored_events > 0 {
                        r.monitored_events
                    } else {
                        self.active_volume().map(|v| v.files + v.directories).unwrap_or(0)
                    };
                    (r.tracked_delta_bytes, r.total_added_bytes, r.total_removed_bytes, events)
                }
                None => (0, 0, 0, self.active_volume().map(|v| v.files + v.directories).unwrap_or(0)),
            }
        };
        let stat_card = container(
            row![
                stat_metric(s.stat_net_change, format_signed_bytes(net_change), if net_change > 0 { GROWTH_RED } else if net_change < 0 { REDUCTION_GREEN } else { INK_PRIMARY }),
                v_divider(),
                stat_metric(s.stat_total_added, format_signed_bytes(total_added), INK_PRIMARY),
                v_divider(),
                stat_metric(s.stat_total_removed, format_signed_bytes(total_removed), INK_PRIMARY),
                v_divider(),
                stat_metric(s.stat_monitored_events, format_count_commas(monitored_events), INK_PRIMARY),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        )
        .padding([7, 14])
        .style(panel_style);
        let scan_label = if self.is_syncing { s.btn_scanning } else { s.btn_scan_now };
        let mut scan_btn = button(text(scan_label).size(12)).padding([8, 16]).style(primary_button);
        if !self.is_syncing {
            scan_btn = scan_btn.on_press(Message::TriggerLiveScan);
        }
        let settings_open = self.active_view == ActiveView::Settings;
        let next_view = if settings_open { ActiveView::Dashboard } else { ActiveView::Settings };
        let gear_color = if settings_open { SELECTION_BLUE } else { INK_PRIMARY };
        let gear_btn = tooltip(
            button(view_gear_icon(gear_color, 16.0))
                .padding([8, 9])
                .style(nav_button(settings_open))
                .on_press(Message::SwitchView(next_view)),
            text(s.nav_settings).size(11).color(INK_PRIMARY),
            tooltip::Position::Bottom,
        )
        .padding(6.0)
        .gap(6.0)
        .style(panel_style);
        let right_actions = row![stat_card, scan_btn, gear_btn].spacing(8).align_y(Alignment::Center);
        row![drives_col, preset_col, interval_text, space::horizontal(), right_actions].spacing(10).align_y(Alignment::End).width(Length::Fill).into()
    }

    fn view_bottom_status_bar<'a>(&'a self, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let engine_label = match self.status.as_ref().map(|st| st.paused) {
            Some(true) => s.footer_engine_paused,
            _ => s.footer_engine_active,
        };
        let ram = self.status.as_ref().map(|st| format_bytes(st.working_set_bytes)).unwrap_or_else(|| "-".to_string());
        let db = self.status.as_ref().map(|st| format_bytes(st.db_size_bytes)).unwrap_or_else(|| "-".to_string());
        let total_items: u64 = self.status.as_ref().map(|st| st.volumes.iter().map(|v| v.files + v.directories).sum()).unwrap_or(0);
        let footer_text = format!("{engine_label}   |   RAM: {ram}   |   DB: {db}   |   Tracked: {}   |   Rust Engine", format_count_commas(total_items));
        let mut line = row![text(footer_text).size(11).font(Font::MONOSPACE).color(INK_MUTED), space::horizontal()].align_y(Alignment::Center);
        if let Some(load_msg) = self.loading_message() {
            line = line.push(text(format!("● {load_msg}")).size(11).color(SELECTION_BLUE));
        } else if let Some(notice) = &self.status_notice {
            line = line.push(text(notice).size(11).color(REDUCTION_GREEN));
        }
        container(line).padding([4, 4]).width(Length::Fill).into()
    }
}

fn stat_metric<'a>(label: &'static str, value: String, value_color: iced::Color) -> Element<'a, Message> {
    column![text(label).size(10.5).color(INK_MUTED), text(value).size(14).font(Font::MONOSPACE).color(value_color)].spacing(2).into()
}

fn v_divider<'a>() -> Element<'a, Message> {
    container(space::vertical()).width(Length::Fixed(1.0)).height(Length::Fixed(28.0)).style(divider_style).into()
}

fn fetch_status_task(client: NamedPipeClient) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.fetch_status()), Message::StatusPolled)
}

fn fetch_snapshot_task(client: NamedPipeClient) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.fetch_snapshot()), Message::SnapshotLoaded)
}

fn fetch_interval_task(client: NamedPipeClient, drive: String, range: QueryRange) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.query_interval(&drive, range, 500, 100)), Message::IntervalLoaded)
}

fn fetch_folder_level_task(client: NamedPipeClient, drive: String, parent_path: String, range: QueryRange, segments: usize) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.query_folder_level(&drive, &parent_path, range, segments).map(Box::new)), Message::FolderLevelLoaded)
}

fn fetch_level_patch_task(client: NamedPipeClient, drive: String, query: LevelPatchQuery) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.query_level_patch(&drive, query)), Message::LevelPatchLoaded)
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
