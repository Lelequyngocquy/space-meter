use crate::app::{ActiveView, Message};
use crate::format::format_signed_bytes;
use crate::i18n::strings;
use crate::theme::{
    badge_style, delta_color, nav_button, panel_style, strip_style, ACCENT_STEEL, ESTIMATE_AMBER, FREED_SIGNAL,
    GROWTH_SIGNAL, INK_MUTED, INK_PRIMARY,
};
use iced::widget::{button, column, container, progress_bar, row, space, text};
use iced::{Alignment, Color, Element, Font, Length};
use spacemeter_core::{AppLanguage, EstimateStatus, IntervalReport, RootCauseCategory, RootCauseMatcher};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

/// Grouped diagnostic summary shown as one card in the Root-Cause View.
#[derive(Debug, Clone, PartialEq)]
pub struct RootCauseCard {
    pub id: String,
    pub category_accent: Color,
    pub title: String,
    pub safe_hint: String,
    pub net_delta_bytes: i64,
    pub moved_bytes: i64,
    pub has_estimated: bool,
    pub is_hidden_system: bool,
    pub top_paths: Vec<(String, i64)>,
    pub primary_path: Option<String>,
}

/// Read-only OS shell integration boundary (strictly no file deletion or modification).
pub trait SafeOsActions: Send + Sync {
    /// Opens the target directory or selects the target file in Windows File Explorer.
    fn open_in_explorer(&self, path: &str) -> std::io::Result<()>;
}

/// Native Windows implementation opening paths read-only in `explorer.exe`.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsSafeActions;

impl SafeOsActions for WindowsSafeActions {
    fn open_in_explorer(&self, path: &str) -> std::io::Result<()> {
        let args = build_explorer_args(path);
        let _ = Command::new("explorer.exe").args(args).spawn()?;
        Ok(())
    }
}

/// Computes read-only `explorer.exe` arguments (selecting files, opening folders).
pub fn build_explorer_args(raw_path: &str) -> Vec<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let p = Path::new(trimmed);
    if p.is_file() {
        vec![format!("/select,{trimmed}")]
    } else if p.exists() {
        vec![trimmed.to_string()]
    } else if let Some(parent) = p.parent() {
        if parent.exists() {
            vec![parent.to_string_lossy().to_string()]
        } else {
            vec![trimmed.to_string()]
        }
    } else {
        vec![trimmed.to_string()]
    }
}

/// Converts a folder path into a recursive wildcard ignore rule for `AddIgnoreRule`.
pub fn folder_ignore_pattern(path: &str) -> String {
    let clean = path.trim().trim_end_matches(['\\', '/']);
    if clean.is_empty() {
        return String::new();
    }
    format!("{clean}\\**")
}

/// Aggregates `IntervalReport` folders into localized Root-Cause cards plus Hidden/VSS card.
pub fn build_root_cause_cards(report: &IntervalReport, matcher: &RootCauseMatcher, lang: AppLanguage) -> Vec<RootCauseCard> {
    let s = strings(lang);
    let mut grouped: HashMap<String, RootCauseCard> = HashMap::new();
    for folder in &report.top_folders {
        let matched_rule = folder
            .root_cause_id
            .as_deref()
            .and_then(|id| matcher.rule_by_id(id))
            .or_else(|| matcher.match_path(&folder.path_hint));
        let (id, accent, title, hint) = if let Some(rule) = matched_rule {
            let title = if lang == AppLanguage::Vi { rule.title_vi.clone() } else { rule.title_en.clone() };
            let hint = if lang == AppLanguage::Vi { rule.safe_hint_vi.clone() } else { rule.safe_hint_en.clone() };
            (rule.id.clone(), category_accent(rule.category), title, hint)
        } else {
            ("other_activity".to_string(), INK_MUTED, s.root_cause_other_title.to_string(), s.root_cause_other_hint.to_string())
        };
        let entry = grouped.entry(id.clone()).or_insert_with(|| RootCauseCard {
            id,
            category_accent: accent,
            title,
            safe_hint: hint,
            net_delta_bytes: 0,
            moved_bytes: 0,
            has_estimated: false,
            is_hidden_system: false,
            top_paths: Vec::new(),
            primary_path: None,
        });
        entry.net_delta_bytes = entry.net_delta_bytes.saturating_add(folder.delta_bytes);
        entry.moved_bytes = entry.moved_bytes.saturating_add(folder.moved_bytes);
        if folder.estimate_status == EstimateStatus::Estimated {
            entry.has_estimated = true;
        }
        entry.top_paths.push((folder.path_hint.clone(), folder.delta_bytes));
    }
    let mut cards: Vec<RootCauseCard> = grouped
        .into_values()
        .map(|mut card| {
            card.top_paths.sort_by_key(|a| std::cmp::Reverse(a.1.unsigned_abs()));
            card.primary_path = card.top_paths.first().map(|(p, _)| p.clone());
            card.top_paths.truncate(4);
            card
        })
        .collect();
    if report.hidden_delta_bytes != 0 {
        cards.push(RootCauseCard {
            id: "hidden_system_vss".to_string(),
            category_accent: ESTIMATE_AMBER,
            title: s.root_cause_hidden_title.to_string(),
            safe_hint: s.root_cause_hidden_hint.to_string(),
            net_delta_bytes: report.hidden_delta_bytes,
            moved_bytes: 0,
            has_estimated: false,
            is_hidden_system: true,
            top_paths: Vec::new(),
            primary_path: None,
        });
    }
    cards.sort_by(|a, b| b.net_delta_bytes.unsigned_abs().cmp(&a.net_delta_bytes.unsigned_abs()).then_with(|| a.id.cmp(&b.id)));
    cards
}

const fn category_accent(cat: RootCauseCategory) -> Color {
    match cat {
        RootCauseCategory::Virtualization => ACCENT_STEEL,
        RootCauseCategory::GpuAndGames => GROWTH_SIGNAL,
        RootCauseCategory::DevArtifacts => FREED_SIGNAL,
        RootCauseCategory::WindowsSystem => ESTIMATE_AMBER,
        RootCauseCategory::AppCache => Color::from_rgb(0.678, 0.565, 0.902),
        RootCauseCategory::Custom => INK_PRIMARY,
    }
}

/// Renders the default everyday-user Root-Cause View with read-only safe actions.
pub fn view_root_cause<'a>(
    report: Option<&'a IntervalReport>,
    matcher: &RootCauseMatcher,
    lang: AppLanguage,
    notice: Option<&'a str>,
) -> Element<'a, Message> {
    let s = strings(lang);
    let mut top_bar = row![
        text(s.nav_root_cause).size(18).color(INK_PRIMARY),
        space::horizontal(),
        button(text(s.btn_switch_inspector).size(12)).padding([6, 12]).style(nav_button(false)).on_press(Message::SwitchView(ActiveView::Inspector)),
    ]
    .align_y(Alignment::Center)
    .spacing(12);
    if let Some(msg) = notice {
        top_bar = top_bar.push(container(text(msg).size(11).color(FREED_SIGNAL)).padding([4, 8]).style(badge_style(FREED_SIGNAL)));
    }
    let Some(rep) = report else {
        return container(column![top_bar, text(s.label_no_changes).size(13).color(INK_MUTED)].spacing(12)).padding(16).width(Length::Fill).style(panel_style).into();
    };
    let cards = build_root_cause_cards(rep, matcher, lang);
    if cards.is_empty() {
        return container(column![top_bar, text(s.label_no_changes).size(13).color(INK_MUTED)].spacing(12)).padding(16).width(Length::Fill).style(panel_style).into();
    }
    let max_mag = cards.iter().map(|c| c.net_delta_bytes.unsigned_abs()).max().unwrap_or(1).max(1) as f64;
    let mut list = column![top_bar].spacing(10).width(Length::Fill);
    for card in cards {
        list = list.push(view_single_card(card, max_mag, lang));
    }
    list.into()
}

fn view_single_card<'a>(card: RootCauseCard, max_mag: f64, lang: AppLanguage) -> Element<'a, Message> {
    let s = strings(lang);
    let mut title_row = row![text("●").size(12).color(card.category_accent), text(card.title).size(15).color(INK_PRIMARY)].spacing(8).align_y(Alignment::Center);
    if card.has_estimated {
        title_row = title_row.push(container(text(s.label_est_badge).size(10).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([2, 6]).style(badge_style(ESTIMATE_AMBER)));
    }
    if card.moved_bytes != 0 && card.net_delta_bytes == 0 {
        title_row = title_row.push(container(text(s.label_moved_badge).size(10).font(Font::MONOSPACE).color(ACCENT_STEEL)).padding([2, 6]).style(badge_style(ACCENT_STEEL)));
    }
    let delta_label = text(format_signed_bytes(card.net_delta_bytes)).size(16).font(Font::MONOSPACE).color(delta_color(card.net_delta_bytes));
    let header = row![title_row, space::horizontal(), delta_label].align_y(Alignment::Center).spacing(10);
    let ratio = ((card.net_delta_bytes.unsigned_abs() as f64) / max_mag).clamp(0.02, 1.0) as f32;
    let mut body = column![header, progress_bar(0.0..=1.0, ratio).girth(4)].spacing(8).width(Length::Fill);
    if !card.top_paths.is_empty() {
        let mut paths_col = column![].spacing(4);
        for (path, delta) in &card.top_paths {
            paths_col = paths_col.push(
                row![
                    text(path.clone()).size(12).font(Font::MONOSPACE).color(INK_MUTED),
                    space::horizontal(),
                    text(format_signed_bytes(*delta)).size(12).font(Font::MONOSPACE).color(delta_color(*delta)),
                ]
                .spacing(10),
            );
        }
        body = body.push(paths_col);
    }
    body = body.push(container(text(card.safe_hint).size(12).color(INK_PRIMARY)).padding([7, 10]).width(Length::Fill).style(strip_style));
    if let Some(primary) = card.primary_path {
        let mut actions = row![
            button(text(s.btn_open_explorer).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::OpenInExplorer(primary.clone())),
            button(text(s.btn_copy_path).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::CopyPath(primary.clone())),
            button(text(s.btn_ignore).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::IgnorePath(folder_ignore_pattern(&primary))),
            space::horizontal(),
            button(text(s.nav_inspector).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::InspectPath(Some(primary.clone()))),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if card.has_estimated {
            actions = actions.push(button(text(s.btn_confirm_exact).size(12)).padding([5, 10]).style(nav_button(true)).on_press(Message::TriggerConfirm(Some(primary))));
        }
        body = body.push(actions);
    }
    container(body).padding(14).width(Length::Fill).style(panel_style).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacemeter_core::{AggregatedFolderDelta, Frn, QueryRange};

    #[test]
    fn groups_root_causes_accurately_adds_hidden_vss_card_and_builds_safe_actions() {
        let matcher = RootCauseMatcher::builtin();
        let report = IntervalReport {
            volume_id: 1,
            range: QueryRange { start_ts: 100, end_ts: 700 },
            top_folders: vec![
                AggregatedFolderDelta { dir_frn: Frn(10), path_hint: r"C:\Users\dev\AppData\Local\Docker\wsl\data".to_string(), delta_bytes: 3_000_000_000, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: Some("wsl_docker_vhdx".to_string()) },
                AggregatedFolderDelta { dir_frn: Frn(11), path_hint: r"D:\App\target\debug".to_string(), delta_bytes: 500_000_000, moved_bytes: 0, estimate_status: EstimateStatus::Estimated, root_cause_id: Some("rust_target".to_string()) },
                AggregatedFolderDelta { dir_frn: Frn(12), path_hint: r"D:\App\target\release".to_string(), delta_bytes: 700_000_000, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: Some("rust_target".to_string()) },
                AggregatedFolderDelta { dir_frn: Frn(13), path_hint: r"D:\Personal\Exports".to_string(), delta_bytes: -200_000_000, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
            ],
            top_files: Vec::new(),
            tracked_delta_bytes: 4_000_000_000,
            hidden_delta_bytes: 1_500_000_000,
            resync_gaps: Vec::new(),
            has_estimated: true,
        };
        let cards_vi = build_root_cause_cards(&report, &matcher, AppLanguage::Vi);
        assert_eq!(cards_vi.len(), 4);
        assert_eq!(cards_vi[0].id, "wsl_docker_vhdx");
        assert_eq!(cards_vi[0].net_delta_bytes, 3_000_000_000);
        assert_eq!(cards_vi[1].id, "hidden_system_vss");
        assert!(cards_vi[1].is_hidden_system);
        assert_eq!(cards_vi[1].net_delta_bytes, 1_500_000_000);
        assert_eq!(cards_vi[2].id, "rust_target");
        assert_eq!(cards_vi[2].net_delta_bytes, 1_200_000_000);
        assert!(cards_vi[2].has_estimated);
        assert_eq!(cards_vi[2].top_paths.len(), 2);
        assert_eq!(cards_vi[3].id, "other_activity");
        assert_eq!(cards_vi[3].net_delta_bytes, -200_000_000);
        assert_eq!(folder_ignore_pattern(r"D:\App\target\release\"), r"D:\App\target\release\**");
        let args = build_explorer_args(r"C:\Windows");
        assert_eq!(args, vec![r"C:\Windows".to_string()]);
    }
}
