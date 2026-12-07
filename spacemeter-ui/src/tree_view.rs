use crate::app::Message;
use crate::format::{format_bytes, format_signed_bytes};
use crate::i18n::strings;
use crate::loading::view_panel_loading;
use crate::theme::{
    badge_style, delta_color, divider_style, nav_button, panel_style, slate_input, tag_pill_style, tree_row_button,
    BORDER, DELETED_CYAN, ESTIMATE_AMBER, FOLDER_GOLD, INK_MUTED, INK_PRIMARY, SELECTION_BLUE,
};
use crate::timeline::is_series_hidden;
use iced::border::Radius;
use iced::widget::{button, column, container, row, scrollable, space, text, text_input};
use iced::{Alignment, Background, Border, Color, Element, Font, Length, Shadow};
use spacemeter_core::{is_deleted_level_entry, AggregatedFolderDelta, AppLanguage, EstimateStatus, IntervalReport, LevelEntryKind, RootCauseMatcher};
use std::collections::HashSet;

/// Ordering mode for siblings in Delta Level Breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeSortMode {
    Magnitude,
    Alphabetical,
}

/// Flattened single-level row rendered in the 4-column Delta Level Breakdown grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedLevelRow {
    pub path: String,
    pub display_name: String,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub total_size_bytes: u64,
    pub is_estimated: bool,
    pub is_deleted: bool,
    pub entry_kind: LevelEntryKind,
    pub root_cause_tag: Option<String>,
}

/// Configuration bundle passed into `build_level_rows`.
pub struct LevelBuildConfig<'a> {
    pub current_path: &'a str,
    pub search_query: &'a str,
    pub sort_mode: TreeSortMode,
    pub hidden_series: &'a HashSet<String>,
    pub matcher: &'a RootCauseMatcher,
    pub lang: AppLanguage,
}

/// Builds a strict single-level list of changed immediate children and optional direct files.
pub fn build_level_rows(folders: &[AggregatedFolderDelta], cfg: &LevelBuildConfig<'_>) -> Vec<ChangedLevelRow> {
    let s = strings(cfg.lang);
    let query = cfg.search_query.trim().to_ascii_lowercase();
    let mut rows = Vec::new();
    for folder in folders {
        if (folder.delta_bytes == 0 && folder.moved_bytes == 0) || is_series_hidden(cfg.hidden_series, &folder.path_hint) {
            continue;
        }
        let is_other_direct = folder.entry_kind == LevelEntryKind::OtherDirectFiles || (folder.entry_kind == LevelEntryKind::Directory && folder.path_hint.eq_ignore_ascii_case(cfg.current_path));
        let entry_kind = if is_other_direct { LevelEntryKind::OtherDirectFiles } else { folder.entry_kind };
        let display_name = if entry_kind == LevelEntryKind::OtherDirectFiles {
            s.label_direct_files.to_string()
        } else {
            folder.path_hint.rsplit('\\').find(|seg| !seg.is_empty()).unwrap_or(&folder.path_hint).to_string()
        };
        if !query.is_empty()
            && !display_name.to_ascii_lowercase().contains(&query)
            && !folder.path_hint.to_ascii_lowercase().contains(&query)
        {
            continue;
        }
        let is_estimated = folder.estimate_status == EstimateStatus::Estimated;
        let is_deleted = is_deleted_level_entry(folder.current_size_bytes, folder.delta_bytes, entry_kind);
        let root_cause_tag = resolve_tag(folder, entry_kind, cfg.matcher, cfg.lang);
        rows.push(ChangedLevelRow {
            path: folder.path_hint.clone(),
            display_name,
            delta_bytes: folder.delta_bytes,
            moved_bytes: folder.moved_bytes,
            total_size_bytes: folder.current_size_bytes,
            is_estimated,
            is_deleted,
            entry_kind,
            root_cause_tag,
        });
    }
    rows.sort_by(|a, b| match cfg.sort_mode {
        TreeSortMode::Alphabetical => a.display_name.to_ascii_lowercase().cmp(&b.display_name.to_ascii_lowercase()),
        TreeSortMode::Magnitude => b
            .delta_bytes
            .unsigned_abs()
            .cmp(&a.delta_bytes.unsigned_abs())
            .then_with(|| b.moved_bytes.unsigned_abs().cmp(&a.moved_bytes.unsigned_abs()))
            .then_with(|| a.display_name.to_ascii_lowercase().cmp(&b.display_name.to_ascii_lowercase())),
    });
    rows.truncate(200);
    rows
}

fn resolve_tag(folder: &AggregatedFolderDelta, entry_kind: LevelEntryKind, matcher: &RootCauseMatcher, lang: AppLanguage) -> Option<String> {
    let rule = folder
        .root_cause_id
        .as_deref()
        .and_then(|id| matcher.rule_by_id(id))
        .or_else(|| matcher.match_path(&folder.path_hint));
    if let Some(r) = rule {
        let raw = if lang == AppLanguage::Vi { &r.title_vi } else { &r.title_en };
        return Some(short_tag(raw));
    }
    if folder.delta_bytes < 0 && entry_kind != LevelEntryKind::OtherDirectFiles {
        return Some(if lang == AppLanguage::Vi { "Đã xóa".to_string() } else { "User Deleted".to_string() });
    }
    None
}

fn short_tag(title: &str) -> String {
    if let Some(idx) = title.find('(') {
        title[..idx].trim().to_string()
    } else {
        title.to_string()
    }
}

/// Compact fixed height (`275 px`) for both lower Delta panels so the Hero Multi-Line Chart fits cleanly.
pub const COMPACT_DELTA_PANEL_HEIGHT: f32 = 275.0;
const COL_DELTA_W: f32 = 148.0;
const COL_SIZE_W: f32 = 112.0;
const COL_TAG_W: f32 = 118.0;
const COL_ACTION_W: f32 = 24.0;
const COL_GAP: f32 = 6.0;
const ROW_PAD_H: f32 = 6.0;
const SCROLL_RIGHT_PAD: f32 = 8.0;
const ROW_FIXED_H: f32 = 30.0;
const DELTA_TEXT_W: f32 = 88.0;
const DELTA_BAR_W: f32 = 54.0;
const SIZE_TEXT_W: f32 = 66.0;
const SIZE_BAR_W: f32 = 40.0;

/// Computes invariant pill-bar reference scales across all changed entries at the current level before filtering.
pub fn level_bar_reference_scales(folders: &[AggregatedFolderDelta]) -> (f32, f32) {
    let mut max_delta: u64 = 1;
    let mut max_total: u64 = 1;
    for folder in folders {
        if folder.delta_bytes == 0 && folder.moved_bytes == 0 {
            continue;
        }
        max_delta = max_delta.max(folder.delta_bytes.unsigned_abs());
        max_total = max_total.max(folder.current_size_bytes);
    }
    (max_delta as f32, max_total as f32)
}

/// Props passed into `view_delta_tree_panel` for the left-side single-level Delta Breakdown card.
pub struct DeltaTreeProps<'a> {
    pub drive: &'a str,
    pub current_path: &'a str,
    pub report: Option<&'a IntervalReport>,
    pub is_single_point: bool,
    pub is_loading: bool,
    pub loading_phase: f32,
    pub search_query: &'a str,
    pub sort_mode: TreeSortMode,
    pub selected_path: Option<&'a str>,
    pub hidden_series: &'a HashSet<String>,
    pub matcher: &'a RootCauseMatcher,
    pub lang: AppLanguage,
}

/// Renders the left-side single-level `Delta Breakdown` panel without nested sub-branch expansion.
pub fn view_delta_tree_panel<'a>(props: DeltaTreeProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let header_bar = row![
        text(s.tree_panel_title).size(15).color(INK_PRIMARY),
        space::horizontal(),
        text_input(s.inspector_search_placeholder, props.search_query)
            .on_input(Message::SearchQueryChanged)
            .padding([3, 8])
            .size(11)
            .width(Length::Fixed(160.0))
            .style(slate_input),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    let col_headers = row![
        container(text(s.tree_col_folder).size(11).color(INK_MUTED).wrapping(text::Wrapping::None)).width(Length::Fill).clip(true),
        text(s.tree_col_delta).size(11).color(INK_MUTED).wrapping(text::Wrapping::None).width(Length::Fixed(COL_DELTA_W)),
        text(s.tree_col_total_size).size(11).color(INK_MUTED).wrapping(text::Wrapping::None).width(Length::Fixed(COL_SIZE_W)),
        text(s.tree_col_root_cause).size(11).color(INK_MUTED).wrapping(text::Wrapping::None).width(Length::Fixed(COL_TAG_W)),
        space::horizontal().width(Length::Fixed(COL_ACTION_W)),
    ]
    .spacing(COL_GAP)
    .align_y(Alignment::Center)
    .padding(iced::Padding { top: 4.0, right: ROW_PAD_H + SCROLL_RIGHT_PAD, bottom: 4.0, left: ROW_PAD_H });
    let sep = container(space::horizontal()).height(Length::Fixed(1.0)).width(Length::Fill).style(divider_style);
    if props.is_single_point {
        let hint = container(text(s.fallback_single_point_hint).size(12).color(INK_MUTED)).padding(12).center_x(Length::Fill).center_y(Length::Fill);
        return container(column![header_bar, col_headers, sep, hint].spacing(6).width(Length::Fill).height(Length::Fill))
            .padding(12)
            .width(Length::FillPortion(53))
            .height(Length::Fill)
            .style(panel_style)
            .into();
    }
    let Some(rep) = props.report else {
        let placeholder: Element<'a, Message> = if props.is_loading {
            view_panel_loading(s.loading_data, props.loading_phase)
        } else {
            container(text(s.label_no_changes).size(12).color(INK_MUTED)).center_x(Length::Fill).center_y(Length::Fill).into()
        };
        return container(column![header_bar, col_headers, sep, placeholder].spacing(6).width(Length::Fill).height(Length::Fill))
            .padding(12)
            .width(Length::FillPortion(53))
            .height(Length::Fill)
            .style(panel_style)
            .into();
    };
    let rows = build_level_rows(
        &rep.top_folders,
        &LevelBuildConfig {
            current_path: props.current_path,
            search_query: props.search_query,
            sort_mode: props.sort_mode,
            hidden_series: props.hidden_series,
            matcher: props.matcher,
            lang: props.lang,
        },
    );
    let (max_delta, max_total) = level_bar_reference_scales(&rep.top_folders);
    let mut body = column![].spacing(3).width(Length::Fill);
    if rows.is_empty() {
        body = body.push(container(text(s.label_no_changes).size(12).color(INK_MUTED)).padding(12));
    } else {
        for r in rows {
            let is_selected = props.selected_path == Some(r.path.as_str());
            let delta_frac = (r.delta_bytes.unsigned_abs() as f32 / max_delta).clamp(0.08, 1.0);
            let total_frac = (r.total_size_bytes as f32 / max_total).clamp(0.08, 1.0);
            let is_file = r.entry_kind != LevelEntryKind::Directory;
            let chip_style = if r.is_deleted { deleted_chip_style } else if is_file { file_chip_style } else { folder_chip_style };
            let item_glyph = container(space::horizontal().width(Length::Fixed(10.0)).height(Length::Fixed(8.0))).style(chip_style);
            let name_col = if r.is_deleted { DELETED_CYAN } else { INK_PRIMARY };
            let name_clip = container(text(r.display_name).size(12).color(name_col).wrapping(text::Wrapping::None)).width(Length::Fill).center_y(Length::Fill).clip(true);
            let path_cell = row![item_glyph, name_clip].spacing(COL_GAP).align_y(Alignment::Center).width(Length::Fill).height(Length::Fill);
            let d_col = if r.is_deleted { DELETED_CYAN } else { delta_color(r.delta_bytes) };
            let delta_label = container(text(format_signed_bytes(r.delta_bytes)).size(12).font(Font::MONOSPACE).color(d_col).wrapping(text::Wrapping::None))
                .width(Length::Fixed(DELTA_TEXT_W))
                .center_y(Length::Fill)
                .clip(true);
            let delta_cell = row![delta_label, mini_pill_bar(delta_frac, d_col, DELTA_BAR_W)]
                .spacing(COL_GAP)
                .align_y(Alignment::Center)
                .width(Length::Fixed(COL_DELTA_W))
                .height(Length::Fill);
            let size_cell: Element<'a, Message> = if r.is_deleted {
                container(text(s.label_deleted_status).size(12).color(DELETED_CYAN).wrapping(text::Wrapping::None))
                    .width(Length::Fixed(COL_SIZE_W))
                    .center_y(Length::Fill)
                    .clip(true)
                    .into()
            } else {
                let total_label = if r.total_size_bytes > 0 { format_bytes(r.total_size_bytes) } else { "-".to_string() };
                let size_text = container(text(total_label).size(12).font(Font::MONOSPACE).color(INK_PRIMARY).wrapping(text::Wrapping::None))
                    .width(Length::Fixed(SIZE_TEXT_W))
                    .center_y(Length::Fill)
                    .clip(true);
                row![size_text, mini_pill_bar(total_frac, Color::from_rgb(0.498, 0.545, 0.600), SIZE_BAR_W)]
                    .spacing(COL_GAP)
                    .align_y(Alignment::Center)
                    .width(Length::Fixed(COL_SIZE_W))
                    .height(Length::Fill)
                    .into()
            };
            let tag_pill: Element<'a, Message> = if r.is_estimated {
                container(text(s.label_est_badge).size(10).font(Font::MONOSPACE).color(ESTIMATE_AMBER).wrapping(text::Wrapping::None))
                    .padding([2, 7])
                    .style(badge_style(ESTIMATE_AMBER))
                    .into()
            } else if r.moved_bytes != 0 && r.delta_bytes == 0 {
                container(text(s.label_moved_badge).size(10).font(Font::MONOSPACE).color(SELECTION_BLUE).wrapping(text::Wrapping::None))
                    .padding([2, 7])
                    .style(badge_style(SELECTION_BLUE))
                    .into()
            } else if let Some(tag) = r.root_cause_tag {
                container(text(tag).size(10).color(INK_PRIMARY).wrapping(text::Wrapping::None)).padding([2, 7]).style(tag_pill_style).into()
            } else {
                space::horizontal().into()
            };
            let tag_slot = container(tag_pill).width(Length::Fixed(COL_TAG_W)).center_y(Length::Fill).clip(true);
            let drill_btn: Element<'a, Message> = if r.entry_kind == LevelEntryKind::Directory {
                button(container(text("→").size(11).font(Font::MONOSPACE)).center(Length::Fill))
                    .padding(0)
                    .width(Length::Fixed(COL_ACTION_W))
                    .height(Length::Fixed(20.0))
                    .style(nav_button(false))
                    .on_press(Message::DrillDownFolder(r.path.clone()))
                    .into()
            } else {
                space::horizontal().width(Length::Fixed(COL_ACTION_W)).into()
            };
            let row_content = row![path_cell, delta_cell, size_cell, tag_slot, drill_btn]
                .spacing(COL_GAP)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .height(Length::Fill);
            let drv = props.drive.to_string();
            let path_click = r.path.clone();
            body = body.push(
                button(row_content)
                    .padding(iced::Padding { top: 0.0, right: ROW_PAD_H, bottom: 0.0, left: ROW_PAD_H })
                    .width(Length::Fill)
                    .height(Length::Fixed(ROW_FIXED_H))
                    .clip(true)
                    .style(tree_row_button(is_selected))
                    .on_press(Message::SelectInspectFolder { drive: drv, path: path_click }),
            );
        }
    }
    let scroll_rows = scrollable(container(body).padding(iced::Padding { top: 0.0, right: SCROLL_RIGHT_PAD, bottom: 0.0, left: 0.0 }).width(Length::Fill))
        .direction(scrollable::Direction::Vertical(scrollable::Scrollbar::new().width(4).scroller_width(4)))
        .height(Length::Fill);
    let content = column![header_bar, col_headers, sep, scroll_rows].spacing(6).width(Length::Fill).height(Length::Fill);
    container(content).padding(12).width(Length::FillPortion(53)).height(Length::Fill).style(panel_style).into()
}

fn mini_pill_bar<'a>(fraction: f32, fill_color: Color, track_w: f32) -> Element<'a, Message> {
    let fill_w = (track_w * fraction.clamp(0.08, 1.0)).max(5.0);
    let fill = container(space::horizontal().width(Length::Fixed(fill_w)).height(Length::Fixed(6.0))).style(move |_theme: &iced::Theme| container::Style {
        text_color: None,
        background: Some(Background::Color(fill_color)),
        border: Border { color: Color::TRANSPARENT, width: 0.0, radius: Radius::from(3.0) },
        shadow: Shadow::default(),
        snap: true,
    });
    container(fill)
        .width(Length::Fixed(track_w))
        .height(Length::Fixed(6.0))
        .style(|_theme: &iced::Theme| container::Style {
            text_color: None,
            background: Some(Background::Color(Color::from_rgba(0.188, 0.212, 0.239, 0.75))),
            border: Border { color: Color::TRANSPARENT, width: 0.0, radius: Radius::from(3.0) },
            shadow: Shadow::default(),
            snap: true,
        })
        .into()
}

fn folder_chip_style(_theme: &iced::Theme) -> container::Style {
    container::Style {
        text_color: None,
        background: Some(Background::Color(FOLDER_GOLD)),
        border: Border { color: BORDER, width: 0.5, radius: Radius::from(2.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

fn file_chip_style(_theme: &iced::Theme) -> container::Style {
    container::Style {
        text_color: None,
        background: Some(Background::Color(SELECTION_BLUE)),
        border: Border { color: BORDER, width: 0.5, radius: Radius::from(2.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

fn deleted_chip_style(_theme: &iced::Theme) -> container::Style {
    container::Style {
        text_color: None,
        background: Some(Background::Color(DELETED_CYAN)),
        border: Border { color: BORDER, width: 0.5, radius: Radius::from(2.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacemeter_core::Frn;

    #[test]
    fn builds_single_level_rows_with_exact_sizes_tags_and_direct_files() {
        let folders = vec![
            AggregatedFolderDelta { dir_frn: Frn(5), path_hint: r"C:\".to_string(), delta_bytes: 32_000_000, moved_bytes: 0, current_size_bytes: 96_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::OtherDirectFiles },
            AggregatedFolderDelta { dir_frn: Frn(100), path_hint: r"C:\old_dump.bin".to_string(), delta_bytes: -200_000_000, moved_bytes: 0, current_size_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::DirectFile },
            AggregatedFolderDelta { dir_frn: Frn(10), path_hint: r"C:\Users".to_string(), delta_bytes: 500_000_000, moved_bytes: 0, current_size_bytes: 32_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("wsl_docker_vhdx".to_string()), entry_kind: LevelEntryKind::Directory },
            AggregatedFolderDelta { dir_frn: Frn(11), path_hint: r"C:\Windows".to_string(), delta_bytes: -120_000_000, moved_bytes: 0, current_size_bytes: 18_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("windows_update".to_string()), entry_kind: LevelEntryKind::Directory },
            AggregatedFolderDelta { dir_frn: Frn(12), path_hint: r"C:\Unchanged".to_string(), delta_bytes: 0, moved_bytes: 0, current_size_bytes: 1_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::Directory },
        ];
        let matcher = RootCauseMatcher::builtin();
        let empty_hidden = HashSet::new();
        let rows = build_level_rows(
            &folders,
            &LevelBuildConfig {
                current_path: r"C:\",
                search_query: "",
                sort_mode: TreeSortMode::Magnitude,
                hidden_series: &empty_hidden,
                matcher: &matcher,
                lang: AppLanguage::En,
            },
        );
        assert_eq!(rows.len(), 4);
        assert!(!rows.iter().any(|r| r.display_name == "Unchanged"));
        assert_eq!(rows[0].display_name, "Users");
        assert_eq!(rows[0].total_size_bytes, 32_000_000_000);
        assert_eq!(rows[0].entry_kind, LevelEntryKind::Directory);
        assert!(rows[0].root_cause_tag.as_deref().unwrap().contains("WSL2"));
        let file_row = rows.iter().find(|r| r.entry_kind == LevelEntryKind::DirectFile).unwrap();
        assert_eq!(file_row.display_name, "old_dump.bin");
        assert!(file_row.is_deleted);
        assert_eq!(file_row.root_cause_tag.as_deref(), Some("User Deleted"));
        let other_direct = rows.iter().find(|r| r.entry_kind == LevelEntryKind::OtherDirectFiles).unwrap();
        assert_eq!(other_direct.total_size_bytes, 96_000_000);
        let hidden = HashSet::from([r"c:\users".to_string(), r"C:\".to_string()]);
        let filtered = build_level_rows(
            &folders,
            &LevelBuildConfig {
                current_path: r"C:\",
                search_query: "",
                sort_mode: TreeSortMode::Magnitude,
                hidden_series: &hidden,
                matcher: &matcher,
                lang: AppLanguage::En,
            },
        );
        assert_eq!(filtered.len(), 2);
        assert!(!filtered.iter().any(|r| r.path.eq_ignore_ascii_case(r"C:\Users")));
        assert!(!filtered.iter().any(|r| r.entry_kind == LevelEntryKind::OtherDirectFiles));
        let (scale_delta, scale_total) = level_bar_reference_scales(&folders);
        assert_eq!(scale_delta, 500_000_000.0);
        assert_eq!(scale_total, 32_000_000_000.0);
    }
}
