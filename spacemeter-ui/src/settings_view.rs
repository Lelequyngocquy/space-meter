use crate::app::{ActiveView, Message};
use crate::i18n::strings;
use crate::theme::{
    amber_button, badge_style, divider_style, modal_backdrop_style, modal_panel_style, nav_button, panel_style,
    primary_button, slate_input, strip_style, ESTIMATE_AMBER, GROWTH_RED, INK_MUTED, INK_PRIMARY, REDUCTION_GREEN,
    SELECTION_BLUE,
};
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Frame, Geometry, LineCap, Path as CanvasPath, Stroke};
use iced::widget::{button, checkbox, column, container, mouse_area, opaque, row, scrollable, space, stack, text, text_input};
use iced::{Alignment, Color, Element, Font, Length, Point, Rectangle, Renderer, Theme};
use spacemeter_core::{
    default_rules_path, normalize_drive_letter, AppConfig, AppLanguage, AutoUpdateMode, IgnoreRule, RootCauseMatcher,
    SystemSettings, UserSettings,
};
use std::collections::HashSet;
use std::f32::consts::TAU;
use std::path::Path;

const GIB: u64 = 1_073_741_824;
const MIB: u64 = 1_048_576;

/// Editable Settings form draft cleanly separating User-mode fields from Admin-only System fields.
#[derive(Debug, Clone)]
pub struct SettingsDraft {
    pub language: AppLanguage,
    pub sync_minutes: String,
    pub idle_confirm_enabled: bool,
    pub auto_update_mode: AutoUpdateMode,
    pub spike_gb: String,
    pub low_free_pct: String,
    pub low_free_gb: String,
    pub cooldown_minutes: String,
    pub new_ignore_pattern: String,
    pub disabled_drives: HashSet<String>,
    pub max_db_mb: String,
    pub rules_validation: Option<(bool, String)>,
}

impl SettingsDraft {
    /// Initializes an editable draft directly from the authoritative `AppConfig`.
    pub fn from_config(cfg: &AppConfig) -> Self {
        Self {
            language: cfg.user.language,
            sync_minutes: (cfg.user.sync_interval_secs / 60).max(1).to_string(),
            idle_confirm_enabled: cfg.user.idle_confirm_enabled,
            auto_update_mode: cfg.user.auto_update_mode,
            spike_gb: (cfg.user.alert_spike_bytes / GIB).max(1).to_string(),
            low_free_pct: cfg.user.alert_low_free_pct.clamp(1, 50).to_string(),
            low_free_gb: (cfg.user.alert_low_free_bytes / GIB).max(1).to_string(),
            cooldown_minutes: (cfg.user.alert_cooldown_secs / 60).max(1).to_string(),
            new_ignore_pattern: String::new(),
            disabled_drives: cfg.system.disabled_drives.iter().map(|d| normalize_drive_letter(d)).collect(),
            max_db_mb: (cfg.system.max_db_bytes / MIB).clamp(10, 2048).to_string(),
            rules_validation: None,
        }
    }

    /// Validates and builds `UserSettings` (saved directly via IPC without UAC).
    pub fn to_user_settings(&self, base: &UserSettings) -> Result<UserSettings, String> {
        let sync_mins: u64 = self.sync_minutes.trim().parse().map_err(|_| "sync interval must be a number (minutes)".to_string())?;
        let spike_gb: u64 = self.spike_gb.trim().parse().map_err(|_| "spike threshold must be a number (GiB)".to_string())?;
        let low_pct: u8 = self.low_free_pct.trim().parse().map_err(|_| "low free % must be 1..=50".to_string())?;
        let low_gb: u64 = self.low_free_gb.trim().parse().map_err(|_| "low free GiB must be a number".to_string())?;
        let cooldown_mins: i64 = self.cooldown_minutes.trim().parse().map_err(|_| "cooldown must be a number (minutes)".to_string())?;
        Ok(UserSettings {
            language: self.language,
            sync_interval_secs: sync_mins.clamp(1, 1440) * 60,
            idle_confirm_enabled: self.idle_confirm_enabled,
            idle_threshold_secs: base.idle_threshold_secs,
            alerts_enabled: base.alerts_enabled,
            alert_spike_bytes: spike_gb.clamp(1, 500) * GIB,
            alert_spike_window_secs: base.alert_spike_window_secs,
            alert_low_free_pct: low_pct.clamp(1, 50),
            alert_low_free_bytes: low_gb.clamp(1, 500) * GIB,
            alert_cooldown_secs: cooldown_mins.clamp(1, 1440) * 60,
            auto_update_mode: self.auto_update_mode,
        })
    }

    /// Validates and builds `SystemSettings` (protected by Named Pipe Admin ACL + selective UAC).
    pub fn to_system_settings(&self, base: &SystemSettings) -> Result<SystemSettings, String> {
        let db_mb: u64 = self.max_db_mb.trim().parse().map_err(|_| "DB cap must be a number (MiB)".to_string())?;
        let mut disabled: Vec<String> = self.disabled_drives.iter().cloned().collect();
        disabled.sort();
        Ok(SystemSettings {
            enabled_drives: base.enabled_drives.clone(),
            disabled_drives: disabled,
            watchdog_interval_secs: base.watchdog_interval_secs,
            watchdog_drop_threshold_bytes: base.watchdog_drop_threshold_bytes,
            max_db_bytes: db_mb.clamp(10, 2048) * MIB,
        })
    }

    /// Toggles monitoring on or off for a fixed NTFS drive letter.
    pub fn toggle_drive(&mut self, drive: &str) {
        let norm = normalize_drive_letter(drive);
        if !self.disabled_drives.remove(&norm) {
            self.disabled_drives.insert(norm);
        }
    }
}

/// Validates a custom `rules.toml` file, returning `(ok, message, matcher)` safely on syntax errors.
pub fn validate_rules_toml(path: &Path) -> (bool, String, RootCauseMatcher) {
    let (matcher, err) = RootCauseMatcher::load_with_user_toml(path);
    match err {
        None => (true, format!("OK — {} active rules loaded from {}", matcher.rules().len(), path.display()), matcher),
        Some(msg) => (false, msg, matcher),
    }
}

/// Props passed to `view_settings` to keep rendering pure and concise.
pub struct SettingsViewProps<'a> {
    pub draft: &'a SettingsDraft,
    pub available_drives: &'a [String],
    pub ignore_rules: &'a [IgnoreRule],
    pub lang: AppLanguage,
    pub notice: Option<&'a str>,
    pub saving_system: bool,
}

/// Crisp vector gear icon rendered on `Canvas` so Windows never falls back to emoji or missing glyphs.
pub struct GearIcon {
    pub color: Color,
}

impl canvas::Program<Message> for GearIcon {
    type State = ();

    fn draw(&self, _state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, _cursor: mouse::Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let cx = bounds.width * 0.5;
        let cy = bounds.height * 0.5;
        let radius = (bounds.width.min(bounds.height) * 0.5 - 1.5).max(3.0);
        let ring_r = radius * 0.62;
        let inner_r = radius * 0.28;
        let tooth_in = ring_r * 0.92;
        let tooth_out = radius;
        let center = Point::new(cx, cy);
        frame.stroke(&CanvasPath::circle(center, ring_r), Stroke::default().with_color(self.color).with_width(2.0));
        frame.stroke(&CanvasPath::circle(center, inner_r), Stroke::default().with_color(self.color).with_width(1.6));
        for i in 0..8 {
            let angle = (i as f32) * (TAU / 8.0);
            let p1 = Point::new(cx + tooth_in * angle.cos(), cy + tooth_in * angle.sin());
            let p2 = Point::new(cx + tooth_out * angle.cos(), cy + tooth_out * angle.sin());
            frame.stroke(&CanvasPath::line(p1, p2), Stroke::default().with_color(self.color).with_width(2.2).with_line_cap(LineCap::Round));
        }
        vec![frame.into_geometry()]
    }
}

/// Renders a crisp `size x size` Fluent gear icon for the header button and Settings modal title.
pub fn view_gear_icon<'a>(color: Color, size: f32) -> Element<'a, Message> {
    Canvas::new(GearIcon { color }).width(Length::Fixed(size)).height(Length::Fixed(size)).into()
}

/// Renders the full 2-column Settings screen separating User-mode preferences from Admin system config.
pub fn view_settings<'a>(props: SettingsViewProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let mut header = row![text(s.nav_settings).size(18).color(INK_PRIMARY), space::horizontal()].align_y(Alignment::Center);
    if let Some(msg) = props.notice {
        header = header.push(container(text(msg).size(12).color(REDUCTION_GREEN)).padding([4, 10]).style(badge_style(REDUCTION_GREEN)));
    }
    column![header, view_settings_columns(&props)].spacing(12).width(Length::Fill).into()
}

/// Renders Settings inside a centered `70% x 70%` modal popup over a dimmed clickable backdrop.
pub fn view_settings_modal<'a>(props: SettingsViewProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let mut header = row![
        view_gear_icon(SELECTION_BLUE, 18.0),
        text(s.nav_settings).size(17).color(INK_PRIMARY),
        space::horizontal(),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    if let Some(msg) = props.notice {
        header = header.push(container(text(msg).size(11.5).color(REDUCTION_GREEN)).padding([3, 10]).style(badge_style(REDUCTION_GREEN)));
    }
    header = header.push(
        button(text(format!("✕  {}", s.viz_close)).size(11.5))
            .padding([5, 11])
            .style(nav_button(false))
            .on_press(Message::SwitchView(ActiveView::Dashboard)),
    );
    let divider = container(space::horizontal()).width(Length::Fill).height(Length::Fixed(1.0)).style(divider_style);
    let body = container(view_settings_columns(&props))
        .padding(iced::Padding { top: 4.0, right: 8.0, bottom: 4.0, left: 0.0 })
        .width(Length::Fill);
    let scroll_body = scrollable(body)
        .direction(scrollable::Direction::Vertical(scrollable::Scrollbar::new().width(4).scroller_width(4)))
        .height(Length::Fill);
    let modal_card = container(column![header, divider, scroll_body].spacing(10).width(Length::Fill).height(Length::Fill))
        .padding(18)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(modal_panel_style);
    let modal_slot = container(opaque(modal_card)).width(Length::FillPortion(70)).height(Length::Fill);
    let middle_row = row![
        space::horizontal().width(Length::FillPortion(15)),
        modal_slot,
        space::horizontal().width(Length::FillPortion(15)),
    ]
    .width(Length::Fill)
    .height(Length::FillPortion(70));
    let centered_layer = column![
        space::vertical().height(Length::FillPortion(15)),
        middle_row,
        space::vertical().height(Length::FillPortion(15)),
    ]
    .width(Length::Fill)
    .height(Length::Fill);
    let backdrop = mouse_area(container(space::horizontal()).width(Length::Fill).height(Length::Fill).style(modal_backdrop_style))
        .on_press(Message::SwitchView(ActiveView::Dashboard));
    stack![backdrop, centered_layer].width(Length::Fill).height(Length::Fill).into()
}

fn view_settings_columns<'a>(props: &SettingsViewProps<'a>) -> Element<'a, Message> {
    let draft = props.draft;
    let user_card = view_user_settings_card(draft, props.lang);
    let ignore_card = view_ignore_rules_card(draft, props.ignore_rules, props.lang);
    let rules_card = view_rules_toml_card(draft, props.lang);
    let system_card = view_system_settings_card(draft, props.available_drives, props.lang, props.saving_system);
    let left_col = column![user_card, ignore_card].spacing(12).width(Length::FillPortion(6));
    let right_col = column![system_card, rules_card].spacing(12).width(Length::FillPortion(4));
    row![left_col, right_col].spacing(14).width(Length::Fill).into()
}

fn view_user_settings_card<'a>(draft: &'a SettingsDraft, lang: AppLanguage) -> Element<'a, Message> {
    let s = strings(lang);
    let lang_row = row![
        text(s.settings_language).size(13).color(INK_PRIMARY),
        space::horizontal(),
        button(text("Tiếng Việt").size(12)).padding([4, 10]).style(nav_button(draft.language == AppLanguage::Vi)).on_press(Message::SettingsLanguage(AppLanguage::Vi)),
        button(text("English").size(12)).padding([4, 10]).style(nav_button(draft.language == AppLanguage::En)).on_press(Message::SettingsLanguage(AppLanguage::En)),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    let cadence_row = row![
        text(s.settings_sync_interval).size(13).color(INK_PRIMARY),
        space::horizontal(),
        button(text("15m").size(12)).padding([4, 9]).style(nav_button(draft.sync_minutes == "15")).on_press(Message::SettingsSyncMinutes("15".to_string())),
        button(text("30m").size(12)).padding([4, 9]).style(nav_button(draft.sync_minutes == "30")).on_press(Message::SettingsSyncMinutes("30".to_string())),
        text_input("15", &draft.sync_minutes).on_input(Message::SettingsSyncMinutes).padding([5, 8]).size(12).width(Length::Fixed(64.0)).style(slate_input),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    let idle_row = checkbox(draft.idle_confirm_enabled).label(s.settings_idle_confirm).on_toggle(Message::SettingsIdleConfirm).size(16);
    let update_row = row![
        text(s.settings_auto_update).size(13).color(INK_PRIMARY),
        space::horizontal(),
        button(text(s.settings_update_auto).size(11)).padding([4, 8]).style(nav_button(draft.auto_update_mode == AutoUpdateMode::Auto)).on_press(Message::SettingsAutoUpdate(AutoUpdateMode::Auto)),
        button(text(s.settings_update_notify).size(11)).padding([4, 8]).style(nav_button(draft.auto_update_mode == AutoUpdateMode::NotifyOnly)).on_press(Message::SettingsAutoUpdate(AutoUpdateMode::NotifyOnly)),
        button(text(s.settings_update_disabled).size(11)).padding([4, 8]).style(nav_button(draft.auto_update_mode == AutoUpdateMode::Disabled)).on_press(Message::SettingsAutoUpdate(AutoUpdateMode::Disabled)),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    let alert_grid = column![
        numeric_row(s.settings_alert_spike_gb, &draft.spike_gb, Message::SettingsSpikeGb),
        numeric_row(s.settings_alert_low_pct, &draft.low_free_pct, Message::SettingsLowPct),
        numeric_row(s.settings_alert_low_gb, &draft.low_free_gb, Message::SettingsLowGb),
        numeric_row(s.settings_alert_cooldown_min, &draft.cooldown_minutes, Message::SettingsCooldownMinutes),
    ]
    .spacing(8);
    let col = column![
        text(s.settings_user_section).size(15).color(INK_PRIMARY),
        text(s.settings_user_desc).size(12).color(INK_MUTED),
        lang_row,
        cadence_row,
        idle_row,
        update_row,
        alert_grid,
        row![space::horizontal(), button(text(s.btn_save).size(13)).padding([7, 16]).style(primary_button).on_press(Message::SaveUserSettings)],
    ]
    .spacing(10);
    container(col).padding(16).width(Length::Fill).style(panel_style).into()
}

fn view_system_settings_card<'a>(
    draft: &'a SettingsDraft,
    available_drives: &'a [String],
    lang: AppLanguage,
    saving_system: bool,
) -> Element<'a, Message> {
    let s = strings(lang);
    let mut drives_col = column![text(s.settings_drives_section).size(13).color(INK_PRIMARY)].spacing(6);
    for drive in available_drives {
        let enabled = !draft.disabled_drives.contains(drive);
        let d_clone = drive.clone();
        drives_col = drives_col.push(checkbox(enabled).label(drive.clone()).on_toggle(move |_| Message::SettingsToggleDrive(d_clone.clone())).size(16));
    }
    let db_row = numeric_row(s.settings_db_cap_mb, &draft.max_db_mb, Message::SettingsMaxDbMb);
    let mut save_btn = button(text(s.btn_save_admin).size(13)).padding([7, 14]).style(amber_button);
    if !saving_system {
        save_btn = save_btn.on_press(Message::SaveSystemSettings);
    }
    let header = row![
        text(s.settings_system_section).size(15).color(INK_PRIMARY),
        space::horizontal(),
        container(text("UAC").size(10).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([2, 6]).style(badge_style(ESTIMATE_AMBER)),
    ]
    .align_y(Alignment::Center);
    let col = column![header, text(s.settings_system_desc).size(12).color(INK_MUTED), drives_col, db_row, row![space::horizontal(), save_btn]].spacing(10);
    container(col).padding(16).width(Length::Fill).style(panel_style).into()
}

fn view_ignore_rules_card<'a>(draft: &'a SettingsDraft, rules: &'a [IgnoreRule], lang: AppLanguage) -> Element<'a, Message> {
    let s = strings(lang);
    let add_row = row![
        text_input(s.settings_ignore_placeholder, &draft.new_ignore_pattern)
            .on_input(Message::SettingsNewIgnoreInput)
            .padding([6, 10])
            .size(12)
            .width(Length::Fill)
            .style(slate_input),
        button(text(s.settings_ignore_add).size(12)).padding([6, 12]).style(nav_button(true)).on_press(Message::SettingsAddIgnoreRule),
    ]
    .spacing(8);
    let mut col = column![text(s.settings_ignore_section).size(15).color(INK_PRIMARY), add_row].spacing(8);
    for rule in rules {
        let pat = rule.pattern.clone();
        col = col.push(
            container(
                row![
                    text(&rule.pattern).size(12).font(Font::MONOSPACE).color(INK_PRIMARY),
                    space::horizontal(),
                    button(text(s.btn_remove).size(11)).padding([3, 8]).style(nav_button(false)).on_press(Message::RemoveIgnoreRule(pat)),
                ]
                .align_y(Alignment::Center),
            )
            .padding([6, 10])
            .width(Length::Fill)
            .style(strip_style),
        );
    }
    container(col).padding(16).width(Length::Fill).style(panel_style).into()
}

fn view_rules_toml_card<'a>(draft: &'a SettingsDraft, lang: AppLanguage) -> Element<'a, Message> {
    let s = strings(lang);
    let rules_path = default_rules_path().to_string_lossy().to_string();
    let mut col = column![
        text(s.settings_rules_section).size(15).color(INK_PRIMARY),
        text(rules_path).size(11).font(Font::MONOSPACE).color(INK_MUTED),
        row![
            button(text(s.btn_open_rules).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::OpenRulesToml),
            button(text(s.btn_validate_rules).size(12)).padding([5, 10]).style(nav_button(true)).on_press(Message::ValidateRulesToml),
        ]
        .spacing(8),
    ]
    .spacing(8);
    if let Some((ok, msg)) = &draft.rules_validation {
        let col_sig = if *ok { REDUCTION_GREEN } else { GROWTH_RED };
        col = col.push(container(text(msg).size(11).font(Font::MONOSPACE).color(col_sig)).padding([6, 8]).width(Length::Fill).style(badge_style(col_sig)));
    } else {
        col = col.push(text("TOML").size(11).color(SELECTION_BLUE));
    }
    container(col).padding(16).width(Length::Fill).style(panel_style).into()
}

fn numeric_row<'a>(label: &'static str, value: &'a str, on_input: impl Fn(String) -> Message + 'a) -> Element<'a, Message> {
    row![
        text(label).size(13).color(INK_PRIMARY),
        space::horizontal(),
        text_input("", value).on_input(on_input).padding([5, 8]).size(12).width(Length::Fixed(76.0)).style(slate_input),
    ]
    .align_y(Alignment::Center)
    .spacing(8)
    .into()
}
