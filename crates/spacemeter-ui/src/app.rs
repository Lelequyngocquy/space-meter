use crate::charts::ChartMode;
use crate::elevation::{save_system_settings_selective, ApplyOutcome, WindowsUacElevator};
use crate::format::{format_bytes, format_relative_ts, used_ratio};
use crate::i18n::{strings, toggle_language};
use crate::inspector_view::{view_inspector, InspectorState, SortOrder};
use crate::ipc_client::{
    classify_snapshot_result, spawn_blocking, ConnectionState, IpcError, NamedPipeClient, ServiceClient, ServiceSnapshot,
};
use crate::root_cause_view::{view_root_cause, SafeOsActions, WindowsSafeActions};
use crate::settings_view::{validate_rules_toml, view_settings, SettingsDraft, SettingsViewProps};
use crate::theme::{
    nav_button, panel_style, primary_button, spacemeter_theme, strip_style, ACCENT_STEEL, ESTIMATE_AMBER,
    FREED_SIGNAL, GROWTH_SIGNAL, INK_MUTED, INK_PRIMARY,
};
use crate::timeline::{view_estimated_banner, view_timeline_panel, TimelinePanelProps, TimelinePreset};
use iced::clipboard;
use iced::widget::{button, column, container, progress_bar, row, scrollable, space, text};
use iced::{Alignment, Element, Font, Length, Subscription, Task, Theme};
use spacemeter_core::ipc::{ServiceStatusDto, VolumeStatusDto, DEFAULT_PIPE_NAME};
use spacemeter_core::{
    default_rules_path, enumerate_fixed_ntfs_volumes, normalize_drive_letter, AppConfig, AppLanguage, AutoUpdateMode,
    ConfirmSummary, IgnoreRule, IntervalReport, QueryRange, RootCauseMatcher, SyncSummary, TimelineBucket,
};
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

/// Primary workspace view tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    RootCause,
    Inspector,
    Settings,
}

/// Elm messages driving `SpaceMeterApp` state transitions.
#[derive(Debug, Clone)]
pub enum Message {
    RefreshNow,
    SnapshotLoaded(Result<ServiceSnapshot, IpcError>),
    IntervalLoaded(Result<IntervalReport, IpcError>),
    TimelineLoaded(Result<Vec<TimelineBucket>, IpcError>),
    SwitchView(ActiveView),
    SelectDrive(String),
    SelectPreset(TimelinePreset),
    TimelineRangeSelected(QueryRange),
    TriggerLiveScan,
    LiveScanDone(Result<SyncSummary, IpcError>),
    TriggerConfirm(Option<String>),
    ConfirmDone(Result<ConfirmSummary, IpcError>),
    OpenInExplorer(String),
    CopyPath(String),
    IgnorePath(String),
    IgnoreSaved(Result<(), IpcError>),
    InspectPath(Option<String>),
    InspectorSearchChanged(String),
    InspectorSortChanged(SortOrder),
    InspectorChartMode(ChartMode),
    InspectorToggleExpand(String),
    InspectorDrillDown(Option<String>),
    InspectorDrillUp,
    InspectorSelectPath(String),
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
    pub connection: ConnectionState,
    pub status: Option<ServiceStatusDto>,
    pub config: AppConfig,
    pub ignore_rules: Vec<IgnoreRule>,
    pub selected_drive: Option<String>,
    pub focus_path: Option<String>,
    pub inspector: InspectorState,
    pub settings_draft: SettingsDraft,
    pub available_drives: Vec<String>,
    pub saving_system_settings: bool,
    pub settings_hydrated: bool,
    pub timeline_preset: TimelinePreset,
    pub overview_range: QueryRange,
    pub selected_range: QueryRange,
    pub timeline_buckets: Vec<TimelineBucket>,
    pub interval_report: Option<IntervalReport>,
    pub is_syncing: bool,
    pub is_confirming: bool,
    pub now_ts: i64,
    pub status_notice: Option<String>,
}

impl SpaceMeterApp {
    /// Initializes app state from `LaunchOptions` and triggers an immediate non-blocking IPC connect.
    pub fn boot(options: LaunchOptions) -> (Self, Task<Message>) {
        let client = NamedPipeClient::new(options.pipe_name);
        let active_view = if options.open_settings { ActiveView::Settings } else { ActiveView::RootCause };
        let selected_drive = options.focus_drive.map(|d| normalize_drive_letter(&d));
        let now_ts = unix_now();
        let preset = TimelinePreset::Last1h;
        let (matcher, _) = RootCauseMatcher::load_with_user_toml(&default_rules_path());
        let mut inspector = InspectorState::default();
        if let Some(p) = &options.focus_path {
            inspector.drill_into(Some(p.clone()));
        }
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
            focus_path: options.focus_path,
            inspector,
            available_drives,
            saving_system_settings: false,
            settings_hydrated: false,
            timeline_preset: preset,
            overview_range: preset.overview_range(now_ts),
            selected_range: preset.selection_range(now_ts),
            timeline_buckets: Vec::new(),
            interval_report: None,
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
                if self.selected_drive.is_none() || !snap.status.volumes.iter().any(|v| Some(&v.drive_letter) == self.selected_drive.as_ref()) {
                    self.selected_drive = snap.status.volumes.first().map(|v| v.drive_letter.clone());
                }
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

    /// Returns whether the currently selected drive or interval contains unconfirmed `~Est` data.
    pub fn has_unconfirmed_estimates(&self) -> bool {
        if self.interval_report.as_ref().is_some_and(|r| r.has_estimated) {
            return true;
        }
        let Some(drive) = &self.selected_drive else { return false; };
        self.status
            .as_ref()
            .and_then(|st| st.volumes.iter().find(|v| &v.drive_letter == drive))
            .is_some_and(|v| v.estimated_entries > 0)
    }

    fn reload_active_drive_data(&self) -> Task<Message> {
        let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
        Task::batch([
            fetch_interval_task(self.client.clone(), drive.clone(), self.selected_range),
            fetch_timeline_task(self.client.clone(), drive, self.overview_range),
        ])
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
                    self.reload_active_drive_data()
                } else {
                    Task::none()
                }
            }
            Message::IntervalLoaded(res) => {
                match res {
                    Ok(report) => self.interval_report = Some(report),
                    Err(err) => self.status_notice = Some(err.to_string()),
                }
                Task::none()
            }
            Message::TimelineLoaded(res) => {
                match res {
                    Ok(buckets) => self.timeline_buckets = buckets,
                    Err(err) => self.status_notice = Some(err.to_string()),
                }
                Task::none()
            }
            Message::SwitchView(view) => {
                self.active_view = view;
                Task::none()
            }
            Message::SelectDrive(drive) => {
                self.selected_drive = Some(normalize_drive_letter(&drive));
                self.inspector.drill_into(None);
                self.reload_active_drive_data()
            }
            Message::SelectPreset(preset) => {
                self.now_ts = unix_now();
                self.timeline_preset = preset;
                self.overview_range = preset.overview_range(self.now_ts);
                self.selected_range = preset.selection_range(self.now_ts);
                self.reload_active_drive_data()
            }
            Message::TimelineRangeSelected(range) => {
                self.timeline_preset = TimelinePreset::Custom;
                self.selected_range = range;
                let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
                fetch_interval_task(self.client.clone(), drive, range)
            }
            Message::TriggerLiveScan => {
                let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
                self.is_syncing = true;
                let client = self.client.clone();
                Task::perform(spawn_blocking(move || client.trigger_sync(&drive, false)), Message::LiveScanDone)
            }
            Message::LiveScanDone(res) => {
                self.is_syncing = false;
                if let Err(err) = res {
                    self.status_notice = Some(err.to_string());
                }
                fetch_snapshot_task(self.client.clone())
            }
            Message::TriggerConfirm(path) => {
                let Some(drive) = self.selected_drive.clone() else { return Task::none(); };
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
            Message::InspectPath(path) => {
                self.focus_path = path.clone();
                self.inspector.drill_into(path);
                self.active_view = ActiveView::Inspector;
                Task::none()
            }
            Message::InspectorSearchChanged(query) => {
                self.inspector.search_query = query;
                Task::none()
            }
            Message::InspectorSortChanged(order) => {
                self.inspector.sort_order = order;
                Task::none()
            }
            Message::InspectorChartMode(mode) => {
                self.inspector.chart_mode = mode;
                Task::none()
            }
            Message::InspectorToggleExpand(path) => {
                self.inspector.toggle_expand(&path);
                Task::none()
            }
            Message::InspectorDrillDown(path) => {
                self.inspector.drill_into(path);
                Task::none()
            }
            Message::InspectorDrillUp => {
                self.inspector.drill_up();
                Task::none()
            }
            Message::InspectorSelectPath(path) => {
                self.inspector.selected_path = Some(path);
                Task::none()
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
        let content = column![header, body].spacing(14).padding(16).width(Length::Fill).height(Length::Fill);
        container(content).width(Length::Fill).height(Length::Fill).into()
    }

    fn view_header<'a>(&'a self, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let (dot_color, status_label) = match (&self.connection, self.status.as_ref().map(|st| st.paused)) {
            (ConnectionState::Connected, Some(true)) => (ESTIMATE_AMBER, s.status_paused),
            (ConnectionState::Connected, _) => (FREED_SIGNAL, s.status_connected),
            (ConnectionState::Connecting | ConnectionState::InitialScanning, _) => (ACCENT_STEEL, s.status_connecting),
            (ConnectionState::ServiceOffline(_) | ConnectionState::Error(_), _) => (GROWTH_SIGNAL, s.status_offline_title),
        };
        let brand = row![
            text("●").size(12).color(dot_color),
            text(s.app_title).size(19).color(INK_PRIMARY),
            text(status_label).size(12).color(INK_MUTED),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        let nav = row![
            button(text(s.nav_root_cause).size(13)).padding([7, 12]).style(nav_button(self.active_view == ActiveView::RootCause)).on_press(Message::SwitchView(ActiveView::RootCause)),
            button(text(s.nav_inspector).size(13)).padding([7, 12]).style(nav_button(self.active_view == ActiveView::Inspector)).on_press(Message::SwitchView(ActiveView::Inspector)),
            button(text(s.nav_settings).size(13)).padding([7, 12]).style(nav_button(self.active_view == ActiveView::Settings)).on_press(Message::SwitchView(ActiveView::Settings)),
        ]
        .spacing(6);
        let lang_code = match self.language {
            AppLanguage::Vi => "VI / EN",
            AppLanguage::En => "EN / VI",
        };
        let scan_label = if self.is_syncing { s.btn_scanning } else { s.btn_scan_now };
        let mut scan_btn = button(text(scan_label).size(13)).padding([7, 14]).style(primary_button);
        if !self.is_syncing && self.connection == ConnectionState::Connected {
            scan_btn = scan_btn.on_press(Message::TriggerLiveScan);
        }
        let controls = row![
            button(text(lang_code).size(12).font(Font::MONOSPACE)).padding([7, 10]).style(nav_button(false)).on_press(Message::ToggleLanguage),
            scan_btn,
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        container(row![brand, space::horizontal(), nav, space::horizontal(), controls].align_y(Alignment::Center).spacing(12))
            .padding([10, 14])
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
        let mut drive_row = row![].spacing(10);
        for vol in &status.volumes {
            let active = self.selected_drive.as_deref() == Some(vol.drive_letter.as_str());
            drive_row = drive_row.push(self.view_drive_pill(vol, active, s));
        }
        let mut workspace = column![drive_row].spacing(12).width(Length::Fill);
        if self.active_view != ActiveView::Settings {
            let (has_gap, tracked, hidden) = self
                .interval_report
                .as_ref()
                .map(|r| (!r.resync_gaps.is_empty(), r.tracked_delta_bytes, r.hidden_delta_bytes))
                .unwrap_or((false, 0, 0));
            workspace = workspace.push(view_timeline_panel(TimelinePanelProps {
                buckets: &self.timeline_buckets,
                overview: self.overview_range,
                selected: self.selected_range,
                active_preset: self.timeline_preset,
                has_resync_gap: has_gap,
                tracked_delta: tracked,
                hidden_delta: hidden,
                lang: self.language,
            }));
            if self.has_unconfirmed_estimates() {
                workspace = workspace.push(view_estimated_banner(self.is_confirming, self.language));
            }
        }
        match self.active_view {
            ActiveView::RootCause => {
                workspace = workspace.push(view_root_cause(self.interval_report.as_ref(), &self.matcher, self.language, self.status_notice.as_deref()));
            }
            ActiveView::Inspector => {
                workspace = workspace.push(view_inspector(self.interval_report.as_ref(), &self.inspector, self.language));
            }
            ActiveView::Settings => {
                workspace = workspace.push(view_settings(SettingsViewProps {
                    draft: &self.settings_draft,
                    available_drives: &self.available_drives,
                    ignore_rules: &self.ignore_rules,
                    lang: self.language,
                    notice: self.status_notice.as_deref(),
                    saving_system: self.saving_system_settings,
                }));
            }
        }
        scrollable(workspace).height(Length::Fill).into()
    }

    fn view_drive_pill<'a>(&'a self, vol: &'a VolumeStatusDto, active: bool, s: &'static crate::i18n::Strings) -> Element<'a, Message> {
        let ratio = used_ratio(vol.total_bytes, vol.free_bytes);
        let sync_age = format_relative_ts(vol.last_sync_ts, self.now_ts, self.language);
        let body = column![
            row![
                text(&vol.drive_letter).size(15).font(Font::MONOSPACE).color(INK_PRIMARY),
                space::horizontal(),
                text(format!("{} {} {}", format_bytes(vol.free_bytes), s.label_free_of, format_bytes(vol.total_bytes)))
                    .size(11)
                    .font(Font::MONOSPACE)
                    .color(INK_MUTED),
            ]
            .align_y(Alignment::Center),
            progress_bar(0.0..=1.0, ratio).girth(5),
            text(format!("{}: {sync_age}", s.label_last_sync)).size(11).color(INK_MUTED),
        ]
        .spacing(5)
        .width(Length::Fixed(220.0));
        button(body).padding([8, 12]).style(nav_button(active)).on_press(Message::SelectDrive(vol.drive_letter.clone())).into()
    }
}

fn fetch_snapshot_task(client: NamedPipeClient) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.fetch_snapshot()), Message::SnapshotLoaded)
}

fn fetch_interval_task(client: NamedPipeClient, drive: String, range: QueryRange) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.query_interval(&drive, range, 500, 100)), Message::IntervalLoaded)
}

fn fetch_timeline_task(client: NamedPipeClient, drive: String, range: QueryRange) -> Task<Message> {
    Task::perform(spawn_blocking(move || client.query_timeline(&drive, range, 72)), Message::TimelineLoaded)
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
