use crate::app::Message;
use crate::format::{format_bytes, format_clock_hm, format_duration_human, format_short_datetime, format_signed_bytes};
use crate::i18n::strings;
use crate::loading::view_panel_loading;
use crate::theme::{
    amber_banner_style, amber_button, badge_style, nav_button, panel_style, series_color, BORDER, CANVAS_BG,
    ESTIMATE_AMBER, INK_MUTED, INK_PRIMARY, SELECTION_BLUE, SURFACE, SURFACE_ELEVATED,
};
use iced::border::Radius;
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Frame, Geometry, LineJoin, Path, Stroke, Text};
use iced::widget::{button, column, container, row, scrollable, space, text};
use iced::{Alignment, Background, Border, Color, Element, Event, Font, Length, Point, Rectangle, Renderer, Shadow, Size, Theme};
use spacemeter_core::{build_grid_timestamps, AppLanguage, FolderSeriesDto, FolderSeriesReport, QueryRange};
use std::collections::HashSet;
use std::fmt;

const PAD_LEFT: f32 = 68.0;
const PAD_RIGHT: f32 = 18.0;
const PAD_TOP: f32 = 28.0;
const PAD_BOTTOM: f32 = 26.0;
const KIB_F64: f64 = 1024.0;
const MIB_F64: f64 = 1_048_576.0;
const GIB_F64: f64 = 1_073_741_824.0;
const TIB_F64: f64 = 1_099_511_627_776.0;
const DEFAULT_EMPTY_CEILING_BYTES: u64 = 10 * 1_048_576;
const NICE_HEADROOM_STEPS: [f64; 27] = [
    1.0, 1.05, 1.1, 1.2, 1.25, 1.4, 1.5, 1.6, 1.8, 2.0, 2.2, 2.5, 2.8, 3.0, 3.5, 4.0, 4.5, 5.0, 5.5, 6.0, 6.5, 7.0,
    7.5, 8.0, 8.5, 9.0, 10.0,
];

/// Fixed canvas height yielding a spacious `~350 px` Hero Multi-Line Storage Chart card.
pub const HERO_CANVAS_HEIGHT: f32 = 290.0;

/// Predefined quick-select intervals defining the Hero chart span and discrete X-axis grid density.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelinePreset {
    Last15m,
    Last1h,
    Last24h,
    Last7d,
    Custom,
}

impl TimelinePreset {
    /// All presets shown inside the Fluent `Quick preset` dropdown.
    pub const ALL: [Self; 5] = [Self::Last15m, Self::Last1h, Self::Last24h, Self::Last7d, Self::Custom];

    /// Returns the number of discrete segments (`N - 1`) across the Line Chart X-axis.
    pub const fn segment_count(self) -> usize {
        match self {
            Self::Last15m => 15,
            Self::Last1h => 12,
            Self::Last24h | Self::Custom => 24,
            Self::Last7d => 28,
        }
    }

    /// Returns the number of discrete time marks (`N = segment_count + 1`) on the Line Chart X-axis.
    pub const fn point_count(self) -> usize {
        self.segment_count() + 1
    }

    /// Returns the full `[start_ts, end_ts]` window plotted across the Hero Line Chart.
    pub fn chart_range(self, now_ts: i64) -> QueryRange {
        let secs = match self {
            Self::Last15m => 15 * 60,
            Self::Last1h => 3600,
            Self::Last24h | Self::Custom => 24 * 3600,
            Self::Last7d => 7 * 24 * 3600,
        };
        QueryRange { start_ts: now_ts - secs, end_ts: now_ts }
    }
}

impl fmt::Display for TimelinePreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Last15m => f.write_str("Last 15m"),
            Self::Last1h => f.write_str("Last 1h"),
            Self::Last24h => f.write_str("Last 24h"),
            Self::Last7d => f.write_str("Last 7d"),
            Self::Custom => f.write_str("Custom Range"),
        }
    }
}

/// Non-negative vertical axis scaling mode for the Multi-Line Storage Chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YScaleMode {
    Linear,
    Log,
}

/// Ordered discrete X-axis selection interval `(x1 -> x2)` snapped to grid marks `0..N`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexSelection {
    pub x1: usize,
    pub x2: usize,
}

impl IndexSelection {
    /// Normalizes two mark indices into an ordered `(x1 <= x2)` selection clamped to `0..point_count`.
    pub fn new(a: usize, b: usize, point_count: usize) -> Self {
        let max_idx = point_count.saturating_sub(1);
        let lo = a.min(b).min(max_idx);
        let hi = a.max(b).min(max_idx);
        Self { x1: lo, x2: hi }
    }

    /// Returns the default full-chart selection `(0 -> N - 1)` from start to end of the Line Chart.
    pub const fn full(point_count: usize) -> Self {
        Self { x1: 0, x2: point_count.saturating_sub(1) }
    }

    /// Returns true when only a single time slice is selected (`x1 == x2`, zero delta fallback).
    pub const fn is_single_point(self) -> bool {
        self.x1 == self.x2
    }
}

/// Maps discrete grid index `idx` in `0..point_count` to horizontal plot offset in `[0.0, plot_w]`.
pub fn index_to_x(idx: usize, point_count: usize, plot_w: f32) -> f32 {
    if point_count <= 1 || plot_w <= 0.0 {
        return 0.0;
    }
    let clamped = idx.min(point_count - 1);
    (clamped as f32 / (point_count - 1) as f32) * plot_w
}

/// Snaps a horizontal plot coordinate in `[0.0, plot_w]` to the nearest discrete grid index `0..point_count`.
pub fn x_to_nearest_index(x_in_plot: f32, point_count: usize, plot_w: f32) -> usize {
    if point_count <= 1 || plot_w <= 0.0 {
        return 0;
    }
    let frac = (x_in_plot / plot_w).clamp(0.0, 1.0);
    (frac * (point_count - 1) as f32).round() as usize
}

/// Computes a balanced dynamic Y-axis ceiling (~10–15% nice-step headroom above peak visible size).
pub fn compute_positive_y_ceiling<'a>(
    series: impl IntoIterator<Item = &'a FolderSeriesDto>,
    hidden: &HashSet<String>,
) -> u64 {
    let mut max_bytes = 0u64;
    for item in series {
        if hidden.contains(&item.path) {
            continue;
        }
        if let Some(&line_max) = item.point_sizes.iter().max() {
            max_bytes = max_bytes.max(line_max);
        }
    }
    if max_bytes == 0 {
        return DEFAULT_EMPTY_CEILING_BYTES;
    }
    let raw = max_bytes as f64;
    let unit = if raw >= TIB_F64 {
        TIB_F64
    } else if raw >= GIB_F64 {
        GIB_F64
    } else if raw >= MIB_F64 {
        MIB_F64
    } else if raw >= KIB_F64 {
        KIB_F64
    } else {
        1.0
    };
    let min_in_unit = if unit == 1.0 { 64.0 } else { 0.1 };
    let target = ((raw / unit) * 1.10).max(min_in_unit);
    let decade = 10f64.powf(target.log10().floor());
    let mantissa = target / decade;
    let nice = NICE_HEADROOM_STEPS.iter().copied().find(|&s| s >= mantissa - 1e-9).unwrap_or(10.0);
    let snapped = (nice * decade * unit).ceil() as u64;
    snapped.max(max_bytes.saturating_add(1))
}

fn format_zero_for_ceiling(ceiling_bytes: u64) -> &'static str {
    let val = ceiling_bytes as f64;
    if val >= TIB_F64 {
        "0 TB"
    } else if val >= GIB_F64 {
        "0 GB"
    } else if val >= MIB_F64 {
        "0 MB"
    } else if val >= KIB_F64 {
        "0 KB"
    } else {
        "0 B"
    }
}

/// Maps a non-negative byte size in `[0, ceiling_bytes]` to normalized height in `[0.0, 1.0]`.
pub fn y_value_to_norm(bytes: u64, ceiling_bytes: u64, scale: YScaleMode) -> f32 {
    let ceil = ceiling_bytes.max(1) as f64;
    let val = (bytes as f64).clamp(0.0, ceil);
    match scale {
        YScaleMode::Linear => (val / ceil) as f32,
        YScaleMode::Log => {
            let num = (val / MIB_F64).ln_1p();
            let den = (ceil / MIB_F64).ln_1p().max(1e-6);
            (num / den).clamp(0.0, 1.0) as f32
        }
    }
}

/// Inverse mapping from normalized height `[0.0, 1.0]` back to byte magnitude for Y-axis grid labels.
pub fn norm_to_y_value(frac: f64, ceiling_bytes: u64, scale: YScaleMode) -> u64 {
    let f = frac.clamp(0.0, 1.0);
    let ceil = ceiling_bytes.max(1) as f64;
    match scale {
        YScaleMode::Linear => (f * ceil).round() as u64,
        YScaleMode::Log => {
            let den = (ceil / MIB_F64).ln_1p();
            ((f * den).exp_m1() * MIB_F64).round().clamp(0.0, ceil) as u64
        }
    }
}

/// Computes the net delta `SUM(Size[x2] - Size[x1])` across visible series (`0` when `x1 == x2`).
pub fn selection_net_delta(series: &[FolderSeriesDto], hidden: &HashSet<String>, sel: IndexSelection) -> i64 {
    if sel.is_single_point() {
        return 0;
    }
    let mut total = 0i64;
    for item in series {
        if hidden.contains(&item.path) || item.point_sizes.len() <= sel.x2 {
            continue;
        }
        let d = (item.point_sizes[sel.x2] as i128) - (item.point_sizes[sel.x1] as i128);
        total = total.saturating_add(d.clamp(i64::MIN as i128, i64::MAX as i128) as i64);
    }
    total
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragKind {
    LeftHandle,
    RightHandle,
    PanInterval { anchor_idx: usize, orig_x1: usize, span: usize },
    NewInterval { anchor_idx: usize },
}

#[derive(Debug, Default)]
pub struct TimelineInteraction {
    drag: Option<DragKind>,
    preview: Option<IndexSelection>,
}

/// Hero Multi-Line Folder Storage Chart (`0 -> max + 1 GB`) with transparent `(x1 -> x2)` selection frame.
pub struct MultiLineStorageChart {
    pub point_timestamps: Vec<i64>,
    pub series: Vec<FolderSeriesDto>,
    pub hidden_series: HashSet<String>,
    pub selection: IndexSelection,
    pub scale_mode: YScaleMode,
    pub lang: AppLanguage,
}

impl canvas::Program<Message> for MultiLineStorageChart {
    type State = TimelineInteraction;

    fn update(&self, state: &mut Self::State, event: &Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<Message>> {
        let Event::Mouse(mouse_event) = event else { return None; };
        let n = self.point_timestamps.len().max(2);
        let plot_w = (bounds.width - PAD_LEFT - PAD_RIGHT).max(20.0);
        match mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let pos = cursor.position_in(bounds)?;
                if pos.x < PAD_LEFT - 12.0 || pos.x > PAD_LEFT + plot_w + 12.0 {
                    return None;
                }
                let x_in_plot = (pos.x - PAD_LEFT).clamp(0.0, plot_w);
                let idx = x_to_nearest_index(x_in_plot, n, plot_w);
                let sel_x0 = PAD_LEFT + index_to_x(self.selection.x1, n, plot_w);
                let sel_x1 = PAD_LEFT + index_to_x(self.selection.x2, n, plot_w);
                let span = self.selection.x2.saturating_sub(self.selection.x1);
                let (drag, initial_preview) = if (pos.x - sel_x0).abs() <= 11.0 {
                    (DragKind::LeftHandle, self.selection)
                } else if (pos.x - sel_x1).abs() <= 11.0 {
                    (DragKind::RightHandle, self.selection)
                } else if span > 0 && span + 1 < n && pos.x > sel_x0 + 11.0 && pos.x < sel_x1 - 11.0 {
                    (DragKind::PanInterval { anchor_idx: idx, orig_x1: self.selection.x1, span }, self.selection)
                } else {
                    (DragKind::NewInterval { anchor_idx: idx }, IndexSelection::new(idx, idx, n))
                };
                state.drag = Some(drag);
                state.preview = Some(initial_preview);
                if initial_preview != self.selection {
                    Some(canvas::Action::publish(Message::ChartSelectionChanged(initial_preview)).and_capture())
                } else {
                    Some(canvas::Action::request_redraw().and_capture())
                }
            }
            mouse::Event::CursorMoved { .. } => {
                if let Some(drag) = state.drag {
                    if let Some(pos) = cursor.position() {
                        let rel_x = (pos.x - bounds.x - PAD_LEFT).clamp(0.0, plot_w);
                        let idx = x_to_nearest_index(rel_x, n, plot_w);
                        let next = match drag {
                            DragKind::LeftHandle => IndexSelection::new(idx, self.selection.x2, n),
                            DragKind::RightHandle => IndexSelection::new(self.selection.x1, idx, n),
                            DragKind::PanInterval { anchor_idx, orig_x1, span } => {
                                let max_start = (n - 1).saturating_sub(span);
                                let shifted = (orig_x1 as isize + idx as isize - anchor_idx as isize).clamp(0, max_start as isize) as usize;
                                IndexSelection { x1: shifted, x2: (shifted + span).min(n - 1) }
                            }
                            DragKind::NewInterval { anchor_idx } => IndexSelection::new(anchor_idx, idx, n),
                        };
                        if state.preview != Some(next) {
                            state.preview = Some(next);
                            return Some(canvas::Action::publish(Message::ChartSelectionChanged(next)).and_capture());
                        }
                    }
                    Some(canvas::Action::request_redraw().and_capture())
                } else if cursor.is_over(bounds) {
                    Some(canvas::Action::request_redraw())
                } else {
                    None
                }
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) => {
                state.drag.take()?;
                let committed = state.preview.take().unwrap_or(self.selection);
                if committed != self.selection {
                    Some(canvas::Action::publish(Message::ChartSelectionChanged(committed)).and_capture())
                } else {
                    Some(canvas::Action::request_redraw().and_capture())
                }
            }
            _ => None,
        }
    }

    fn draw(&self, state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, cursor: mouse::Cursor) -> Vec<Geometry> {
        let s = strings(self.lang);
        let mut frame = Frame::new(renderer, bounds.size());
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), SURFACE);
        let n = self.point_timestamps.len().max(2);
        let plot_w = (bounds.width - PAD_LEFT - PAD_RIGHT).max(40.0);
        let plot_h = (bounds.height - PAD_TOP - PAD_BOTTOM).max(40.0);
        let plot_bottom = PAD_TOP + plot_h;
        let ceiling_bytes = compute_positive_y_ceiling(&self.series, &self.hidden_series);
        let y_to_px = |bytes: u64| -> f32 {
            let norm = y_value_to_norm(bytes, ceiling_bytes, self.scale_mode);
            PAD_TOP + plot_h * (1.0 - norm)
        };
        let grid_color = Color { a: 0.42, ..BORDER };
        for step_i in 0..=5 {
            let frac = step_i as f64 / 5.0;
            let py = PAD_TOP + plot_h * (1.0 - frac as f32);
            let label_bytes = norm_to_y_value(frac, ceiling_bytes, self.scale_mode);
            let stroke_w = if step_i == 0 { 1.2 } else { 0.8 };
            let line_col = if step_i == 0 { Color::from_rgba(0.545, 0.580, 0.620, 0.55) } else { grid_color };
            frame.stroke(&Path::line(Point::new(PAD_LEFT, py), Point::new(PAD_LEFT + plot_w, py)), Stroke::default().with_color(line_col).with_width(stroke_w));
            let label_str = if step_i == 0 { format_zero_for_ceiling(ceiling_bytes).to_string() } else { format_bytes(label_bytes) };
            let label_col = if step_i == 0 { INK_PRIMARY } else { INK_MUTED };
            frame.fill_text(Text { content: label_str, position: Point::new(6.0, py - 6.0), color: label_col, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
        }
        let span_secs = self.point_timestamps.last().copied().unwrap_or(0) - self.point_timestamps.first().copied().unwrap_or(0);
        let label_stride = ((n - 1) / 8).max(1);
        for idx in 0..n {
            let gx = PAD_LEFT + index_to_x(idx, n, plot_w);
            frame.stroke(&Path::line(Point::new(gx, PAD_TOP), Point::new(gx, plot_bottom)), Stroke::default().with_color(Color { a: 0.24, ..BORDER }).with_width(0.8));
            if idx % label_stride == 0 || idx + 1 == n {
                let ts = self.point_timestamps.get(idx).copied().unwrap_or(0);
                let tick_str = if span_secs > 90_000 { format_short_datetime(ts) } else { format_clock_hm(ts) };
                let approx_half = tick_str.len() as f32 * 3.1;
                let tx = (gx - approx_half).clamp(PAD_LEFT, (PAD_LEFT + plot_w - approx_half * 2.0).max(PAD_LEFT));
                frame.fill_text(Text { content: tick_str, position: Point::new(tx, plot_bottom + 7.0), color: INK_MUTED, size: iced::Pixels(10.0), font: Font::MONOSPACE, ..Text::default() });
            }
        }
        let mut visible_drawn = 0usize;
        for (idx, item) in self.series.iter().enumerate() {
            if self.hidden_series.contains(&item.path) || item.point_sizes.len() < 2 {
                continue;
            }
            visible_drawn += 1;
            let col = series_color(idx);
            let count = item.point_sizes.len().min(n);
            let line_path = Path::new(|b| {
                for (k, &sz) in item.point_sizes.iter().take(count).enumerate() {
                    let pt = Point::new(PAD_LEFT + index_to_x(k, n, plot_w), y_to_px(sz));
                    if k == 0 { b.move_to(pt); } else { b.line_to(pt); }
                }
            });
            frame.stroke(&line_path, Stroke::default().with_color(col).with_width(2.1).with_line_join(LineJoin::Round));
            for k in 1..count {
                if item.bucket_deltas.get(k - 1).copied().unwrap_or(0) != 0 {
                    let pt = Point::new(PAD_LEFT + index_to_x(k, n, plot_w), y_to_px(item.point_sizes[k]));
                    frame.fill(&Path::circle(pt, 3.0), col);
                    frame.stroke(&Path::circle(pt, 3.0), Stroke::default().with_color(CANVAS_BG).with_width(1.0));
                }
            }
        }
        if visible_drawn == 0 {
            let msg = s.chart_no_changed_series.to_string();
            let mw = msg.chars().count() as f32 * 6.4;
            frame.fill_text(Text { content: msg, position: Point::new(PAD_LEFT + (plot_w - mw).max(0.0) * 0.5, PAD_TOP + plot_h * 0.46), color: INK_MUTED, size: iced::Pixels(12.0), ..Text::default() });
        }
        let active_sel = state.preview.unwrap_or(self.selection);
        let sel_x0 = PAD_LEFT + index_to_x(active_sel.x1, n, plot_w);
        let sel_x1 = PAD_LEFT + index_to_x(active_sel.x2, n, plot_w);
        let t1 = self.point_timestamps.get(active_sel.x1).copied().unwrap_or(0);
        let t2 = self.point_timestamps.get(active_sel.x2).copied().unwrap_or(t1);
        if active_sel.is_single_point() {
            frame.stroke(&Path::line(Point::new(sel_x0, PAD_TOP + 2.0), Point::new(sel_x0, plot_bottom - 2.0)), Stroke::default().with_color(SELECTION_BLUE).with_width(1.8));
            let handle_y = PAD_TOP + plot_h * 0.5 - 14.0;
            let pill = Path::rounded_rectangle(Point::new(sel_x0 - 4.0, handle_y), Size::new(8.0, 28.0), Radius::from(4.0));
            frame.fill(&pill, SELECTION_BLUE);
            let badge = format!("x1 = x2 @ {} | Δ = 0 GB", format_short_datetime(t1));
            let bw = (badge.chars().count() as f32 * 6.5 + 16.0).min(plot_w - 8.0);
            let bx = (sel_x0 - bw * 0.5).clamp(PAD_LEFT + 4.0, (PAD_LEFT + plot_w - bw - 4.0).max(PAD_LEFT + 4.0));
            frame.fill(&Path::rounded_rectangle(Point::new(bx, PAD_TOP - 11.0), Size::new(bw, 20.0), Radius::from(5.0)), SELECTION_BLUE);
            frame.fill_text(Text { content: badge, position: Point::new(bx + 8.0, PAD_TOP - 7.0), color: CANVAS_BG, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
        } else {
            let sel_w = (sel_x1 - sel_x0).max(8.0);
            let frame_rect = Path::rounded_rectangle(Point::new(sel_x0, PAD_TOP + 2.0), Size::new(sel_w, plot_h - 4.0), Radius::from(7.0));
            frame.stroke(&frame_rect, Stroke::default().with_color(SELECTION_BLUE).with_width(1.8));
            for hx in [sel_x0, sel_x1] {
                let handle_y = PAD_TOP + plot_h * 0.5 - 14.0;
                let pill = Path::rounded_rectangle(Point::new(hx - 4.0, handle_y), Size::new(8.0, 28.0), Radius::from(4.0));
                frame.fill(&pill, SELECTION_BLUE);
                frame.stroke(&Path::line(Point::new(hx - 1.2, handle_y + 7.0), Point::new(hx - 1.2, handle_y + 21.0)), Stroke::default().with_color(CANVAS_BG).with_width(1.0));
                frame.stroke(&Path::line(Point::new(hx + 1.2, handle_y + 7.0), Point::new(hx + 1.2, handle_y + 21.0)), Stroke::default().with_color(CANVAS_BG).with_width(1.0));
            }
            let sel_dur = format_duration_human(t2 - t1);
            let sel_net = selection_net_delta(&self.series, &self.hidden_series, active_sel);
            let top_badge_text = format!("{}: {} | {}: {}", s.chart_selected_period, sel_dur, s.chart_net_delta, format_signed_bytes(sel_net));
            let top_w = (top_badge_text.chars().count() as f32 * 6.5 + 18.0).min(plot_w - 8.0);
            let top_x = (sel_x0 + (sel_w - top_w) * 0.5).clamp(PAD_LEFT + 4.0, (PAD_LEFT + plot_w - top_w - 4.0).max(PAD_LEFT + 4.0));
            frame.fill(&Path::rounded_rectangle(Point::new(top_x, PAD_TOP - 11.0), Size::new(top_w, 20.0), Radius::from(5.0)), SELECTION_BLUE);
            frame.fill_text(Text { content: top_badge_text, position: Point::new(top_x + 9.0, PAD_TOP - 7.0), color: CANVAS_BG, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
            let bot_text = format!("[T1 === {} === T2 === {}]", format_short_datetime(t1), format_short_datetime(t2));
            let bot_w = (bot_text.chars().count() as f32 * 6.3 + 16.0).min(plot_w - 8.0);
            let bot_x = (sel_x0 + (sel_w - bot_w) * 0.5).clamp(PAD_LEFT + 4.0, (PAD_LEFT + plot_w - bot_w - 4.0).max(PAD_LEFT + 4.0));
            frame.fill(&Path::rounded_rectangle(Point::new(bot_x, plot_bottom - 12.0), Size::new(bot_w, 20.0), Radius::from(5.0)), SELECTION_BLUE);
            frame.fill_text(Text { content: bot_text, position: Point::new(bot_x + 8.0, plot_bottom - 8.0), color: CANVAS_BG, size: iced::Pixels(10.0), font: Font::MONOSPACE, ..Text::default() });
        }
        if let Some(pos) = cursor.position_in(bounds) {
            if pos.x >= PAD_LEFT && pos.x <= PAD_LEFT + plot_w && pos.y >= PAD_TOP && pos.y <= plot_bottom && state.drag.is_none() {
                let hover_idx = x_to_nearest_index(pos.x - PAD_LEFT, n, plot_w);
                let hx = PAD_LEFT + index_to_x(hover_idx, n, plot_w);
                frame.stroke(&Path::line(Point::new(hx, PAD_TOP), Point::new(hx, plot_bottom)), Stroke::default().with_color(Color::from_rgba(0.90, 0.93, 0.95, 0.28)).with_width(1.0));
                if let Some((best_col, best_series, sz)) = nearest_hovered_series(&self.series, &self.hidden_series, hover_idx, pos.y, &y_to_px) {
                    let h_ts = self.point_timestamps.get(hover_idx).copied().unwrap_or(0);
                    let tip = format!("{} | {}: {}", format_short_datetime(h_ts), short_series_name(&best_series.path), format_bytes(sz));
                    let tw = (tip.chars().count() as f32 * 6.5 + 18.0).min(plot_w - 12.0);
                    let tx = (hx + 10.0).min((PAD_LEFT + plot_w - tw - 4.0).max(PAD_LEFT + 4.0));
                    let ty = (pos.y - 26.0).clamp(PAD_TOP + 12.0, plot_bottom - 34.0);
                    let pill = Path::rounded_rectangle(Point::new(tx, ty), Size::new(tw, 21.0), Radius::from(5.0));
                    frame.fill(&pill, Color::from_rgba(0.051, 0.067, 0.090, 0.94));
                    frame.stroke(&pill, Stroke::default().with_color(best_col).with_width(1.1));
                    frame.fill_text(Text { content: tip, position: Point::new(tx + 8.0, ty + 4.0), color: INK_PRIMARY, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
                }
            }
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, state: &Self::State, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if state.drag.is_some() {
            return mouse::Interaction::Grabbing;
        }
        let Some(pos) = cursor.position_in(bounds) else { return mouse::Interaction::default(); };
        let n = self.point_timestamps.len().max(2);
        let plot_w = (bounds.width - PAD_LEFT - PAD_RIGHT).max(20.0);
        let sel_x0 = PAD_LEFT + index_to_x(self.selection.x1, n, plot_w);
        let sel_x1 = PAD_LEFT + index_to_x(self.selection.x2, n, plot_w);
        let span = self.selection.x2.saturating_sub(self.selection.x1);
        if (pos.x - sel_x0).abs() <= 11.0 || (pos.x - sel_x1).abs() <= 11.0 {
            mouse::Interaction::ResizingHorizontally
        } else if span > 0 && span + 1 < n && pos.x > sel_x0 && pos.x < sel_x1 {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::Crosshair
        }
    }
}

fn nearest_hovered_series<'a>(
    series: &'a [FolderSeriesDto],
    hidden: &HashSet<String>,
    hover_idx: usize,
    cursor_y: f32,
    y_to_px: &dyn Fn(u64) -> f32,
) -> Option<(Color, &'a FolderSeriesDto, u64)> {
    let mut best: Option<(f32, Color, &'a FolderSeriesDto, u64)> = None;
    for (i, item) in series.iter().enumerate() {
        if hidden.contains(&item.path) {
            continue;
        }
        let Some(&sz) = item.point_sizes.get(hover_idx) else { continue; };
        let dist = (y_to_px(sz) - cursor_y).abs();
        if best.is_none_or(|b| dist < b.0) {
            best = Some((dist, series_color(i), item, sz));
        }
    }
    best.map(|(_, c, s, sz)| (c, s, sz))
}

fn short_series_name(path: &str) -> String {
    let parts: Vec<&str> = path.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        format!("{}\\{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        path.to_string()
    }
}

fn legend_chip_button(col: Color, visible: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = match status {
            button::Status::Hovered => Color { a: if visible { 0.22 } else { 0.10 }, ..col },
            _ => if visible { Color { a: 0.13, ..col } } else { SURFACE_ELEVATED },
        };
        let border_col = if visible { Color { a: 0.55, ..col } } else { BORDER };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if visible { INK_PRIMARY } else { INK_MUTED },
            border: Border { color: border_col, width: 1.0, radius: Radius::from(5.0) },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

/// Props passed into `view_timeline_panel` for the Hero Multi-Line Storage Chart card.
pub struct TimelinePanelProps<'a> {
    pub series_report: Option<&'a FolderSeriesReport>,
    pub fallback_range: QueryRange,
    pub fallback_segments: usize,
    pub selection: IndexSelection,
    pub max_depth: usize,
    pub scale_mode: YScaleMode,
    pub hidden_series: &'a HashSet<String>,
    pub has_resync_gap: bool,
    pub is_loading: bool,
    pub loading_phase: f32,
    pub lang: AppLanguage,
}

/// Renders the spacious `~350 px` Hero Multi-Line Storage Chart with `L5/L10`, `Linear/Log`, and legend toggles.
pub fn view_timeline_panel<'a>(props: TimelinePanelProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let mut header = row![text(s.chart_timeline_title).size(13).color(INK_PRIMARY), space::horizontal()].spacing(6).align_y(Alignment::Center);
    if props.has_resync_gap {
        header = header.push(container(text(s.label_resync_gap).size(11).color(ESTIMATE_AMBER)).padding([2, 8]).style(badge_style(ESTIMATE_AMBER)));
    }
    if !props.hidden_series.is_empty() {
        header = header.push(button(text(s.chart_show_all_lines).size(10)).padding([2, 7]).style(nav_button(false)).on_press(Message::ShowAllSeries));
    }
    header = header
        .push(button(text(s.chart_depth_l5).size(10).font(Font::MONOSPACE)).padding([2, 7]).style(nav_button(props.max_depth == 5)).on_press(Message::SetMaxDepth(5)))
        .push(button(text(s.chart_depth_l10).size(10).font(Font::MONOSPACE)).padding([2, 7]).style(nav_button(props.max_depth == 10)).on_press(Message::SetMaxDepth(10)))
        .push(button(text(s.chart_scale_linear).size(10)).padding([2, 7]).style(nav_button(props.scale_mode == YScaleMode::Linear)).on_press(Message::SetChartScale(YScaleMode::Linear)))
        .push(button(text(s.chart_scale_log).size(10).font(Font::MONOSPACE)).padding([2, 7]).style(nav_button(props.scale_mode == YScaleMode::Log)).on_press(Message::SetChartScale(YScaleMode::Log)));
    let point_timestamps = props
        .series_report
        .map(|r| r.point_timestamps.clone())
        .filter(|v| v.len() >= 2)
        .unwrap_or_else(|| build_grid_timestamps(props.fallback_range, props.fallback_segments));
    let series_vec: Vec<FolderSeriesDto> = props
        .series_report
        .map(|r| {
            if props.max_depth <= 5 && !r.series_l5.is_empty() {
                r.series_l5.clone()
            } else {
                r.series.clone()
            }
        })
        .unwrap_or_default();
    let mut legend_row = row![].spacing(6).align_y(Alignment::Center);
    for (idx, item) in series_vec.iter().take(12).enumerate() {
        let visible = !props.hidden_series.contains(&item.path);
        let col = series_color(idx);
        let label = format!("● {} ({})", short_series_name(&item.path), format_bytes(item.current_size_bytes));
        legend_row = legend_row.push(
            button(text(label).size(10.5).font(Font::MONOSPACE))
                .padding([2, 7])
                .style(legend_chip_button(col, visible))
                .on_press(Message::ToggleSeriesVisibility(item.path.clone())),
        );
    }
    let body: Element<'a, Message> = if props.is_loading && props.series_report.is_none() {
        container(view_panel_loading(s.loading_timeline, props.loading_phase))
            .width(Length::Fill)
            .height(Length::Fixed(HERO_CANVAS_HEIGHT))
            .into()
    } else {
        Canvas::new(MultiLineStorageChart {
            point_timestamps,
            series: series_vec.clone(),
            hidden_series: props.hidden_series.clone(),
            selection: props.selection,
            scale_mode: props.scale_mode,
            lang: props.lang,
        })
        .width(Length::Fill)
        .height(Length::Fixed(HERO_CANVAS_HEIGHT))
        .into()
    };
    let mut col = column![header, body].spacing(6).width(Length::Fill);
    if !series_vec.is_empty() {
        let legend_scroll = scrollable(legend_row).direction(scrollable::Direction::Horizontal(scrollable::Scrollbar::new().width(3).scroller_width(3)));
        col = col.push(legend_scroll);
    }
    container(col).padding([12, 16]).width(Length::Fill).style(panel_style).into()
}

/// Renders the prominent amber confirmation strip whenever the active interval contains `~Est` entries.
pub fn view_estimated_banner<'a>(drive: String, is_confirming: bool, lang: AppLanguage) -> Element<'a, Message> {
    let s = strings(lang);
    let btn_label = if is_confirming { s.btn_confirming } else { s.btn_confirm_exact };
    let mut confirm_btn = button(text(btn_label).size(12)).padding([6, 12]).style(amber_button);
    if !is_confirming {
        confirm_btn = confirm_btn.on_press(Message::TriggerConfirm { drive, path: None });
    }
    container(
        row![
            container(text(s.label_est_badge).size(11).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([2, 6]).style(badge_style(ESTIMATE_AMBER)),
            text(s.label_estimated_banner).size(13).color(INK_PRIMARY),
            space::horizontal(),
            confirm_btn,
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    )
    .padding([8, 14])
    .width(Length::Fill)
    .style(amber_banner_style)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacemeter_core::{EstimateStatus, Frn};

    #[test]
    fn snaps_discrete_indices_computes_balanced_dynamic_ceiling_and_interval_delta() {
        let gib = 1_073_741_824u64;
        let mib = 1_048_576u64;
        assert_eq!(TimelinePreset::Last15m.point_count(), 16);
        assert_eq!(TimelinePreset::Last1h.point_count(), 13);
        assert_eq!(TimelinePreset::Last24h.point_count(), 25);
        assert_eq!(TimelinePreset::Last7d.point_count(), 29);
        assert!((index_to_x(0, 25, 480.0) - 0.0).abs() < 1e-4);
        assert!((index_to_x(12, 25, 480.0) - 240.0).abs() < 1e-4);
        assert!((index_to_x(24, 25, 480.0) - 480.0).abs() < 1e-4);
        assert_eq!(x_to_nearest_index(238.0, 25, 480.0), 12);
        let full = IndexSelection::full(25);
        assert_eq!(full, IndexSelection { x1: 0, x2: 24 });
        assert!(!full.is_single_point());
        let single = IndexSelection::new(7, 7, 25);
        assert!(single.is_single_point());
        assert_eq!(compute_positive_y_ceiling(std::iter::empty(), &HashSet::new()), 10 * mib);
        let s_small = FolderSeriesDto {
            path: r"C:\SmallLogs".to_string(),
            dir_frn: Frn(5),
            net_delta_bytes: 50 * mib as i64,
            moved_bytes: 0,
            current_size_bytes: 50 * mib,
            estimate_status: EstimateStatus::Exact,
            root_cause_id: None,
            bucket_deltas: vec![50 * mib as i64],
            bucket_moved: vec![0],
            point_sizes: vec![0, 50 * mib],
        };
        assert_eq!(compute_positive_y_ceiling(&[s_small], &HashSet::new()), 55 * mib);
        let s1 = FolderSeriesDto {
            path: r"C:\Docker".to_string(),
            dir_frn: Frn(10),
            net_delta_bytes: 8 * gib as i64,
            moved_bytes: 0,
            current_size_bytes: 40 * gib,
            estimate_status: EstimateStatus::Exact,
            root_cause_id: None,
            bucket_deltas: vec![0, 8 * gib as i64, 0],
            bucket_moved: vec![0, 0, 0],
            point_sizes: vec![32 * gib, 32 * gib, 40 * gib, 40 * gib],
        };
        let s2 = FolderSeriesDto {
            path: r"C:\Cargo".to_string(),
            dir_frn: Frn(20),
            net_delta_bytes: -(gib as i64),
            moved_bytes: 0,
            current_size_bytes: 2 * gib,
            estimate_status: EstimateStatus::Exact,
            root_cause_id: None,
            bucket_deltas: vec![0, 0, -(gib as i64)],
            bucket_moved: vec![0, 0, 0],
            point_sizes: vec![3 * gib, 3 * gib, 3 * gib, 2 * gib],
        };
        let series = vec![s1, s2];
        let mut hidden = HashSet::new();
        assert_eq!(compute_positive_y_ceiling(&series, &hidden), 45 * gib);
        assert_eq!(selection_net_delta(&series, &hidden, IndexSelection::new(0, 3, 4)), 7 * gib as i64);
        assert_eq!(selection_net_delta(&series, &hidden, IndexSelection::new(2, 2, 4)), 0);
        hidden.insert(r"C:\Docker".to_string());
        assert_eq!(compute_positive_y_ceiling(&series, &hidden), 3_758_096_384);
        let ratio = (3 * gib) as f64 / compute_positive_y_ceiling(&series, &hidden) as f64;
        assert!((0.82..=0.93).contains(&ratio));
        assert!((y_value_to_norm(0, 4 * gib, YScaleMode::Linear) - 0.0).abs() < 1e-5);
        assert!((y_value_to_norm(4 * gib, 4 * gib, YScaleMode::Log) - 1.0).abs() < 1e-5);
        assert!(y_value_to_norm(64 * mib, 40 * gib, YScaleMode::Log) > y_value_to_norm(64 * mib, 40 * gib, YScaleMode::Linear));
    }
}
