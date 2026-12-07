use crate::app::Message;
use crate::format::format_signed_bytes;
use crate::i18n::strings;
use crate::theme::{
    amber_button, badge_style, delta_color, nav_button, panel_style, strip_style, DELETED_CYAN, ESTIMATE_AMBER,
    GROWTH_RED, INK_MUTED, INK_PRIMARY, REDUCTION_GREEN, SELECTION_BLUE,
};
use iced::widget::{button, column, container, row, scrollable, space, text};
use iced::{Alignment, Color, Element, Font, Length};
use spacemeter_core::{
    files_in_branch_interval, AppLanguage, EstimateStatus, FileEvent, FileEventKind, IntervalReport,
    LevelEntryKind, RootCauseCategory, RootCauseMatcher, ScopedFileEvent,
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
    pub is_file: bool,
    pub is_deleted: bool,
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
    let prefix_lower = normalize_cmp_path(path);
    let prefix_slash = format!("{prefix_lower}\\");
    let matched_kind = report.and_then(|rep| rep.top_folders.iter().find(|f| f.path_hint.eq_ignore_ascii_case(path)).map(|f| f.entry_kind));
    let is_file = matched_kind == Some(LevelEntryKind::DirectFile);
    let is_other_direct = matched_kind == Some(LevelEntryKind::OtherDirectFiles);
    let mut net_delta = 0i64;
    let mut moved = 0i64;
    let mut has_est = false;
    let mut matched_count = 0usize;
    let mut matched_all_zero = true;
    let mut matched_frns = HashSet::new();
    let mut subpaths: Vec<(String, i64)> = Vec::new();
    let mut best_rule_id: Option<String> = None;
    let mut best_rule_mag = 0u64;
    if let Some(rep) = report {
        for f in &rep.top_folders {
            let norm = normalize_cmp_path(&f.path_hint);
            let matches = if is_file {
                f.entry_kind == LevelEntryKind::DirectFile && norm == prefix_lower
            } else if is_other_direct {
                f.entry_kind == LevelEntryKind::OtherDirectFiles && norm == prefix_lower
            } else {
                norm == prefix_lower || norm.starts_with(&prefix_slash)
            };
            if matches {
                matched_count += 1;
                if f.current_size_bytes > 0 {
                    matched_all_zero = false;
                }
                net_delta = net_delta.saturating_add(f.delta_bytes);
                moved = moved.saturating_add(f.moved_bytes);
                if f.estimate_status == EstimateStatus::Estimated {
                    has_est = true;
                }
                matched_frns.insert(f.dir_frn.0);
                if !is_file {
                    subpaths.push((f.path_hint.clone(), f.delta_bytes));
                }
                let mag = f.delta_bytes.unsigned_abs();
                let candidate_rule = f.root_cause_id.clone().or_else(|| matcher.match_path(&f.path_hint).map(|r| r.id.clone()));
                if candidate_rule.is_some() && mag >= best_rule_mag {
                    best_rule_mag = mag;
                    best_rule_id = candidate_rule;
                }
            }
        }
    }
    let is_deleted = matched_count > 0 && !is_other_direct && matched_all_zero && net_delta < 0;
    subpaths.sort_by_key(|a| std::cmp::Reverse(a.1.unsigned_abs()));
    subpaths.truncate(6);
    let notable_files = resolve_notable_files(report, scoped_files, path, &prefix_lower, matched_kind, &matched_frns);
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
        is_file,
        is_deleted,
        top_subpaths: subpaths,
        notable_files,
    }
}

fn normalize_cmp_path(path: &str) -> String {
    path.trim().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()
}

fn resolve_notable_files(
    report: Option<&IntervalReport>,
    scoped_files: Option<&[ScopedFileEvent]>,
    path: &str,
    prefix_lower: &str,
    matched_kind: Option<LevelEntryKind>,
    matched_frns: &HashSet<u64>,
) -> Vec<FileEvent> {
    let Some(rep) = report else {
        return Vec::new();
    };
    match matched_kind {
        Some(LevelEntryKind::DirectFile) => {
            let trimmed = path.trim().replace('/', "\\");
            let Some((parent_raw, file_name)) = trimmed.rsplit_once('\\') else {
                return Vec::new();
            };
            let parent_lower = normalize_cmp_path(parent_raw);
            if let Some(files) = scoped_files {
                let mut out: Vec<FileEvent> = files
                    .iter()
                    .filter(|sf| sf.event.bucket_ts > rep.range.start_ts && sf.event.bucket_ts <= rep.range.end_ts)
                    .filter(|sf| normalize_cmp_path(&sf.folder_path) == parent_lower && sf.event.file_name.eq_ignore_ascii_case(file_name))
                    .map(|sf| sf.event.clone())
                    .collect();
                out.sort_by_key(|ev| std::cmp::Reverse(ev.delta_bytes.unsigned_abs()));
                out.truncate(10);
                return out;
            }
            rep.top_files.iter().filter(|ev| matched_frns.contains(&ev.frn.0) || ev.file_name.eq_ignore_ascii_case(file_name)).take(10).cloned().collect()
        }
        Some(LevelEntryKind::OtherDirectFiles) => {
            let promoted_frns: HashSet<u64> = rep.top_folders.iter().filter(|f| f.entry_kind == LevelEntryKind::DirectFile).map(|f| f.dir_frn.0).collect();
            if let Some(files) = scoped_files {
                let mut out: Vec<FileEvent> = files
                    .iter()
                    .filter(|sf| sf.event.bucket_ts > rep.range.start_ts && sf.event.bucket_ts <= rep.range.end_ts)
                    .filter(|sf| normalize_cmp_path(&sf.folder_path) == prefix_lower && !promoted_frns.contains(&sf.event.frn.0))
                    .map(|sf| sf.event.clone())
                    .collect();
                out.sort_by_key(|ev| std::cmp::Reverse(ev.delta_bytes.unsigned_abs()));
                out.truncate(10);
                return out;
            }
            rep.top_files.iter().filter(|ev| matched_frns.contains(&ev.parent_frn.0) && !promoted_frns.contains(&ev.frn.0)).take(10).cloned().collect()
        }
        _ => {
            if let Some(files) = scoped_files {
                files_in_branch_interval(files, rep.range, path, 10)
            } else {
                rep.top_files.iter().filter(|ev| matched_frns.contains(&ev.parent_frn.0)).take(10).cloned().collect()
            }
        }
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

/// Renders the inline Root-Cause Detail card replacing Delta Treemap (`47%` right split) with identical bounds.
pub fn view_root_cause_drawer<'a>(
    detail: RootCauseDetail,
    can_drill_into: bool,
    can_confirm_exact: bool,
    is_confirming: bool,
    lang: AppLanguage,
) -> Element<'a, Message> {
    let s = strings(lang);
    let mut header = row![
        text("●").size(12).color(detail.accent),
        text(format!("{}: {}", s.viz_drawer_title, detail.title)).size(13.5).color(INK_PRIMARY).width(Length::Fill),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    if detail.has_estimated {
        header = header.push(container(text(s.label_est_badge).size(10).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([2, 6]).style(badge_style(ESTIMATE_AMBER)));
    }
    if detail.is_deleted {
        header = header.push(container(text(s.label_deleted_status).size(10).font(Font::MONOSPACE).color(DELETED_CYAN)).padding([2, 6]).style(badge_style(DELETED_CYAN)));
    }
    if detail.moved_bytes != 0 && detail.net_delta_bytes == 0 {
        header = header.push(container(text(s.label_moved_badge).size(10).font(Font::MONOSPACE).color(SELECTION_BLUE)).padding([2, 6]).style(badge_style(SELECTION_BLUE)));
    }
    let delta_col = if detail.is_deleted { DELETED_CYAN } else { delta_color(detail.net_delta_bytes) };
    header = header
        .push(text(format_signed_bytes(detail.net_delta_bytes)).size(13.5).font(Font::MONOSPACE).color(delta_col))
        .push(button(text(s.viz_close).size(11)).padding([3, 9]).style(nav_button(false)).on_press(Message::CloseInspectDrawer));
    let mut details = column![].spacing(6).width(Length::Fill);
    if let Some(p) = &detail.path {
        details = details.push(text(p.clone()).size(11.5).font(Font::MONOSPACE).color(INK_MUTED));
    }
    details = details.push(container(text(detail.safe_hint).size(11.5).color(INK_PRIMARY)).padding([6, 10]).width(Length::Fill).style(strip_style));
    if !detail.top_subpaths.is_empty() {
        let mut sub_col = column![text(s.root_cause_paths_label).size(11.5).color(INK_MUTED)].spacing(3);
        for (sp, d) in detail.top_subpaths {
            sub_col = sub_col.push(
                row![
                    text(sp).size(11).font(Font::MONOSPACE).color(INK_PRIMARY).width(Length::Fill),
                    text(format_signed_bytes(d)).size(11).font(Font::MONOSPACE).color(delta_color(d)),
                ]
                .spacing(8),
            );
        }
        details = details.push(sub_col);
    }
    if !detail.notable_files.is_empty() {
        let mut file_col = column![text(s.inspector_top_files).size(11.5).color(INK_MUTED)].spacing(3);
        for ev in detail.notable_files {
            let (tag, col) = file_event_badge(ev.event_kind);
            file_col = file_col.push(
                row![
                    container(text(tag).size(9).font(Font::MONOSPACE).color(col)).padding([1, 5]).style(badge_style(col)),
                    text(ev.file_name).size(11).font(Font::MONOSPACE).color(INK_PRIMARY).width(Length::Fill),
                    text(format_signed_bytes(ev.delta_bytes)).size(11).font(Font::MONOSPACE).color(delta_color(ev.delta_bytes)),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            );
        }
        details = details.push(file_col);
    }
    let scroll_details = scrollable(container(details).padding(iced::Padding { top: 0.0, right: 8.0, bottom: 0.0, left: 0.0 }).width(Length::Fill))
        .direction(scrollable::Direction::Vertical(scrollable::Scrollbar::new().width(4).scroller_width(4)))
        .height(Length::Fill);
    let mut card = column![header, scroll_details].spacing(8).width(Length::Fill).height(Length::Fill);
    if let Some(p) = detail.path {
        let ignore_pattern = if detail.is_file { p.clone() } else { folder_ignore_pattern(&p) };
        let mut actions = row![
            button(text(s.btn_open_explorer).size(11)).padding([4, 7]).style(nav_button(false)).on_press(Message::OpenInExplorer(p.clone())),
            button(text(s.btn_copy_path).size(11)).padding([4, 7]).style(nav_button(false)).on_press(Message::CopyPath(p.clone())),
            button(text(s.btn_ignore).size(11)).padding([4, 7]).style(nav_button(false)).on_press(Message::IgnorePath(ignore_pattern)),
            space::horizontal(),
        ]
        .spacing(5)
        .align_y(Alignment::Center);
        if can_drill_into {
            actions = actions.push(button(text(format!("{} →", s.btn_drill_into)).size(11)).padding([4, 7]).style(nav_button(false)).on_press(Message::DrillDownFolder(p.clone())));
        }
        if detail.has_estimated && can_confirm_exact {
            let mut confirm_btn = button(text(if is_confirming { s.btn_confirming } else { s.btn_confirm_exact }).size(11)).padding([4, 7]).style(amber_button);
            if !is_confirming {
                confirm_btn = confirm_btn.on_press(Message::TriggerConfirm { drive: detail.drive, path: Some(p) });
            }
            actions = actions.push(confirm_btn);
        }
        card = card.push(actions);
    }
    container(card).padding(12).width(Length::FillPortion(47)).height(Length::Fill).style(panel_style).into()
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
                AggregatedFolderDelta { dir_frn: Frn(10), path_hint: r"C:\Users\dev\AppData\Local\Docker\wsl\data".to_string(), delta_bytes: 3_000_000_000, moved_bytes: 0, current_size_bytes: 32_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("wsl_docker_vhdx".to_string()), entry_kind: LevelEntryKind::Directory },
                AggregatedFolderDelta { dir_frn: Frn(11), path_hint: r"D:\App\target\debug".to_string(), delta_bytes: 500_000_000, moved_bytes: 0, current_size_bytes: 1_500_000_000, estimate_status: EstimateStatus::Estimated, root_cause_id: Some("rust_target".to_string()), entry_kind: LevelEntryKind::Directory },
                AggregatedFolderDelta { dir_frn: Frn(12), path_hint: r"D:\App\target\release".to_string(), delta_bytes: 700_000_000, moved_bytes: 0, current_size_bytes: 2_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("rust_target".to_string()), entry_kind: LevelEntryKind::Directory },
                AggregatedFolderDelta { dir_frn: Frn(13), path_hint: r"D:\Personal\Exports".to_string(), delta_bytes: -200_000_000, moved_bytes: 0, current_size_bytes: 1_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::Directory },
                AggregatedFolderDelta { dir_frn: Frn(90), path_hint: r"D:\dump.bin".to_string(), delta_bytes: 400_000_000, moved_bytes: 0, current_size_bytes: 400_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::DirectFile },
                AggregatedFolderDelta { dir_frn: Frn(92), path_hint: r"D:\old_dump.bin".to_string(), delta_bytes: -300_000_000, moved_bytes: 0, current_size_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::DirectFile },
                AggregatedFolderDelta { dir_frn: Frn(5), path_hint: r"D:\".to_string(), delta_bytes: 1_000_000, moved_bytes: 0, current_size_bytes: 2_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::OtherDirectFiles },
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
        assert!(!detail.is_file);
        assert_eq!(detail.top_subpaths.len(), 2);
        let scoped = vec![
            ScopedFileEvent { folder_path: r"D:\".to_string(), event: FileEvent { volume_id: 1, bucket_ts: 400, frn: Frn(90), parent_frn: Frn(5), file_name: "dump.bin".to_string(), delta_bytes: 400_000_000, event_kind: FileEventKind::Create, estimate_status: EstimateStatus::Exact } },
            ScopedFileEvent { folder_path: r"D:\Personal\Exports".to_string(), event: FileEvent { volume_id: 1, bucket_ts: 400, frn: Frn(91), parent_frn: Frn(13), file_name: "clip.mp4".to_string(), delta_bytes: -200_000_000, event_kind: FileEventKind::Delete, estimate_status: EstimateStatus::Exact } },
        ];
        let file_detail = resolve_root_cause_detail(
            &InspectedTarget::Folder { drive: "D:".to_string(), path: r"D:\dump.bin".to_string() },
            Some(&report),
            Some(&scoped),
            &matcher,
            AppLanguage::En,
        );
        assert!(file_detail.is_file);
        assert!(!file_detail.is_deleted);
        assert_eq!(file_detail.net_delta_bytes, 400_000_000);
        assert_eq!(file_detail.notable_files.len(), 1);
        assert_eq!(file_detail.notable_files[0].file_name, "dump.bin");
        let deleted_detail = resolve_root_cause_detail(
            &InspectedTarget::Folder { drive: "D:".to_string(), path: r"D:\old_dump.bin".to_string() },
            Some(&report),
            Some(&scoped),
            &matcher,
            AppLanguage::En,
        );
        assert!(deleted_detail.is_file);
        assert!(deleted_detail.is_deleted);
        assert_eq!(deleted_detail.net_delta_bytes, -300_000_000);
        let other_detail = resolve_root_cause_detail(
            &InspectedTarget::Folder { drive: "D:".to_string(), path: r"D:\".to_string() },
            Some(&report),
            Some(&scoped),
            &matcher,
            AppLanguage::En,
        );
        assert!(!other_detail.is_file);
        assert_eq!(other_detail.net_delta_bytes, 1_000_000);
        assert!(other_detail.notable_files.is_empty());
    }
}
