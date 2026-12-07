use crate::format::{
    format_bytes, format_count_commas, format_duration_human, format_filename_stamp, format_iso_local_datetime,
    format_signed_bytes,
};
use crate::timeline::{is_series_hidden, IndexSelection, TimelinePreset};
use serde::{Deserialize, Serialize};
use spacemeter_core::{
    is_deleted_level_entry, level_depth, normalize_level_path, AppLanguage, EstimateStatus, ExportContextPayload,
    ExportContextQuery, FileEventKind, FolderLevelReport, FolderSeriesDto, IgnoreRule, IntervalReport, LevelEntryKind,
    QueryRange, RootCauseMatcher, ScopedFileEvent, VisibleSubtreeDelta,
};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const MAX_TIMELINE_EXPORT_SERIES: usize = 12;

/// SSOT eligibility status controlling the Hero Chart `Export Log` button and tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportEligibility {
    Ready { visible_count: usize, is_single_point: bool },
    DisabledNoData,
    DisabledAllHidden,
    Busy,
}

impl ExportEligibility {
    /// Returns true when clicking `Export Log` is allowed.
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    /// Returns the number of visible series eligible for export (`0` when disabled).
    pub const fn visible_count(self) -> usize {
        match self {
            Self::Ready { visible_count, .. } => visible_count,
            _ => 0,
        }
    }
}

/// Evaluates whether the current chart state can be exported without leaking hidden series.
pub fn can_export_visible_log(
    is_connected: bool,
    is_syncing: bool,
    is_exporting: bool,
    level_report: Option<&FolderLevelReport>,
    hidden_series: &HashSet<String>,
    selection: IndexSelection,
) -> ExportEligibility {
    if is_exporting {
        return ExportEligibility::Busy;
    }
    if !is_connected || (is_syncing && level_report.is_none()) {
        return ExportEligibility::DisabledNoData;
    }
    let Some(level) = level_report else {
        return ExportEligibility::DisabledNoData;
    };
    let all_active = collect_active_level_series(level);
    if all_active.is_empty() {
        return ExportEligibility::DisabledNoData;
    }
    let visible_count = all_active.iter().filter(|s| !is_series_hidden(hidden_series, &s.path)).count();
    if visible_count == 0 {
        return ExportEligibility::DisabledAllHidden;
    }
    ExportEligibility::Ready { visible_count, is_single_point: selection.is_single_point() }
}

/// Extracts normalized visible series paths and `include_direct_self` for backend `QueryExportContext`.
pub fn collect_visible_export_scope(level: &FolderLevelReport, hidden_series: &HashSet<String>) -> (Vec<String>, bool) {
    let mut visible_paths = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for s in &level.series {
        if !series_has_activity(s) || is_series_hidden(hidden_series, &s.path) {
            continue;
        }
        if seen.insert(s.path.to_ascii_lowercase()) {
            visible_paths.push(s.path.clone());
        }
    }
    let include_direct_self = level
        .direct_series
        .as_ref()
        .is_some_and(|ds| series_has_activity(ds) && !is_series_hidden(hidden_series, &ds.path));
    (visible_paths, include_direct_self)
}

/// Builds a backend `ExportContextQuery` scoped strictly to currently visible paths and `[T1 -> T2]`.
pub fn build_export_context_query(
    current_path: &str,
    range: QueryRange,
    level: &FolderLevelReport,
    hidden_series: &HashSet<String>,
) -> ExportContextQuery {
    let (visible_paths, include_direct_self) = collect_visible_export_scope(level, hidden_series);
    ExportContextQuery {
        parent_path: current_path.to_string(),
        range,
        visible_paths,
        include_direct_self,
        subtree_limit_per_series: 25,
        file_limit: 250,
    }
}

/// Generates a filesystem-safe default export filename (`spacemeter_<Drive>_<Slug>_<T1>_to_<T2>.md`).
pub fn default_export_filename(drive: &str, current_path: &str, start_ts: i64, end_ts: i64) -> String {
    let drive_ch: String = drive.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let norm = normalize_level_path(drive, current_path);
    let slug_raw = norm
        .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == ':' || c == '\\')
        .replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|', ' '], "_");
    let slug: String = slug_raw.chars().take(28).collect();
    let slug_clean = slug.trim_matches('_');
    let level_part = if slug_clean.is_empty() { "Root" } else { slug_clean };
    let t1 = format_filename_stamp(start_ts);
    let t2 = format_filename_stamp(end_ts);
    let drv = if drive_ch.is_empty() { "Drive" } else { drive_ch.as_str() };
    format!("spacemeter_{drv}_{level_part}_{t1}_to_{t2}.md")
}

/// Single visible entry at the active navigation level `L(k)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportLevelEntry {
    pub path: String,
    pub entry_kind: LevelEntryKind,
    pub is_deleted: bool,
    pub size_at_t1_bytes: u64,
    pub size_at_t2_bytes: u64,
    pub current_size_bytes: u64,
    pub net_delta_bytes: i64,
    pub moved_bytes: i64,
    pub estimate_status: EstimateStatus,
    pub root_cause_id: Option<String>,
    pub matches_search: bool,
}

/// Deduplicated SpaceMeter root-cause knowledge hint attached to visible branches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRootCauseHint {
    pub id: String,
    pub category: String,
    pub title_en: String,
    pub title_vi: String,
    pub process_hint: String,
    pub safe_hint_en: String,
    pub safe_hint_vi: String,
    pub matched_paths: Vec<String>,
}

/// Per-bucket progression point for one visible series across `[x1..=x2]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportTimelineRow {
    pub path: String,
    pub entry_kind: LevelEntryKind,
    pub point_sizes: Vec<u64>,
    pub bucket_deltas: Vec<i64>,
}

/// Normalized notable file event included in the exported diagnostic context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportFileEventRow {
    pub timestamp_unix: i64,
    pub timestamp_local: String,
    pub full_path: String,
    pub event_kind: FileEventKind,
    pub delta_bytes: i64,
    pub estimate_status: EstimateStatus,
}

/// Structured AI-ready diagnostic export document renderable to both Markdown (`.md`) and JSON (`.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticExportDocument {
    pub drive: String,
    pub cluster_size: u32,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub current_path: String,
    pub depth: usize,
    pub start_ts: i64,
    pub end_ts: i64,
    pub preset_label: String,
    pub selection_x1: usize,
    pub selection_x2: usize,
    pub is_single_point: bool,
    pub visible_series_count: usize,
    pub search_query: String,
    pub inspected_path: Option<String>,
    pub active_ignore_rules: Vec<String>,
    pub has_estimated: bool,
    pub resync_gaps_count: usize,
    pub deep_query_unavailable: bool,
    pub visible_net_delta_bytes: i64,
    pub visible_added_bytes: i64,
    pub visible_removed_bytes: i64,
    pub volume_net_delta_bytes: i64,
    pub volume_added_bytes: i64,
    pub volume_removed_bytes: i64,
    pub volume_monitored_events: u64,
    pub visible_entries: Vec<ExportLevelEntry>,
    pub root_cause_hints: Vec<ExportRootCauseHint>,
    pub deep_subtrees: Vec<VisibleSubtreeDelta>,
    pub notable_files: Vec<ExportFileEventRow>,
    pub total_matching_files: usize,
    pub truncated_files: usize,
    pub timeline_timestamps: Vec<i64>,
    pub timeline_rows: Vec<ExportTimelineRow>,
}

/// Borrowed UI + backend inputs required to construct a `DiagnosticExportDocument`.
pub struct ExportBuildInput<'a> {
    pub drive: &'a str,
    pub current_path: &'a str,
    pub range: QueryRange,
    pub preset: TimelinePreset,
    pub selection: IndexSelection,
    pub level_report: &'a FolderLevelReport,
    pub interval_report: Option<&'a IntervalReport>,
    pub hidden_series: &'a HashSet<String>,
    pub search_query: &'a str,
    pub inspected_path: Option<&'a str>,
    pub ignore_rules: &'a [IgnoreRule],
    pub matcher: &'a RootCauseMatcher,
    pub total_bytes_fallback: u64,
    pub free_bytes_fallback: u64,
    pub backend_context: Option<&'a ExportContextPayload>,
}

/// Builds an AI-ready diagnostic document while strictly omitting any hidden series across every section.
pub fn build_export_document(input: &ExportBuildInput<'_>) -> Option<DiagnosticExportDocument> {
    let all_active = collect_active_level_series(input.level_report);
    let visible_series: Vec<&FolderSeriesDto> = all_active
        .into_iter()
        .filter(|s| !is_series_hidden(input.hidden_series, &s.path))
        .collect();
    if visible_series.is_empty() {
        return None;
    }
    let canonical_parent = normalize_level_path(input.drive, input.current_path);
    let depth = level_depth(input.drive, &canonical_parent);
    let total_points = input.level_report.point_timestamps.len();
    let max_idx = total_points.saturating_sub(1);
    let x1 = input.selection.x1.min(max_idx);
    let x2 = input.selection.x2.min(max_idx).max(x1);
    let is_single_point = x1 == x2;
    let query_lower = input.search_query.trim().to_ascii_lowercase();
    let mut visible_entries = Vec::with_capacity(visible_series.len());
    let mut visible_net = 0i64;
    let mut visible_added = 0i64;
    let mut visible_removed = 0i64;
    let mut has_estimated = false;
    let mut vis_folder_paths: Vec<String> = Vec::new();
    let mut vis_file_paths: Vec<String> = Vec::new();
    let mut include_direct_self = false;
    for s in &visible_series {
        let size_t1 = s.point_sizes.get(x1).copied().unwrap_or(0);
        let size_t2 = s.point_sizes.get(x2).copied().unwrap_or(s.current_size_bytes);
        let (net_delta, moved) = if is_single_point {
            (0i64, 0i64)
        } else {
            let d: i64 = s.bucket_deltas.get(x1..x2).unwrap_or(&[]).iter().copied().sum();
            let m: i64 = s.bucket_moved.get(x1..x2).unwrap_or(&[]).iter().copied().sum();
            (d, m)
        };
        let is_deleted = is_deleted_level_entry(size_t2, net_delta, s.entry_kind);
        visible_net = visible_net.saturating_add(net_delta);
        if net_delta > 0 {
            visible_added = visible_added.saturating_add(net_delta);
        } else if net_delta < 0 {
            visible_removed = visible_removed.saturating_add(net_delta);
        }
        if s.estimate_status == EstimateStatus::Estimated {
            has_estimated = true;
        }
        match s.entry_kind {
            LevelEntryKind::Directory => vis_folder_paths.push(s.path.clone()),
            LevelEntryKind::DirectFile => vis_file_paths.push(s.path.clone()),
            LevelEntryKind::OtherDirectFiles => include_direct_self = true,
        }
        let rc_id = s.root_cause_id.clone().or_else(|| input.matcher.match_path(&s.path).map(|r| r.id.clone()));
        let matches_search = !query_lower.is_empty() && s.path.to_ascii_lowercase().contains(&query_lower);
        visible_entries.push(ExportLevelEntry {
            path: s.path.clone(),
            entry_kind: s.entry_kind,
            is_deleted,
            size_at_t1_bytes: size_t1,
            size_at_t2_bytes: size_t2,
            current_size_bytes: s.current_size_bytes,
            net_delta_bytes: net_delta,
            moved_bytes: moved,
            estimate_status: s.estimate_status,
            root_cause_id: rc_id,
            matches_search,
        });
    }
    visible_entries.sort_by(|a, b| {
        b.net_delta_bytes
            .unsigned_abs()
            .cmp(&a.net_delta_bytes.unsigned_abs())
            .then_with(|| b.moved_bytes.unsigned_abs().cmp(&a.moved_bytes.unsigned_abs()))
            .then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
    });
    let deep_subtrees: Vec<VisibleSubtreeDelta> = match input.backend_context {
        Some(ctx) => ctx
            .subtree_contributors
            .iter()
            .filter(|sub| {
                !is_series_hidden(input.hidden_series, &sub.parent_series_path)
                    && !is_non_root_hidden(input.hidden_series, &canonical_parent, &sub.path)
                    && vis_folder_paths.iter().any(|vp| vp.eq_ignore_ascii_case(&sub.parent_series_path))
            })
            .cloned()
            .collect(),
        None => Vec::new(),
    };
    for sub in &deep_subtrees {
        if sub.estimate_status == EstimateStatus::Estimated {
            has_estimated = true;
        }
    }
    let (raw_files, total_matching_files, truncated_files) = match input.backend_context {
        Some(ctx) => (ctx.scoped_files.clone(), ctx.total_matching_files, ctx.truncated_files),
        None => {
            let fallback_files: Vec<ScopedFileEvent> = input
                .level_report
                .window_files
                .iter()
                .filter(|sf| sf.event.bucket_ts >= input.range.start_ts && sf.event.bucket_ts <= input.range.end_ts)
                .cloned()
                .collect();
            let count = fallback_files.len();
            (fallback_files, count, 0)
        }
    };
    let mut notable_files = Vec::new();
    for sf in raw_files {
        let full_path = join_display_path(&sf.folder_path, &sf.event.file_name);
        if is_non_root_hidden(input.hidden_series, &canonical_parent, &sf.folder_path) || is_series_hidden(input.hidden_series, &full_path) {
            continue;
        }
        let in_visible_branch = vis_folder_paths.iter().any(|vp| is_same_or_descendant(&sf.folder_path, vp))
            || vis_file_paths.iter().any(|fp| fp.eq_ignore_ascii_case(&full_path))
            || (include_direct_self && sf.folder_path.eq_ignore_ascii_case(&canonical_parent));
        if !in_visible_branch {
            continue;
        }
        if sf.event.estimate_status == EstimateStatus::Estimated {
            has_estimated = true;
        }
        notable_files.push(ExportFileEventRow {
            timestamp_unix: sf.event.bucket_ts,
            timestamp_local: format_iso_local_datetime(sf.event.bucket_ts),
            full_path,
            event_kind: sf.event.event_kind,
            delta_bytes: sf.event.delta_bytes,
            estimate_status: sf.event.estimate_status,
        });
    }
    let root_cause_hints = build_root_cause_hints(&visible_entries, &deep_subtrees, input.matcher);
    let timeline_timestamps = input.level_report.point_timestamps.get(x1..=x2).unwrap_or(&[]).to_vec();
    let mut timeline_candidates: Vec<&FolderSeriesDto> = visible_series;
    timeline_candidates.sort_by(|a, b| {
        let mag_a = series_window_magnitude(a, x1, x2);
        let mag_b = series_window_magnitude(b, x1, x2);
        mag_b.cmp(&mag_a).then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
    });
    timeline_candidates.truncate(MAX_TIMELINE_EXPORT_SERIES);
    let timeline_rows: Vec<ExportTimelineRow> = timeline_candidates
        .into_iter()
        .map(|s| ExportTimelineRow {
            path: s.path.clone(),
            entry_kind: s.entry_kind,
            point_sizes: s.point_sizes.get(x1..=x2).unwrap_or(&[]).to_vec(),
            bucket_deltas: if is_single_point { Vec::new() } else { s.bucket_deltas.get(x1..x2).unwrap_or(&[]).to_vec() },
        })
        .collect();
    let (cluster_size, total_bytes, free_bytes, vol_net, vol_added, vol_removed, vol_events, resync_gaps_count) = match input.backend_context {
        Some(ctx) => (
            ctx.cluster_size,
            if ctx.total_bytes > 0 { ctx.total_bytes } else { input.total_bytes_fallback },
            if ctx.total_bytes > 0 { ctx.free_bytes } else { input.free_bytes_fallback },
            ctx.volume_tracked_delta_in_range,
            ctx.volume_added_bytes_in_range,
            ctx.volume_removed_bytes_in_range,
            ctx.volume_monitored_events_in_range,
            ctx.resync_gaps.len(),
        ),
        None => {
            let (vn, va, vr, ve, gaps) = match input.interval_report {
                Some(r) => (r.tracked_delta_bytes, r.total_added_bytes, r.total_removed_bytes, r.monitored_events, r.resync_gaps.len()),
                None => (input.level_report.tracked_delta_bytes, visible_added, visible_removed, 0, input.level_report.resync_gaps.len()),
            };
            (4096, input.total_bytes_fallback, input.free_bytes_fallback, vn, va, vr, ve, gaps)
        }
    };
    let inspected_visible = input
        .inspected_path
        .filter(|p| !is_series_hidden(input.hidden_series, p) && !is_non_root_hidden(input.hidden_series, &canonical_parent, p))
        .map(|p| p.to_string());
    Some(DiagnosticExportDocument {
        drive: input.drive.to_string(),
        cluster_size,
        total_bytes,
        used_bytes: total_bytes.saturating_sub(free_bytes),
        free_bytes,
        current_path: canonical_parent,
        depth,
        start_ts: input.range.start_ts,
        end_ts: input.range.end_ts,
        preset_label: input.preset.to_string(),
        selection_x1: x1,
        selection_x2: x2,
        is_single_point,
        visible_series_count: visible_entries.len(),
        search_query: input.search_query.trim().to_string(),
        inspected_path: inspected_visible,
        active_ignore_rules: input.ignore_rules.iter().map(|r| r.pattern.clone()).collect(),
        has_estimated,
        resync_gaps_count,
        deep_query_unavailable: input.backend_context.is_none(),
        visible_net_delta_bytes: visible_net,
        visible_added_bytes: visible_added,
        visible_removed_bytes: visible_removed,
        volume_net_delta_bytes: vol_net,
        volume_added_bytes: vol_added,
        volume_removed_bytes: vol_removed,
        volume_monitored_events: vol_events,
        visible_entries,
        root_cause_hints,
        deep_subtrees,
        notable_files,
        total_matching_files,
        truncated_files,
        timeline_timestamps,
        timeline_rows,
    })
}

impl DiagnosticExportDocument {
    /// Serializes the diagnostic context as pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("JSON encode error: {e}"))
    }

    /// Renders an AI-optimized structured Markdown diagnostic report (sections 0 through 8).
    pub fn to_markdown(&self) -> String {
        let mut out = String::with_capacity(8192);
        let used_pct = if self.total_bytes > 0 { (self.used_bytes as f64 / self.total_bytes as f64) * 100.0 } else { 0.0 };
        let _ = writeln!(out, "# SpaceMeter Diagnostic Log (AI-Ready Context)\n");
        let _ = writeln!(out, "> **Instructions for AI Assistant:**");
        let _ = writeln!(out, "> Analyze the Windows NTFS storage activity inside the selected scope below.");
        let _ = writeln!(out, "> 1. Identify which visible folders/files caused the space change during `[T1 -> T2]`.");
        let _ = writeln!(out, "> 2. Explain what application or Windows subsystem likely owns each top contributor.");
        let _ = writeln!(out, "> 3. Classify cleanup safety into 3 tiers: **Safe to Delete Directly**, **Clean via App/CLI Command**, or **Caution / Keep**.");
        let _ = writeln!(out, "> 4. Term guide: `Allocated` = real NTFS cluster bytes on disk; `Moved` = same-volume rename/move (0 net disk growth); `~Est` = fast storm estimate or pre-install NTFS metadata reconstruction; `Deleted` = removed completely (0 B on disk).");
        let _ = writeln!(out, "> 5. Only items currently **visible** to the user are included below; any series hidden by the user was strictly omitted.\n");
        let _ = writeln!(out, "## 1. Environment & Selection Scope");
        let _ = writeln!(
            out,
            "- **Drive:** `{}` (NTFS, Cluster: {} B) — Total: `{}` | Used: `{}` ({:.1}%) | Free: `{}`",
            escape_md_code(&format!(r"{}\", self.drive.trim_end_matches('\\'))),
            self.cluster_size,
            format_bytes(self.total_bytes),
            format_bytes(self.used_bytes),
            used_pct,
            format_bytes(self.free_bytes)
        );
        let _ = writeln!(out, "- **Current Navigation Level:** `{}` (`L{}`)", escape_md_code(&self.current_path), self.depth + 1);
        if self.is_single_point {
            let _ = writeln!(
                out,
                "- **Selected Point-in-Time Snapshot (`x1=x2={}`):** `{}` (Single-point snapshot: `Delta = 0 B`, analyze static current sizes below; Preset: `{}`)",
                self.selection_x1,
                format_iso_local_datetime(self.start_ts),
                self.preset_label
            );
        } else {
            let dur = format_duration_human((self.end_ts - self.start_ts).max(60));
            let _ = writeln!(
                out,
                "- **Selected Time Window (`x1={} -> x2={}`):** `{}` -> `{}` (Duration: `{}`, Preset: `{}`)",
                self.selection_x1,
                self.selection_x2,
                format_iso_local_datetime(self.start_ts),
                format_iso_local_datetime(self.end_ts),
                dur,
                self.preset_label
            );
        }
        let _ = writeln!(out, "- **Visible Series Count:** `{}` visible (series hidden by user are strictly omitted)", self.visible_series_count);
        if !self.search_query.is_empty() {
            let _ = writeln!(out, "- **Active Breakdown Search Filter:** `{}` (entries matching this query are highlighted)", escape_md_code(&self.search_query));
        }
        if let Some(ref insp) = self.inspected_path {
            let _ = writeln!(out, "- **Currently Inspected Path:** `{}`", escape_md_code(insp));
        }
        if !self.active_ignore_rules.is_empty() {
            let rules_str = self.active_ignore_rules.iter().map(|r| format!("`{}`", escape_md_code(r))).collect::<Vec<_>>().join(", ");
            let _ = writeln!(out, "- **Active Ignore Rules:** {rules_str}");
        }
        let reliability = if self.has_estimated { "~Est (contains estimated or pre-install reconstructed entries)" } else { "Exact" };
        let _ = writeln!(out, "- **Data Reliability:** `{reliability}` (`{}` USN resync gaps in window)", self.resync_gaps_count);
        if self.deep_query_unavailable {
            let _ = writeln!(out, "- **Note:** Deep subtree query unavailable from service; exported from in-memory UI snapshot.");
        }
        let _ = writeln!(out, "\n## 2. Selected Interval Summary");
        let _ = writeln!(
            out,
            "- **Visible Series Net Delta:** `{}` (`{} B`) — Added: `{}` | Removed: `{}`",
            format_signed_bytes(self.visible_net_delta_bytes),
            self.visible_net_delta_bytes,
            format_signed_bytes(self.visible_added_bytes),
            format_signed_bytes(self.visible_removed_bytes)
        );
        let _ = writeln!(
            out,
            "- **Total Volume Activity (All Paths, Hidden Names Omitted):** Net `{}` | Added: `{}` | Removed: `{}` | Monitored Events: `{}`",
            format_signed_bytes(self.volume_net_delta_bytes),
            format_signed_bytes(self.volume_added_bytes),
            format_signed_bytes(self.volume_removed_bytes),
            format_count_commas(self.volume_monitored_events)
        );
        let _ = writeln!(out, "\n## 3. Visible Level Entries (`L{}`)", self.depth + 1);
        let _ = writeln!(out, "| Path | Kind | Size @ T1 | Size @ T2 | Current Size | Net Delta | Moved | Status | Rule ID |");
        let _ = writeln!(out, "|---|---|---:|---:|---:|---:|---:|---|---|");
        for e in &self.visible_entries {
            let kind_str = match (e.entry_kind, e.is_deleted) {
                (_, true) => "Deleted",
                (LevelEntryKind::Directory, false) => "Directory",
                (LevelEntryKind::DirectFile, false) => "DirectFile",
                (LevelEntryKind::OtherDirectFiles, false) => "OtherDirectFiles",
            };
            let status_str = format_entry_status(e.estimate_status, e.is_deleted, e.moved_bytes, e.net_delta_bytes);
            let rule_str = e.root_cause_id.as_deref().unwrap_or("-");
            let path_label = if e.matches_search { format!("`{}` *(search match)*", escape_md_table(&e.path)) } else { format!("`{}`", escape_md_table(&e.path)) };
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | `{}` |",
                path_label,
                kind_str,
                format_bytes(e.size_at_t1_bytes),
                format_bytes(e.size_at_t2_bytes),
                format_bytes(e.current_size_bytes),
                format_signed_bytes(e.net_delta_bytes),
                format_signed_bytes(e.moved_bytes),
                status_str,
                escape_md_table(rule_str)
            );
        }
        let _ = writeln!(out, "\n## 4. Root-Cause Hints (From SpaceMeter Rules)");
        if self.root_cause_hints.is_empty() {
            let _ = writeln!(out, "- No built-in or user `rules.toml` patterns matched the visible paths.");
        } else {
            for hint in &self.root_cause_hints {
                let paths = hint.matched_paths.iter().take(5).map(|p| format!("`{}`", escape_md_code(p))).collect::<Vec<_>>().join(", ");
                let _ = writeln!(out, "### `{}` — {} ({})", escape_md_code(&hint.id), hint.title_en, hint.category);
                let _ = writeln!(out, "- **VI Title:** {}", hint.title_vi);
                let _ = writeln!(out, "- **Likely Process / Subsystem:** `{}`", escape_md_code(&hint.process_hint));
                let _ = writeln!(out, "- **Safety Guidance (EN):** {}", hint.safe_hint_en);
                let _ = writeln!(out, "- **Safety Guidance (VI):** {}", hint.safe_hint_vi);
                let _ = writeln!(out, "- **Matched Visible Paths:** {paths}\n");
            }
        }
        let _ = writeln!(out, "## 5. Deep Subtree Breakdown (Inside Visible Branches)");
        if self.deep_subtrees.is_empty() {
            let _ = writeln!(out, "- No deeper subfolder changes recorded beneath the visible branches in this interval.");
        } else {
            let mut grouped: BTreeMap<&str, Vec<&VisibleSubtreeDelta>> = BTreeMap::new();
            for sub in &self.deep_subtrees {
                grouped.entry(sub.parent_series_path.as_str()).or_default().push(sub);
            }
            for (parent, subs) in grouped {
                let _ = writeln!(out, "\n### Beneath `{}`", escape_md_code(parent));
                let _ = writeln!(out, "| Subfolder Path | Rel Depth | Net Delta | Moved | Current Size | Status | Rule ID |");
                let _ = writeln!(out, "|---|---:|---:|---:|---:|---|---|");
                for sub in subs {
                    let is_del = sub.current_size_bytes == 0 && sub.delta_bytes < 0;
                    let status_str = format_entry_status(sub.estimate_status, is_del, sub.moved_bytes, sub.delta_bytes);
                    let rule_str = sub.root_cause_id.as_deref().unwrap_or("-");
                    let _ = writeln!(
                        out,
                        "| `{}` | +{} | {} | {} | {} | {} | `{}` |",
                        escape_md_table(&sub.path),
                        sub.depth_relative_to_parent,
                        format_signed_bytes(sub.delta_bytes),
                        format_signed_bytes(sub.moved_bytes),
                        format_bytes(sub.current_size_bytes),
                        status_str,
                        escape_md_table(rule_str)
                    );
                }
            }
        }
        let _ = writeln!(out, "\n## 6. Notable File Events (Scoped to Visible Branches)");
        if self.notable_files.is_empty() {
            let _ = writeln!(out, "- No notable file events (`>= 1 MiB`) recorded for the visible paths in this interval.");
        } else {
            let _ = writeln!(out, "| Timestamp | Full Path | Kind | Delta | Status |");
            let _ = writeln!(out, "|---|---|---|---:|---|");
            for ev in &self.notable_files {
                let status = if ev.estimate_status == EstimateStatus::Estimated { "~Est" } else { "Exact" };
                let _ = writeln!(
                    out,
                    "| `{}` | `{}` | `{}` | {} | {} |",
                    ev.timestamp_local,
                    escape_md_table(&ev.full_path),
                    ev.event_kind.as_str(),
                    format_signed_bytes(ev.delta_bytes),
                    status
                );
            }
            if self.truncated_files > 0 {
                let _ = writeln!(out, "\n*Note: truncated {} additional matching file events (showing top {} of {} by magnitude).*", self.truncated_files, self.notable_files.len(), self.total_matching_files);
            }
        }
        let _ = writeln!(out, "\n## 7. Timeline Progression (`x1={}` -> `x2={}`)", self.selection_x1, self.selection_x2);
        if self.timeline_timestamps.is_empty() || self.timeline_rows.is_empty() {
            let _ = writeln!(out, "- No timeline progression points available.");
        } else {
            for row in &self.timeline_rows {
                let _ = writeln!(out, "\n### `{}`", escape_md_code(&row.path));
                let _ = writeln!(out, "| Mark | Timestamp | Point Size | Step Delta |");
                let _ = writeln!(out, "|---:|---|---:|---:|");
                for (i, &ts) in self.timeline_timestamps.iter().enumerate() {
                    let pt_sz = row.point_sizes.get(i).copied().unwrap_or(0);
                    let step_str = if i == 0 { "-".to_string() } else { format_signed_bytes(row.bucket_deltas.get(i - 1).copied().unwrap_or(0)) };
                    let _ = writeln!(out, "| x{} | `{}` | {} | {} |", self.selection_x1 + i, format_iso_local_datetime(ts), format_bytes(pt_sz), step_str);
                }
            }
        }
        let _ = writeln!(out, "\n## 8. Suggested Diagnostic Prompts");
        let _ = writeln!(out, "1. *Which visible folder or file is the primary culprit behind the disk space change in `[T1 -> T2]`, and was it a one-time burst or continuous leak?*");
        let _ = writeln!(out, "2. *Group every top contributor above into 3 safety buckets: (a) Safe to delete directly, (b) Clean via official app/CLI command, (c) Do not delete.*");
        let _ = writeln!(out, "3. *Give me exact, non-destructive PowerShell commands to inspect or safely reclaim space from the safe/CLI-managed contributors.*");
        out
    }
}

/// Dependency-inverted OS boundary for native Save File dialog and atomic file writing (testable headlessly).
pub trait LogSaveTarget: Send + Sync {
    fn pick_save_path(&self, default_filename: &str, lang: AppLanguage) -> Option<PathBuf>;
    fn write_atomic(&self, path: &Path, content: &str) -> Result<(), String>;
}

/// Native Windows Save File Dialog (`GetSaveFileNameW`) + atomic UTF-8 file writer.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsLogSaveTarget;

impl LogSaveTarget for WindowsLogSaveTarget {
    fn pick_save_path(&self, default_filename: &str, lang: AppLanguage) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            pick_windows_save_path(default_filename, lang)
        }
        #[cfg(not(windows))]
        {
            let _ = (default_filename, lang);
            None
        }
    }

    fn write_atomic(&self, path: &Path, content: &str) -> Result<(), String> {
        let tmp_name = format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("spacemeter_log"));
        let tmp_path = path.with_file_name(tmp_name);
        std::fs::write(&tmp_path, content.as_bytes()).map_err(|e| format!("Failed to write export temp file: {e}"))?;
        if std::fs::rename(&tmp_path, path).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            std::fs::write(path, content.as_bytes()).map_err(|e| format!("Failed to write export file: {e}"))?;
        }
        Ok(())
    }
}

/// Renders either `.json` or `.md` according to the target file extension and persists atomically.
pub fn render_and_write_export(target: &dyn LogSaveTarget, path: &Path, doc: &DiagnosticExportDocument) -> Result<usize, String> {
    let is_json = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let content = if is_json { doc.to_json()? } else { doc.to_markdown() };
    let len = content.len();
    target.write_atomic(path, &content)?;
    Ok(len)
}

#[cfg(windows)]
fn pick_windows_save_path(default_filename: &str, lang: AppLanguage) -> Option<PathBuf> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let filter_str = match lang {
        AppLanguage::Vi => "Báo cáo Markdown cho AI (*.md)\0*.md\0Dữ liệu JSON (*.json)\0*.json\0\0",
        AppLanguage::En => "Markdown Diagnostic Log (*.md)\0*.md\0JSON Data (*.json)\0*.json\0\0",
    };
    let title_str = match lang {
        AppLanguage::Vi => "Xuất Log Ngữ cảnh cho AI\0",
        AppLanguage::En => "Export AI Diagnostic Log\0",
    };
    let def_ext: Vec<u16> = "md\0".encode_utf16().collect();
    let filter: Vec<u16> = filter_str.encode_utf16().collect();
    let title: Vec<u16> = title_str.encode_utf16().collect();
    let mut file_buf = vec![0u16; 1024];
    for (i, code) in default_filename.encode_utf16().take(file_buf.len() - 1).enumerate() {
        file_buf[i] = code;
    }
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: PCWSTR(def_ext.as_ptr()),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    let accepted = unsafe { GetSaveFileNameW(&mut ofn).as_bool() };
    if !accepted {
        return None;
    }
    let nul = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let chosen = String::from_utf16_lossy(&file_buf[..nul]);
    if chosen.trim().is_empty() {
        return None;
    }
    let mut path = PathBuf::from(chosen);
    if path.extension().is_none() {
        path.set_extension(if ofn.nFilterIndex == 2 { "json" } else { "md" });
    }
    Some(path)
}

fn collect_active_level_series(level: &FolderLevelReport) -> Vec<&FolderSeriesDto> {
    let mut out: Vec<&FolderSeriesDto> = level.series.iter().filter(|s| series_has_activity(s)).collect();
    if let Some(ref ds) = level.direct_series {
        if series_has_activity(ds) {
            out.push(ds);
        }
    }
    out
}

fn series_has_activity(s: &FolderSeriesDto) -> bool {
    s.net_delta_bytes != 0 || s.moved_bytes != 0 || s.bucket_deltas.iter().any(|&v| v != 0)
}

fn series_window_magnitude(s: &FolderSeriesDto, x1: usize, x2: usize) -> u64 {
    if x1 == x2 {
        return s.point_sizes.get(x1).copied().unwrap_or(s.current_size_bytes);
    }
    let d: u64 = s.bucket_deltas.get(x1..x2).unwrap_or(&[]).iter().map(|v| v.unsigned_abs()).sum();
    let m: u64 = s.bucket_moved.get(x1..x2).unwrap_or(&[]).iter().map(|v| v.unsigned_abs()).sum();
    d.saturating_add(m)
}

fn build_root_cause_hints(
    entries: &[ExportLevelEntry],
    subtrees: &[VisibleSubtreeDelta],
    matcher: &RootCauseMatcher,
) -> Vec<ExportRootCauseHint> {
    let mut by_id: BTreeMap<String, ExportRootCauseHint> = BTreeMap::new();
    let mut attach = |path: &str, rule_id_opt: Option<&str>| {
        let rule = rule_id_opt.and_then(|id| matcher.rule_by_id(id)).or_else(|| matcher.match_path(path));
        let Some(r) = rule else { return; };
        let hint = by_id.entry(r.id.clone()).or_insert_with(|| ExportRootCauseHint {
            id: r.id.clone(),
            category: format!("{:?}", r.category),
            title_en: r.title_en.clone(),
            title_vi: r.title_vi.clone(),
            process_hint: r.process_hint.clone().unwrap_or_else(|| "N/A".to_string()),
            safe_hint_en: r.safe_hint_en.clone(),
            safe_hint_vi: r.safe_hint_vi.clone(),
            matched_paths: Vec::new(),
        });
        if !hint.matched_paths.iter().any(|p| p.eq_ignore_ascii_case(path)) {
            hint.matched_paths.push(path.to_string());
        }
    };
    for e in entries {
        attach(&e.path, e.root_cause_id.as_deref());
    }
    for sub in subtrees {
        attach(&sub.path, sub.root_cause_id.as_deref());
    }
    by_id.into_values().collect()
}

fn is_non_root_hidden(hidden_series: &HashSet<String>, canonical_parent: &str, path: &str) -> bool {
    hidden_series
        .iter()
        .filter(|h| !h.eq_ignore_ascii_case(canonical_parent))
        .any(|h| is_same_or_descendant(path, h))
}

fn is_same_or_descendant(candidate: &str, ancestor: &str) -> bool {
    if candidate.eq_ignore_ascii_case(ancestor) {
        return true;
    }
    if candidate.len() <= ancestor.len() {
        return false;
    }
    if ancestor.ends_with('\\') {
        candidate[..ancestor.len()].eq_ignore_ascii_case(ancestor)
    } else {
        candidate.as_bytes().get(ancestor.len()) == Some(&b'\\') && candidate[..ancestor.len()].eq_ignore_ascii_case(ancestor)
    }
}

fn join_display_path(folder: &str, file_name: &str) -> String {
    if folder.ends_with('\\') { format!("{folder}{file_name}") } else { format!(r"{folder}\{file_name}") }
}

fn escape_md_table(raw: &str) -> String {
    raw.replace('|', r"\|").replace('`', "'").replace(['\r', '\n'], " ")
}

fn escape_md_code(raw: &str) -> String {
    raw.replace('`', "'").replace(['\r', '\n'], " ")
}

fn format_entry_status(est: EstimateStatus, is_deleted: bool, moved: i64, delta: i64) -> String {
    let mut parts = Vec::new();
    if is_deleted {
        parts.push("Deleted (0 B on disk)");
    }
    if moved != 0 && delta == 0 {
        parts.push("Moved (same volume, 0 net growth)");
    } else if moved != 0 {
        parts.push("Moved");
    }
    if est == EstimateStatus::Estimated {
        parts.push("~Est");
    } else if parts.is_empty() {
        parts.push("Exact");
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacemeter_core::{FileEvent, Frn};

    fn sample_level() -> FolderLevelReport {
        let mib = 1_048_576u64;
        FolderLevelReport {
            volume_id: 1,
            parent_path: r"C:\".to_string(),
            depth: 0,
            range: QueryRange::new(1_750_000_000, 1_750_003_600).unwrap(),
            point_timestamps: vec![1_750_000_000, 1_750_001_800, 1_750_003_600],
            series: vec![
                FolderSeriesDto {
                    path: r"C:\Users".to_string(),
                    dir_frn: Frn(10),
                    net_delta_bytes: (50 * mib) as i64,
                    moved_bytes: 0,
                    current_size_bytes: 200 * mib,
                    estimate_status: EstimateStatus::Exact,
                    root_cause_id: None,
                    bucket_deltas: vec![(20 * mib) as i64, (30 * mib) as i64],
                    bucket_moved: vec![0, 0],
                    point_sizes: vec![150 * mib, 170 * mib, 200 * mib],
                    entry_kind: LevelEntryKind::Directory,
                },
                FolderSeriesDto {
                    path: r"C:\Windows".to_string(),
                    dir_frn: Frn(20),
                    net_delta_bytes: (80 * mib) as i64,
                    moved_bytes: 0,
                    current_size_bytes: 500 * mib,
                    estimate_status: EstimateStatus::Exact,
                    root_cause_id: Some("windows_update".to_string()),
                    bucket_deltas: vec![(80 * mib) as i64, 0],
                    bucket_moved: vec![0, 0],
                    point_sizes: vec![420 * mib, 500 * mib, 500 * mib],
                    entry_kind: LevelEntryKind::Directory,
                },
            ],
            direct_series: Some(FolderSeriesDto {
                path: r"C:\".to_string(),
                dir_frn: Frn(5),
                net_delta_bytes: (10 * mib) as i64,
                moved_bytes: 0,
                current_size_bytes: 10 * mib,
                estimate_status: EstimateStatus::Exact,
                root_cause_id: None,
                bucket_deltas: vec![(10 * mib) as i64, 0],
                bucket_moved: vec![0, 0],
                point_sizes: vec![0, 10 * mib, 10 * mib],
                entry_kind: LevelEntryKind::OtherDirectFiles,
            }),
            window_files: Vec::new(),
            segment_tracked_deltas: vec![(110 * mib) as i64, (30 * mib) as i64],
            segment_hidden_deltas: vec![0, 0],
            segment_added_bytes: vec![(110 * mib) as i64, (30 * mib) as i64],
            segment_removed_bytes: vec![0, 0],
            segment_event_counts: vec![3, 1],
            tracked_delta_bytes: (140 * mib) as i64,
            hidden_delta_bytes: 0,
            resync_gaps: Vec::new(),
            has_estimated: false,
            cursor_delta_id: 1,
            cursor_file_id: 1,
            cursor_snapshot_id: 1,
        }
    }

    #[test]
    fn disables_export_when_all_series_hidden_or_no_data() {
        let level = sample_level();
        let sel = IndexSelection::full(3);
        let mut hidden = HashSet::new();
        assert_eq!(can_export_visible_log(false, false, false, Some(&level), &hidden, sel), ExportEligibility::DisabledNoData);
        assert_eq!(can_export_visible_log(true, false, false, None, &hidden, sel), ExportEligibility::DisabledNoData);
        assert_eq!(can_export_visible_log(true, false, true, Some(&level), &hidden, sel), ExportEligibility::Busy);
        assert_eq!(can_export_visible_log(true, false, false, Some(&level), &hidden, sel), ExportEligibility::Ready { visible_count: 3, is_single_point: false });
        hidden.insert(r"C:\Users".to_string());
        hidden.insert(r"C:\Windows".to_string());
        hidden.insert(r"C:\".to_string());
        assert_eq!(can_export_visible_log(true, false, false, Some(&level), &hidden, sel), ExportEligibility::DisabledAllHidden);
    }

    #[test]
    fn omits_hidden_series_across_all_sections_and_escapes_pipes() {
        let mib = 1_048_576u64;
        let level = sample_level();
        let mut hidden = HashSet::new();
        hidden.insert(r"C:\Windows".to_string());
        hidden.insert(r"C:\".to_string());
        let backend_ctx = ExportContextPayload {
            drive_letter: "C:".to_string(),
            cluster_size: 4096,
            total_bytes: 500_000_000_000,
            free_bytes: 100_000_000_000,
            volume_tracked_delta_in_range: (140 * mib) as i64,
            volume_added_bytes_in_range: (140 * mib) as i64,
            volume_removed_bytes_in_range: 0,
            volume_monitored_events_in_range: 42,
            subtree_contributors: vec![
                VisibleSubtreeDelta {
                    parent_series_path: r"C:\Users".to_string(),
                    path: r"C:\Users\dev\AppData\Local\Docker\wsl\disk".to_string(),
                    depth_relative_to_parent: 6,
                    delta_bytes: (50 * mib) as i64,
                    moved_bytes: 0,
                    current_size_bytes: 50 * mib,
                    estimate_status: EstimateStatus::Exact,
                    root_cause_id: Some("wsl_docker_vhdx".to_string()),
                },
                VisibleSubtreeDelta {
                    parent_series_path: r"C:\Windows".to_string(),
                    path: r"C:\Windows\WinSxS\SecretHidden".to_string(),
                    depth_relative_to_parent: 3,
                    delta_bytes: (80 * mib) as i64,
                    moved_bytes: 0,
                    current_size_bytes: 80 * mib,
                    estimate_status: EstimateStatus::Exact,
                    root_cause_id: None,
                },
            ],
            scoped_files: vec![
                ScopedFileEvent {
                    folder_path: r"C:\Users\dev\AppData\Local\Docker\wsl\disk".to_string(),
                    event: FileEvent {
                        volume_id: 1,
                        bucket_ts: 1_750_002_000,
                        frn: Frn(500),
                        parent_frn: Frn(12),
                        file_name: "ext4|pipe.vhdx".to_string(),
                        delta_bytes: (50 * mib) as i64,
                        event_kind: FileEventKind::Grow,
                        estimate_status: EstimateStatus::Exact,
                    },
                },
                ScopedFileEvent {
                    folder_path: r"C:\Windows\WinSxS".to_string(),
                    event: FileEvent {
                        volume_id: 1,
                        bucket_ts: 1_750_001_000,
                        frn: Frn(600),
                        parent_frn: Frn(22),
                        file_name: "hidden_update.cab".to_string(),
                        delta_bytes: (80 * mib) as i64,
                        event_kind: FileEventKind::Create,
                        estimate_status: EstimateStatus::Exact,
                    },
                },
            ],
            total_matching_files: 2,
            truncated_files: 0,
            resync_gaps: Vec::new(),
        };
        let matcher = RootCauseMatcher::builtin();
        let doc = build_export_document(&ExportBuildInput {
            drive: "C:",
            current_path: r"C:\",
            range: level.range,
            preset: TimelinePreset::Last24h,
            selection: IndexSelection::full(3),
            level_report: &level,
            interval_report: None,
            hidden_series: &hidden,
            search_query: "",
            inspected_path: Some(r"C:\Windows"),
            ignore_rules: &[],
            matcher: &matcher,
            total_bytes_fallback: 500_000_000_000,
            free_bytes_fallback: 100_000_000_000,
            backend_context: Some(&backend_ctx),
        })
        .unwrap();
        assert_eq!(doc.visible_series_count, 1);
        assert_eq!(doc.visible_net_delta_bytes, (50 * mib) as i64);
        assert!(doc.inspected_path.is_none(), "hidden inspected path must be stripped");
        let md = doc.to_markdown();
        assert!(md.contains(r"C:\Users"));
        assert!(md.contains(r"ext4\|pipe.vhdx"), "pipe chars in filenames must be escaped in Markdown tables");
        assert!(md.contains("wsl_docker_vhdx") || md.contains("Docker") || md.contains("WSL"));
        assert!(!md.contains(r"C:\Windows"), "hidden branch must never appear in Markdown output");
        assert!(!md.contains("SecretHidden"), "hidden deep subtree must never appear");
        assert!(!md.contains("hidden_update.cab"), "hidden file event must never appear");
        let json = doc.to_json().unwrap();
        assert!(!json.contains("SecretHidden"));
        assert!(!json.contains("hidden_update.cab"));
    }
}
