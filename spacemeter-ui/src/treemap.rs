use crate::app::Message;
use crate::format::format_signed_bytes;
use crate::i18n::strings;
use crate::loading::view_panel_loading;
use crate::theme::{
    panel_style, CANVAS_BG, DELETED_CYAN, ESTIMATE_AMBER, GROWTH_RED, INK_MUTED, INK_PRIMARY, REDUCTION_GREEN,
    SELECTION_BLUE, SURFACE,
};
use crate::timeline::is_series_hidden;
use iced::border::Radius;
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Frame, Geometry, Path, Stroke, Text};
use iced::widget::{column, container, row, text};
use iced::{Alignment, Color, Element, Event, Font, Length, Point, Rectangle, Renderer, Size, Theme};
use spacemeter_core::{is_deleted_level_entry, AggregatedFolderDelta, AppLanguage, EstimateStatus, IntervalReport, LevelEntryKind};
use std::collections::{HashMap, HashSet};

/// Normalized leaf tile rendered inside `Delta Treemap (Space Change %)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreemapItem {
    pub path: String,
    pub label: String,
    pub delta_bytes: i64,
    pub is_estimated: bool,
    pub is_deleted: bool,
}

/// Positioned rectangle tile in the Delta Treemap layout.
#[derive(Debug, Clone)]
pub struct TreemapRect {
    pub path: String,
    pub label: String,
    pub delta_bytes: i64,
    pub is_estimated: bool,
    pub is_deleted: bool,
    pub rect: Rectangle,
    pub rank_ratio: f32,
}

/// Builds deduplicated single-level `TreemapItem` entries sorted by `|Delta Change|` descending.
pub fn build_treemap_items(folders: &[AggregatedFolderDelta], current_path: &str, direct_label: &str) -> Vec<TreemapItem> {
    let mut grouped: HashMap<String, (String, String, i64, bool, u64, LevelEntryKind)> = HashMap::new();
    for f in folders {
        if f.delta_bytes == 0 {
            continue;
        }
        let lower_key = f.path_hint.to_ascii_lowercase();
        let is_other_direct = f.entry_kind == LevelEntryKind::OtherDirectFiles || (f.entry_kind == LevelEntryKind::Directory && f.path_hint.eq_ignore_ascii_case(current_path));
        let kind = if is_other_direct { LevelEntryKind::OtherDirectFiles } else { f.entry_kind };
        let entry = grouped.entry(lower_key).or_insert_with(|| {
            let label = if is_other_direct { direct_label.to_string() } else { short_treemap_label(&f.path_hint) };
            (f.path_hint.clone(), label, 0, false, f.current_size_bytes, kind)
        });
        entry.2 = entry.2.saturating_add(f.delta_bytes);
        if f.estimate_status == EstimateStatus::Estimated {
            entry.3 = true;
        }
        entry.4 = entry.4.max(f.current_size_bytes);
    }
    let mut items: Vec<TreemapItem> = grouped
        .into_values()
        .filter(|(_, _, delta, _, _, _)| *delta != 0)
        .map(|(path, label, delta_bytes, is_estimated, cur_bytes, kind)| TreemapItem {
            path,
            label,
            delta_bytes,
            is_estimated,
            is_deleted: is_deleted_level_entry(cur_bytes, delta_bytes, kind),
        })
        .collect();
    items.sort_by(|a, b| b.delta_bytes.unsigned_abs().cmp(&a.delta_bytes.unsigned_abs()).then_with(|| a.path.cmp(&b.path)));
    items.truncate(28);
    items
}

/// Computes a balanced binary-partition Treemap whose tile area strictly equals `|Delta Change|`.
pub fn compute_treemap_layout(items: &[TreemapItem], bounds: Rectangle) -> Vec<TreemapRect> {
    if items.is_empty() || bounds.width <= 6.0 || bounds.height <= 6.0 {
        return Vec::new();
    }
    let max_mag = items.iter().map(|i| i.delta_bytes.unsigned_abs()).max().unwrap_or(1).max(1) as f32;
    let refs: Vec<&TreemapItem> = items.iter().collect();
    let mut out = Vec::with_capacity(items.len());
    partition_tiles(&refs, bounds, max_mag, &mut out);
    out
}

fn partition_tiles(items: &[&TreemapItem], rect: Rectangle, max_mag: f32, out: &mut Vec<TreemapRect>) {
    if items.is_empty() || rect.width < 3.0 || rect.height < 3.0 {
        return;
    }
    if items.len() == 1 {
        let it = items[0];
        let rank_ratio = (it.delta_bytes.unsigned_abs() as f32 / max_mag).clamp(0.15, 1.0);
        out.push(TreemapRect { path: it.path.clone(), label: it.label.clone(), delta_bytes: it.delta_bytes, is_estimated: it.is_estimated, is_deleted: it.is_deleted, rect, rank_ratio });
        return;
    }
    let total: f64 = items.iter().map(|i| i.delta_bytes.unsigned_abs().max(1) as f64).sum::<f64>().max(1.0);
    let mut acc = 0.0;
    let mut split = 1usize;
    for (idx, it) in items.iter().enumerate() {
        acc += it.delta_bytes.unsigned_abs().max(1) as f64;
        if acc >= total * 0.5 || idx + 1 == items.len() - 1 {
            split = (idx + 1).clamp(1, items.len() - 1);
            break;
        }
    }
    let left_w: f64 = items[..split].iter().map(|i| i.delta_bytes.unsigned_abs().max(1) as f64).sum();
    let ratio = (left_w / total).clamp(0.08, 0.92) as f32;
    let (r1, r2) = if rect.width >= rect.height {
        let w1 = rect.width * ratio;
        (Rectangle::new(Point::new(rect.x, rect.y), Size::new(w1, rect.height)), Rectangle::new(Point::new(rect.x + w1, rect.y), Size::new(rect.width - w1, rect.height)))
    } else {
        let h1 = rect.height * ratio;
        (Rectangle::new(Point::new(rect.x, rect.y), Size::new(rect.width, h1)), Rectangle::new(Point::new(rect.x, rect.y + h1), Size::new(rect.width, rect.height - h1)))
    };
    partition_tiles(&items[..split], r1, max_mag, out);
    partition_tiles(&items[split..], r2, max_mag, out);
}

fn short_treemap_label(path: &str) -> String {
    path.rsplit('\\').find(|s| !s.is_empty()).unwrap_or(path).to_string()
}

fn tile_color(delta_bytes: i64, is_deleted: bool, rank_ratio: f32, hovered: bool) -> Color {
    let boost = if hovered { 0.10 } else { 0.0 };
    if is_deleted {
        let r = (0.09 + 0.06 * rank_ratio + boost * 0.3).min(0.35);
        let g = (0.38 + 0.24 * rank_ratio + boost).min(0.76);
        let b = (0.44 + 0.26 * rank_ratio + boost).min(0.84);
        return Color::from_rgb(r, g, b);
    }
    if delta_bytes > 0 {
        let r = (0.50 + 0.45 * rank_ratio + boost).min(1.0);
        let g = (0.18 + 0.16 * rank_ratio + boost * 0.5).min(0.65);
        let b = (0.18 + 0.12 * rank_ratio + boost * 0.4).min(0.60);
        Color::from_rgb(r, g, b)
    } else {
        let r = (0.14 + 0.08 * rank_ratio + boost * 0.4).min(0.45);
        let g = (0.36 + 0.28 * rank_ratio + boost).min(0.85);
        let b = (0.20 + 0.12 * rank_ratio + boost * 0.5).min(0.55);
        Color::from_rgb(r, g, b)
    }
}

/// Interactive `Delta Treemap (Space Change %)` canvas widget matching `docs/ui.txt`.
pub struct DeltaTreemapCanvas {
    pub drive: String,
    pub items: Vec<TreemapItem>,
    pub selected_path: Option<String>,
    pub hidden_series: HashSet<String>,
}

impl DeltaTreemapCanvas {
    fn layout_tiles(&self, bounds_size: Size) -> Vec<TreemapRect> {
        compute_treemap_layout(&self.items, Rectangle::new(Point::ORIGIN, bounds_size))
    }

    fn visible_tile_at<'a>(&self, tiles: &'a [TreemapRect], pos: Point) -> Option<&'a TreemapRect> {
        tiles.iter().find(|t| !is_series_hidden(&self.hidden_series, &t.path) && t.rect.contains(pos))
    }
}

impl canvas::Program<Message> for DeltaTreemapCanvas {
    type State = ();

    fn update(&self, _state: &mut Self::State, event: &Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<Message>> {
        let Event::Mouse(mouse_event) = event else { return None; };
        match mouse_event {
            mouse::Event::CursorMoved { .. } => {
                if cursor.is_over(bounds) { Some(canvas::Action::request_redraw()) } else { None }
            }
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let pos = cursor.position_in(bounds)?;
                let tiles = self.layout_tiles(bounds.size());
                let hit = self.visible_tile_at(&tiles, pos)?;
                Some(canvas::Action::publish(Message::SelectInspectFolder { drive: self.drive.clone(), path: hit.path.clone() }).and_capture())
            }
            _ => None,
        }
    }

    fn draw(&self, _state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, cursor: mouse::Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), SURFACE);
        let hover_pos = cursor.position_in(bounds);
        let tiles = self.layout_tiles(bounds.size());
        let mut tooltip: Option<(String, i64)> = None;
        for tile in &tiles {
            if is_series_hidden(&self.hidden_series, &tile.path) {
                continue;
            }
            let inset = Rectangle::new(Point::new(tile.rect.x + 2.0, tile.rect.y + 2.0), Size::new((tile.rect.width - 4.0).max(1.0), (tile.rect.height - 4.0).max(1.0)));
            let hovered = hover_pos.is_some_and(|p| inset.contains(p));
            let selected = self.selected_path.as_deref() == Some(tile.path.as_str());
            let shape = Path::rounded_rectangle(inset.position(), inset.size(), Radius::from(5.0));
            frame.fill(&shape, tile_color(tile.delta_bytes, tile.is_deleted, tile.rank_ratio, hovered));
            let border_col = if selected { SELECTION_BLUE } else if hovered { INK_PRIMARY } else if tile.is_estimated { ESTIMATE_AMBER } else { CANVAS_BG };
            frame.stroke(&shape, Stroke::default().with_color(border_col).with_width(if selected || hovered { 2.0 } else { 1.0 }));
            if inset.width >= 78.0 && inset.height >= 44.0 {
                let max_chars = ((inset.width - 12.0) / 6.8).max(5.0) as usize;
                let line1 = truncate_label(&tile.label, max_chars);
                let line2 = format!("({})", format_signed_bytes(tile.delta_bytes));
                let est_w1 = line1.chars().count() as f32 * 6.4;
                let est_w2 = line2.chars().count() as f32 * 6.4;
                let cx = inset.x + inset.width * 0.5;
                let cy = inset.y + inset.height * 0.5;
                frame.fill_text(Text { content: line1, position: Point::new((cx - est_w1 * 0.5).max(inset.x + 6.0), cy - 14.0), color: INK_PRIMARY, size: iced::Pixels(12.0), ..Text::default() });
                frame.fill_text(Text { content: line2, position: Point::new((cx - est_w2 * 0.5).max(inset.x + 6.0), cy + 3.0), color: Color::from_rgba(0.95, 0.97, 0.99, 0.90), size: iced::Pixels(11.5), font: Font::MONOSPACE, ..Text::default() });
            }
            if hovered {
                tooltip = Some((tile.path.clone(), tile.delta_bytes));
            }
        }
        if let Some((path, delta)) = tooltip {
            let tip = format!("{}  ({})", truncate_label(&path, 52), format_signed_bytes(delta));
            let tw = (tip.chars().count() as f32 * 6.6 + 16.0).min(bounds.width - 10.0);
            let pill = Path::rounded_rectangle(Point::new(5.0, bounds.height - 26.0), Size::new(tw, 21.0), Radius::from(5.0));
            frame.fill(&pill, Color::from_rgba(0.051, 0.067, 0.090, 0.94));
            frame.stroke(&pill, Stroke::default().with_color(SELECTION_BLUE).with_width(1.0));
            frame.fill_text(Text { content: tip, position: Point::new(12.0, bounds.height - 22.0), color: INK_PRIMARY, size: iced::Pixels(11.0), font: Font::MONOSPACE, ..Text::default() });
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, _state: &Self::State, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        let Some(pos) = cursor.position_in(bounds) else { return mouse::Interaction::default(); };
        let tiles = self.layout_tiles(bounds.size());
        if self.visible_tile_at(&tiles, pos).is_some() { mouse::Interaction::Pointer } else { mouse::Interaction::default() }
    }
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars || max_chars <= 3 {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars - 3).collect();
        out.push_str("...");
        out
    }
}

/// Props passed into `view_delta_treemap_panel` for clean single-level rendering.
pub struct DeltaTreemapProps<'a> {
    pub drive: &'a str,
    pub current_path: &'a str,
    pub report: Option<&'a IntervalReport>,
    pub is_single_point: bool,
    pub is_loading: bool,
    pub loading_phase: f32,
    pub selected_path: Option<&'a str>,
    pub hidden_series: &'a HashSet<String>,
    pub lang: AppLanguage,
}

/// Renders the right-side `Delta Treemap (Space Change %)` panel scoped strictly to the active level.
pub fn view_delta_treemap_panel<'a>(props: DeltaTreemapProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let title = text(s.treemap_panel_title).size(15).color(INK_PRIMARY);
    let items = if props.is_single_point {
        Vec::new()
    } else {
        props.report.map(|r| build_treemap_items(&r.top_folders, props.current_path, s.label_direct_files)).unwrap_or_default()
    };
    let body: Element<'a, Message> = if props.is_single_point {
        container(text(s.fallback_single_point_hint).size(12).color(INK_MUTED)).padding(12).center_x(Length::Fill).center_y(Length::Fill).into()
    } else if props.is_loading && props.report.is_none() {
        view_panel_loading(s.loading_data, props.loading_phase)
    } else if items.is_empty() {
        container(text(s.label_no_changes).size(12).color(INK_MUTED)).center_x(Length::Fill).center_y(Length::Fill).into()
    } else {
        Canvas::new(DeltaTreemapCanvas {
            drive: props.drive.to_string(),
            items,
            selected_path: props.selected_path.map(ToString::to_string),
            hidden_series: props.hidden_series.clone(),
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    };
    let legend = container(
        row![
            text(s.treemap_legend_red).size(11).color(GROWTH_RED),
            text("|").size(11).color(INK_MUTED),
            text(s.treemap_legend_green).size(11).color(REDUCTION_GREEN),
            text("|").size(11).color(INK_MUTED),
            text(s.treemap_legend_deleted).size(11).color(DELETED_CYAN),
            text("|").size(11).color(INK_MUTED),
            text(s.treemap_legend_area).size(11).color(INK_MUTED),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .center_x(Length::Fill);
    container(column![title, body, legend].spacing(8).width(Length::Fill).height(Length::Fill))
        .padding(12)
        .width(Length::FillPortion(47))
        .height(Length::Fill)
        .style(panel_style)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacemeter_core::Frn;

    #[test]
    fn computes_treemap_area_proportional_to_absolute_delta() {
        let folders = vec![
            AggregatedFolderDelta { dir_frn: Frn(1), path_hint: r"C:\Docker\wsl".to_string(), delta_bytes: 8_100_000_000, moved_bytes: 0, current_size_bytes: 32_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::Directory },
            AggregatedFolderDelta { dir_frn: Frn(2), path_hint: r"C:\Windows\SoftwareDistribution".to_string(), delta_bytes: -1_900_000_000, moved_bytes: 0, current_size_bytes: 3_200_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::Directory },
            AggregatedFolderDelta { dir_frn: Frn(9), path_hint: r"C:\pagefile.sys".to_string(), delta_bytes: 500_000_000, moved_bytes: 0, current_size_bytes: 4_000_000_000, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::DirectFile },
            AggregatedFolderDelta { dir_frn: Frn(10), path_hint: r"C:\old_vid.mp4".to_string(), delta_bytes: -300_000_000, moved_bytes: 0, current_size_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None, entry_kind: LevelEntryKind::DirectFile },
        ];
        let items = build_treemap_items(&folders, r"C:\", "[Other direct files]");
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].label, "wsl");
        assert!(items.iter().any(|it| it.label == "pagefile.sys" && !it.is_deleted));
        assert!(items.iter().any(|it| it.label == "old_vid.mp4" && it.is_deleted));
        let areas = items.iter().take(2).cloned().collect::<Vec<_>>();
        let rects = compute_treemap_layout(&areas, Rectangle::new(Point::ORIGIN, Size::new(500.0, 300.0)));
        assert_eq!(rects.len(), 2);
        let a0 = rects[0].rect.width * rects[0].rect.height;
        let a1 = rects[1].rect.width * rects[1].rect.height;
        assert!((a0 + a1 - 150_000.0).abs() < 1.0);
        assert!(a0 > a1 * 3.5);
        let canvas = DeltaTreemapCanvas {
            drive: "C:".to_string(),
            items: areas,
            selected_path: None,
            hidden_series: HashSet::from([r"C:\Docker\wsl".to_string()]),
        };
        let preserved = canvas.layout_tiles(Size::new(500.0, 300.0));
        assert_eq!(preserved.len(), 2);
        assert_eq!(preserved[1].rect, rects[1].rect);
        let pt_in_hidden = Point::new(rects[0].rect.x + 5.0, rects[0].rect.y + 5.0);
        let pt_in_visible = Point::new(rects[1].rect.x + 5.0, rects[1].rect.y + 5.0);
        assert!(canvas.visible_tile_at(&preserved, pt_in_hidden).is_none());
        assert_eq!(canvas.visible_tile_at(&preserved, pt_in_visible).unwrap().path, r"C:\Windows\SoftwareDistribution");
    }
}
