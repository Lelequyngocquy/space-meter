use crate::app::{ActiveView, Message};
use crate::charts::{ChartMode, ChartNode, DeltaChartCanvas};
use crate::format::format_signed_bytes;
use crate::i18n::strings;
use crate::root_cause_view::folder_ignore_pattern;
use crate::theme::{
    badge_style, delta_color, nav_button, panel_style, slate_input, strip_style, ACCENT_STEEL, ESTIMATE_AMBER,
    FREED_SIGNAL, GROWTH_SIGNAL, INK_MUTED, INK_PRIMARY,
};
use iced::widget::canvas::Canvas;
use iced::widget::{button, column, container, row, scrollable, space, text, text_input};
use iced::{Alignment, Element, Font, Length};
use spacemeter_core::{AggregatedFolderDelta, AppLanguage, EstimateStatus, FileEvent, FileEventKind, IntervalReport};
use std::collections::{HashMap, HashSet};

/// Ordering options for the Inspector Delta Tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Magnitude,
    Growth,
    Freed,
    Name,
}

/// Interactive state for the Power User Inspector view (Tree + Charts + Top Files).
#[derive(Debug, Clone)]
pub struct InspectorState {
    pub chart_mode: ChartMode,
    pub sort_order: SortOrder,
    pub search_query: String,
    pub drill_root: Option<String>,
    pub expanded_paths: HashSet<String>,
    pub selected_path: Option<String>,
}

impl Default for InspectorState {
    fn default() -> Self {
        Self {
            chart_mode: ChartMode::Treemap,
            sort_order: SortOrder::Magnitude,
            search_query: String::new(),
            drill_root: None,
            expanded_paths: HashSet::new(),
            selected_path: None,
        }
    }
}

impl InspectorState {
    /// Drills into `path` (or resets to drive root when `None`) and syncs selection.
    pub fn drill_into(&mut self, path: Option<String>) {
        self.drill_root = path.map(|p| normalize_folder_key(&p));
        self.selected_path = self.drill_root.clone();
    }

    /// Moves one directory level upward from the current `drill_root`.
    pub fn drill_up(&mut self) {
        let Some(curr) = self.drill_root.clone() else { return; };
        self.drill_root = parent_dir_key(&curr);
        self.selected_path = self.drill_root.clone();
    }

    /// Toggles expansion state for a folder node in the Delta Tree.
    pub fn toggle_expand(&mut self, path: &str) {
        let key = normalize_folder_key(path);
        if !self.expanded_paths.remove(&key) {
            self.expanded_paths.insert(key);
        }
    }
}

/// Flattened visible row rendered inside the expandable Delta Tree table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub is_estimated: bool,
    pub has_children: bool,
    pub is_expanded: bool,
}

/// Synchronized Inspector projection derived from an `IntervalReport` and `InspectorState`.
#[derive(Debug, Clone)]
pub struct InspectorProjection {
    pub breadcrumbs: Vec<(String, Option<String>)>,
    pub visible_rows: Vec<TreeRow>,
    pub chart_nodes: Vec<ChartNode>,
    pub top_files: Vec<FileEvent>,
}

struct NodeAgg {
    path: String,
    parent: Option<String>,
    name: String,
    delta_bytes: i64,
    moved_bytes: i64,
    is_estimated: bool,
    children: Vec<String>,
}

/// Builds a hierarchical Delta Tree, Treemap/Sunburst nodes, breadcrumbs, and top files from `report`.
pub fn build_inspector_projection(report: &IntervalReport, state: &InspectorState, lang: AppLanguage) -> InspectorProjection {
    let s = strings(lang);
    let mut nodes: HashMap<String, NodeAgg> = HashMap::new();
    for folder in &report.top_folders {
        insert_folder_with_ancestors(&mut nodes, folder);
    }
    let child_links: Vec<(String, String)> = nodes.values().filter_map(|n| n.parent.as_ref().map(|p| (p.clone(), n.path.clone()))).collect();
    for (parent, child) in child_links {
        if let Some(p_node) = nodes.get_mut(&parent) {
            if !p_node.children.contains(&child) {
                p_node.children.push(child);
            }
        }
    }
    let active_root = state.drill_root.as_deref().filter(|r| nodes.contains_key(*r));
    let breadcrumbs = build_breadcrumbs(active_root, s.inspector_root_crumb);
    let root_keys: Vec<String> = if let Some(root_key) = active_root {
        nodes.get(root_key).map(|n| n.children.clone()).unwrap_or_default()
    } else {
        nodes.values().filter(|n| n.parent.is_none()).map(|n| n.path.clone()).collect()
    };
    let query = state.search_query.trim().to_ascii_lowercase();
    let mut visible_rows = Vec::new();
    if query.is_empty() {
        let mut sorted_roots = root_keys.clone();
        sort_node_keys(&mut sorted_roots, &nodes, state.sort_order);
        for key in sorted_roots {
            flatten_tree_rows(&key, 0, &nodes, &state.expanded_paths, state.sort_order, &mut visible_rows);
            if visible_rows.len() >= 250 {
                break;
            }
        }
    } else {
        let mut matched: Vec<String> = nodes
            .values()
            .filter(|n| {
                let in_scope = active_root.is_none_or(|r| n.path.eq_ignore_ascii_case(r) || n.path.starts_with(&format!("{r}\\")));
                in_scope && n.path.to_ascii_lowercase().contains(&query)
            })
            .map(|n| n.path.clone())
            .collect();
        sort_node_keys(&mut matched, &nodes, state.sort_order);
        for key in matched.into_iter().take(250) {
            if let Some(n) = nodes.get(&key) {
                visible_rows.push(TreeRow {
                    path: n.path.clone(),
                    name: n.path.clone(),
                    depth: 0,
                    delta_bytes: n.delta_bytes,
                    moved_bytes: n.moved_bytes,
                    is_estimated: n.is_estimated,
                    has_children: !n.children.is_empty(),
                    is_expanded: state.expanded_paths.contains(&n.path),
                });
            }
        }
    }
    let mut chart_nodes = Vec::new();
    let mut sorted_chart_roots = root_keys;
    sort_node_keys(&mut sorted_chart_roots, &nodes, state.sort_order);
    for key in sorted_chart_roots.into_iter().take(48) {
        collect_chart_nodes(&key, None, 0, &nodes, state.sort_order, &mut chart_nodes);
    }
    let scope_prefix = state.selected_path.as_deref().or(active_root);
    let scoped_frns: HashSet<u64> = if let Some(prefix) = scope_prefix {
        report
            .top_folders
            .iter()
            .filter(|f| {
                let norm = normalize_folder_key(&f.path_hint);
                norm.eq_ignore_ascii_case(prefix) || norm.starts_with(&format!("{prefix}\\"))
            })
            .map(|f| f.dir_frn.0)
            .collect()
    } else {
        HashSet::new()
    };
    let top_files: Vec<FileEvent> = report
        .top_files
        .iter()
        .filter(|ev| {
            let matches_query = query.is_empty() || ev.file_name.to_ascii_lowercase().contains(&query);
            let matches_scope = scoped_frns.is_empty() || scoped_frns.contains(&ev.parent_frn.0);
            matches_query && matches_scope
        })
        .take(40)
        .cloned()
        .collect();
    InspectorProjection { breadcrumbs, visible_rows, chart_nodes, top_files }
}

fn insert_folder_with_ancestors(nodes: &mut HashMap<String, NodeAgg>, folder: &AggregatedFolderDelta) {
    let full = normalize_folder_key(&folder.path_hint);
    if full.is_empty() {
        return;
    }
    let is_est = folder.estimate_status == EstimateStatus::Estimated;
    let mut cur = Some(full);
    while let Some(key) = cur {
        let parent = parent_dir_key(&key);
        let name = leaf_name(&key);
        let entry = nodes.entry(key.clone()).or_insert_with(|| NodeAgg {
            path: key.clone(),
            parent: parent.clone(),
            name,
            delta_bytes: 0,
            moved_bytes: 0,
            is_estimated: false,
            children: Vec::new(),
        });
        entry.delta_bytes = entry.delta_bytes.saturating_add(folder.delta_bytes);
        entry.moved_bytes = entry.moved_bytes.saturating_add(folder.moved_bytes);
        if is_est {
            entry.is_estimated = true;
        }
        cur = parent;
    }
}

fn flatten_tree_rows(
    key: &str,
    depth: usize,
    nodes: &HashMap<String, NodeAgg>,
    expanded: &HashSet<String>,
    sort: SortOrder,
    out: &mut Vec<TreeRow>,
) {
    if out.len() >= 250 {
        return;
    }
    let Some(node) = nodes.get(key) else { return; };
    let is_expanded = expanded.contains(key);
    out.push(TreeRow {
        path: node.path.clone(),
        name: node.name.clone(),
        depth,
        delta_bytes: node.delta_bytes,
        moved_bytes: node.moved_bytes,
        is_estimated: node.is_estimated,
        has_children: !node.children.is_empty(),
        is_expanded,
    });
    if is_expanded && !node.children.is_empty() {
        let mut kids = node.children.clone();
        sort_node_keys(&mut kids, nodes, sort);
        for child in kids {
            flatten_tree_rows(&child, depth + 1, nodes, expanded, sort, out);
            if out.len() >= 250 {
                break;
            }
        }
    }
}

fn collect_chart_nodes(
    key: &str,
    parent_path: Option<String>,
    depth: usize,
    nodes: &HashMap<String, NodeAgg>,
    sort: SortOrder,
    out: &mut Vec<ChartNode>,
) {
    if depth >= 3 {
        return;
    }
    let Some(node) = nodes.get(key) else { return; };
    out.push(ChartNode {
        path: node.path.clone(),
        parent_path,
        label: node.name.clone(),
        delta_bytes: node.delta_bytes,
        moved_bytes: node.moved_bytes,
        is_estimated: node.is_estimated,
        depth,
    });
    if depth < 2 && !node.children.is_empty() {
        let mut kids = node.children.clone();
        sort_node_keys(&mut kids, nodes, sort);
        for child in kids.into_iter().take(24) {
            collect_chart_nodes(&child, Some(node.path.clone()), depth + 1, nodes, sort, out);
        }
    }
}

fn sort_node_keys(keys: &mut [String], nodes: &HashMap<String, NodeAgg>, sort: SortOrder) {
    keys.sort_by(|a, b| {
        let na = &nodes[a];
        let nb = &nodes[b];
        match sort {
            SortOrder::Magnitude => nb.delta_bytes.unsigned_abs().cmp(&na.delta_bytes.unsigned_abs()).then_with(|| a.cmp(b)),
            SortOrder::Growth => nb.delta_bytes.cmp(&na.delta_bytes).then_with(|| a.cmp(b)),
            SortOrder::Freed => na.delta_bytes.cmp(&nb.delta_bytes).then_with(|| a.cmp(b)),
            SortOrder::Name => na.name.to_ascii_lowercase().cmp(&nb.name.to_ascii_lowercase()),
        }
    });
}

fn build_breadcrumbs(active_root: Option<&str>, root_label: &str) -> Vec<(String, Option<String>)> {
    let mut crumbs = vec![(root_label.to_string(), None)];
    let Some(root) = active_root else { return crumbs; };
    let mut parts = Vec::new();
    let mut cur = Some(root.to_string());
    while let Some(k) = cur {
        parts.push((leaf_name(&k), Some(k.clone())));
        cur = parent_dir_key(&k);
    }
    parts.reverse();
    crumbs.extend(parts);
    crumbs
}

/// Normalizes a Windows folder path key for stable hierarchical grouping.
pub fn normalize_folder_key(raw: &str) -> String {
    let replaced = raw.trim().replace('/', "\\");
    let trimmed = replaced.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        trimmed.to_ascii_uppercase()
    } else {
        trimmed.to_string()
    }
}

/// Returns the parent directory key of a normalized Windows path, or `None` at drive root.
pub fn parent_dir_key(path: &str) -> Option<String> {
    let idx = path.rfind('\\')?;
    if idx == 0 {
        return None;
    }
    Some(path[..idx].to_string())
}

fn leaf_name(path: &str) -> String {
    path.rsplit('\\').next().unwrap_or(path).to_string()
}

/// Renders the Power User Inspector view: breadcrumbs, Treemap/Sunburst canvas, Delta Tree, and Top Files.
pub fn view_inspector<'a>(
    report: Option<&'a IntervalReport>,
    state: &'a InspectorState,
    lang: AppLanguage,
) -> Element<'a, Message> {
    let s = strings(lang);
    let mode_toggle = row![
        button(text(s.inspector_chart_treemap).size(12)).padding([5, 10]).style(nav_button(state.chart_mode == ChartMode::Treemap)).on_press(Message::InspectorChartMode(ChartMode::Treemap)),
        button(text(s.inspector_chart_sunburst).size(12)).padding([5, 10]).style(nav_button(state.chart_mode == ChartMode::Sunburst)).on_press(Message::InspectorChartMode(ChartMode::Sunburst)),
    ]
    .spacing(6);
    let search = text_input(s.inspector_search_placeholder, &state.search_query)
        .on_input(Message::InspectorSearchChanged)
        .padding([6, 10])
        .size(12)
        .width(Length::Fixed(240.0))
        .style(slate_input);
    let sort_btn = |label: &'static str, order: SortOrder| {
        button(text(label).size(11)).padding([5, 8]).style(nav_button(state.sort_order == order)).on_press(Message::InspectorSortChanged(order))
    };
    let sort_bar = row![
        sort_btn(s.inspector_sort_abs, SortOrder::Magnitude),
        sort_btn(s.inspector_sort_growth, SortOrder::Growth),
        sort_btn(s.inspector_sort_freed, SortOrder::Freed),
        sort_btn(s.inspector_sort_name, SortOrder::Name),
    ]
    .spacing(5);
    let toolbar = row![
        button(text(s.btn_switch_root_cause).size(12)).padding([5, 10]).style(nav_button(false)).on_press(Message::SwitchView(ActiveView::RootCause)),
        mode_toggle,
        space::horizontal(),
        search,
        sort_bar,
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    let Some(rep) = report else {
        return container(column![toolbar, text(s.label_no_changes).size(13).color(INK_MUTED)].spacing(12)).padding(16).width(Length::Fill).style(panel_style).into();
    };
    let proj = build_inspector_projection(rep, state, lang);
    let mut crumb_row = row![].spacing(4).align_y(Alignment::Center);
    for (idx, (label, target)) in proj.breadcrumbs.into_iter().enumerate() {
        if idx > 0 {
            crumb_row = crumb_row.push(text("/").size(12).color(INK_MUTED));
        }
        crumb_row = crumb_row.push(button(text(label).size(12).font(Font::MONOSPACE)).padding([3, 7]).style(nav_button(false)).on_press(Message::InspectorDrillDown(target)));
    }
    let chart_widget: Element<'a, Message> = Canvas::new(DeltaChartCanvas {
        mode: state.chart_mode,
        nodes: proj.chart_nodes,
        selected_path: state.selected_path.clone(),
        can_drill_up: state.drill_root.is_some(),
    })
    .width(Length::Fill)
    .height(Length::Fixed(340.0))
    .into();
    let mut left_col = column![crumb_row, chart_widget].spacing(8).width(Length::FillPortion(5));
    if let Some(sel) = state.selected_path.as_ref().or(state.drill_root.as_ref()) {
        left_col = left_col.push(
            container(
                row![
                    text(sel).size(11).font(Font::MONOSPACE).color(INK_PRIMARY),
                    space::horizontal(),
                    button(text(s.btn_open_explorer).size(11)).padding([4, 8]).style(nav_button(false)).on_press(Message::OpenInExplorer(sel.clone())),
                    button(text(s.btn_copy_path).size(11)).padding([4, 8]).style(nav_button(false)).on_press(Message::CopyPath(sel.clone())),
                    button(text(s.btn_ignore).size(11)).padding([4, 8]).style(nav_button(false)).on_press(Message::IgnorePath(folder_ignore_pattern(sel))),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            )
            .padding([6, 10])
            .width(Length::Fill)
            .style(strip_style),
        );
    }
    let mut tree_col = column![].spacing(4).width(Length::Fill);
    if proj.visible_rows.is_empty() {
        tree_col = tree_col.push(text(s.label_no_changes).size(13).color(INK_MUTED));
    } else {
        for r in proj.visible_rows {
            tree_col = tree_col.push(view_tree_row(r, state.selected_path.as_deref(), lang));
        }
    }
    let right_col = container(scrollable(tree_col).height(Length::Fixed(375.0))).padding(10).width(Length::FillPortion(5)).style(panel_style);
    let split = row![container(left_col).padding(10).style(panel_style), right_col].spacing(12).width(Length::Fill);
    let files_panel = view_top_files_panel(&proj.top_files, lang);
    column![container(toolbar).padding([10, 12]).width(Length::Fill).style(strip_style), split, files_panel].spacing(10).width(Length::Fill).into()
}

fn view_tree_row<'a>(r: TreeRow, selected_path: Option<&str>, lang: AppLanguage) -> Element<'a, Message> {
    let s = strings(lang);
    let is_selected = selected_path == Some(r.path.as_str());
    let indent = (r.depth.min(8) * 14) as f32;
    let mut line = row![space::horizontal().width(Length::Fixed(indent))].spacing(6).align_y(Alignment::Center);
    if r.has_children {
        let chevron = if r.is_expanded { "v" } else { ">" };
        line = line.push(button(text(chevron).size(11).font(Font::MONOSPACE)).padding([2, 6]).style(nav_button(false)).on_press(Message::InspectorToggleExpand(r.path.clone())));
    } else {
        line = line.push(space::horizontal().width(Length::Fixed(22.0)));
    }
    line = line.push(
        button(text(r.name).size(12).font(Font::MONOSPACE).color(INK_PRIMARY))
            .padding([3, 6])
            .style(nav_button(is_selected))
            .on_press(Message::InspectorSelectPath(r.path.clone())),
    );
    if r.is_estimated {
        line = line.push(container(text(s.label_est_badge).size(10).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([1, 5]).style(badge_style(ESTIMATE_AMBER)));
    }
    if r.moved_bytes != 0 && r.delta_bytes == 0 {
        line = line.push(container(text(s.label_moved_badge).size(10).font(Font::MONOSPACE).color(ACCENT_STEEL)).padding([1, 5]).style(badge_style(ACCENT_STEEL)));
    }
    line = line.push(space::horizontal());
    line = line.push(text(format_signed_bytes(r.delta_bytes)).size(12).font(Font::MONOSPACE).color(delta_color(r.delta_bytes)));
    if r.has_children {
        line = line.push(button(text("+").size(11).font(Font::MONOSPACE)).padding([2, 6]).style(nav_button(false)).on_press(Message::InspectorDrillDown(Some(r.path))));
    }
    line.into()
}

fn view_top_files_panel<'a>(files: &[FileEvent], lang: AppLanguage) -> Element<'a, Message> {
    let s = strings(lang);
    let mut col = column![text(s.inspector_top_files).size(14).color(INK_PRIMARY)].spacing(6).width(Length::Fill);
    if files.is_empty() {
        col = col.push(text(s.label_no_changes).size(12).color(INK_MUTED));
    } else {
        for ev in files.iter().take(20) {
            let (kind_tag, kind_color) = match ev.event_kind {
                FileEventKind::Create | FileEventKind::Grow => ("GROW", GROWTH_SIGNAL),
                FileEventKind::Delete | FileEventKind::Shrink => ("FREE", FREED_SIGNAL),
                FileEventKind::Move => ("MOVE", ACCENT_STEEL),
            };
            let mut r = row![
                container(text(kind_tag).size(10).font(Font::MONOSPACE).color(kind_color)).padding([2, 6]).style(badge_style(kind_color)),
                text(ev.file_name.clone()).size(12).font(Font::MONOSPACE).color(INK_PRIMARY),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            if ev.estimate_status == EstimateStatus::Estimated {
                r = r.push(container(text(s.label_est_badge).size(10).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([1, 5]).style(badge_style(ESTIMATE_AMBER)));
            }
            r = r.push(space::horizontal());
            r = r.push(text(format_signed_bytes(ev.delta_bytes)).size(12).font(Font::MONOSPACE).color(delta_color(ev.delta_bytes)));
            col = col.push(r);
        }
    }
    container(col).padding(12).width(Length::Fill).style(panel_style).into()
}
