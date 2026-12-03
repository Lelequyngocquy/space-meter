use crate::app::Message;
use crate::format::format_signed_bytes;
use crate::theme::{
    ACCENT_STEEL, BORDER, CANVAS_BG, ESTIMATE_AMBER, FREED_SIGNAL, GROWTH_SIGNAL, INK_MUTED, INK_PRIMARY, SURFACE,
};
use iced::mouse;
use iced::widget::canvas::{self, Frame, Geometry, Path, Stroke, Text};
use iced::{Color, Event, Font, Point, Rectangle, Renderer, Size, Theme};
use std::f32::consts::TAU;

/// Interactive visualization mode in the Power User Inspector view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartMode {
    Treemap,
    Sunburst,
}

/// Normalized folder node rendered by Treemap or Sunburst canvas layouts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartNode {
    pub path: String,
    pub parent_path: Option<String>,
    pub label: String,
    pub delta_bytes: i64,
    pub moved_bytes: i64,
    pub is_estimated: bool,
    pub depth: usize,
}

impl ChartNode {
    /// Returns positive visual weight used for proportional area/arc allocation.
    pub fn weight(&self) -> f64 {
        let mag = self.delta_bytes.unsigned_abs().max(self.moved_bytes.unsigned_abs());
        mag.max(1) as f64
    }
}

/// Computed rectangle tile in the Treemap layout.
#[derive(Debug, Clone)]
pub struct TreemapTile {
    pub path: String,
    pub label: String,
    pub delta_bytes: i64,
    pub is_estimated: bool,
    pub rect: Rectangle,
}

/// Computed radial ring slice in the Sunburst layout.
#[derive(Debug, Clone)]
pub struct SunburstSlice {
    pub path: String,
    pub label: String,
    pub delta_bytes: i64,
    pub is_estimated: bool,
    pub depth: usize,
    pub inner_r: f32,
    pub outer_r: f32,
    pub start_angle: f32,
    pub end_angle: f32,
}

/// Computes a fast, balanced binary-partition Treemap layout for immediate child nodes.
pub fn compute_treemap_rects(nodes: &[ChartNode], bounds: Rectangle) -> Vec<TreemapTile> {
    if nodes.is_empty() || bounds.width <= 4.0 || bounds.height <= 4.0 {
        return Vec::new();
    }
    let mut items: Vec<&ChartNode> = nodes.iter().filter(|n| n.depth == 0).collect();
    if items.is_empty() {
        items = nodes.iter().collect();
    }
    items.sort_by(|a, b| b.weight().total_cmp(&a.weight()).then_with(|| a.path.cmp(&b.path)));
    items.truncate(64);
    let mut out = Vec::with_capacity(items.len());
    partition_treemap(&items, bounds, &mut out);
    out
}

fn partition_treemap(items: &[&ChartNode], rect: Rectangle, out: &mut Vec<TreemapTile>) {
    if items.is_empty() || rect.width < 2.0 || rect.height < 2.0 {
        return;
    }
    if items.len() == 1 {
        let n = items[0];
        out.push(TreemapTile { path: n.path.clone(), label: n.label.clone(), delta_bytes: n.delta_bytes, is_estimated: n.is_estimated, rect });
        return;
    }
    let total: f64 = items.iter().map(|n| n.weight()).sum::<f64>().max(1.0);
    let mut acc = 0.0;
    let mut split = 1usize;
    for (idx, item) in items.iter().enumerate() {
        acc += item.weight();
        if acc >= total * 0.5 || idx + 1 == items.len() - 1 {
            split = (idx + 1).clamp(1, items.len() - 1);
            break;
        }
    }
    let left_weight: f64 = items[..split].iter().map(|n| n.weight()).sum();
    let ratio = (left_weight / total).clamp(0.05, 0.95) as f32;
    let (r1, r2) = if rect.width >= rect.height {
        let w1 = rect.width * ratio;
        (Rectangle::new(Point::new(rect.x, rect.y), Size::new(w1, rect.height)), Rectangle::new(Point::new(rect.x + w1, rect.y), Size::new(rect.width - w1, rect.height)))
    } else {
        let h1 = rect.height * ratio;
        (Rectangle::new(Point::new(rect.x, rect.y), Size::new(rect.width, h1)), Rectangle::new(Point::new(rect.x, rect.y + h1), Size::new(rect.width, rect.height - h1)))
    };
    partition_treemap(&items[..split], r1, out);
    partition_treemap(&items[split..], r2, out);
}

#[derive(Clone, Copy)]
struct SunburstGeom {
    hub_r: f32,
    ring_w: f32,
}

/// Computes up to 3 concentric rings of proportional Sunburst slices around the center hub.
pub fn compute_sunburst_arcs(nodes: &[ChartNode], max_radius: f32) -> Vec<SunburstSlice> {
    if nodes.is_empty() || max_radius <= 24.0 {
        return Vec::new();
    }
    let hub_r = max_radius * 0.24;
    let ring_w = (max_radius - hub_r) / 3.0;
    let roots: Vec<&ChartNode> = nodes.iter().filter(|n| n.depth == 0).collect();
    if roots.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    layout_sunburst_ring(&roots, nodes, 0, SunburstGeom { hub_r, ring_w }, (0.0, TAU), &mut out);
    out
}

fn layout_sunburst_ring(
    siblings: &[&ChartNode],
    all_nodes: &[ChartNode],
    depth: usize,
    geom: SunburstGeom,
    arc: (f32, f32),
    out: &mut Vec<SunburstSlice>,
) {
    let (start_a, span_a) = arc;
    if depth >= 3 || siblings.is_empty() || span_a < 0.02 {
        return;
    }
    let total: f64 = siblings.iter().map(|n| n.weight()).sum::<f64>().max(1.0);
    let inner_r = geom.hub_r + depth as f32 * geom.ring_w + 1.5;
    let outer_r = geom.hub_r + (depth as f32 + 1.0) * geom.ring_w - 1.5;
    let mut cursor = start_a;
    for node in siblings.iter().take(40) {
        let angle = ((node.weight() / total) as f32) * span_a;
        if angle >= 0.015 {
            out.push(SunburstSlice {
                path: node.path.clone(),
                label: node.label.clone(),
                delta_bytes: node.delta_bytes,
                is_estimated: node.is_estimated,
                depth,
                inner_r,
                outer_r,
                start_angle: cursor,
                end_angle: cursor + angle,
            });
            let children: Vec<&ChartNode> = all_nodes.iter().filter(|c| c.depth == depth + 1 && c.parent_path.as_deref() == Some(node.path.as_str())).collect();
            if !children.is_empty() {
                layout_sunburst_ring(&children, all_nodes, depth + 1, SunburstGeom { ..geom }, (cursor, angle), out);
            }
        }
        cursor += angle;
    }
}

/// Hit-tests a cursor position against computed Sunburst ring slices.
pub fn hit_test_sunburst(point: Point, center: Point, slices: &[SunburstSlice]) -> Option<&SunburstSlice> {
    let dx = point.x - center.x;
    let dy = point.y - center.y;
    let dist = (dx * dx + dy * dy).sqrt();
    let mut angle = dy.atan2(dx);
    if angle < 0.0 {
        angle += TAU;
    }
    slices.iter().find(|s| dist >= s.inner_r && dist <= s.outer_r && angle >= s.start_angle && angle <= s.end_angle)
}

/// Interactive Treemap / Sunburst canvas widget supporting hover tooltips and click drill-down.
pub struct DeltaChartCanvas {
    pub mode: ChartMode,
    pub nodes: Vec<ChartNode>,
    pub selected_path: Option<String>,
    pub can_drill_up: bool,
}

impl canvas::Program<Message> for DeltaChartCanvas {
    type State = ();

    fn update(&self, _state: &mut Self::State, event: &Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<Message>> {
        let Event::Mouse(mouse_event) = event else { return None; };
        match mouse_event {
            mouse::Event::CursorMoved { .. } => {
                if cursor.is_over(bounds) {
                    Some(canvas::Action::request_redraw())
                } else {
                    None
                }
            }
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let pos = cursor.position_in(bounds)?;
                match self.mode {
                    ChartMode::Treemap => {
                        let tiles = compute_treemap_rects(&self.nodes, Rectangle::new(Point::new(4.0, 4.0), Size::new((bounds.width - 8.0).max(0.0), (bounds.height - 8.0).max(0.0))));
                        let hit = tiles.into_iter().find(|t| t.rect.contains(pos))?;
                        Some(canvas::Action::publish(Message::InspectorDrillDown(Some(hit.path))).and_capture())
                    }
                    ChartMode::Sunburst => {
                        let center = Point::new(bounds.width * 0.5, bounds.height * 0.5);
                        let max_r = (bounds.width.min(bounds.height) * 0.45).max(1.0);
                        let hub_r = max_r * 0.24;
                        let dist = ((pos.x - center.x).powi(2) + (pos.y - center.y).powi(2)).sqrt();
                        if dist < hub_r && self.can_drill_up {
                            return Some(canvas::Action::publish(Message::InspectorDrillUp).and_capture());
                        }
                        let slices = compute_sunburst_arcs(&self.nodes, max_r);
                        let hit = hit_test_sunburst(pos, center, &slices)?;
                        Some(canvas::Action::publish(Message::InspectorDrillDown(Some(hit.path.clone()))).and_capture())
                    }
                }
            }
            _ => None,
        }
    }

    fn draw(&self, _state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, cursor: mouse::Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), CANVAS_BG);
        let hover_pos = cursor.position_in(bounds);
        let mut tooltip: Option<(String, i64, bool)> = None;
        match self.mode {
            ChartMode::Treemap => {
                let inner = Rectangle::new(Point::new(4.0, 4.0), Size::new((bounds.width - 8.0).max(0.0), (bounds.height - 8.0).max(0.0)));
                let tiles = compute_treemap_rects(&self.nodes, inner);
                for tile in &tiles {
                    let hovered = hover_pos.is_some_and(|p| tile.rect.contains(p));
                    let selected = self.selected_path.as_deref() == Some(tile.path.as_str());
                    let fill = tile_fill_color(tile.delta_bytes, hovered, selected);
                    let inset = Rectangle::new(Point::new(tile.rect.x + 1.5, tile.rect.y + 1.5), Size::new((tile.rect.width - 3.0).max(1.0), (tile.rect.height - 3.0).max(1.0)));
                    frame.fill_rectangle(inset.position(), inset.size(), fill);
                    let border_color = if hovered || selected { INK_PRIMARY } else if tile.is_estimated { ESTIMATE_AMBER } else { CANVAS_BG };
                    let rect_path = Path::rectangle(inset.position(), inset.size());
                    frame.stroke(&rect_path, Stroke::default().with_color(border_color).with_width(if hovered || selected { 1.8 } else { 1.0 }));
                    if inset.width >= 68.0 && inset.height >= 34.0 {
                        let max_chars = ((inset.width - 10.0) / 7.2).max(4.0) as usize;
                        let short = truncate_chars(&tile.label, max_chars);
                        frame.fill_text(Text { content: short, position: Point::new(inset.x + 6.0, inset.y + 5.0), color: INK_PRIMARY, size: iced::Pixels(11.5), ..Text::default() });
                        frame.fill_text(Text { content: format_signed_bytes(tile.delta_bytes), position: Point::new(inset.x + 6.0, inset.y + 20.0), color: Color::from_rgba(0.95, 0.97, 0.99, 0.85), size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
                    }
                    if hovered {
                        tooltip = Some((tile.path.clone(), tile.delta_bytes, tile.is_estimated));
                    }
                }
            }
            ChartMode::Sunburst => {
                let center = Point::new(bounds.width * 0.5, bounds.height * 0.5);
                let max_r = (bounds.width.min(bounds.height) * 0.45).max(1.0);
                let slices = compute_sunburst_arcs(&self.nodes, max_r);
                let hovered_path = hover_pos.and_then(|p| hit_test_sunburst(p, center, &slices)).map(|s| s.path.as_str());
                for slice in &slices {
                    let hovered = hovered_path == Some(slice.path.as_str());
                    let selected = self.selected_path.as_deref() == Some(slice.path.as_str());
                    let sector = build_annular_sector(center, slice.inner_r, slice.outer_r, slice.start_angle, slice.end_angle);
                    frame.fill(&sector, tile_fill_color(slice.delta_bytes, hovered, selected));
                    let edge = if hovered || selected { INK_PRIMARY } else if slice.is_estimated { ESTIMATE_AMBER } else { CANVAS_BG };
                    frame.stroke(&sector, Stroke::default().with_color(edge).with_width(if hovered || selected { 1.6 } else { 0.9 }));
                    if hovered {
                        tooltip = Some((slice.path.clone(), slice.delta_bytes, slice.is_estimated));
                    }
                }
                let hub_r = max_r * 0.24;
                frame.fill(&Path::circle(center, hub_r - 2.0), SURFACE);
                frame.stroke(&Path::circle(center, hub_r - 2.0), Stroke::default().with_color(BORDER).with_width(1.2));
                let hub_label = if self.can_drill_up { ".." } else { "ROOT" };
                frame.fill_text(Text { content: hub_label.to_string(), position: Point::new(center.x - 14.0, center.y - 7.0), color: INK_MUTED, size: iced::Pixels(12.0), font: Font::MONOSPACE, ..Text::default() });
            }
        }
        if let Some((path, delta, est)) = tooltip {
            let suffix = if est { " [~Est]" } else { "" };
            let tip = format!("{}  {}{}", truncate_chars(&path, 58), format_signed_bytes(delta), suffix);
            let box_w = (tip.len() as f32 * 6.8 + 18.0).min(bounds.width - 12.0);
            frame.fill_rectangle(Point::new(6.0, bounds.height - 28.0), Size::new(box_w, 22.0), Color::from_rgba(0.086, 0.118, 0.161, 0.94));
            frame.stroke(&Path::rectangle(Point::new(6.0, bounds.height - 28.0), Size::new(box_w, 22.0)), Stroke::default().with_color(ACCENT_STEEL).with_width(1.0));
            frame.fill_text(Text { content: tip, position: Point::new(12.0, bounds.height - 23.0), color: INK_PRIMARY, size: iced::Pixels(11.0), font: Font::MONOSPACE, ..Text::default() });
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, _state: &Self::State, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if cursor.is_over(bounds) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
    }
}

fn tile_fill_color(delta_bytes: i64, hovered: bool, selected: bool) -> Color {
    let base = if delta_bytes > 0 { GROWTH_SIGNAL } else if delta_bytes < 0 { FREED_SIGNAL } else { ACCENT_STEEL };
    let alpha = if hovered { 0.88 } else if selected { 0.74 } else { 0.46 };
    Color { a: alpha, ..base }
}

fn build_annular_sector(center: Point, inner_r: f32, outer_r: f32, start_a: f32, end_a: f32) -> Path {
    let steps = (((end_a - start_a) / 0.12).ceil() as usize).clamp(4, 48);
    Path::new(|b| {
        for i in 0..=steps {
            let a = start_a + (end_a - start_a) * (i as f32 / steps as f32);
            let p = Point::new(center.x + outer_r * a.cos(), center.y + outer_r * a.sin());
            if i == 0 {
                b.move_to(p);
            } else {
                b.line_to(p);
            }
        }
        for i in (0..=steps).rev() {
            let a = start_a + (end_a - start_a) * (i as f32 / steps as f32);
            b.line_to(Point::new(center.x + inner_r * a.cos(), center.y + inner_r * a.sin()));
        }
        b.close();
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars <= 3 {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_bounded_treemap_tiles_and_sunburst_hit_testing() {
        let nodes = vec![
            ChartNode { path: r"C:\A".to_string(), parent_path: None, label: "A".to_string(), delta_bytes: 300, moved_bytes: 0, is_estimated: false, depth: 0 },
            ChartNode { path: r"C:\B".to_string(), parent_path: None, label: "B".to_string(), delta_bytes: -100, moved_bytes: 0, is_estimated: true, depth: 0 },
            ChartNode { path: r"C:\A\Sub".to_string(), parent_path: Some(r"C:\A".to_string()), label: "Sub".to_string(), delta_bytes: 200, moved_bytes: 0, is_estimated: false, depth: 1 },
        ];
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(400.0, 240.0));
        let tiles = compute_treemap_rects(&nodes, bounds);
        assert_eq!(tiles.len(), 2);
        let total_area: f32 = tiles.iter().map(|t| t.rect.width * t.rect.height).sum();
        assert!((total_area - 400.0 * 240.0).abs() < 1.0);
        let slices = compute_sunburst_arcs(&nodes, 120.0);
        assert_eq!(slices.len(), 3);
        let mid_r = (slices[0].inner_r + slices[0].outer_r) * 0.5;
        let mid_a = (slices[0].start_angle + slices[0].end_angle) * 0.5;
        let probe = Point::new(200.0 + mid_r * mid_a.cos(), 120.0 + mid_r * mid_a.sin());
        let hit = hit_test_sunburst(probe, Point::new(200.0, 120.0), &slices).unwrap();
        assert_eq!(hit.path, slices[0].path);
    }
}
