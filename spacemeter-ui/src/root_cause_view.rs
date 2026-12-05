use crate::app::Message;
use crate::format::format_signed_bytes;
use crate::i18n::strings;
use crate::theme::{
    amber_button, badge_style, delta_color, nav_button, panel_style, strip_style, ESTIMATE_AMBER, GROWTH_RED,
    INK_MUTED, INK_PRIMARY, REDUCTION_GREEN, SELECTION_BLUE,
};
use iced::widget::{button, column, container, row, space, text};
use iced::{Alignment, Color, Element, Font, Length};
use spacemeter_core::{
    files_in_branch_interval, AppLanguage, EstimateStatus, FileEvent, FileEventKind, IntervalReport,
    RootCauseCategory, RootCauseMatcher, ScopedFileEvent,
};
use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

/// Target clicked by the user on a Line or Tree branch to inspect its underlying root cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectedTarget {
    Folder { drive: String, path: String },
}

/// Detailed bilingual root-cause explanation rendered inside the click-to-inspect drawer.
#[derive(Debug, Clone)]
pub struct RootCauseDetail {
    pub drive: String,
    pub path: Option<String>,
    pub rule_id: String,
    pub accent: Color,
    pub title: String,
    pub safe_hint: String,
    pub net_delta_bytes: i64,
    pub moved_bytes: i64,
    pub has_estimated: bool,
    pub top_subpaths: Vec<(String, i64)>,
    pub notable_files: Vec<FileEvent>,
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

/// Resolves the bilingual root cause, sub-paths, and notable files for a clicked Line or Delta row.
pub fn resolve_root_cause_detail(
    target: &InspectedTarget,
    report: Option<&IntervalReport>,
    scoped_files: Option<&[ScopedFileEvent]>,
    matcher: &RootCauseMatcher,
    lang: AppLanguage,
) -> RootCauseDetail {
    let s = strings(lang);
    let InspectedTarget::Folder { drive, path } = target;
    let prefix_lower = path.trim().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
    let prefix_slash = format!("{prefix_lower}\\");
    let mut net_delta = 0i64;
    let mut moved = 0i64;
    let mut has_est = false;
    let mut matched_frns = HashSet::new();
    let mut subpaths: Vec<(String, i64)> = Vec::new();
    let mut best_rule_id: Option<String> = None;
    let mut best_rule_mag = 0u64;
    if let Some(rep) = report {
        for f in &rep.top_folders {
            let norm = f.path_hint.trim().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
            if norm == prefix_lower || norm.starts_with(&prefix_slash) {
                net_delta = net_delta.saturating_add(f.delta_bytes);
                moved = moved.saturating_add(f.moved_bytes);
                if f.estimate_status == EstimateStatus::Estimated {
                    has_est = true;
                }
                matched_frns.insert(f.dir_frn.0);
                subpaths.push((f.path_hint.clone(), f.delta_bytes));
                let mag = f.delta_bytes.unsigned_abs();
                let candidate_rule = f.root_cause_id.clone().or_else(|| matcher.match_path(&f.path_hint).map(|r| r.id.clone()));
                if candidate_rule.is_some() && mag >= best_rule_mag {
                    best_rule_mag = mag;
                    best_rule_id = candidate_rule;
                }
            }
        }
    }
    subpaths.sort_by_key(|a| std::cmp::Reverse(a.1.unsigned_abs()));
    subpaths.truncate(6);
    let notable_files: Vec<FileEvent> = match (report, scoped_files) {
        (Some(rep), Some(files)) => files_in_branch_interval(files, rep.range, path, 10),
        (Some(rep), None) => rep.top_files.iter().filter(|ev| matched_frns.contains(&ev.parent_frn.0)).take(10).cloned().collect(),
        (None, _) => Vec::new(),
    };
    let rule = best_rule_id.as_deref().and_then(|id| matcher.rule_by_id(id)).or_else(|| matcher.match_path(path));
    let (rule_id, accent, title, safe_hint) = if let Some(r) = rule {
        let t = if lang == AppLanguage::Vi { r.title_vi.clone() } else { r.title_en.clone() };
        let h = if lang == AppLanguage::Vi { r.safe_hint_vi.clone() } else { r.safe_hint_en.clone() };
        (r.id.clone(), category_accent(r.category), t, h)
    } else {
        ("other_activity".to_string(), SELECTION_BLUE, s.root_cause_other_title.to_string(), s.root_cause_other_hint.to_string())
    };
    RootCauseDetail {
        drive: drive.clone(),
        path: Some(path.clone()),
        rule_id,
        accent,
        title,
        safe_hint,
        net_delta_bytes: net_delta,
        moved_bytes: moved,
        has_estimated: has_est,
        top_subpaths: subpaths,
        notable_files,
    }
}

/// Maps a file event kind to its semantic badge tag and Fluent Dark color (`Red = Growth`, `Green = Reduction`).
pub const fn file_event_badge(kind: FileEventKind) -> (&'static str, Color) {
    match kind {
        FileEventKind::Create | FileEventKind::Grow => ("GROW", GROWTH_RED),
        FileEventKind::Delete | FileEventKind::Shrink => ("FREE", REDUCTION_GREEN),
        FileEventKind::Move => ("MOV", SELECTION_BLUE),
    }
}

const fn category_accent(cat: RootCauseCategory) -> Color {
    match cat {
        RootCauseCategory::Virtualization => SELECTION_BLUE,
        RootCauseCategory::GpuAndGames => GROWTH_RED,
        RootCauseCategory::DevArtifacts => REDUCTION_GREEN,
        RootCauseCategory::WindowsSystem => ESTIMATE_AMBER,
        RootCauseCategory::AppCache => Color::from_rgb(0.678, 0.565, 0.902),
        RootCauseCategory::Custom => INK_PRIMARY,
    }
}

/// Renders the click-to-inspect Root-Cause Detail Drawer docked below the drive visualizers.
pub fn view_root_cause_drawer<'a>(detail: RootCauseDetail, can_drill_into: bool, is_confirming: bool, lang: AppLanguage) -> Element<'a, Message> {
    let s = strings(lang);
    let mut header = row![
        text("●").size(13).color(detail.accent),
        text(format!("{}: {}", s.viz_drawer_title, detail.title)).size(15).color(INK_PRIMARY),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    if detail.has_estimated {
        header = header.push(container(text(s.label_est_badge).size(10).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([2, 6]).style(badge_style(ESTIMATE_AMBER)));
    }
    if detail.moved_bytes != 0 && detail.net_delta_bytes == 0 {
        header = header.push(container(text(s.label_moved_badge).size(10).font(Font::MONOSPACE).color(SELECTION_BLUE)).padding([2, 6]).style(badge_style(SELECTION_BLUE)));
    }
    header = header
        .push(space::horizontal())
        .push(text(format_signed_bytes(detail.net_delta_bytes)).size(15).font(Font::MONOSPACE).color(delta_color(detail.net_delta_bytes)))
        .push(button(text(s.viz_close).size(11)).padding([4, 10]).style(nav_button(false)).on_press(Message::CloseInspectDrawer));
    let mut body = column![header].spacing(8).width(Length::Fill);
    if let Some(p) = &detail.path {
        body = body.push(text(p.clone()).size(12).font(Font::MONOSPACE).color(INK_MUTED));
    }
    body = body.push(container(text(detail.safe_hint).size(12).color(INK_PRIMARY)).padding([8, 12]).width(Length::Fill).style(strip_style));
    if !detail.top_subpaths.is_empty() {
        let mut sub_col = column![text(s.root_cause_paths_label).size(12).color(INK_MUTED)].spacing(3);
        for (sp, d) in detail.top_subpaths {
            sub_col = sub_col.push(
                row![
                    text(sp).size(11).font(Font::MONOSPACE).color(INK_PRIMARY),
                    space::horizontal(),
                    text(format_signed_bytes(d)).size(11).font(Font::MONOSPACE).color(delta_color(d)),
                ]
                .spacing(10),
            );
        }
        body = body.push(sub_col);
    }
    if !detail.notable_files.is_empty() {
        let mut file_col = column![text(s.inspector_top_files).size(12).color(INK_MUTED)].spacing(3);
        for ev in detail.notable_files {
            let (tag, col) = file_event_badge(ev.event_kind);
            file_col = file_col.push(
                row![
                    container(text(tag).size(9).font(Font::MONOSPACE).color(col)).padding([1, 5]).style(badge_style(col)),
                    text(ev.file_name).size(11).font(Font::MONOSPACE).color(INK_PRIMARY),
                    space::horizontal(),
                    text(format_signed_bytes(ev.delta_bytes)).size(11).font(Font::MONOSPACE).color(delta_color(ev.delta_bytes)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }
        body = body.push(file_col);
    }
    if let Some(p) = detail.path {
        let mut actions = row![
            button(text(s.btn_open_explorer).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::OpenInExplorer(p.clone())),
            button(text(s.btn_copy_path).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::CopyPath(p.clone())),
            button(text(s.btn_ignore).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::IgnorePath(folder_ignore_pattern(&p))),
            space::horizontal(),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if can_drill_into {
            actions = actions.push(button(text(format!("{} →", s.btn_drill_into)).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::DrillDownFolder(p.clone())));
        }
        if detail.has_estimated {
            let mut confirm_btn = button(text(if is_confirming { s.btn_confirming } else { s.btn_confirm_exact }).size(12)).padding([5, 10]).style(amber_button);
            if !is_confirming {
                confirm_btn = confirm_btn.on_press(Message::TriggerConfirm { drive: detail.drive, path: Some(p) });
            }
            actions = actions.push(confirm_btn);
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
    fn resolves_clicked_branch_root_cause_detail_and_event_badges() {
        let matcher = RootCauseMatcher::builtin();
        let report = IntervalReport {
            volume_id: 1,
            range: QueryRange { start_ts: 100, end_ts: 700 },
            top_folders: vec![
                AggregatedFolderDelta { dir_frn: Frn(10), path_hint: r"C:\Users\dev\AppData\Local\Docker\wsl\data".to_string(), delta_bytes: 3_000_000_000, moved_bytes: 0, current_size_bytes: 32_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("wsl_docker_vhdx".to_string()) },
                AggregatedFolderDelta { dir_frn: Frn(11), path_hint: r"D:\App\target\debug".to_string(), delta_bytes: 500_000_000, moved_bytes: 0, current_size_bytes: 1_500_000_000, estimate_status: EstimateStatus::Estimated, root_cause_id: Some("rust_target".to_string()) },
                AggregatedFolderDelta { dir_frn: Frn(12), path_hint: r"D:\App\target\release".to_string(), delta_bytes: 700_000_000, moved_bytes: 0, current_size_bytes: 2_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("rust_target".to_string()) },
                AggregatedFolderDelta { dir_frn: Frn(13), path_hint: r"D:\Personal\Exports".to_string(), delta_bytes: -200_000_000, moved_bytes: 0, current_size_bytes: 1_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None },
            ],
            top_files: Vec::new(),
            tracked_delta_bytes: 4_000_000_000,
            hidden_delta_bytes: 1_500_000_000,
            total_added_bytes: 4_200_000_000,
            total_removed_bytes: -200_000_000,
            monitored_events: 4,
            resync_gaps: Vec::new(),
            has_estimated: true,
        };
        assert_eq!(file_event_badge(FileEventKind::Grow), ("GROW", GROWTH_RED));
        assert_eq!(file_event_badge(FileEventKind::Delete), ("FREE", REDUCTION_GREEN));
        assert_eq!(file_event_badge(FileEventKind::Move), ("MOV", SELECTION_BLUE));
        let detail = resolve_root_cause_detail(
            &InspectedTarget::Folder { drive: "D:".to_string(), path: r"D:\App\target".to_string() },
            Some(&report),
            None,
            &matcher,
            AppLanguage::Vi,
        );
        assert_eq!(detail.rule_id, "rust_target");
        assert_eq!(detail.net_delta_bytes, 1_200_000_000);
        assert!(detail.has_estimated);
        assert_eq!(detail.top_subpaths.len(), 2);
    }
}
