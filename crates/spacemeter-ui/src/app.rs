use crate::elevation::{save_system_settings_selective, ApplyOutcome, WindowsUacElevator};
use crate::format::{format_bytes, format_relative_ts, format_signed_bytes, used_ratio};
use crate::i18n::{strings, toggle_language};
use crate::ipc_client::{
    classify_snapshot_result, spawn_blocking, ConnectionState, IpcError, NamedPipeClient, ServiceClient, ServiceSnapshot,
};
use crate::line_chart::{view_drive_lines, DriveLinesProps, LineAxisMode};
use crate::root_cause_view::{
    resolve_root_cause_detail, view_root_cause_drawer, InspectedTarget, SafeOsActions, WindowsSafeActions,
};
use crate::settings_view::{validate_rules_toml, view_settings, SettingsDraft, SettingsViewProps};
use crate::theme::{
    amber_button, badge_style, delta_color, nav_button, panel_style, primary_button, slate_input, spacemeter_theme,
    strip_style, ACCENT_STEEL, ADDED_GREEN, ESTIMATE_AMBER, INK_MUTED, INK_PRIMARY, REMOVED_RED,
};
use crate::timeline::{view_estimated_banner, view_timeline_panel, TimelinePanelProps, TimelinePreset};
use crate::tree_view::{view_drive_tree, DriveTreeProps, TreeSortMode};
use iced::clipboard;
use iced::widget::{button, column, container, progress_bar, row, scrollable, space, text, text_input};
use iced::{Alignment, Element, Font, Length, Subscription, Task, Theme};
use spacemeter_core::ipc::{ServiceStatusDto, VolumeStatusDto, DEFAULT_PIPE_NAME};
use spacemeter_core::{
    default_rules_path, enumerate_fixed_ntfs_volumes, normalize_drive_letter, AppConfig, AppLanguage, AutoUpdateMode,
    ConfirmSummary, FolderSeriesReport, IgnoreRule, IntervalReport, QueryRange, RootCauseMatcher, SyncSummary,
    TimelineBucket,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Startup parameters passed via CLI flags (including launches from `spacemeter-tray` and Toast buttons).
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

/// Top-level minimalist workspace views: Main Visualizer (`Lines`/`Tree`) and `Settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Visualize,
    Settings,
}

/// Main panel visualization mode switchable in 1 click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualizeMode {
    Lines,
    Tree,
}

/// Elm messages driving `SpaceMeterApp` state transitions.
#[derive(Debug, Clone)]
pub enum Message {
    RefreshNow,
    SnapshotLoaded(Result<ServiceSnapshot, IpcError>),
    DriveIntervalLoaded { drive: String, result: Result<IntervalReport, IpcError> },
    DriveSeriesLoaded { drive: String, result: Result<FolderSeriesReport, IpcError> },
    DriveTimelineLoaded { drive: String, result: Result<Vec<TimelineBucket>, IpcError> },
    SwitchView(ActiveView),
    SetVisualizeMode(VisualizeMode),
    SelectDriveFilter(Option<String>),
    SetMaxDepth(usize),
    SetLineAxisMode(LineAxisMode),
    SetTreeSortMode(TreeSortMode),
    SetTreeExpandAll(bool),
    TreeToggleExpand(String),
    ToggleSeriesVisibility(String),
    SearchQueryChanged(String),
    SelectInspectFolder { drive: String, path: String },
    SelectInspectHidden(String),
    CloseInspectDrawer,
    SelectPreset(TimelinePreset),
    TimelineRangeSelected(QueryRange),
    TriggerLiveScan(Option<String>),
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

/// Root `iced` application state for SpaceMeter Desktop GUI.
pub struct SpaceMeterApp {
    client: NamedPipeClient,
    pub matcher: RootCauseMatcher,
    pub language: AppLanguage,
    pub active_view: ActiveView,
    pub viz_mode: VisualizeMode,
    pub connection: ConnectionState,
    pub status: Option<ServiceStatusDto>,
    pub config: AppConfig,
    pub ignore_rules: Vec<IgnoreRule>,
    pub drive_filter: Option<String>,
    pub max_depth: usize,
    pub line_axis_mode: LineAxisMode,
    pub tree_sort_mode: TreeSortMode,
    pub tree_expand_all: bool,
    pub tree_expanded_paths: HashSet<String>,
    pub hidden_series_paths: HashSet<String>,
    pub search_query: String,
    pub inspected_target: Option<InspectedTarget>,
    pub timeline_preset: TimelinePreset,
    pub overview_range: QueryRange,
    pub selected_range: QueryRange,
    pub interval_reports: HashMap<String, IntervalReport>,
    pub folder_series: HashMap<String, FolderSeriesReport>,
    pub timeline_buckets: HashMap<String, Vec<TimelineBucket>>,
    pub settings_draft: SettingsDraft,
    pub available_drives: Vec<String>,
    pub saving_system_settings: bool,
    pub settings_hydrated: bool,
    pub is_syncing: bool,
    pub is_confirming: bool,
    pub now_ts: i64,
    pub status_notice: Option<String>,
}

impl SpaceMeterApp {
    /// Initializes app state from `LaunchOptions` and triggers an immediate non-blocking IPC connect.
    pub fn boot(options: LaunchOptions) -> (Self, Task<Message>) {
        let client = NamedPipeClient::new(options.pipe_name);
        let active_view = if options.open_settings { ActiveView::Settings } else { ActiveView::Visualize };
        let drive_filter = options.focus_drive.map(|d| normalize_drive_letter(&d));
        let inspected_target = match (&drive_filter, options.focus_path) {
            (Some(drv), Some(p)) => Some(InspectedTarget::Folder { drive: drv.clone(), path: p }),
            (None, Some(p)) => Some(InspectedTarget::Folder { drive: normalize_drive_letter(&p[..2.min(p.len())]), path: p }),
            _ => None,
        };
        let now_ts = unix_now();
        let preset = TimelinePreset::Last1h;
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
            viz_mode: VisualizeMode::Lines,
            connection: ConnectionState::Connecting,
            status: None,
            settings_draft: SettingsDraft::from_config(&default_cfg),
            config: default_cfg,
            ignore_rules: Vec::new(),
            drive_filter,
            max_depth: 5,
            line_axis_mode: LineAxisMode::Cumulative,
            tree_sort_mode: TreeSortMode::Alphabetical,
            tree_expand_all: true,
            tree_expanded_paths: HashSet::new(),
            hidden_series_paths: HashSet::new(),
            search_query: String::new(),
            inspected_target,
            timeline_preset: preset,
            overview_range: preset.overview_range(now_ts),
            selected_range: preset.selection_range(now_ts),
            interval_reports: HashMap::new(),
            folder_series: HashMap::new(),
            timeline_buckets: HashMap::new(),
            available_drives,
            saving_system_settings: false,
            settings_hydrated: false,
            is_syncing: false,
            is_confirming: false,
            now_ts,
            status_notice: None,
        };
        let task = fetch_snapshot_task(client);
        (app, task)
    }

    /// Returns the canonical window title expected by `spacemeter-tray` foreground focus.
    pub fn title(&self) -> String {
        strings(self.language).app_title.to_string()
    }

    /// Returns the custom Deep Slate Telemetry theme.
    pub fn theme(&self) -> Theme {
        spacemeter_theme()
    }

    /// Subscribes to low-frequency background status refresh while the UI window is open.
    pub fn subscription(&self) -> Subscription<Message> {
        iced::time::every(Duration::from_secs(30)).map(|_| Message::RefreshNow)
    }

    /// Applies an incoming snapshot response deterministically (testable without GPU runtime).
    pub fn apply_snapshot(&mut self, result: Result<ServiceSnapshot, IpcError>) {
        self.now_ts = unix_now();
        self.connection = classify_snapshot_result(&result);
        match result {
            Ok(snap) => {
                self.language = snap.config.user.language;
                if self.timeline_preset != TimelinePreset::Custom {
                    self.overview_range = self.timeline_preset.overview_range(self.now_ts);
                    self.selected_range = self.timeline_preset.selection_range(self.now_ts);
                }
                for vol in &snap.status.volumes {
                    let norm = normalize_drive_letter(&vol.drive_letter);
                    if !self.available_drives.contains(&norm) {
                        self.available_drives.push(norm);
                    }
                }
                self.available_drives.sort();
                if let Some(filter) = &self.drive_filter {
                    if !snap.status.volumes.iter().any(|v| &v.drive_letter == filter) {
                        self.drive_filter = None;
                    }
                }
                if !self.settings_hydrated || self.active_view != ActiveView::Settings {
                    self.settings_draft = SettingsDraft::from_config(&snap.config);
                    self.settings_hydrated = true;
                }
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

    /// Returns the list of tracked drives currently visible based on `drive_filter`.
    pub fn visible_volumes(&self) -> Vec<&VolumeStatusDto> {
        let Some(st) = &self.status else { return Vec::new(); };
        st.volumes
            .iter()
            .filter(|v| self.drive_filter.as_deref().is_none_or(|f| f == v.drive_letter.as_str()))
            .collect()
    }

    /// Returns whether a drive currently has unconfirmed `~Est` data.
    pub fn drive_has_estimates(&self, drive: &str) -> bool {
        if self.interval_reports.get(drive).is_some_and(|r| r.has_estimated) {
            return true;
        }
        if self.folder_series.get(drive).is_some_and(|r| r.has_estimated) {
            return true;
        }
        self.status
            .as_ref()
            .and_then(|st| st.volumes.iter().find(|v| v.drive_letter == drive))
            .is_some_and(|v| v.estimated_entries > 0)
    }

    fn reload_all_drives_data(&self) -> Task<Message> {
        let Some(st) = &self.status else { return Task::none(); };
        let mut tasks = Vec::new();
        for vol in &st.volumes {
            let d = vol.drive_letter.clone();
            tasks.push(fetch_interval_task(self.client.clone(), d.clone(), self.selected_range));
            tasks.push(fetch_series_task(self.client.clone(), d.clone(), self.selected_range, self.max_depth));
            tasks.push(fetch_timeline_task(self.client.clone(), d, self.overview_range));
        }
        Task::batch(tasks)
    }

    fn reload_series_for_depth(&self) -> Task<Message> {
        let Some(st) = &self.status else { return Task::none(); };
        let tasks: Vec<Task<Message>> = st
            .volumes
            .iter()
            .map(|v| fetch_series_task(self.client.clone(), v.drive_letter.clone(), self.selected_range, self.max_depth))
            .collect();
        Task::batch(tasks)
    }

    /// Handles UI events and async IPC completions.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::RefreshNow => {
                if matches!(self.connection, ConnectionState::ServiceOffline(_) | ConnectionState::Error(_)) {
                    self.connection = ConnectionState::Connecting;
                }
                fetch_snapshot_task(self.client.clone())
            }
            Message::SnapshotLoaded(result) => {
                self.apply_snapshot(result);
                if self.connection == ConnectionState::Connected {
                    self.reload_all_drives_data()
                } else {
                    Task::none()
                }
            }
            Message::DriveIntervalLoaded { drive, result } => {
                match result {
                    Ok(report) => {
                        self.interval_reports.insert(drive, report);
                    }
                    Err(err) => self.status_notice = Some(err.to_string()),
                }
                Task::none()
            }
            Message::DriveSeriesLoaded { drive, result } => {
                match result {
                    Ok(report) => {
                        self.folder_series.insert(drive, report);
                    }
                    Err(err) => self.status_notice = Some(err.to_string()),
                }
                Task::none()
            }
            Message::DriveTimelineLoaded { drive, result } => {
                match result {
                    Ok(buckets) => {
                        self.timeline_buckets.insert(drive, buckets);
                    }
                    Err(err) => self.status_notice = Some(err.to_string()),
                }
                Task::none()
            }
            Message::SwitchView(view) => {
                self.active_view = view;
                Task::none()
            }
            Message::SetVisualizeMode(mode) => {
                self.viz_mode = mode;
                Task::none()
            }
            Message::SelectDriveFilter(filter) => {
                self.drive_filter = filter.map(|d| normalize_drive_letter(&d));
                Task::none()
            }
            Message::SetMaxDepth(depth) => {
                self.max_depth = depth.clamp(1, 10);
                self.reload_series_for_depth()
            }
            Message::SetLineAxisMode(mode) => {
                self.line_axis_mode = mode;
                Task::none()
            }
            Message::SetTreeSortMode(mode) => {
                self.tree_sort_mode = mode;
                Task::none()
            }
            Message::SetTreeExpandAll(expand) => {
                self.tree_expand_all = expand;
                if !expand {
                    self.tree_expanded_paths.clear();
                }
                Task::none()
            }
            Message::TreeToggleExpand(path) => {
                self.tree_expand_all = false;
                if !self.tree_expanded_paths.remove(&path) {
                    self.tree_expanded_paths.insert(path);
                }
                Task::none()
            }
            Message::ToggleSeriesVisibility(path) => {
                if !self.hidden_series_paths.remove(&path) {
                    self.hidden_series_paths.insert(path);
                }
                Task::none()
            }
            Message::SearchQueryChanged(query) => {
                self.search_query = query;
                Task::none()
            }
            Message::SelectInspectFolder { drive, path } => {
                self.inspected_target = Some(InspectedTarget::Folder { drive, path });
                Task::none()
            }
            Message::SelectInspectHidden(drive) => {
                self.inspected_target = Some(InspectedTarget::HiddenSystem { drive });
                Task::none()
            }
            Message::CloseInspectDrawer => {
                self.inspected_target = None;
                Task::none()
            }
            Message::SelectPreset(preset) => {
                self.now_ts = unix_now();
                self.timeline_preset = preset;
                self.overview_range = preset.overview_range(self.now_ts);
                self.selected_range = preset.selection_range(self.now_ts);
                self.reload_all_drives_data()
            }
            Message::TimelineRangeSelected(range) => {
                self.timeline_preset = TimelinePreset::Custom;
                self.selected_range = range;
                let Some(st) = &self.status else { return Task::none(); };
                let mut tasks = Vec::new();
                for vol in &st.volumes {
                    tasks.push(fetch_interval_task(self.client.clone(), vol.drive_letter.clone(), range));
                    tasks.push(fetch_series_task(self.client.clone(), vol.drive_letter.clone(), range, self.max_depth));
                }
                Task::batch(tasks)
            }
            Message::TriggerLiveScan(target_drive) => {
                let drives: Vec<String> = if let Some(drv) = target_drive.or_else(|| self.drive_filter.clone()) {
                    vec![drv]
                } else {
                    self.status.as_ref().map(|st| st.volumes.iter().map(|v| v.drive_letter.clone()).collect()).unwrap_or_default()
                };
                if drives.is_empty() {
                    return Task::none();
                }
                self.is_syncing = true;
                let tasks: Vec<Task<Message>> = drives
                    .into_iter()
                    .map(|drv| {
                        let client = self.client.clone();
                        Task::perform(spawn_blocking(move || client.trigger_sync(&drv, false)), Message::LiveScanDone)
                    })
                    .collect();
                Task::batch(tasks)
            }
            Message::LiveScanDone(res) => {
                self.is_syncing = false;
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
                Task::none()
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
        }
    }

    /// Renders the SpaceMeter top command strip and current workspace view.
    pub fn view(&self) -> Element<'_, Message> {
        let s = strings(self.language);
        let header = self.view_header(s);
        let body = match &self.connection {
            ConnectionState::Connecting => self.view_state_card(s.status_connecting, s.status_initial_scan_body, None, false),
            ConnectionState::ServiceOffline(detail) => self.view_state_card(s.status_offline_title, s.status_offline_body, Some(format!("{}\n({detail})", s.status_offline_hint)), true),
            ConnectionState::InitialScanning => self.view_state_card(s.status_initial_scan_title, s.status_initial_scan_body, None, true),
            ConnectionState::Error(detail) => self.view_state_card(s.status_error_prefix, detail, None, true),
            ConnectionState::Connected => self.view_connected_shell(s),
        };
        let content = column![header, body].spacing(12).padding(14).width(Length::Fill).height(Length::Fill);
        container(content).width(Length::Fill).height(Length::Fill).into()
    }

    fn view_header<'a>(&'a self, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let (dot_color, status_label) = match (&self.connection, self.status.as_ref().map(|st| st.paused)) {
            (ConnectionState::Connected, Some(true)) => (ESTIMATE_AMBER, s.status_paused),
            (ConnectionState::Connected, _) => (ADDED_GREEN, s.status_connected),
            (ConnectionState::Connecting | ConnectionState::InitialScanning, _) => (ACCENT_STEEL, s.status_connecting),
            (ConnectionState::ServiceOffline(_) | ConnectionState::Error(_), _) => (REMOVED_RED, s.status_offline_title),
        };
        let brand = row![
            text("●").size(12).color(dot_color),
            text(s.app_title).size(18).color(INK_PRIMARY),
            text(status_label).size(12).color(INK_MUTED),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        let nav = row![
            button(text(s.nav_visualize).size(13)).padding([7, 14]).style(nav_button(self.active_view == ActiveView::Visualize)).on_press(Message::SwitchView(ActiveView::Visualize)),
            button(text(s.nav_settings).size(13)).padding([7, 14]).style(nav_button(self.active_view == ActiveView::Settings)).on_press(Message::SwitchView(ActiveView::Settings)),
        ]
        .spacing(6);
        let lang_code = match self.language {
            AppLanguage::Vi => "VI / EN",
            AppLanguage::En => "EN / VI",
        };
        let scan_label = if self.is_syncing { s.btn_scanning } else { s.btn_scan_now };
        let mut scan_btn = button(text(scan_label).size(13)).padding([7, 14]).style(primary_button);
        if !self.is_syncing && self.connection == ConnectionState::Connected {
            scan_btn = scan_btn.on_press(Message::TriggerLiveScan(None));
        }
        let controls = row![
            button(text(lang_code).size(12).font(Font::MONOSPACE)).padding([7, 10]).style(nav_button(false)).on_press(Message::ToggleLanguage),
            scan_btn,
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        container(row![brand, space::horizontal(), nav, space::horizontal(), controls].align_y(Alignment::Center).spacing(12))
            .padding([9, 14])
            .width(Length::Fill)
            .style(strip_style)
            .into()
    }

    fn view_state_card<'a>(&'a self, title: &'a str, body: &'a str, hint: Option<String>, show_retry: bool) -> Element<'a, Message> {
        let s = strings(self.language);
        let mut inner = column![text(title).size(20).color(INK_PRIMARY), text(body).size(14).color(INK_MUTED)].spacing(10).max_width(680);
        if let Some(code_hint) = hint {
            inner = inner.push(container(text(code_hint).size(12).font(Font::MONOSPACE).color(INK_PRIMARY)).padding(10).style(strip_style));
        }
        if show_retry {
            inner = inner.push(button(text(s.btn_retry).size(13)).padding([8, 16]).style(primary_button).on_press(Message::RefreshNow));
        }
        container(container(inner).padding(24).style(panel_style)).center_x(Length::Fill).center_y(Length::Fill).into()
    }

    fn view_connected_shell<'a>(&'a self, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let Some(status) = &self.status else {
            return self.view_state_card(s.status_connecting, s.status_initial_scan_body, None, false);
        };
        if self.active_view == ActiveView::Settings {
            return scrollable(view_settings(SettingsViewProps {
                draft: &self.settings_draft,
                available_drives: &self.available_drives,
                ignore_rules: &self.ignore_rules,
                lang: self.language,
                notice: self.status_notice.as_deref(),
                saving_system: self.saving_system_settings,
            }))
            .height(Length::Fill)
            .into();
        }
        let mut workspace = column![].spacing(10).width(Length::Fill);
        workspace = workspace.push(self.view_visualizer_controls(status, s));
        let visible_vols = self.visible_volumes();
        let (scrubber_buckets, total_tracked, total_hidden, any_gap) = self.aggregate_scrubber_stats(&visible_vols);
        workspace = workspace.push(view_timeline_panel(TimelinePanelProps {
            buckets: scrubber_buckets,
            overview: self.overview_range,
            selected: self.selected_range,
            active_preset: self.timeline_preset,
            has_resync_gap: any_gap,
            tracked_delta: total_tracked,
            hidden_delta: total_hidden,
            lang: self.language,
        }));
        if let Some(first_est_drive) = visible_vols.iter().find(|v| self.drive_has_estimates(&v.drive_letter)) {
            workspace = workspace.push(view_estimated_banner(first_est_drive.drive_letter.clone(), self.is_confirming, self.language));
        }
        for vol in visible_vols {
            workspace = workspace.push(self.view_drive_panel(vol, s));
        }
        if let Some(target) = &self.inspected_target {
            let drv = match target {
                InspectedTarget::Folder { drive, .. } | InspectedTarget::HiddenSystem { drive } => drive.as_str(),
            };
            let detail = resolve_root_cause_detail(target, self.interval_reports.get(drv), &self.matcher, self.language);
            workspace = workspace.push(view_root_cause_drawer(detail, self.is_confirming, self.language));
        } else {
            workspace = workspace.push(
                row![
                    text(s.viz_click_line_hint).size(12).color(INK_MUTED),
                    space::horizontal(),
                    text(format!("{}: {}  |  {}: {}", s.label_service_ram, format_bytes(status.working_set_bytes), s.label_db_size, format_bytes(status.db_size_bytes)))
                        .size(11)
                        .font(Font::MONOSPACE)
                        .color(INK_MUTED),
                ]
                .align_y(Alignment::Center),
            );
        }
        scrollable(workspace).height(Length::Fill).into()
    }

    fn view_visualizer_controls<'a>(&'a self, status: &'a ServiceStatusDto, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let mut drive_pills = row![
            button(text(s.viz_all_drives).size(12)).padding([5, 10]).style(nav_button(self.drive_filter.is_none())).on_press(Message::SelectDriveFilter(None)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        for vol in &status.volumes {
            let active = self.drive_filter.as_deref() == Some(vol.drive_letter.as_str());
            drive_pills = drive_pills.push(
                button(text(&vol.drive_letter).size(12).font(Font::MONOSPACE))
                    .padding([5, 10])
                    .style(nav_button(active))
                    .on_press(Message::SelectDriveFilter(Some(vol.drive_letter.clone()))),
            );
        }
        let mode_switch = row![
            button(text(s.viz_mode_lines).size(12)).padding([5, 11]).style(nav_button(self.viz_mode == VisualizeMode::Lines)).on_press(Message::SetVisualizeMode(VisualizeMode::Lines)),
            button(text(s.viz_mode_tree).size(12)).padding([5, 11]).style(nav_button(self.viz_mode == VisualizeMode::Tree)).on_press(Message::SetVisualizeMode(VisualizeMode::Tree)),
        ]
        .spacing(6);
        let depth_bar = row![
            text(format!("{}:", s.viz_depth_label)).size(12).color(INK_MUTED),
            button(text("-").size(12).font(Font::MONOSPACE)).padding([4, 8]).style(nav_button(false)).on_press(Message::SetMaxDepth(self.max_depth.saturating_sub(1).max(1))),
            button(text("3").size(12).font(Font::MONOSPACE)).padding([4, 8]).style(nav_button(self.max_depth == 3)).on_press(Message::SetMaxDepth(3)),
            button(text("5").size(12).font(Font::MONOSPACE)).padding([4, 8]).style(nav_button(self.max_depth == 5)).on_press(Message::SetMaxDepth(5)),
            button(text("10").size(12).font(Font::MONOSPACE)).padding([4, 8]).style(nav_button(self.max_depth == 10)).on_press(Message::SetMaxDepth(10)),
            button(text("+").size(12).font(Font::MONOSPACE)).padding([4, 8]).style(nav_button(false)).on_press(Message::SetMaxDepth((self.max_depth + 1).min(10))),
            container(text(format!("L{}", self.max_depth)).size(11).font(Font::MONOSPACE).color(ACCENT_STEEL)).padding([3, 7]).style(badge_style(ACCENT_STEEL)),
        ]
        .spacing(5)
        .align_y(Alignment::Center);
        let mode_opts: Element<'a, Message> = match self.viz_mode {
            VisualizeMode::Lines => row![
                button(text(s.viz_axis_cumulative).size(11)).padding([4, 9]).style(nav_button(self.line_axis_mode == LineAxisMode::Cumulative)).on_press(Message::SetLineAxisMode(LineAxisMode::Cumulative)),
                button(text(s.viz_axis_per_bucket).size(11)).padding([4, 9]).style(nav_button(self.line_axis_mode == LineAxisMode::PerBucket)).on_press(Message::SetLineAxisMode(LineAxisMode::PerBucket)),
            ]
            .spacing(5)
            .into(),
            VisualizeMode::Tree => row![
                button(text(s.viz_sort_alpha).size(11)).padding([4, 8]).style(nav_button(self.tree_sort_mode == TreeSortMode::Alphabetical)).on_press(Message::SetTreeSortMode(TreeSortMode::Alphabetical)),
                button(text(s.viz_sort_delta).size(11)).padding([4, 8]).style(nav_button(self.tree_sort_mode == TreeSortMode::Magnitude)).on_press(Message::SetTreeSortMode(TreeSortMode::Magnitude)),
                button(text(if self.tree_expand_all { s.viz_collapse_all } else { s.viz_expand_all }).size(11)).padding([4, 8]).style(nav_button(false)).on_press(Message::SetTreeExpandAll(!self.tree_expand_all)),
            ]
            .spacing(5)
            .into(),
        };
        let search = text_input(s.inspector_search_placeholder, &self.search_query)
            .on_input(Message::SearchQueryChanged)
            .padding([5, 9])
            .size(12)
            .width(Length::Fixed(190.0))
            .style(slate_input);
        let mut bar = row![drive_pills, mode_switch, depth_bar, space::horizontal(), mode_opts, search].spacing(10).align_y(Alignment::Center);
        if let Some(msg) = &self.status_notice {
            bar = bar.push(container(text(msg).size(11).color(ADDED_GREEN)).padding([3, 8]).style(badge_style(ADDED_GREEN)));
        }
        container(bar).padding([8, 12]).width(Length::Fill).style(strip_style).into()
    }

    fn view_drive_panel<'a>(&'a self, vol: &'a VolumeStatusDto, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let drive = vol.drive_letter.as_str();
        let ratio = used_ratio(vol.total_bytes, vol.free_bytes);
        let sync_age = format_relative_ts(vol.last_sync_ts, self.now_ts, self.language);
        let interval = self.interval_reports.get(drive);
        let series = self.folder_series.get(drive);
        let tracked_delta = interval.map(|r| r.tracked_delta_bytes).unwrap_or(0);
        let hidden_delta = interval.map(|r| r.hidden_delta_bytes).unwrap_or(0);
        let selected_in_drive = match &self.inspected_target {
            Some(InspectedTarget::Folder { drive: d, path }) if d == drive => Some(path.as_str()),
            _ => None,
        };
        let mut drv_header = row![
            container(text(drive).size(15).font(Font::MONOSPACE).color(INK_PRIMARY)).padding([3, 9]).style(badge_style(ACCENT_STEEL)),
            container(progress_bar(0.0..=1.0, ratio).girth(6)).width(Length::Fixed(110.0)),
            text(format!("{} {} {}", format_bytes(vol.free_bytes), s.label_free_of, format_bytes(vol.total_bytes))).size(11).font(Font::MONOSPACE).color(INK_MUTED),
            text(format!("{}: {sync_age}", s.label_last_sync)).size(11).color(INK_MUTED),
            space::horizontal(),
            container(text(format_signed_bytes(tracked_delta)).size(12).font(Font::MONOSPACE).color(delta_color(tracked_delta))).padding([3, 8]).style(badge_style(delta_color(tracked_delta))),
        ]
        .spacing(10)
        .align_y(Alignment::Center);
        if hidden_delta != 0 {
            drv_header = drv_header.push(
                button(text(format!("VSS {}", format_signed_bytes(hidden_delta))).size(11).font(Font::MONOSPACE).color(ESTIMATE_AMBER))
                    .padding([3, 8])
                    .style(nav_button(false))
                    .on_press(Message::SelectInspectHidden(vol.drive_letter.clone())),
            );
        }
        if self.drive_has_estimates(drive) {
            drv_header = drv_header.push(
                button(text(s.label_est_badge).size(11).font(Font::MONOSPACE))
                    .padding([3, 8])
                    .style(amber_button)
                    .on_press(Message::TriggerConfirm { drive: vol.drive_letter.clone(), path: None }),
            );
        }
        drv_header = drv_header.push(
            button(text(s.btn_scan_now).size(11)).padding([4, 9]).style(nav_button(false)).on_press(Message::TriggerLiveScan(Some(vol.drive_letter.clone()))),
        );
        let viz_body = match self.viz_mode {
            VisualizeMode::Lines => view_drive_lines(DriveLinesProps {
                drive,
                report: series,
                axis_mode: self.line_axis_mode,
                search_query: &self.search_query,
                hidden_paths: &self.hidden_series_paths,
                selected_path: selected_in_drive,
                lang: self.language,
            }),
            VisualizeMode::Tree => view_drive_tree(DriveTreeProps {
                drive,
                report: interval,
                max_depth: self.max_depth,
                search_query: &self.search_query,
                expanded_paths: &self.tree_expanded_paths,
                expand_all: self.tree_expand_all,
                sort_mode: self.tree_sort_mode,
                selected_path: selected_in_drive,
                lang: self.language,
            }),
        };
        container(column![drv_header, viz_body].spacing(10).width(Length::Fill)).padding(12).width(Length::Fill).style(panel_style).into()
    }

    fn aggregate_scrubber_stats<'a>(&'a self, vols: &[&'a VolumeStatusDto]) -> (&'a [TimelineBucket], i64, i64, bool) {
        let primary_buckets: &[TimelineBucket] = vols
            .first()
            .and_then(|v| self.timeline_buckets.get(&v.drive_letter))
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let mut tracked = 0i64;
        let mut hidden = 0i64;
        let mut any_gap = false;
        for v in vols {
            if let Some(rep) = self.interval_reports.get(&v.drive_letter) {
                tracked = tracked.saturating_add(rep.tracked_delta_bytes);
                hidden = hidden.saturating_add(rep.hidden_delta_bytes);
                if !rep.resync_gaps.is_empty() {
                    any_gap = true;
                }
            }
        }
        (primary_buckets, tracked, hidden, any_gap)
    }
}

fn fetch_snapshot_task(client: NamedPipeClient) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.fetch_snapshot()), Message::SnapshotLoaded)
}

fn fetch_interval_task(client: NamedPipeClient, drive: String, range: QueryRange) -> Task<Message> {
    let drv = drive.clone();
    Task::perform(spawn_blocking(move || client.query_interval(&drv, range, 500, 100)), move |result| Message::DriveIntervalLoaded { drive, result })
}

fn fetch_series_task(client: NamedPipeClient, drive: String, range: QueryRange, max_depth: usize) -> Task<Message> {
    let drv = drive.clone();
    Task::perform(spawn_blocking(move || client.query_folder_series(&drv, range, max_depth, 36)), move |result| Message::DriveSeriesLoaded { drive, result })
}

fn fetch_timeline_task(client: NamedPipeClient, drive: String, range: QueryRange) -> Task<Message> {
    let drv = drive.clone();
    Task::perform(spawn_blocking(move || client.query_timeline(&drv, range, 72)), move |result| Message::DriveTimelineLoaded { drive, result })
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
