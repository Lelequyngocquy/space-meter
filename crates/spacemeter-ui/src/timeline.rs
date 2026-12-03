use crate::app::Message;
use crate::format::{format_clock_hm, format_duration_human, format_short_datetime, format_signed_bytes};
use crate::i18n::strings;
use crate::loading::view_panel_loading;
use crate::theme::{
    amber_banner_style, amber_button, badge_style, panel_style, BORDER, CANVAS_BG, ESTIMATE_AMBER, GROWTH_RED,
    INK_MUTED, INK_PRIMARY, REDUCTION_GREEN, SELECTION_BLUE, SURFACE,
};
use iced::border::Radius;
use iced::mouse;
use iced::widget::canvas::{self, gradient, Canvas, Frame, Geometry, Gradient, LineJoin, Path, Stroke, Text};
use iced::widget::{button, column, container, row, space, text};
use iced::{Alignment, Color, Element, Event, Font, Length, Point, Rectangle, Renderer, Size, Theme};
use spacemeter_core::{AppLanguage, QueryRange, RootCauseMatcher, TimelineBucket};
use std::fmt;

const PAD_LEFT: f32 = 66.0;
const PAD_RIGHT: f32 = 18.0;
const PAD_TOP: f32 = 28.0;
const PAD_BOTTOM: f32 = 26.0;

/// Predefined quick-select intervals for the Top Bar dropdown and Time-Travel Chart.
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

    /// Returns the selected `[T1 -> T2]` query range anchored at `now_ts`.
    pub fn selection_range(self, now_ts: i64) -> QueryRange {
        let secs = match self {
            Self::Last15m => 15 * 60,
            Self::Last1h => 3600,
            Self::Last24h => 24 * 3600,
            Self::Last7d => 7 * 24 * 3600,
            Self::Custom => 6 * 3600,
        };
        QueryRange { start_ts: now_ts - secs, end_ts: now_ts }
    }

    /// Returns the broader timeline canvas range shown behind the brush selector.
    pub fn overview_range(self, now_ts: i64) -> QueryRange {
        let secs = match self {
            Self::Last15m => 2 * 3600,
            Self::Last1h => 6 * 3600,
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

/// Prominent peak or drop annotation rendered directly on the timeline curve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeakCallout {
    pub bucket_idx: usize,
    pub ts: i64,
    pub net_delta_bytes: i64,
    pub label: String,
    pub is_growth: bool,
}

/// Maps a Unix timestamp inside `window` to a horizontal pixel X coordinate in `[0.0, width]`.
pub fn ts_to_x(ts: i64, window: QueryRange, width: f32) -> f32 {
    let span = (window.end_ts - window.start_ts).max(1) as f64;
    let frac = ((ts - window.start_ts) as f64 / span).clamp(0.0, 1.0);
    (frac * width as f64) as f32
}

/// Maps a horizontal pixel X coordinate in `[0.0, width]` back to a clamped Unix timestamp.
pub fn x_to_ts(x: f32, window: QueryRange, width: f32) -> i64 {
    if width <= 0.0 {
        return window.start_ts;
    }
    let frac = (x / width).clamp(0.0, 1.0) as f64;
    let span = (window.end_ts - window.start_ts).max(1) as f64;
    window.start_ts + (frac * span).round() as i64
}

/// Normalizes two dragged timestamps into an ordered `QueryRange` clamped within `window` (min 60s).
pub fn normalize_selection(a_ts: i64, b_ts: i64, window: QueryRange) -> QueryRange {
    let lo = a_ts.min(b_ts).clamp(window.start_ts, window.end_ts);
    let hi = a_ts.max(b_ts).clamp(window.start_ts, window.end_ts);
    if hi - lo < 60 {
        let expanded_hi = (lo + 60).min(window.end_ts);
        let expanded_lo = (expanded_hi - 60).max(window.start_ts);
        QueryRange { start_ts: expanded_lo, end_ts: expanded_hi }
    } else {
        QueryRange { start_ts: lo, end_ts: hi }
    }
}

/// Extracts up to 3 well-spaced peak/drop callout annotations from timeline buckets.
pub fn extract_peak_callouts(buckets: &[TimelineBucket], matcher: &RootCauseMatcher, lang: AppLanguage) -> Vec<PeakCallout> {
    if buckets.is_empty() {
        return Vec::new();
    }
    let mut candidates: Vec<(usize, i64, bool)> = buckets
        .iter()
        .enumerate()
        .filter_map(|(idx, b)| {
            let net = b.growth_bytes.saturating_sub(b.freed_bytes);
            if net == 0 { None } else { Some((idx, net, net > 0)) }
        })
        .collect();
    candidates.sort_by_key(|a| std::cmp::Reverse(a.1.unsigned_abs()));
    let min_gap = (buckets.len() / 6).max(3);
    let mut picked: Vec<PeakCallout> = Vec::new();
    for (idx, net, is_growth) in candidates {
        if picked.len() >= 3 {
            break;
        }
        if picked.iter().any(|p| p.bucket_idx.abs_diff(idx) < min_gap) {
            continue;
        }
        let b = &buckets[idx];
        let cause_name = resolve_callout_name(b, matcher, lang);
        picked.push(PeakCallout {
            bucket_idx: idx,
            ts: b.start_ts,
            net_delta_bytes: net,
            label: format!("{cause_name} ({})", format_signed_bytes(net)),
            is_growth,
        });
    }
    picked.sort_by_key(|c| c.bucket_idx);
    picked
}

fn resolve_callout_name(bucket: &TimelineBucket, matcher: &RootCauseMatcher, lang: AppLanguage) -> String {
    if let Some(id) = &bucket.peak_root_cause_id {
        if let Some(rule) = matcher.rule_by_id(id) {
            return if lang == AppLanguage::Vi { rule.title_vi.clone() } else { rule.title_en.clone() };
        }
    }
    if let Some(path) = &bucket.peak_path {
        if let Some(rule) = matcher.match_path(path) {
            return if lang == AppLanguage::Vi { rule.title_vi.clone() } else { rule.title_en.clone() };
        }
        let parts: Vec<&str> = path.split('\\').filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2 {
            return format!("{}\\{}", parts[parts.len() - 2], parts[parts.len() - 1]);
        }
        if let Some(last) = parts.last() {
            return (*last).to_string();
        }
    }
    if bucket.growth_bytes >= bucket.freed_bytes { "Disk Spike".to_string() } else { "Space Freed".to_string() }
}

/// Evaluates Catmull-Rom smooth spline points `(x, y_val)` from raw bucket values.
pub fn sample_smooth_curve(values: &[f64], plot_left: f32, plot_w: f32, steps_per_seg: usize) -> Vec<(f32, f64)> {
    let n = values.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![(plot_left, values[0]), (plot_left + plot_w, values[0])];
    }
    let steps = steps_per_seg.max(2);
    let mut out = Vec::with_capacity((n - 1) * steps + 1);
    for i in 0..(n - 1) {
        let p0 = values[i.saturating_sub(1)];
        let p1 = values[i];
        let p2 = values[i + 1];
        let p3 = values[(i + 2).min(n - 1)];
        let x1 = plot_left + (i as f32 / (n - 1) as f32) * plot_w;
        let x2 = plot_left + ((i + 1) as f32 / (n - 1) as f32) * plot_w;
        for s in 0..steps {
            let t = s as f64 / steps as f64;
            let t2 = t * t;
            let t3 = t2 * t;
            let v = 0.5 * ((2.0 * p1) + (-p0 + p2) * t + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2 + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3);
            let lo = p1.min(p2);
            let hi = p1.max(p2);
            let overshoot = (hi - lo) * 0.15;
            let clamped = v.clamp(lo - overshoot, hi + overshoot);
            out.push((x1 + (x2 - x1) * t as f32, clamped));
        }
    }
    out.push((plot_left + plot_w, values[n - 1]));
    out
}

/// Splits sampled curve points cleanly into contiguous positive (`> 0`) and negative (`< 0`) runs at exact zero crossings.
pub fn split_polarity_runs(samples: &[(f32, f64)]) -> Vec<(bool, Vec<(f32, f64)>)> {
    if samples.len() < 2 {
        return Vec::new();
    }
    let mut runs: Vec<(bool, Vec<(f32, f64)>)> = Vec::new();
    let mut cur_pos = samples[0].1 >= 0.0;
    let mut cur_pts = vec![samples[0]];
    for &(x1, y1) in &samples[1..] {
        let (x0, y0) = *cur_pts.last().unwrap();
        let next_pos = y1 >= 0.0;
        if (y0 > 0.0 && y1 < 0.0) || (y0 < 0.0 && y1 > 0.0) {
            let frac = (y0 / (y0 - y1)) as f32;
            let xz = x0 + (x1 - x0) * frac;
            cur_pts.push((xz, 0.0));
            runs.push((cur_pos, cur_pts));
            cur_pos = next_pos;
            cur_pts = vec![(xz, 0.0), (x1, y1)];
        } else {
            cur_pts.push((x1, y1));
        }
    }
    if cur_pts.len() >= 2 {
        runs.push((cur_pos, cur_pts));
    }
    runs
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragKind {
    LeftHandle,
    RightHandle,
    PanWindow { offset_start: i64, span: i64 },
    NewBrush { anchor_ts: i64 },
}

#[derive(Debug, Default)]
pub struct TimelineInteraction {
    drag: Option<DragKind>,
    preview: Option<QueryRange>,
}

/// Hero smooth-curve Time-Travel Interval Timeline canvas matching `docs/ui.txt`.
pub struct TimeTravelChart {
    pub buckets: Vec<TimelineBucket>,
    pub overview: QueryRange,
    pub selected: QueryRange,
    pub callouts: Vec<PeakCallout>,
    pub lang: AppLanguage,
}

impl TimeTravelChart {
    fn compute_selected_net_delta(&self, range: QueryRange) -> i64 {
        let mut net = 0i64;
        for b in &self.buckets {
            if b.end_ts >= range.start_ts && b.start_ts <= range.end_ts {
                net = net.saturating_add(b.growth_bytes.saturating_sub(b.freed_bytes));
            }
        }
        net
    }
}

impl canvas::Program<Message> for TimeTravelChart {
    type State = TimelineInteraction;

    fn update(&self, state: &mut Self::State, event: &Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<Message>> {
        let Event::Mouse(mouse_event) = event else { return None; };
        let plot_w = (bounds.width - PAD_LEFT - PAD_RIGHT).max(20.0);
        match mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let pos = cursor.position_in(bounds)?;
                if pos.x < PAD_LEFT - 10.0 || pos.x > PAD_LEFT + plot_w + 10.0 {
                    return None;
                }
                let x_in_plot = (pos.x - PAD_LEFT).clamp(0.0, plot_w);
                let ts = x_to_ts(x_in_plot, self.overview, plot_w);
                let sel_x0 = PAD_LEFT + ts_to_x(self.selected.start_ts, self.overview, plot_w);
                let sel_x1 = PAD_LEFT + ts_to_x(self.selected.end_ts, self.overview, plot_w);
                let drag = if (pos.x - sel_x0).abs() <= 11.0 {
                    DragKind::LeftHandle
                } else if (pos.x - sel_x1).abs() <= 11.0 {
                    DragKind::RightHandle
                } else if pos.x > sel_x0 + 11.0 && pos.x < sel_x1 - 11.0 {
                    DragKind::PanWindow { offset_start: ts - self.selected.start_ts, span: self.selected.end_ts - self.selected.start_ts }
                } else {
                    DragKind::NewBrush { anchor_ts: ts }
                };
                state.drag = Some(drag);
                state.preview = Some(self.selected);
                Some(canvas::Action::request_redraw().and_capture())
            }
            mouse::Event::CursorMoved { .. } => {
                if let Some(drag) = state.drag {
                    if let Some(pos) = cursor.position() {
                        let rel_x = (pos.x - bounds.x - PAD_LEFT).clamp(0.0, plot_w);
                        let ts = x_to_ts(rel_x, self.overview, plot_w);
                        let next = match drag {
                            DragKind::LeftHandle => normalize_selection(ts, self.selected.end_ts, self.overview),
                            DragKind::RightHandle => normalize_selection(self.selected.start_ts, ts, self.overview),
                            DragKind::PanWindow { offset_start, span } => {
                                let lo = (ts - offset_start).clamp(self.overview.start_ts, (self.overview.end_ts - span).max(self.overview.start_ts));
                                QueryRange { start_ts: lo, end_ts: (lo + span).min(self.overview.end_ts) }
                            }
                            DragKind::NewBrush { anchor_ts } => normalize_selection(anchor_ts, ts, self.overview),
                        };
                        state.preview = Some(next);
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
                let committed = state.preview.take().unwrap_or(self.selected);
                Some(canvas::Action::publish(Message::TimelineRangeSelected(committed)).and_capture())
            }
            _ => None,
        }
    }

    fn draw(&self, state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, cursor: mouse::Cursor) -> Vec<Geometry> {
        let s = strings(self.lang);
        let mut frame = Frame::new(renderer, bounds.size());
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), SURFACE);
        let plot_w = (bounds.width - PAD_LEFT - PAD_RIGHT).max(40.0);
        let plot_h = (bounds.height - PAD_TOP - PAD_BOTTOM).max(40.0);
        let plot_bottom = PAD_TOP + plot_h;
        let net_vals: Vec<f64> = self.buckets.iter().map(|b| b.growth_bytes.saturating_sub(b.freed_bytes) as f64).collect();
        let raw_max = net_vals.iter().copied().fold(0.0f64, f64::max);
        let raw_min = net_vals.iter().copied().fold(0.0f64, f64::min);
        let (y_min, y_max) = nice_y_bounds(raw_min, raw_max);
        let y_to_px = |v: f64| -> f32 {
            let norm = ((v - y_min) / (y_max - y_min).max(1.0)).clamp(0.0, 1.0);
            PAD_TOP + plot_h * (1.0 - norm as f32)
        };
        let zero_y = y_to_px(0.0);
        let grid_color = Color { a: 0.45, ..BORDER };
        for step_i in 0..=6 {
            let frac = step_i as f64 / 6.0;
            let val = y_min + (y_max - y_min) * frac;
            let py = y_to_px(val);
            let is_zero = (py - zero_y).abs() < 3.0;
            frame.stroke(&Path::line(Point::new(PAD_LEFT, py), Point::new(PAD_LEFT + plot_w, py)), Stroke::default().with_color(grid_color).with_width(0.8));
            if !is_zero {
                frame.fill_text(Text { content: format_axis_gb(val), position: Point::new(8.0, py - 6.0), color: INK_MUTED, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
            }
        }
        frame.stroke(&Path::line(Point::new(PAD_LEFT, zero_y), Point::new(PAD_LEFT + plot_w, zero_y)), Stroke::default().with_color(Color::from_rgba(0.545, 0.580, 0.620, 0.55)).with_width(1.2));
        frame.fill_text(Text { content: "0 GB".to_string(), position: Point::new(8.0, zero_y - 6.0), color: INK_PRIMARY, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
        let x_ticks = 9usize;
        for i in 0..=x_ticks {
            let frac = i as f32 / x_ticks as f32;
            let gx = PAD_LEFT + frac * plot_w;
            frame.stroke(&Path::line(Point::new(gx, PAD_TOP), Point::new(gx, plot_bottom)), Stroke::default().with_color(Color { a: 0.30, ..BORDER }).with_width(0.8));
            let tick_ts = x_to_ts(frac * plot_w, self.overview, plot_w);
            frame.fill_text(Text { content: format_clock_hm(tick_ts), position: Point::new((gx - 16.0).max(PAD_LEFT), plot_bottom + 7.0), color: INK_MUTED, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
        }
        let samples = sample_smooth_curve(&net_vals, PAD_LEFT, plot_w, 8);
        let runs = split_polarity_runs(&samples);
        let red_grad = Gradient::Linear(
            gradient::Linear::new(Point::new(0.0, PAD_TOP), Point::new(0.0, zero_y))
                .add_stop(0.0, Color { a: 0.44, ..GROWTH_RED })
                .add_stop(1.0, Color { a: 0.02, ..GROWTH_RED }),
        );
        let green_grad = Gradient::Linear(
            gradient::Linear::new(Point::new(0.0, zero_y), Point::new(0.0, plot_bottom))
                .add_stop(0.0, Color { a: 0.02, ..REDUCTION_GREEN })
                .add_stop(1.0, Color { a: 0.38, ..REDUCTION_GREEN }),
        );
        for (is_pos, pts) in &runs {
            if pts.len() < 2 {
                continue;
            }
            let area = Path::new(|b| {
                b.move_to(Point::new(pts[0].0, zero_y));
                for &(px, pv) in pts {
                    b.line_to(Point::new(px, y_to_px(pv)));
                }
                b.line_to(Point::new(pts[pts.len() - 1].0, zero_y));
                b.close();
            });
            frame.fill(&area, if *is_pos { red_grad } else { green_grad });
            let curve = Path::new(|b| {
                for (i, &(px, pv)) in pts.iter().enumerate() {
                    let p = Point::new(px, y_to_px(pv));
                    if i == 0 { b.move_to(p); } else { b.line_to(p); }
                }
            });
            let stroke_col = if *is_pos { GROWTH_RED } else { REDUCTION_GREEN };
            frame.stroke(&curve, Stroke::default().with_color(stroke_col).with_width(2.2).with_line_join(LineJoin::Round));
        }
        let active_sel = state.preview.unwrap_or(self.selected);
        let sel_x0 = PAD_LEFT + ts_to_x(active_sel.start_ts, self.overview, plot_w);
        let sel_x1 = (PAD_LEFT + ts_to_x(active_sel.end_ts, self.overview, plot_w)).max(sel_x0 + 18.0);
        let sel_w = sel_x1 - sel_x0;
        let brush_rect = Path::rounded_rectangle(Point::new(sel_x0, PAD_TOP + 2.0), Size::new(sel_w, plot_h - 4.0), Radius::from(8.0));
        frame.fill(&brush_rect, Color::from_rgba(0.345, 0.651, 1.000, 0.11));
        frame.stroke(&brush_rect, Stroke::default().with_color(SELECTION_BLUE).with_width(1.8));
        for hx in [sel_x0, sel_x1] {
            let handle_y = PAD_TOP + plot_h * 0.5 - 14.0;
            let pill = Path::rounded_rectangle(Point::new(hx - 4.0, handle_y), Size::new(8.0, 28.0), Radius::from(4.0));
            frame.fill(&pill, SELECTION_BLUE);
            frame.stroke(&Path::line(Point::new(hx - 1.2, handle_y + 7.0), Point::new(hx - 1.2, handle_y + 21.0)), Stroke::default().with_color(CANVAS_BG).with_width(1.0));
            frame.stroke(&Path::line(Point::new(hx + 1.2, handle_y + 7.0), Point::new(hx + 1.2, handle_y + 21.0)), Stroke::default().with_color(CANVAS_BG).with_width(1.0));
        }
        let sel_dur = format_duration_human(active_sel.end_ts - active_sel.start_ts);
        let sel_net = self.compute_selected_net_delta(active_sel);
        let top_badge_text = format!("{}: {} | {}: {}", s.chart_selected_period, sel_dur, s.chart_net_delta, format_signed_bytes(sel_net));
        let top_w = (top_badge_text.len() as f32 * 6.6 + 18.0).min(plot_w - 8.0);
        let top_x = (sel_x0 + (sel_w - top_w) * 0.5).clamp(PAD_LEFT + 4.0, PAD_LEFT + plot_w - top_w - 4.0);
        frame.fill(&Path::rounded_rectangle(Point::new(top_x, PAD_TOP - 11.0), Size::new(top_w, 20.0), Radius::from(5.0)), SELECTION_BLUE);
        frame.fill_text(Text { content: top_badge_text, position: Point::new(top_x + 9.0, PAD_TOP - 7.0), color: CANVAS_BG, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
        let bot_text = format!("[T1 === {} === T2 === {}]", format_short_datetime(active_sel.start_ts), format_short_datetime(active_sel.end_ts));
        let bot_w = (bot_text.len() as f32 * 6.4 + 16.0).min(plot_w - 8.0);
        let bot_x = (sel_x0 + (sel_w - bot_w) * 0.5).clamp(PAD_LEFT + 4.0, PAD_LEFT + plot_w - bot_w - 4.0);
        frame.fill(&Path::rounded_rectangle(Point::new(bot_x, plot_bottom - 12.0), Size::new(bot_w, 20.0), Radius::from(5.0)), SELECTION_BLUE);
        frame.fill_text(Text { content: bot_text, position: Point::new(bot_x + 8.0, plot_bottom - 8.0), color: CANVAS_BG, size: iced::Pixels(10.0), font: Font::MONOSPACE, ..Text::default() });
        let n_b = self.buckets.len().max(1);
        for callout in &self.callouts {
            let cx = PAD_LEFT + (callout.bucket_idx as f32 / (n_b.saturating_sub(1).max(1)) as f32) * plot_w;
            let cy = y_to_px(callout.net_delta_bytes as f64);
            let dot_col = if callout.is_growth { GROWTH_RED } else { REDUCTION_GREEN };
            frame.fill(&Path::circle(Point::new(cx, cy), 4.2), dot_col);
            frame.stroke(&Path::circle(Point::new(cx, cy), 4.2), Stroke::default().with_color(INK_PRIMARY).with_width(1.2));
            let label_w = (callout.label.chars().count() as f32 * 6.8 + 18.0).min(240.0);
            let lx = (cx + 10.0).min(PAD_LEFT + plot_w - label_w - 4.0).max(PAD_LEFT + 4.0);
            let ly = if callout.is_growth { (cy - 24.0).max(PAD_TOP + 12.0) } else { (cy + 10.0).min(plot_bottom - 34.0) };
            let pill = Path::rounded_rectangle(Point::new(lx, ly), Size::new(label_w, 22.0), Radius::from(6.0));
            frame.fill(&pill, Color::from_rgba(0.118, 0.145, 0.184, 0.94));
            frame.stroke(&pill, Stroke::default().with_color(Color::from_rgb(0.275, 0.314, 0.369)).with_width(1.0));
            frame.fill_text(Text { content: callout.label.clone(), position: Point::new(lx + 8.0, ly + 4.5), color: INK_PRIMARY, size: iced::Pixels(11.0), ..Text::default() });
        }
        if let Some(pos) = cursor.position_in(bounds) {
            if pos.x >= PAD_LEFT && pos.x <= PAD_LEFT + plot_w && pos.y >= PAD_TOP && pos.y <= plot_bottom && state.drag.is_none() {
                frame.stroke(&Path::line(Point::new(pos.x, PAD_TOP), Point::new(pos.x, plot_bottom)), Stroke::default().with_color(Color::from_rgba(0.90, 0.93, 0.95, 0.25)).with_width(1.0));
            }
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, state: &Self::State, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if state.drag.is_some() {
            return mouse::Interaction::Grabbing;
        }
        let Some(pos) = cursor.position_in(bounds) else { return mouse::Interaction::default(); };
        let plot_w = (bounds.width - PAD_LEFT - PAD_RIGHT).max(20.0);
        let sel_x0 = PAD_LEFT + ts_to_x(self.selected.start_ts, self.overview, plot_w);
        let sel_x1 = PAD_LEFT + ts_to_x(self.selected.end_ts, self.overview, plot_w);
        if (pos.x - sel_x0).abs() <= 11.0 || (pos.x - sel_x1).abs() <= 11.0 {
            mouse::Interaction::ResizingHorizontally
        } else if pos.x > sel_x0 && pos.x < sel_x1 {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::Crosshair
        }
    }
}

fn nice_y_bounds(raw_min: f64, raw_max: f64) -> (f64, f64) {
    let gib = 1_073_741_824.0;
    let hi = if raw_max <= 0.0 { 2.0 * gib } else { (raw_max * 1.25).max(1_048_576.0) };
    let lo = if raw_min >= 0.0 { -(hi * 0.45) } else { (raw_min * 1.25).min(-1_048_576.0) };
    (lo, hi)
}

fn format_axis_gb(val: f64) -> String {
    let gib = 1_073_741_824.0;
    let mib = 1_048_576.0;
    let abs = val.abs();
    let sign = if val < 0.0 { "-" } else { "" };
    if abs >= gib {
        format!("{sign}{:.0} GB", abs / gib)
    } else if abs >= mib {
        format!("{sign}{:.0} MB", abs / mib)
    } else {
        "0 GB".to_string()
    }
}

/// Props passed into `view_timeline_panel` for the Hero Time-Travel Line Chart card.
pub struct TimelinePanelProps<'a> {
    pub buckets: &'a [TimelineBucket],
    pub overview: QueryRange,
    pub selected: QueryRange,
    pub has_resync_gap: bool,
    pub is_loading: bool,
    pub loading_phase: f32,
    pub matcher: &'a RootCauseMatcher,
    pub lang: AppLanguage,
}

/// Renders the Hero `LINE CHART — TIME-TRAVEL INTERVAL TIMELINE` panel.
pub fn view_timeline_panel<'a>(props: TimelinePanelProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let callouts = extract_peak_callouts(props.buckets, props.matcher, props.lang);
    let mut header = row![text(s.chart_timeline_title).size(13).color(INK_PRIMARY), space::horizontal()].align_y(Alignment::Center);
    if props.has_resync_gap {
        header = header.push(container(text(s.label_resync_gap).size(11).color(ESTIMATE_AMBER)).padding([2, 8]).style(badge_style(ESTIMATE_AMBER)));
    }
    let body: Element<'a, Message> = if props.is_loading && props.buckets.is_empty() {
        container(view_panel_loading(s.loading_timeline, props.loading_phase)).width(Length::Fill).height(Length::Fixed(248.0)).into()
    } else {
        Canvas::new(TimeTravelChart {
            buckets: props.buckets.to_vec(),
            overview: props.overview,
            selected: props.selected,
            callouts,
            lang: props.lang,
        })
        .width(Length::Fill)
        .height(Length::Fixed(248.0))
        .into()
    };
    container(column![header, body].spacing(6).width(Length::Fill)).padding([12, 16]).width(Length::Fill).style(panel_style).into()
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

    #[test]
    fn maps_coordinates_splits_curve_polarity_and_extracts_peak_callouts() {
        let win = QueryRange { start_ts: 1000, end_ts: 4600 };
        assert!((ts_to_x(1000, win, 360.0) - 0.0).abs() < 1e-4);
        assert!((ts_to_x(2800, win, 360.0) - 180.0).abs() < 1e-4);
        assert_eq!(x_to_ts(90.0, win, 360.0), 1900);
        let dragged = normalize_selection(3000, 1500, win);
        assert_eq!(dragged, QueryRange { start_ts: 1500, end_ts: 3000 });
        let samples = sample_smooth_curve(&[0.0, 4.0, -2.0, 3.0], 0.0, 300.0, 4);
        let runs = split_polarity_runs(&samples);
        assert!(runs.iter().any(|(is_pos, _)| *is_pos));
        assert!(runs.iter().any(|(is_pos, _)| !*is_pos));
        let mut buckets: Vec<TimelineBucket> = (0..20)
            .map(|i| TimelineBucket { start_ts: 1000 + i * 180, end_ts: 1180 + i * 180, growth_bytes: 0, freed_bytes: 0, has_resync_gap: false, has_estimated: false, peak_path: None, peak_delta_bytes: 0, peak_root_cause_id: None })
            .collect();
        buckets[4].growth_bytes = 6_000_000_000;
        buckets[4].peak_root_cause_id = Some("wsl_docker_vhdx".to_string());
        buckets[12].freed_bytes = 1_800_000_000;
        buckets[12].peak_root_cause_id = Some("windows_update".to_string());
        let callouts = extract_peak_callouts(&buckets, &RootCauseMatcher::builtin(), AppLanguage::En);
        assert_eq!(callouts.len(), 2);
        assert!(callouts[0].is_growth);
        assert!(!callouts[1].is_growth);
    }
}
