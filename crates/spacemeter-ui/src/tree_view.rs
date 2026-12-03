use crate::app::Message;
use crate::format::format_signed_bytes;
use crate::i18n::strings;
use crate::theme::{
    badge_style, delta_color, nav_button, strip_style, ACCENT_STEEL, ADDED_GREEN, ESTIMATE_AMBER, INK_MUTED,
    INK_PRIMARY, REMOVED_RED,
};
use iced::widget::{button, column, container, progress_bar, row, space, text};
use iced::{Alignment, Element, Font, Length};
use spacemeter_core::{truncate_path_to_depth, AggregatedFolderDelta, AppLanguage, EstimateStatus, IntervalReport};
use std::collections::{HashMap, HashSet};

/// Ordering mode for siblings in the Changed-Only Depth Tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeSortMode {
    Alphabetical,
    Magnitude,
}

/// Flattened visible folder branch rendered in the Changed-Only Depth Tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedTreeRow {
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub is_estimated: bool,
    pub has_children: bool,
    pub is_expanded: bool,
    pub root_cause_id: Option<String>,
}

struct TreeNodeAgg {
    path: String,
    parent: Option<String>,
    name: String,
    depth: usize,
    delta_bytes: i64,
    moved_bytes: i64,
    is_estimated: bool,
    root_cause_id: Option<String>,
    children: Vec<String>,
}

/// Builds a changed-only folder tree rolled up to `max_depth` beneath drive root (`depth = 0`).
pub fn build_changed_depth_tree(
    folders: &[AggregatedFolderDelta],
    max_depth: usize,
    search_query: &str,
    expanded_paths: &HashSet<String>,
    expand_all: bool,
    sort_mode: TreeSortMode,
) -> Vec<ChangedTreeRow> {
    let depth_limit = max_depth.clamp(1, 20);
    let mut nodes: HashMap<String, TreeNodeAgg> = HashMap::new();
    for folder in folders {
        if folder.delta_bytes == 0 && folder.moved_bytes == 0 {
            continue;
        }
        let truncated = truncate_path_to_depth(&folder.path_hint, depth_limit);
        if truncated.is_empty() {
            continue;
        }
        insert_with_ancestors(&mut nodes, &truncated, folder);
    }
    let links: Vec<(String, String)> = nodes.values().filter_map(|n| n.parent.as_ref().map(|p| (p.clone(), n.path.clone()))).collect();
    for (parent, child) in links {
        if let Some(p_node) = nodes.get_mut(&parent) {
            if !p_node.children.contains(&child) {
                p_node.children.push(child);
            }
        }
    }
    let query = search_query.trim().to_ascii_lowercase();
    let mut rows = Vec::new();
    if query.is_empty() {
        let mut roots: Vec<String> = nodes.values().filter(|n| n.parent.is_none()).map(|n| n.path.clone()).collect();
        sort_keys(&mut roots, &nodes, sort_mode);
        for r in roots {
            flatten_changed_node(&r, &nodes, expanded_paths, expand_all, sort_mode, &mut rows);
            if rows.len() >= 300 {
                break;
            }
        }
    } else {
        let mut matched: Vec<String> = nodes
            .values()
            .filter(|n| n.path.to_ascii_lowercase().contains(&query))
            .map(|n| n.path.clone())
            .collect();
        sort_keys(&mut matched, &nodes, sort_mode);
        for key in matched.into_iter().take(300) {
            if let Some(n) = nodes.get(&key) {
                rows.push(ChangedTreeRow {
                    path: n.path.clone(),
                    name: n.path.clone(),
                    depth: n.depth,
                    delta_bytes: n.delta_bytes,
                    moved_bytes: n.moved_bytes,
                    is_estimated: n.is_estimated,
                    has_children: !n.children.is_empty(),
                    is_expanded: true,
                    root_cause_id: n.root_cause_id.clone(),
                });
            }
        }
    }
    rows
}

fn insert_with_ancestors(nodes: &mut HashMap<String, TreeNodeAgg>, truncated_path: &str, folder: &AggregatedFolderDelta) {
    let is_est = folder.estimate_status == EstimateStatus::Estimated;
    let mut cur = Some(truncated_path.to_string());
    while let Some(key) = cur {
        let parent = parent_key(&key);
        let depth = path_depth(&key);
        let name = key.rsplit('\\').next().unwrap_or(&key).to_string();
        let entry = nodes.entry(key.clone()).or_insert_with(|| TreeNodeAgg {
            path: key.clone(),
            parent: parent.clone(),
            name,
            depth,
            delta_bytes: 0,
            moved_bytes: 0,
            is_estimated: false,
            root_cause_id: None,
            children: Vec::new(),
        });
        entry.delta_bytes = entry.delta_bytes.saturating_add(folder.delta_bytes);
        entry.moved_bytes = entry.moved_bytes.saturating_add(folder.moved_bytes);
        if is_est {
            entry.is_estimated = true;
        }
        if entry.root_cause_id.is_none() && key == truncated_path {
            entry.root_cause_id = folder.root_cause_id.clone();
        }
        cur = parent;
    }
}

fn flatten_changed_node(
    key: &str,
    nodes: &HashMap<String, TreeNodeAgg>,
    expanded: &HashSet<String>,
    expand_all: bool,
    sort_mode: TreeSortMode,
    out: &mut Vec<ChangedTreeRow>,
) {
    if out.len() >= 300 {
        return;
    }
    let Some(node) = nodes.get(key) else { return; };
    let is_expanded = expand_all || node.depth == 0 || expanded.contains(key);
    out.push(ChangedTreeRow {
        path: node.path.clone(),
        name: node.name.clone(),
        depth: node.depth,
        delta_bytes: node.delta_bytes,
        moved_bytes: node.moved_bytes,
        is_estimated: node.is_estimated,
        has_children: !node.children.is_empty(),
        is_expanded,
        root_cause_id: node.root_cause_id.clone(),
    });
    if is_expanded && !node.children.is_empty() {
        let mut kids = node.children.clone();
        sort_keys(&mut kids, nodes, sort_mode);
        for child in kids {
            flatten_changed_node(&child, nodes, expanded, expand_all, sort_mode, out);
            if out.len() >= 300 {
                break;
            }
        }
    }
}

fn sort_keys(keys: &mut [String], nodes: &HashMap<String, TreeNodeAgg>, mode: TreeSortMode) {
    keys.sort_by(|a, b| {
        let na = &nodes[a];
        let nb = &nodes[b];
        match mode {
            TreeSortMode::Alphabetical => na.name.to_ascii_lowercase().cmp(&nb.name.to_ascii_lowercase()),
            TreeSortMode::Magnitude => nb.delta_bytes.unsigned_abs().cmp(&na.delta_bytes.unsigned_abs()).then_with(|| na.name.to_ascii_lowercase().cmp(&nb.name.to_ascii_lowercase())),
        }
    });
}

fn parent_key(path: &str) -> Option<String> {
    let idx = path.rfind('\\')?;
    if idx == 0 { None } else { Some(path[..idx].to_string()) }
}

fn path_depth(path: &str) -> usize {
    path.matches('\\').count()
}

/// Props passed into `view_drive_tree` to keep rendering concise and clippy-clean.
pub struct DriveTreeProps<'a> {
    pub drive: &'a str,
    pub report: Option<&'a IntervalReport>,
    pub max_depth: usize,
    pub search_query: &'a str,
    pub expanded_paths: &'a HashSet<String>,
    pub expand_all: bool,
    pub sort_mode: TreeSortMode,
    pub selected_path: Option<&'a str>,
    pub lang: AppLanguage,
}

/// Renders one drive's Changed-Only Depth Tree (Green `+` added / Red `-` removed).
pub fn view_drive_tree<'a>(props: DriveTreeProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let Some(rep) = props.report else {
        return text(s.label_no_changes).size(12).color(INK_MUTED).into();
    };
    let rows = build_changed_depth_tree(&rep.top_folders, props.max_depth, props.search_query, props.expanded_paths, props.expand_all, props.sort_mode);
    if rows.is_empty() {
        return text(s.label_no_changes).size(12).color(INK_MUTED).into();
    }
    let max_mag = rows.iter().map(|r| r.delta_bytes.unsigned_abs()).max().unwrap_or(1).max(1) as f64;
    let mut list = column![].spacing(4).width(Length::Fill);
    for r in rows {
        let is_selected = props.selected_path == Some(r.path.as_str());
        let indent = (r.depth.min(10) * 16) as f32;
        let ratio = ((r.delta_bytes.unsigned_abs() as f64) / max_mag).clamp(0.02, 1.0) as f32;
        let mut line = row![space::horizontal().width(Length::Fixed(indent))].spacing(6).align_y(Alignment::Center);
        if r.has_children {
            let chevron = if r.is_expanded { "v" } else { ">" };
            line = line.push(button(text(chevron).size(11).font(Font::MONOSPACE)).padding([2, 6]).style(nav_button(false)).on_press(Message::TreeToggleExpand(r.path.clone())));
        } else {
            line = line.push(space::horizontal().width(Length::Fixed(22.0)));
        }
        line = line.push(text(format!("L{}", r.depth)).size(10).font(Font::MONOSPACE).color(INK_MUTED));
        let drv = props.drive.to_string();
        let path_click = r.path.clone();
        line = line.push(
            button(text(r.name).size(12).font(Font::MONOSPACE).color(INK_PRIMARY))
                .padding([3, 7])
                .style(nav_button(is_selected))
                .on_press(Message::SelectInspectFolder { drive: drv, path: path_click }),
        );
        if r.is_estimated {
            line = line.push(container(text(s.label_est_badge).size(9).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([1, 5]).style(badge_style(ESTIMATE_AMBER)));
        }
        if r.moved_bytes != 0 && r.delta_bytes == 0 {
            line = line.push(container(text(s.label_moved_badge).size(9).font(Font::MONOSPACE).color(ACCENT_STEEL)).padding([1, 5]).style(badge_style(ACCENT_STEEL)));
        }
        let bar_col = if r.delta_bytes > 0 { ADDED_GREEN } else if r.delta_bytes < 0 { REMOVED_RED } else { INK_MUTED };
        line = line.push(space::horizontal());
        line = line.push(container(progress_bar(0.0..=1.0, ratio).girth(4)).width(Length::Fixed(72.0)));
        line = line.push(
            container(text(format_signed_bytes(r.delta_bytes)).size(12).font(Font::MONOSPACE).color(delta_color(r.delta_bytes)))
                .width(Length::Fixed(104.0))
                .padding([2, 6])
                .style(badge_style(bar_col)),
        );
        list = list.push(line);
    }
    container(list).padding(8).width(Length::Fill).style(strip_style).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacemeter_core::Frn;

    #[test]
    fn filters_unchanged_folders_rolls_up_depth_5_and_sorts_alphabetically() {
        let folders = vec![
            AggregatedFolderDelta { dir_frn: Frn(10), path_hint: r"C:\Users\dev\AppData\Local\Docker\wsl\data".to_string(), delta_bytes: 500_000_000, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: Some("wsl_docker_vhdx".to_string()) },
            AggregatedFolderDelta { dir_frn: Frn(11), path_hint: r"C:\Users\dev\AppData\Local\Temp\old".to_string(), delta_bytes: -120_000_000, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
            AggregatedFolderDelta { dir_frn: Frn(12), path_hint: r"C:\Unchanged\Folder".to_string(), delta_bytes: 0, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None },
        ];
        let rows = build_changed_depth_tree(&folders, 5, "", &HashSet::new(), true, TreeSortMode::Alphabetical);
        assert!(rows.iter().all(|r| r.depth <= 5));
        assert!(!rows.iter().any(|r| r.path.contains("Unchanged")));
        let root = rows.iter().find(|r| r.path == "C:").unwrap();
        assert_eq!(root.delta_bytes, 380_000_000);
        let docker = rows.iter().find(|r| r.path == r"C:\Users\dev\AppData\Local\Docker").unwrap();
        assert_eq!(docker.depth, 5);
        assert_eq!(docker.delta_bytes, 500_000_000);
    }
}
