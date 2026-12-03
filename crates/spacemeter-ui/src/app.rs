use crate::format::{format_bytes, format_relative_ts, used_ratio};
use crate::i18n::{strings, toggle_language};
use crate::ipc_client::{
    classify_snapshot_result, spawn_blocking, ConnectionState, IpcError, NamedPipeClient, ServiceClient, ServiceSnapshot,
};
use crate::theme::{
    nav_button, panel_style, primary_button, spacemeter_theme, strip_style, ACCENT_STEEL, ESTIMATE_AMBER, FREED_SIGNAL,
    GROWTH_SIGNAL, INK_MUTED, INK_PRIMARY,
};
use iced::widget::{button, column, container, progress_bar, row, scrollable, space, text};
use iced::{Alignment, Element, Font, Length, Subscription, Task, Theme};
use spacemeter_core::ipc::{ServiceStatusDto, VolumeStatusDto, DEFAULT_PIPE_NAME};
use spacemeter_core::{normalize_drive_letter, AppConfig, AppLanguage, IgnoreRule};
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
    SwitchView(ActiveView),
    SelectDrive(String),
    ToggleLanguage,
    LanguagePersisted(Result<(), IpcError>),
}

/// Root `iced` application state for SpaceMeter Desktop GUI.
pub struct SpaceMeterApp {
    client: NamedPipeClient,
    pub language: AppLanguage,
    pub active_view: ActiveView,
    pub connection: ConnectionState,
    pub status: Option<ServiceStatusDto>,
    pub config: AppConfig,
    pub ignore_rules: Vec<IgnoreRule>,
    pub selected_drive: Option<String>,
    pub focus_path: Option<String>,
    pub now_ts: i64,
    pub status_notice: Option<String>,
}

impl SpaceMeterApp {
    /// Initializes app state from `LaunchOptions` and triggers an immediate non-blocking IPC connect.
    pub fn boot(options: LaunchOptions) -> (Self, Task<Message>) {
        let client = NamedPipeClient::new(options.pipe_name);
        let active_view = if options.open_settings { ActiveView::Settings } else { ActiveView::RootCause };
        let selected_drive = options.focus_drive.map(|d| normalize_drive_letter(&d));
        let app = Self {
            client: client.clone(),
            language: AppLanguage::Vi,
            active_view,
            connection: ConnectionState::Connecting,
            status: None,
            config: AppConfig::default(),
            ignore_rules: Vec::new(),
            selected_drive,
            focus_path: options.focus_path,
            now_ts: unix_now(),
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
                Task::none()
            }
            Message::SwitchView(view) => {
                self.active_view = view;
                Task::none()
            }
            Message::SelectDrive(drive) => {
                self.selected_drive = Some(normalize_drive_letter(&drive));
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
        let controls = row![
            button(text(lang_code).size(12).font(Font::MONOSPACE)).padding([7, 10]).style(nav_button(false)).on_press(Message::ToggleLanguage),
            button(text(s.btn_retry).size(13)).padding([7, 12]).style(primary_button).on_press(Message::RefreshNow),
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
        let metrics = row![
            text(format!("{}: {}", s.label_service_ram, format_bytes(status.working_set_bytes))).size(12).font(Font::MONOSPACE).color(INK_MUTED),
            text(format!("{}: {}", s.label_db_size, format_bytes(status.db_size_bytes))).size(12).font(Font::MONOSPACE).color(INK_MUTED),
        ]
        .spacing(18);
        let active_label = match self.active_view {
            ActiveView::RootCause => s.nav_root_cause,
            ActiveView::Inspector => s.nav_inspector,
            ActiveView::Settings => s.nav_settings,
        };
        let placeholder_card = container(
            column![
                text(active_label).size(18).color(INK_PRIMARY),
                text(s.label_no_changes).size(13).color(INK_MUTED),
                metrics,
            ]
            .spacing(10),
        )
        .padding(18)
        .width(Length::Fill)
        .style(panel_style);
        scrollable(column![drive_row, placeholder_card].spacing(14).width(Length::Fill)).height(Length::Fill).into()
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

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
