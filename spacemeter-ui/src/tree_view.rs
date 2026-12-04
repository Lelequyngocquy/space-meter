use crate::app::Message;
use crate::format::{format_bytes, format_signed_bytes};
use crate::i18n::strings;
use crate::loading::view_panel_loading;
use crate::theme::{
    badge_style, delta_color, divider_style, nav_button, panel_style, slate_input, tag_pill_style, tree_row_button,
    BORDER, ESTIMATE_AMBER, FOLDER_GOLD, INK_MUTED, INK_PRIMARY, SELECTION_BLUE,
};
use iced::border::Radius;
use iced::widget::{button, column, container, row, scrollable, space, text, text_input};
use iced::{Alignment, Background, Border, Color, Element, Font, Length, Shadow};
use spacemeter_core::{
    truncate_path_to_depth, AggregatedFolderDelta, AppLanguage, EstimateStatus, IntervalReport, RootCauseMatcher,
};
use std::collections::{HashMap, HashSet};

/// Ordering mode for siblings in Delta Tree Explorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeSortMode {
    Magnitude,
    Alphabetical,
}

/// Flattened visible folder row rendered in the 4-column `Delta Tree Explorer` grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedTreeRow {
    pub path: String,
    pub display_name: String,
    pub depth: usize,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub total_size_bytes: u64,
    pub is_estimated: bool,
    pub has_children: bool,
    pub is_expanded: bool,
    pub root_cause_tag: Option<String>,
}

struct TreeNodeAgg {
    path: String,
    parent: Option<String>,
    name: String,
    depth: usize,
    delta_bytes: i64,
    moved_bytes: i64,
    total_size_bytes: u64,
    is_estimated: bool,
    root_cause_id: Option<String>,
    children: Vec<String>,
}

/// Configuration bundle passed into `build_changed_depth_tree`.
pub struct TreeBuildConfig<'a> {
    pub max_depth: usize,
    pub search_query: &'a str,
    pub expanded_paths: &'a HashSet<String>,
    pub expand_all: bool,
    pub sort_mode: TreeSortMode,
    pub matcher: &'a RootCauseMatcher,
    pub lang: AppLanguage,
}

/// Builds a changed-only hierarchical folder tree rolled up to `max_depth` with resolved Root-Cause tags.
pub fn build_changed_depth_tree(folders: &[AggregatedFolderDelta], cfg: &TreeBuildConfig<'_>) -> Vec<ChangedTreeRow> {
    let depth_limit = cfg.max_depth.clamp(1, 20);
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
    let query = cfg.search_query.trim().to_ascii_lowercase();
    let mut rows = Vec::new();
    if query.is_empty() {
        let mut roots: Vec<String> = nodes.values().filter(|n| n.parent.is_none()).map(|n| n.path.clone()).collect();
        sort_keys(&mut roots, &nodes, cfg.sort_mode);
        for r in roots {
            flatten_changed_node(&r, &nodes, cfg, &mut rows);
            if rows.len() >= 250 {
                break;
            }
        }
    } else {
        let mut matched: Vec<String> = nodes.values().filter(|n| n.path.to_ascii_lowercase().contains(&query)).map(|n| n.path.clone()).collect();
        sort_keys(&mut matched, &nodes, cfg.sort_mode);
        for key in matched.into_iter().take(250) {
            if let Some(n) = nodes.get(&key) {
                rows.push(ChangedTreeRow {
                    path: n.path.clone(),
                    display_name: n.path.clone(),
                    depth: n.depth,
                    delta_bytes: n.delta_bytes,
                    moved_bytes: n.moved_bytes,
                    total_size_bytes: n.total_size_bytes,
                    is_estimated: n.is_estimated,
                    has_children: !n.children.is_empty(),
                    is_expanded: true,
                    root_cause_tag: resolve_tag(n, cfg.matcher, cfg.lang),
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
        let depth = key.matches('\\').count();
        let name = key.rsplit('\\').next().unwrap_or(&key).to_string();
        let entry = nodes.entry(key.clone()).or_insert_with(|| TreeNodeAgg {
            path: key.clone(),
            parent: parent.clone(),
            name,
            depth,
            delta_bytes: 0,
            moved_bytes: 0,
            total_size_bytes: 0,
            is_estimated: false,
            root_cause_id: None,
            children: Vec::new(),
        });
        entry.delta_bytes = entry.delta_bytes.saturating_add(folder.delta_bytes);
        entry.moved_bytes = entry.moved_bytes.saturating_add(folder.moved_bytes);
        entry.total_size_bytes = entry.total_size_bytes.saturating_add(folder.current_size_bytes);
        if is_est {
            entry.is_estimated = true;
        }
        if entry.root_cause_id.is_none() && key == truncated_path {
            entry.root_cause_id = folder.root_cause_id.clone();
        }
        cur = parent;
    }
}

fn flatten_changed_node(key: &str, nodes: &HashMap<String, TreeNodeAgg>, cfg: &TreeBuildConfig<'_>, out: &mut Vec<ChangedTreeRow>) {
    if out.len() >= 250 {
        return;
    }
    let Some(node) = nodes.get(key) else { return; };
    let is_expanded = cfg.expand_all || node.depth <= 1 || cfg.expanded_paths.contains(key);
    let display_name = if node.depth <= 1 { node.path.clone() } else { format!("\\{}", node.name) };
    out.push(ChangedTreeRow {
        path: node.path.clone(),
        display_name,
        depth: node.depth,
        delta_bytes: node.delta_bytes,
        moved_bytes: node.moved_bytes,
        total_size_bytes: node.total_size_bytes,
        is_estimated: node.is_estimated,
        has_children: !node.children.is_empty(),
        is_expanded,
        root_cause_tag: resolve_tag(node, cfg.matcher, cfg.lang),
    });
    if is_expanded && !node.children.is_empty() {
        let mut kids = node.children.clone();
        sort_keys(&mut kids, nodes, cfg.sort_mode);
        for child in kids {
            flatten_changed_node(&child, nodes, cfg, out);
            if out.len() >= 250 {
                break;
            }
        }
    }
}

fn resolve_tag(node: &TreeNodeAgg, matcher: &RootCauseMatcher, lang: AppLanguage) -> Option<String> {
    let rule = node
        .root_cause_id
        .as_deref()
        .and_then(|id| matcher.rule_by_id(id))
        .or_else(|| matcher.match_path(&node.path));
    if let Some(r) = rule {
        let raw = if lang == AppLanguage::Vi { &r.title_vi } else { &r.title_en };
        return Some(short_tag(raw));
    }
    if node.delta_bytes < 0 && node.children.is_empty() {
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

/// Compact fixed height (`275 px`) for both lower Delta panels so the Hero Multi-Line Chart fits cleanly.
pub const COMPACT_DELTA_PANEL_HEIGHT: f32 = 275.0;

/// Props passed into `view_delta_tree_panel` for the left-side `Delta Tree Explorer` card.
pub struct DeltaTreeProps<'a> {
    pub drive: &'a str,
    pub report: Option<&'a IntervalReport>,
    pub is_single_point: bool,
    pub is_loading: bool,
    pub loading_phase: f32,
    pub max_depth: usize,
    pub search_query: &'a str,
    pub expanded_paths: &'a HashSet<String>,
    pub expand_all: bool,
    pub sort_mode: TreeSortMode,
    pub selected_path: Option<&'a str>,
    pub matcher: &'a RootCauseMatcher,
    pub lang: AppLanguage,
}

/// Renders the left-side 4-column `Delta Tree Explorer` panel matching `docs/ui.txt`.
pub fn view_delta_tree_panel<'a>(props: DeltaTreeProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let header_bar = row![
        text(s.tree_panel_title).size(15).color(INK_PRIMARY),
        space::horizontal(),
        button(text("L5").size(10).font(Font::MONOSPACE)).padding([2, 6]).style(nav_button(props.max_depth == 5)).on_press(Message::SetMaxDepth(5)),
        button(text("L10").size(10).font(Font::MONOSPACE)).padding([2, 6]).style(nav_button(props.max_depth == 10)).on_press(Message::SetMaxDepth(10)),
        text_input(s.inspector_search_placeholder, props.search_query)
            .on_input(Message::SearchQueryChanged)
            .padding([3, 8])
            .size(11)
            .width(Length::Fixed(140.0))
            .style(slate_input),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    let col_headers = row![
        text(s.tree_col_folder).size(11).color(INK_MUTED).width(Length::FillPortion(5)),
        text(s.tree_col_delta).size(11).color(INK_MUTED).width(Length::Fixed(148.0)),
        text(s.tree_col_total_size).size(11).color(INK_MUTED).width(Length::Fixed(112.0)),
        text(s.tree_col_root_cause).size(11).color(INK_MUTED).width(Length::Fixed(142.0)),
    ]
    .spacing(8)
    .padding([4, 6]);
    let sep = container(space::horizontal()).height(Length::Fixed(1.0)).width(Length::Fill).style(divider_style);
    if props.is_single_point {
        let hint = container(text(s.fallback_single_point_hint).size(12).color(INK_MUTED)).padding(12).center_x(Length::Fill).center_y(Length::Fill);
        return container(column![header_bar, col_headers, sep, hint].spacing(8).width(Length::Fill).height(Length::Fill))
            .padding(14)
            .width(Length::FillPortion(53))
            .height(Length::Fixed(COMPACT_DELTA_PANEL_HEIGHT))
            .style(panel_style)
            .into();
    }
    let Some(rep) = props.report else {
        let placeholder: Element<'a, Message> = if props.is_loading {
            view_panel_loading(s.loading_data, props.loading_phase)
        } else {
            container(text(s.label_no_changes).size(12).color(INK_MUTED)).center_x(Length::Fill).center_y(Length::Fill).into()
        };
        return container(column![header_bar, col_headers, sep, placeholder].spacing(8).width(Length::Fill).height(Length::Fill))
            .padding(14)
            .width(Length::FillPortion(53))
            .height(Length::Fixed(COMPACT_DELTA_PANEL_HEIGHT))
            .style(panel_style)
            .into();
    };
    let rows = build_changed_depth_tree(
        &rep.top_folders,
        &TreeBuildConfig {
            max_depth: props.max_depth,
            search_query: props.search_query,
            expanded_paths: props.expanded_paths,
            expand_all: props.expand_all,
            sort_mode: props.sort_mode,
            matcher: props.matcher,
            lang: props.lang,
        },
    );
    let mut body = column![].spacing(3).width(Length::Fill);
    if rows.is_empty() {
        body = body.push(container(text(s.label_no_changes).size(12).color(INK_MUTED)).padding(12));
    } else {
        let max_delta = rows.iter().map(|r| r.delta_bytes.unsigned_abs()).max().unwrap_or(1).max(1) as f32;
        let max_total = rows.iter().map(|r| r.total_size_bytes).max().unwrap_or(1).max(1) as f32;
        for r in rows {
            let is_selected = props.selected_path == Some(r.path.as_str());
            let indent = (r.depth.min(8) * 14) as f32;
            let delta_frac = (r.delta_bytes.unsigned_abs() as f32 / max_delta).clamp(0.08, 1.0);
            let total_frac = (r.total_size_bytes as f32 / max_total).clamp(0.08, 1.0);
            let chevron: Element<'a, Message> = if r.has_children {
                button(text(if r.is_expanded { "v" } else { ">" }).size(10).font(Font::MONOSPACE).color(INK_MUTED))
                    .padding([1, 4])
                    .style(tree_row_button(false))
                    .on_press(Message::TreeToggleExpand(r.path.clone()))
                    .into()
            } else {
                space::horizontal().width(Length::Fixed(16.0)).into()
            };
            let folder_glyph = container(space::horizontal().width(Length::Fixed(10.0)).height(Length::Fixed(8.0))).style(folder_chip_style);
            let path_cell = row![
                space::horizontal().width(Length::Fixed(indent)),
                chevron,
                folder_glyph,
                text(r.display_name).size(12).color(INK_PRIMARY),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::FillPortion(5));
            let d_col = delta_color(r.delta_bytes);
            let delta_cell = row![
                text(format_signed_bytes(r.delta_bytes)).size(12).font(Font::MONOSPACE).color(d_col).width(Length::Fixed(78.0)),
                mini_pill_bar(delta_frac, d_col, 52.0),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::Fixed(148.0));
            let total_label = if r.total_size_bytes > 0 { format_bytes(r.total_size_bytes) } else { "-".to_string() };
            let size_cell = row![
                text(total_label).size(12).font(Font::MONOSPACE).color(INK_PRIMARY).width(Length::Fixed(64.0)),
                mini_pill_bar(total_frac, Color::from_rgb(0.498, 0.545, 0.600), 34.0),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::Fixed(112.0));
            let tag_cell: Element<'a, Message> = if r.is_estimated {
                container(text(s.label_est_badge).size(10).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([2, 7]).style(badge_style(ESTIMATE_AMBER)).into()
            } else if r.moved_bytes != 0 && r.delta_bytes == 0 {
                container(text(s.label_moved_badge).size(10).font(Font::MONOSPACE).color(SELECTION_BLUE)).padding([2, 7]).style(badge_style(SELECTION_BLUE)).into()
            } else if let Some(tag) = r.root_cause_tag {
                container(text(tag).size(10).color(INK_PRIMARY)).padding([2, 7]).style(tag_pill_style).into()
            } else {
                space::horizontal().into()
            };
            let row_content = row![path_cell, delta_cell, size_cell, container(tag_cell).width(Length::Fixed(142.0))]
                .spacing(8)
                .align_y(Alignment::Center)
                .width(Length::Fill);
            let drv = props.drive.to_string();
            let path_click = r.path.clone();
            body = body.push(
                button(row_content)
                    .padding([5, 6])
                    .width(Length::Fill)
                    .style(tree_row_button(is_selected))
                    .on_press(Message::SelectInspectFolder { drive: drv, path: path_click }),
            );
        }
    }
    let content = column![header_bar, col_headers, sep, scrollable(body).height(Length::Fill)].spacing(6).width(Length::Fill).height(Length::Fill);
    container(content).padding(14).width(Length::FillPortion(53)).height(Length::Fixed(COMPACT_DELTA_PANEL_HEIGHT)).style(panel_style).into()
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

#[cfg(test)]
mod tests {
    use super::*;
    use spacemeter_core::Frn;

    #[test]
    fn builds_4_column_changed_tree_with_sizes_tags_and_depth_rollup() {
        let folders = vec![
            AggregatedFolderDelta { dir_frn: Frn(10), path_hint: r"C:\Users\dev\AppData\Local\Docker\wsl\data".to_string(), delta_bytes: 500_000_000, moved_bytes: 0, current_size_bytes: 32_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("wsl_docker_vhdx".to_string()) },
            AggregatedFolderDelta { dir_frn: Frn(11), path_hint: r"C:\Windows\SoftwareDistribution\Download".to_string(), delta_bytes: -120_000_000, moved_bytes: 0, current_size_bytes: 3_200_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: Some("windows_update".to_string()) },
            AggregatedFolderDelta { dir_frn: Frn(12), path_hint: r"C:\Unchanged\Folder".to_string(), delta_bytes: 0, moved_bytes: 0, current_size_bytes: 1_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None },
        ];
        let matcher = RootCauseMatcher::builtin();
        let rows = build_changed_depth_tree(
            &folders,
            &TreeBuildConfig {
                max_depth: 5,
                search_query: "",
                expanded_paths: &HashSet::new(),
                expand_all: true,
                sort_mode: TreeSortMode::Magnitude,
                matcher: &matcher,
                lang: AppLanguage::En,
            },
        );
        assert!(rows.iter().all(|r| r.depth <= 5));
        assert!(!rows.iter().any(|r| r.path.contains("Unchanged")));
        let docker = rows.iter().find(|r| r.path == r"C:\Users\dev\AppData\Local\Docker").unwrap();
        assert_eq!(docker.total_size_bytes, 32_000_000_000);
        assert!(docker.root_cause_tag.as_deref().unwrap().contains("WSL2"));
    }
}
