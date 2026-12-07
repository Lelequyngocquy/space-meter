use crate::app::Message;
use crate::export_log::ExportEligibility;
use crate::format::{
    format_bytes, format_clock_hm, format_duration_human, format_short_date_year, format_short_datetime,
    format_signed_bytes,
};
use crate::i18n::strings;
use crate::loading::view_panel_loading;
use crate::theme::{
    badge_style, nav_button, panel_style, series_color, BORDER, CANVAS_BG, ESTIMATE_AMBER, INK_MUTED, INK_PRIMARY,
    SELECTION_BLUE, SURFACE, SURFACE_ELEVATED,
};
use iced::border::Radius;
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Frame, Geometry, LineCap, LineJoin, Path, Stroke, Text};
use iced::widget::{button, column, container, mouse_area, row, scrollable, space, text, tooltip};
use iced::{Alignment, Background, Border, Color, Element, Event, Font, Length, Point, Rectangle, Renderer, Shadow, Size, Theme};
use spacemeter_core::{
    build_grid_timestamps, is_deleted_level_entry, level_depth, normalize_level_path, AppLanguage,
    FolderLevelReport, FolderSeriesDto, LevelEntryKind, QueryRange,
};
use std::collections::HashSet;
use std::fmt;

const PAD_LEFT: f32 = 68.0;
const PAD_RIGHT: f32 = 18.0;
const PAD_TOP: f32 = 36.0;
const PAD_BOTTOM: f32 = 46.0;
const SEL_OUTSET_Y: f32 = 12.0;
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
/// Maximum pixel distance from a polyline segment to treat hover or click as hitting that line.
pub const LINE_CLICK_HIT_RADIUS_PX: f32 = 12.0;
const DRAG_CLICK_THRESHOLD_PX: f32 = 6.0;
const FLAT_SEGMENT_ALPHA: f32 = 0.28;
const FLAT_SEGMENT_HOVER_ALPHA: f32 = 0.55;
const SELECTION_FRAME_ALPHA: f32 = 0.45;

/// Predefined quick-select intervals defining the Hero chart span and discrete X-axis grid density.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelinePreset {
    Last15m,
    Last1h,
    Last24h,
    Last7d,
    Last30d,
    Last90d,
    Last365d,
    Custom,
}

impl TimelinePreset {
    /// All presets shown inside the Fluent `Quick preset` dropdown.
    pub const ALL: [Self; 8] = [
        Self::Last15m,
        Self::Last1h,
        Self::Last24h,
        Self::Last7d,
        Self::Last30d,
        Self::Last90d,
        Self::Last365d,
        Self::Custom,
    ];

    /// Returns the number of discrete segments (`N - 1`) across the Line Chart X-axis.
    pub const fn segment_count(self) -> usize {
        match self {
            Self::Last15m => 15,
            Self::Last1h => 12,
            Self::Last24h | Self::Custom => 24,
            Self::Last7d => 28,
            Self::Last30d => 30,
            Self::Last90d => 45,
            Self::Last365d => 52,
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
            Self::Last30d => 30 * 24 * 3600,
            Self::Last90d => 90 * 24 * 3600,
            Self::Last365d => 365 * 24 * 3600,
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
            Self::Last30d => f.write_str("Last 30d"),
            Self::Last90d => f.write_str("Last 90d"),
            Self::Last365d => f.write_str("Last 365d"),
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
        if is_series_hidden(hidden, &item.path) {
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
        if is_series_hidden(hidden, &item.path) || item.point_sizes.len() <= sel.x2 {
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
    press_pos: Option<Point>,
    moved_beyond_click: bool,
}

/// Hero Multi-Line Folder Storage Chart (`0 -> max + headroom`) with `(x1 -> x2)` selection and click-to-drill.
pub struct MultiLineStorageChart {
    pub drive: String,
    pub current_path: String,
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
                state.press_pos = Some(pos);
                state.moved_beyond_click = false;
                if (pos.x - sel_x0).abs() <= 11.0 {
                    state.drag = Some(DragKind::LeftHandle);
                    state.preview = Some(self.selection);
                } else if (pos.x - sel_x1).abs() <= 11.0 {
                    state.drag = Some(DragKind::RightHandle);
                    state.preview = Some(self.selection);
                } else if span > 0 && span + 1 < n && pos.x > sel_x0 + 11.0 && pos.x < sel_x1 - 11.0 {
                    state.drag = Some(DragKind::PanInterval { anchor_idx: idx, orig_x1: self.selection.x1, span });
                    state.preview = Some(self.selection);
                } else {
                    state.drag = Some(DragKind::NewInterval { anchor_idx: idx });
                    state.preview = None;
                }
                Some(canvas::Action::request_redraw().and_capture())
            }
            mouse::Event::ButtonPressed(mouse::Button::Right) => {
                let pos = cursor.position_in(bounds)?;
                let (_, hit_series, _) = hit_test_series_line(&self.series, &self.hidden_series, self.point_timestamps.len(), bounds.size(), pos, self.scale_mode)?;
                resolve_line_click_message(&self.drive, &self.current_path, hit_series, mouse::Button::Right).map(|msg| canvas::Action::publish(msg).and_capture())
            }
            mouse::Event::CursorMoved { .. } => {
                if let Some(drag) = state.drag {
                    if let Some(pos) = cursor.position() {
                        let local_pos = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                        if let Some(pp) = state.press_pos {
                            if (local_pos.x - pp.x).hypot(local_pos.y - pp.y) >= DRAG_CLICK_THRESHOLD_PX {
                                state.moved_beyond_click = true;
                            }
                        }
                        if state.moved_beyond_click || matches!(drag, DragKind::LeftHandle | DragKind::RightHandle) {
                            let rel_x = (local_pos.x - PAD_LEFT).clamp(0.0, plot_w);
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
                    }
                    Some(canvas::Action::request_redraw().and_capture())
                } else if cursor.is_over(bounds) {
                    Some(canvas::Action::request_redraw())
                } else {
                    None
                }
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) => {
                let drag = state.drag.take()?;
                let press_pos = state.press_pos.take();
                let was_click = !state.moved_beyond_click && matches!(drag, DragKind::NewInterval { .. } | DragKind::PanInterval { .. });
                state.moved_beyond_click = false;
                let preview = state.preview.take();
                if was_click {
                    let release_pos = cursor.position_in(bounds).or(press_pos);
                    if let Some(rpos) = release_pos {
                        if let Some((_, hit_series, _)) = hit_test_series_line(&self.series, &self.hidden_series, self.point_timestamps.len(), bounds.size(), rpos, self.scale_mode) {
                            if let Some(msg) = resolve_line_click_message(&self.drive, &self.current_path, hit_series, mouse::Button::Left) {
                                return Some(canvas::Action::publish(msg).and_capture());
                            }
                        }
                    }
                    if let DragKind::NewInterval { anchor_idx } = drag {
                        let single = IndexSelection::new(anchor_idx, anchor_idx, n);
                        if single != self.selection {
                            return Some(canvas::Action::publish(Message::ChartSelectionChanged(single)).and_capture());
                        }
                    }
                    return Some(canvas::Action::request_redraw().and_capture());
                }
                let committed = preview.unwrap_or(self.selection);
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
        let (plot_w, plot_h, plot_bottom) = plot_bounds(bounds.size());
        let sel_top = PAD_TOP - SEL_OUTSET_Y;
        let sel_bottom = plot_bottom + SEL_OUTSET_Y;
        let sel_h = plot_h + SEL_OUTSET_Y * 2.0;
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
                let tick_str = if span_secs > 30 * 86_400 {
                    format_short_date_year(ts)
                } else if span_secs > 90_000 {
                    format_short_datetime(ts)
                } else {
                    format_clock_hm(ts)
                };
                let approx_half = tick_str.len() as f32 * 3.1;
                let tx = (gx - approx_half).clamp(PAD_LEFT, (PAD_LEFT + plot_w - approx_half * 2.0).max(PAD_LEFT));
                frame.fill_text(Text { content: tick_str, position: Point::new(tx, plot_bottom + 27.0), color: INK_MUTED, size: iced::Pixels(10.0), font: Font::MONOSPACE, ..Text::default() });
            }
        }
        let hovered_line = cursor
            .position_in(bounds)
            .filter(|_| state.drag.is_none())
            .and_then(|pos| hit_test_series_line(&self.series, &self.hidden_series, self.point_timestamps.len(), bounds.size(), pos, self.scale_mode).map(|(c, item, sz)| (pos, c, item, sz)));
        let mut visible_drawn = 0usize;
        for (idx, item) in self.series.iter().enumerate() {
            if is_series_hidden(&self.hidden_series, &item.path) || item.point_sizes.len() < 2 {
                continue;
            }
            visible_drawn += 1;
            let col = series_color(idx);
            let is_hovered = hovered_line.as_ref().is_some_and(|(_, _, h, _)| h.path == item.path);
            let count = item.point_sizes.len().min(n);
            let points: Vec<Point> = item
                .point_sizes
                .iter()
                .take(count)
                .enumerate()
                .map(|(k, &sz)| Point::new(PAD_LEFT + index_to_x(k, n, plot_w), y_to_px(sz)))
                .collect();
            if let Some(flat_path) = build_filtered_line_path(&points, |k| is_flat_segment(item, k)) {
                let flat_col = segment_stroke_color(col, true, is_hovered);
                let flat_w = if is_hovered { 2.6 } else { 1.7 };
                frame.stroke(&flat_path, Stroke::default().with_color(flat_col).with_width(flat_w).with_line_join(LineJoin::Round).with_line_cap(LineCap::Round));
            }
            if let Some(active_path) = build_filtered_line_path(&points, |k| !is_flat_segment(item, k)) {
                let active_col = segment_stroke_color(col, false, is_hovered);
                let active_w = if is_hovered { 3.3 } else { 2.3 };
                frame.stroke(&active_path, Stroke::default().with_color(active_col).with_width(active_w).with_line_join(LineJoin::Round).with_line_cap(LineCap::Round));
            }
            for (k, &pt) in points.iter().enumerate().skip(1) {
                if item.bucket_deltas.get(k - 1).copied().unwrap_or(0) != 0 {
                    frame.fill(&Path::circle(pt, if is_hovered { 3.8 } else { 3.0 }), col);
                    frame.stroke(&Path::circle(pt, if is_hovered { 3.8 } else { 3.0 }), Stroke::default().with_color(CANVAS_BG).with_width(1.0));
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
        let sel_overlay_col = Color { a: SELECTION_FRAME_ALPHA, ..SELECTION_BLUE };
        let handle_grip_col = Color { a: 0.55, ..CANVAS_BG };
        if active_sel.is_single_point() {
            frame.stroke(&Path::line(Point::new(sel_x0, sel_top), Point::new(sel_x0, sel_bottom)), Stroke::default().with_color(sel_overlay_col).with_width(1.8));
            let handle_y = PAD_TOP + plot_h * 0.5 - 14.0;
            let pill = Path::rounded_rectangle(Point::new(sel_x0 - 4.0, handle_y), Size::new(8.0, 28.0), Radius::from(4.0));
            frame.fill(&pill, sel_overlay_col);
            let badge = format!("x1 = x2 @ {} | Δ = 0 GB", format_short_datetime(t1));
            let bw = (badge.chars().count() as f32 * 6.5 + 16.0).min(plot_w - 8.0);
            let bx = (sel_x0 - bw * 0.5).clamp(PAD_LEFT + 4.0, (PAD_LEFT + plot_w - bw - 4.0).max(PAD_LEFT + 4.0));
            frame.fill(&Path::rounded_rectangle(Point::new(bx, sel_top - 10.0), Size::new(bw, 18.0), Radius::from(5.0)), SELECTION_BLUE);
            frame.fill_text(Text { content: badge, position: Point::new(bx + 8.0, sel_top - 7.0), color: CANVAS_BG, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
        } else {
            let sel_w = (sel_x1 - sel_x0).max(8.0);
            let frame_rect = Path::rounded_rectangle(Point::new(sel_x0, sel_top), Size::new(sel_w, sel_h), Radius::from(7.0));
            frame.stroke(&frame_rect, Stroke::default().with_color(sel_overlay_col).with_width(1.8));
            for hx in [sel_x0, sel_x1] {
                let handle_y = PAD_TOP + plot_h * 0.5 - 14.0;
                let pill = Path::rounded_rectangle(Point::new(hx - 4.0, handle_y), Size::new(8.0, 28.0), Radius::from(4.0));
                frame.fill(&pill, sel_overlay_col);
                frame.stroke(&Path::line(Point::new(hx - 1.2, handle_y + 7.0), Point::new(hx - 1.2, handle_y + 21.0)), Stroke::default().with_color(handle_grip_col).with_width(1.0));
                frame.stroke(&Path::line(Point::new(hx + 1.2, handle_y + 7.0), Point::new(hx + 1.2, handle_y + 21.0)), Stroke::default().with_color(handle_grip_col).with_width(1.0));
            }
            let sel_dur = format_duration_human(t2 - t1);
            let sel_net = selection_net_delta(&self.series, &self.hidden_series, active_sel);
            let top_badge_text = format!("{}: {} | {}: {}", s.chart_selected_period, sel_dur, s.chart_net_delta, format_signed_bytes(sel_net));
            let top_w = (top_badge_text.chars().count() as f32 * 6.5 + 18.0).min(plot_w - 8.0);
            let top_x = (sel_x0 + (sel_w - top_w) * 0.5).clamp(PAD_LEFT + 4.0, (PAD_LEFT + plot_w - top_w - 4.0).max(PAD_LEFT + 4.0));
            frame.fill(&Path::rounded_rectangle(Point::new(top_x, sel_top - 10.0), Size::new(top_w, 18.0), Radius::from(5.0)), SELECTION_BLUE);
            frame.fill_text(Text { content: top_badge_text, position: Point::new(top_x + 9.0, sel_top - 7.0), color: CANVAS_BG, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
            let bot_text = format!("[T1 === {} === T2 === {}]", format_short_datetime(t1), format_short_datetime(t2));
            let bot_w = (bot_text.chars().count() as f32 * 6.3 + 16.0).min(plot_w - 8.0);
            let bot_x = (sel_x0 + (sel_w - bot_w) * 0.5).clamp(PAD_LEFT + 4.0, (PAD_LEFT + plot_w - bot_w - 4.0).max(PAD_LEFT + 4.0));
            frame.fill(&Path::rounded_rectangle(Point::new(bot_x, sel_bottom - 7.0), Size::new(bot_w, 18.0), Radius::from(5.0)), SELECTION_BLUE);
            frame.fill_text(Text { content: bot_text, position: Point::new(bot_x + 8.0, sel_bottom - 4.0), color: CANVAS_BG, size: iced::Pixels(10.0), font: Font::MONOSPACE, ..Text::default() });
        }
        if let Some((pos, best_col, best_series, sz)) = hovered_line {
            let hover_idx = x_to_nearest_index(pos.x - PAD_LEFT, n, plot_w);
            let hx = PAD_LEFT + index_to_x(hover_idx, n, plot_w);
            frame.stroke(&Path::line(Point::new(hx, PAD_TOP), Point::new(hx, plot_bottom)), Stroke::default().with_color(Color::from_rgba(0.90, 0.93, 0.95, 0.28)).with_width(1.0));
            let h_ts = self.point_timestamps.get(hover_idx).copied().unwrap_or(0);
            let name = series_display_label(best_series, &self.current_path, s.label_direct_files);
            let sz_text = if is_deleted_level_entry(best_series.current_size_bytes, best_series.net_delta_bytes, best_series.entry_kind) && sz == 0 {
                format!("0 MB ({})", s.label_deleted_status)
            } else {
                format_bytes(sz)
            };
            let tip = if is_drillable_series(best_series, &self.current_path) {
                format!("{} | {}: {} | {}", format_short_datetime(h_ts), name, sz_text, s.chart_click_line_hint)
            } else {
                format!("{} | {}: {} | {}", format_short_datetime(h_ts), name, sz_text, s.chart_click_file_hint)
            };
            let tw = (tip.chars().count() as f32 * 6.3 + 18.0).min(plot_w - 12.0);
            let tx = (hx + 10.0).min((PAD_LEFT + plot_w - tw - 4.0).max(PAD_LEFT + 4.0));
            let ty = (pos.y - 26.0).clamp(PAD_TOP + 12.0, plot_bottom - 34.0);
            let pill = Path::rounded_rectangle(Point::new(tx, ty), Size::new(tw, 21.0), Radius::from(5.0));
            frame.fill(&pill, Color::from_rgba(0.051, 0.067, 0.090, 0.94));
            frame.stroke(&pill, Stroke::default().with_color(best_col).with_width(1.1));
            frame.fill_text(Text { content: tip, position: Point::new(tx + 8.0, ty + 4.0), color: INK_PRIMARY, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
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
        } else if hit_test_series_line(&self.series, &self.hidden_series, self.point_timestamps.len(), bounds.size(), pos, self.scale_mode).is_some() {
            mouse::Interaction::Pointer
        } else if span > 0 && span + 1 < n && pos.x > sel_x0 && pos.x < sel_x1 {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::Crosshair
        }
    }
}

/// Returns ordered `(label, canonical_path)` pairs forming the clickable breadcrumb trail.
pub fn build_breadcrumb_segments(drive_letter: &str, current_path: &str) -> Vec<(String, String)> {
    let canonical = normalize_level_path(drive_letter, current_path);
    let parts: Vec<&str> = canonical.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Vec::new();
    }
    let root = format!(r"{}\", parts[0]);
    let mut out = vec![(root.clone(), root)];
    let mut acc = parts[0].to_string();
    for seg in parts.iter().skip(1) {
        acc.push('\\');
        acc.push_str(seg);
        out.push(((*seg).to_string(), acc.clone()));
    }
    out
}

/// Returns true when `item` represents a child directory beneath `current_path` (eligible for drill-down).
pub fn is_drillable_series(item: &FolderSeriesDto, current_path: &str) -> bool {
    item.entry_kind == LevelEntryKind::Directory && !item.path.eq_ignore_ascii_case(current_path)
}

/// Maps a chart line click to inspection (left-click) or child drill-down (right-click on folders).
pub fn resolve_line_click_message(drive: &str, current_path: &str, item: &FolderSeriesDto, button: mouse::Button) -> Option<Message> {
    match button {
        mouse::Button::Left => Some(Message::SelectInspectFolder { drive: drive.to_string(), path: item.path.clone() }),
        mouse::Button::Right if is_drillable_series(item, current_path) => Some(Message::DrillDownFolder(item.path.clone())),
        _ => None,
    }
}

/// Builds Top 12 visible chart lines ranked equally across child folders, direct files, and residual direct activity.
pub fn build_chart_series(level_report: Option<&FolderLevelReport>) -> Vec<FolderSeriesDto> {
    let Some(rep) = level_report else { return Vec::new(); };
    let mut items: Vec<FolderSeriesDto> = rep.series.clone();
    if let Some(ds) = &rep.direct_series {
        items.push(ds.clone());
    }
    items.sort_by(|a, b| {
        let act_a: u64 = a.bucket_deltas.iter().map(|d| d.unsigned_abs()).sum::<u64>().saturating_add(a.moved_bytes.unsigned_abs());
        let act_b: u64 = b.bucket_deltas.iter().map(|d| d.unsigned_abs()).sum::<u64>().saturating_add(b.moved_bytes.unsigned_abs());
        act_b.cmp(&act_a).then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
    });
    items.truncate(12);
    items
}

fn plot_bounds(bounds_size: Size) -> (f32, f32, f32) {
    let plot_w = (bounds_size.width - PAD_LEFT - PAD_RIGHT).max(40.0);
    let plot_h = (bounds_size.height - PAD_TOP - PAD_BOTTOM).max(40.0);
    (plot_w, plot_h, PAD_TOP + plot_h)
}

/// Hit-tests drawn series polylines within `LINE_CLICK_HIT_RADIUS_PX`; returns `(color, series, nearest_point_bytes)`.
pub fn hit_test_series_line<'a>(
    series: &'a [FolderSeriesDto],
    hidden: &HashSet<String>,
    point_len: usize,
    bounds_size: Size,
    cursor_pos: Point,
    scale_mode: YScaleMode,
) -> Option<(Color, &'a FolderSeriesDto, u64)> {
    let (plot_w, plot_h, plot_bottom) = plot_bounds(bounds_size);
    if cursor_pos.x < PAD_LEFT || cursor_pos.x > PAD_LEFT + plot_w || cursor_pos.y < PAD_TOP - 4.0 || cursor_pos.y > plot_bottom + 4.0 {
        return None;
    }
    let n = point_len.max(2);
    let ceiling_bytes = compute_positive_y_ceiling(series, hidden);
    let hover_idx = x_to_nearest_index(cursor_pos.x - PAD_LEFT, n, plot_w);
    let mut best: Option<(f32, Color, &'a FolderSeriesDto, u64)> = None;
    for (idx, item) in series.iter().enumerate() {
        if is_series_hidden(hidden, &item.path) || item.point_sizes.len() < 2 {
            continue;
        }
        let count = item.point_sizes.len().min(n);
        let mut min_dist = f32::MAX;
        for k in 0..count.saturating_sub(1) {
            let p0 = Point::new(PAD_LEFT + index_to_x(k, n, plot_w), PAD_TOP + plot_h * (1.0 - y_value_to_norm(item.point_sizes[k], ceiling_bytes, scale_mode)));
            let p1 = Point::new(PAD_LEFT + index_to_x(k + 1, n, plot_w), PAD_TOP + plot_h * (1.0 - y_value_to_norm(item.point_sizes[k + 1], ceiling_bytes, scale_mode)));
            if cursor_pos.x >= p0.x - LINE_CLICK_HIT_RADIUS_PX && cursor_pos.x <= p1.x + LINE_CLICK_HIT_RADIUS_PX {
                min_dist = min_dist.min(point_to_segment_distance(cursor_pos, p0, p1));
            }
        }
        if min_dist <= LINE_CLICK_HIT_RADIUS_PX && best.is_none_or(|b| min_dist < b.0) {
            let sz = item.point_sizes.get(hover_idx).copied().unwrap_or(item.current_size_bytes);
            best = Some((min_dist, series_color(idx), item, sz));
        }
    }
    best.map(|(_, c, s, sz)| (c, s, sz))
}

fn point_to_segment_distance(p: Point, a: Point, b: Point) -> f32 {
    let abx = b.x - a.x;
    let aby = b.y - a.y;
    let len_sq = abx * abx + aby * aby;
    if len_sq <= f32::EPSILON {
        return (p.x - a.x).hypot(p.y - a.y);
    }
    let t = (((p.x - a.x) * abx + (p.y - a.y) * aby) / len_sq).clamp(0.0, 1.0);
    let proj_x = a.x + t * abx;
    let proj_y = a.y + t * aby;
    (p.x - proj_x).hypot(p.y - proj_y)
}

fn series_display_label(item: &FolderSeriesDto, current_path: &str, direct_label: &str) -> String {
    if item.entry_kind == LevelEntryKind::OtherDirectFiles || item.path.eq_ignore_ascii_case(current_path) {
        return direct_label.to_string();
    }
    item.path.rsplit('\\').find(|s| !s.is_empty()).unwrap_or(&item.path).to_string()
}

fn legend_chip_button(col: Color, visible: bool, isolated: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let base_alpha = if isolated { 0.22 } else if visible { 0.13 } else { 0.0 };
        let bg = match status {
            button::Status::Hovered => Color { a: if visible { 0.28 } else { 0.10 }, ..col },
            _ => if visible { Color { a: base_alpha, ..col } } else { SURFACE_ELEVATED },
        };
        let border_col = if isolated { Color { a: 0.92, ..col } } else if visible { Color { a: 0.55, ..col } } else { BORDER };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if visible { INK_PRIMARY } else { INK_MUTED },
            border: Border { color: border_col, width: if isolated { 1.4 } else { 1.0 }, radius: Radius::from(5.0) },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

fn legend_tooltip_style(accent: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(Color::from_rgba(0.051, 0.067, 0.090, 0.96))),
        border: Border { color: accent, width: 1.0, radius: Radius::from(6.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Returns all unique level series paths (folders, direct files, and residual direct activity).
pub fn all_level_series_paths(level_report: Option<&FolderLevelReport>) -> Vec<String> {
    let Some(rep) = level_report else { return Vec::new(); };
    let mut out: Vec<String> = rep.series.iter().map(|s| s.path.clone()).collect();
    if let Some(ds) = &rep.direct_series {
        if !out.iter().any(|p| p.eq_ignore_ascii_case(&ds.path)) {
            out.push(ds.path.clone());
        }
    }
    out
}

/// Returns true when `path` is hidden inside `hidden_series` (case-insensitive for NTFS paths).
pub fn is_series_hidden(hidden_series: &HashSet<String>, path: &str) -> bool {
    hidden_series.contains(path) || hidden_series.iter().any(|h| h.eq_ignore_ascii_case(path))
}

/// Returns true when `target_path` is visible while every other path in `all_paths` is hidden.
pub fn is_series_isolated(hidden_series: &HashSet<String>, all_paths: &[String], target_path: &str) -> bool {
    if all_paths.len() <= 1 || is_series_hidden(hidden_series, target_path) {
        return false;
    }
    all_paths.iter().all(|p| p.eq_ignore_ascii_case(target_path) || is_series_hidden(hidden_series, p))
}

/// Toggles visibility of a single chart series on legend left-click.
pub fn toggle_series_visibility(hidden_series: &mut HashSet<String>, target_path: &str) {
    let existing: Vec<String> = hidden_series.iter().filter(|h| h.eq_ignore_ascii_case(target_path)).cloned().collect();
    if existing.is_empty() {
        hidden_series.insert(target_path.to_string());
    } else {
        for key in existing {
            hidden_series.remove(&key);
        }
    }
}

/// Isolates `target_path` (hiding all other lines) on right-click, or restores all lines when already isolated.
pub fn toggle_isolate_series(hidden_series: &mut HashSet<String>, all_paths: &[String], target_path: &str) {
    if all_paths.len() <= 1 || is_series_isolated(hidden_series, all_paths, target_path) {
        hidden_series.clear();
        return;
    }
    hidden_series.clear();
    for p in all_paths {
        if p != target_path {
            hidden_series.insert(p.clone());
        }
    }
}

/// Hides every chart series listed in `all_paths` so the user can selectively re-enable specific lines.
pub fn hide_all_series(hidden_series: &mut HashSet<String>, all_paths: &[String]) {
    hidden_series.extend(all_paths.iter().cloned());
}

/// Props passed into `view_timeline_panel` for the Hero Multi-Line Storage Chart card.
pub struct TimelinePanelProps<'a> {
    pub drive: &'a str,
    pub current_path: &'a str,
    pub level_report: Option<&'a FolderLevelReport>,
    pub fallback_range: QueryRange,
    pub fallback_segments: usize,
    pub selection: IndexSelection,
    pub scale_mode: YScaleMode,
    pub hidden_series: &'a HashSet<String>,
    pub has_resync_gap: bool,
    pub is_loading: bool,
    pub loading_phase: f32,
    pub export_eligibility: ExportEligibility,
    pub lang: AppLanguage,
}

/// Renders the Hero Multi-Line Storage Chart with Breadcrumb/Back navigation, `Linear/Log`, and line toggles.
pub fn view_timeline_panel<'a>(props: TimelinePanelProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let series_vec = build_chart_series(props.level_report);
    let all_paths = all_level_series_paths(props.level_report);
    let any_visible = series_vec.iter().any(|it| !is_series_hidden(props.hidden_series, &it.path));
    let mut header = row![text(s.chart_timeline_title).size(13).color(INK_PRIMARY), space::horizontal()].spacing(6).align_y(Alignment::Center);
    if props.has_resync_gap {
        header = header.push(container(text(s.label_resync_gap).size(11).color(ESTIMATE_AMBER)).padding([2, 8]).style(badge_style(ESTIMATE_AMBER)));
    }
    let (export_label, export_tip, tip_accent) = match props.export_eligibility {
        ExportEligibility::Ready { visible_count, is_single_point } => (
            format!("↓ {} ({visible_count})", s.btn_export_log),
            if is_single_point { s.export_tooltip_single_point } else { s.export_tooltip_ready },
            SELECTION_BLUE,
        ),
        ExportEligibility::Busy => (s.btn_exporting_log.to_string(), s.btn_exporting_log, SELECTION_BLUE),
        ExportEligibility::DisabledAllHidden => (format!("↓ {}", s.btn_export_log), s.export_tooltip_all_hidden, ESTIMATE_AMBER),
        ExportEligibility::DisabledNoData => (format!("↓ {}", s.btn_export_log), s.export_tooltip_no_data, BORDER),
    };
    let mut export_btn = button(text(export_label).size(10).color(if props.export_eligibility.is_enabled() { INK_PRIMARY } else { INK_MUTED }))
        .padding([2, 8])
        .style(nav_button(false));
    if props.export_eligibility.is_enabled() {
        export_btn = export_btn.on_press(Message::ExportVisibleLog);
    }
    let export_with_tip = tooltip(export_btn, text(export_tip).size(11).color(INK_PRIMARY), tooltip::Position::Bottom)
        .padding(6.0)
        .gap(6.0)
        .style(legend_tooltip_style(tip_accent));
    header = header.push(export_with_tip);
    if any_visible {
        header = header.push(button(text(s.chart_hide_all_lines).size(10)).padding([2, 7]).style(nav_button(false)).on_press(Message::HideAllSeries));
    }
    if !props.hidden_series.is_empty() {
        header = header.push(button(text(s.chart_show_all_lines).size(10)).padding([2, 7]).style(nav_button(false)).on_press(Message::ShowAllSeries));
    }
    header = header
        .push(button(text(s.chart_scale_linear).size(10)).padding([2, 7]).style(nav_button(props.scale_mode == YScaleMode::Linear)).on_press(Message::SetChartScale(YScaleMode::Linear)))
        .push(button(text(s.chart_scale_log).size(10).font(Font::MONOSPACE)).padding([2, 7]).style(nav_button(props.scale_mode == YScaleMode::Log)).on_press(Message::SetChartScale(YScaleMode::Log)));
    let depth = level_depth(props.drive, props.current_path);
    let mut back_btn = button(text(format!("← {}", s.btn_back_parent)).size(11)).padding([2, 8]).style(nav_button(false));
    if depth > 0 {
        back_btn = back_btn.on_press(Message::NavigateUp);
    }
    let mut breadcrumb_row = row![
        back_btn,
        container(text(format!("L{}", depth + 1)).size(10.5).font(Font::MONOSPACE).color(SELECTION_BLUE)).padding([2, 6]).style(badge_style(SELECTION_BLUE)),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    let segments = build_breadcrumb_segments(props.drive, props.current_path);
    let seg_len = segments.len();
    for (idx, (label, seg_path)) in segments.into_iter().enumerate() {
        if idx > 0 {
            breadcrumb_row = breadcrumb_row.push(text("›").size(12).color(INK_MUTED));
        }
        let is_current = idx + 1 == seg_len;
        let mut crumb = button(text(label).size(11).font(Font::MONOSPACE)).padding([2, 7]).style(nav_button(is_current));
        if !is_current {
            crumb = crumb.on_press(Message::NavigateBreadcrumb(seg_path));
        }
        breadcrumb_row = breadcrumb_row.push(crumb);
    }
    let point_timestamps = props
        .level_report
        .map(|r| r.point_timestamps.clone())
        .filter(|v| v.len() >= 2)
        .unwrap_or_else(|| build_grid_timestamps(props.fallback_range, props.fallback_segments));
    let mut legend_row = row![].spacing(6).align_y(Alignment::Center);
    for (idx, item) in series_vec.iter().enumerate() {
        let visible = !is_series_hidden(props.hidden_series, &item.path);
        let isolated = is_series_isolated(props.hidden_series, &all_paths, &item.path);
        let col = series_color(idx);
        let name = series_display_label(item, props.current_path, s.label_direct_files);
        let glyph = if item.entry_kind == LevelEntryKind::Directory { "●" } else { "◆" };
        let size_label = if is_deleted_level_entry(item.current_size_bytes, item.net_delta_bytes, item.entry_kind) {
            s.label_deleted_status.to_string()
        } else {
            format_bytes(item.current_size_bytes)
        };
        let label = format!("{glyph} {} ({})", name, size_label);
        let chip_btn = button(text(label).size(10.5).font(Font::MONOSPACE))
            .padding([2, 7])
            .style(legend_chip_button(col, visible, isolated))
            .on_press(Message::ToggleSeriesVisibility(item.path.clone()));
        let interactive_chip = mouse_area(chip_btn).on_right_press(Message::IsolateSeriesVisibility(item.path.clone()));
        let tip_msg = if isolated { s.chart_legend_hint_isolated } else { s.chart_legend_hint };
        let chip_with_tip = tooltip(interactive_chip, text(tip_msg).size(11).color(INK_PRIMARY), tooltip::Position::Top)
            .padding(6.0)
            .gap(6.0)
            .style(legend_tooltip_style(col));
        legend_row = legend_row.push(chip_with_tip);
    }
    let body: Element<'a, Message> = if props.is_loading && props.level_report.is_none() {
        container(view_panel_loading(s.loading_timeline, props.loading_phase))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    } else {
        Canvas::new(MultiLineStorageChart {
            drive: props.drive.to_string(),
            current_path: props.current_path.to_string(),
            point_timestamps,
            series: series_vec.clone(),
            hidden_series: props.hidden_series.clone(),
            selection: props.selection,
            scale_mode: props.scale_mode,
            lang: props.lang,
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    };
    let nav_bar = scrollable(breadcrumb_row).direction(scrollable::Direction::Horizontal(scrollable::Scrollbar::new().width(3).scroller_width(3)));
    let mut col = column![header, nav_bar, body].spacing(5).width(Length::Fill).height(Length::Fill);
    if !series_vec.is_empty() {
        let legend_scroll = scrollable(legend_row).direction(scrollable::Direction::Horizontal(scrollable::Scrollbar::new().width(3).scroller_width(3)));
        col = col.push(legend_scroll);
    }
    container(col).padding([10, 14]).width(Length::Fill).height(Length::FillPortion(56)).style(panel_style).into()
}

/// Returns true when segment `(idx - 1 -> idx)` is flat (no size or delta change).
pub fn is_flat_segment(item: &FolderSeriesDto, idx: usize) -> bool {
    if idx == 0 || idx >= item.point_sizes.len() {
        return false;
    }
    item.point_sizes[idx] == item.point_sizes[idx - 1] && item.bucket_deltas.get(idx - 1).copied().unwrap_or(0) == 0
}

/// Computes stroke color by dimming flat horizontal runs while preserving vivid sloped transitions.
pub fn segment_stroke_color(base: Color, is_flat: bool, is_hovered: bool) -> Color {
    if is_flat {
        Color { a: if is_hovered { FLAT_SEGMENT_HOVER_ALPHA } else { FLAT_SEGMENT_ALPHA }, ..base }
    } else {
        base
    }
}

fn build_filtered_line_path<F: Fn(usize) -> bool>(points: &[Point], include_seg: F) -> Option<Path> {
    let mut has_any = false;
    let path = Path::new(|b| {
        let mut active_run = false;
        for seg_idx in 1..points.len() {
            if include_seg(seg_idx) {
                if !active_run {
                    b.move_to(points[seg_idx - 1]);
                    active_run = true;
                }
                b.line_to(points[seg_idx]);
                has_any = true;
            } else {
                active_run = false;
            }
        }
    });
    has_any.then_some(path)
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
        assert_eq!(TimelinePreset::Last30d.point_count(), 31);
        assert_eq!(TimelinePreset::Last90d.point_count(), 46);
        assert_eq!(TimelinePreset::Last365d.point_count(), 53);
        let r365 = TimelinePreset::Last365d.chart_range(1_800_000_000);
        assert_eq!(r365.end_ts - r365.start_ts, 365 * 86_400);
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
            entry_kind: LevelEntryKind::Directory,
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
            entry_kind: LevelEntryKind::Directory,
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
            entry_kind: LevelEntryKind::Directory,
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
        let crumbs = build_breadcrumb_segments("c:", r"C:\Users\dev");
        assert_eq!(crumbs, vec![(r"C:\".to_string(), r"C:\".to_string()), ("Users".to_string(), r"C:\Users".to_string()), ("dev".to_string(), r"C:\Users\dev".to_string())]);
        let ceiling = compute_positive_y_ceiling(&series, &HashSet::new());
        let (plot_w, plot_h, plot_bottom) = plot_bounds(Size::new(500.0, HERO_CANVAS_HEIGHT));
        const { assert!(PAD_TOP - SEL_OUTSET_Y > 10.0); }
        assert!(plot_bottom + SEL_OUTSET_Y + 12.0 <= HERO_CANVAS_HEIGHT);
        let docker_mid_x = PAD_LEFT + index_to_x(1, 4, plot_w);
        let docker_y = PAD_TOP + plot_h * (1.0 - y_value_to_norm(32 * gib, ceiling, YScaleMode::Linear));
        let (_, hit, _) = hit_test_series_line(&series, &HashSet::new(), 4, Size::new(500.0, HERO_CANVAS_HEIGHT), Point::new(docker_mid_x, docker_y), YScaleMode::Linear).unwrap();
        assert_eq!(hit.path, r"C:\Docker");
        assert!(is_drillable_series(hit, r"C:\"));
        assert!(!is_drillable_series(hit, r"C:\Docker"));
        assert!(hit_test_series_line(&series, &HashSet::new(), 4, Size::new(500.0, HERO_CANVAS_HEIGHT), Point::new(docker_mid_x, PAD_TOP + 2.0), YScaleMode::Linear).is_none());
        assert!(is_flat_segment(&series[0], 1));
        assert!(!is_flat_segment(&series[0], 2));
        assert!(is_flat_segment(&series[0], 3));
        let base_col = series_color(0);
        let flat_col = segment_stroke_color(base_col, true, false);
        let flat_hover = segment_stroke_color(base_col, true, true);
        let sloped_col = segment_stroke_color(base_col, false, false);
        assert!(flat_col.a < flat_hover.a && flat_hover.a < sloped_col.a);
        assert!((sloped_col.a - 1.0).abs() < 1e-5);
        let file_series = FolderSeriesDto {
            path: r"C:\pagefile.sys".to_string(),
            dir_frn: Frn(99),
            net_delta_bytes: 4 * gib as i64,
            moved_bytes: 0,
            current_size_bytes: 8 * gib,
            estimate_status: EstimateStatus::Exact,
            root_cause_id: None,
            bucket_deltas: vec![0, 4 * gib as i64, 0],
            bucket_moved: vec![0, 0, 0],
            point_sizes: vec![4 * gib, 4 * gib, 8 * gib, 8 * gib],
            entry_kind: LevelEntryKind::DirectFile,
        };
        let other_direct = FolderSeriesDto {
            path: r"C:\".to_string(),
            dir_frn: Frn(5),
            net_delta_bytes: 2 * mib as i64,
            moved_bytes: 0,
            current_size_bytes: 2 * mib,
            estimate_status: EstimateStatus::Exact,
            root_cause_id: None,
            bucket_deltas: vec![0, 2 * mib as i64, 0],
            bucket_moved: vec![0, 0, 0],
            point_sizes: vec![0, 0, 2 * mib, 2 * mib],
            entry_kind: LevelEntryKind::OtherDirectFiles,
        };
        assert!(!is_drillable_series(&file_series, r"C:\"));
        assert!(!is_drillable_series(&other_direct, r"C:\"));
        assert!(matches!(resolve_line_click_message("C:", r"C:\", &series[0], mouse::Button::Left), Some(Message::SelectInspectFolder { drive, path }) if drive == "C:" && path == r"C:\Docker"));
        assert!(matches!(resolve_line_click_message("C:", r"C:\", &series[0], mouse::Button::Right), Some(Message::DrillDownFolder(path)) if path == r"C:\Docker"));
        assert!(matches!(resolve_line_click_message("C:", r"C:\", &file_series, mouse::Button::Left), Some(Message::SelectInspectFolder { drive, path }) if drive == "C:" && path == r"C:\pagefile.sys"));
        assert!(resolve_line_click_message("C:", r"C:\", &file_series, mouse::Button::Right).is_none());
        assert!(resolve_line_click_message("C:", r"C:\", &other_direct, mouse::Button::Right).is_none());
        assert_eq!(series_display_label(&file_series, r"C:\", "[Other direct files]"), "pagefile.sys");
        assert_eq!(series_display_label(&other_direct, r"C:\", "[Other direct files]"), "[Other direct files]");
        let level_report = FolderLevelReport {
            volume_id: 1,
            parent_path: r"C:\".to_string(),
            depth: 0,
            range: QueryRange { start_ts: 0, end_ts: 300 },
            point_timestamps: vec![0, 100, 200, 300],
            series: vec![series[1].clone(), file_series.clone(), series[0].clone()],
            direct_series: Some(other_direct),
            window_files: Vec::new(),
            segment_tracked_deltas: vec![0, 0, 0],
            segment_hidden_deltas: vec![0, 0, 0],
            segment_added_bytes: vec![0, 0, 0],
            segment_removed_bytes: vec![0, 0, 0],
            segment_event_counts: vec![0, 0, 0],
            tracked_delta_bytes: 0,
            hidden_delta_bytes: 0,
            resync_gaps: Vec::new(),
            has_estimated: false,
            cursor_delta_id: 0,
            cursor_file_id: 0,
            cursor_snapshot_id: 0,
        };
        let ranked = build_chart_series(Some(&level_report));
        assert_eq!(ranked.len(), 4);
        assert_eq!(ranked[0].path, r"C:\Docker");
        assert_eq!(ranked[1].path, r"C:\pagefile.sys");
        assert_eq!(ranked[2].path, r"C:\Cargo");
        assert_eq!(ranked[3].entry_kind, LevelEntryKind::OtherDirectFiles);
        let paths: Vec<String> = vec![r"C:\Docker".to_string(), r"C:\Cargo".to_string(), r"C:\pagefile.sys".to_string()];
        let mut hidden = HashSet::new();
        toggle_series_visibility(&mut hidden, &paths[1]);
        assert_eq!(hidden, HashSet::from([r"C:\Cargo".to_string()]));
        toggle_series_visibility(&mut hidden, &paths[1]);
        assert!(hidden.is_empty());
        toggle_isolate_series(&mut hidden, &paths, &paths[0]);
        assert!(is_series_isolated(&hidden, &paths, &paths[0]));
        assert_eq!(hidden, HashSet::from([r"C:\Cargo".to_string(), r"C:\pagefile.sys".to_string()]));
        toggle_isolate_series(&mut hidden, &paths, &paths[1]);
        assert!(is_series_isolated(&hidden, &paths, &paths[1]));
        assert_eq!(hidden, HashSet::from([r"C:\Docker".to_string(), r"C:\pagefile.sys".to_string()]));
        toggle_isolate_series(&mut hidden, &paths, &paths[1]);
        assert!(hidden.is_empty());
        let single_path = vec![r"C:\Only".to_string()];
        toggle_series_visibility(&mut hidden, &single_path[0]);
        assert!(hidden.contains(&single_path[0]));
        toggle_isolate_series(&mut hidden, &single_path, &single_path[0]);
        assert!(hidden.is_empty());
        hide_all_series(&mut hidden, &paths);
        assert_eq!(hidden.len(), 3);
        toggle_series_visibility(&mut hidden, &paths[0]);
        toggle_series_visibility(&mut hidden, &paths[2]);
        assert_eq!(hidden, HashSet::from([r"C:\Cargo".to_string()]));
    }
}
