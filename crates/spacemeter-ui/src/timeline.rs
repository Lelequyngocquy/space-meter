use crate::app::Message;
use crate::format::{format_bytes, format_clock_hm, format_signed_bytes};
use crate::i18n::strings;
use crate::theme::{
    amber_banner_style, amber_button, badge_style, nav_button, panel_style, ACCENT_STEEL, BORDER, CANVAS_BG,
    ESTIMATE_AMBER, FREED_SIGNAL, GROWTH_SIGNAL, INK_MUTED, INK_PRIMARY,
};
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Frame, Geometry, Path, Stroke, Text};
use iced::widget::{button, column, container, row, space, text};
use iced::{Alignment, Color, Element, Event, Font, Length, Point, Rectangle, Renderer, Size, Theme};
use spacemeter_core::{AppLanguage, QueryRange, TimelineBucket};

/// Predefined quick-select intervals for the Timeline Scrubber.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelinePreset {
    Last15m,
    Last1h,
    Last24h,
    Last7d,
    Custom,
}

impl TimelinePreset {
    /// Returns the selected `[T1 -> T2]` query range anchored at `now_ts`.
    pub fn selection_range(self, now_ts: i64) -> QueryRange {
        let secs = match self {
            Self::Last15m => 15 * 60,
            Self::Last1h => 3600,
            Self::Last24h => 24 * 3600,
            Self::Last7d => 7 * 24 * 3600,
            Self::Custom => 3600,
        };
        QueryRange { start_ts: now_ts - secs, end_ts: now_ts }
    }

    /// Returns the broader overview timeline window rendered on the scrubber canvas.
    pub fn overview_range(self, now_ts: i64) -> QueryRange {
        let secs = match self {
            Self::Last15m | Self::Last1h => 6 * 3600,
            Self::Last24h => 24 * 3600,
            Self::Last7d => 7 * 24 * 3600,
            Self::Custom => 24 * 3600,
        };
        QueryRange { start_ts: now_ts - secs, end_ts: now_ts }
    }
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

#[derive(Debug, Default)]
pub struct ScrubberInteraction {
    drag_anchor_ts: Option<i64>,
    drag_current_ts: Option<i64>,
}

/// Interactive bipolar storage timeline scrubber rendered on `iced::widget::Canvas`.
pub struct TimelineScrubber<'a> {
    pub buckets: &'a [TimelineBucket],
    pub overview: QueryRange,
    pub selected: QueryRange,
}

impl canvas::Program<Message> for TimelineScrubber<'_> {
    type State = ScrubberInteraction;

    fn update(&self, state: &mut Self::State, event: &Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<Message>> {
        let Event::Mouse(mouse_event) = event else { return None; };
        match mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let pos = cursor.position_in(bounds)?;
                let ts = x_to_ts(pos.x, self.overview, bounds.width);
                state.drag_anchor_ts = Some(ts);
                state.drag_current_ts = Some(ts);
                Some(canvas::Action::request_redraw().and_capture())
            }
            mouse::Event::CursorMoved { .. } => {
                if state.drag_anchor_ts.is_some() {
                    if let Some(pos) = cursor.position() {
                        let rel_x = (pos.x - bounds.x).clamp(0.0, bounds.width);
                        state.drag_current_ts = Some(x_to_ts(rel_x, self.overview, bounds.width));
                    }
                    Some(canvas::Action::request_redraw().and_capture())
                } else if cursor.is_over(bounds) {
                    Some(canvas::Action::request_redraw())
                } else {
                    None
                }
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) => {
                let anchor = state.drag_anchor_ts.take()?;
                let end = state.drag_current_ts.take().unwrap_or(anchor);
                let range = normalize_selection(anchor, end, self.overview);
                Some(canvas::Action::publish(Message::TimelineRangeSelected(range)).and_capture())
            }
            _ => None,
        }
    }

    fn draw(&self, state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, cursor: mouse::Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let w = bounds.width;
        let h = bounds.height;
        let baseline_y = h * 0.56;
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), CANVAS_BG);
        let active_range = match (state.drag_anchor_ts, state.drag_current_ts) {
            (Some(a), Some(b)) => normalize_selection(a, b, self.overview),
            _ => self.selected,
        };
        let sel_x0 = ts_to_x(active_range.start_ts, self.overview, w);
        let sel_x1 = ts_to_x(active_range.end_ts, self.overview, w).max(sel_x0 + 3.0);
        frame.fill_rectangle(Point::new(sel_x0, 0.0), Size::new(sel_x1 - sel_x0, h), Color::from_rgba(0.294, 0.612, 0.886, 0.16));
        let zero_line = Path::line(Point::new(0.0, baseline_y), Point::new(w, baseline_y));
        frame.stroke(&zero_line, Stroke::default().with_color(BORDER).with_width(1.0));
        let max_mag = self.buckets.iter().map(|b| b.growth_bytes.max(b.freed_bytes)).max().unwrap_or(1).max(1) as f64;
        let up_max = (baseline_y - 12.0).max(8.0);
        let down_max = (h - baseline_y - 10.0).max(8.0);
        if !self.buckets.is_empty() {
            let slot_w = w / self.buckets.len() as f32;
            let bar_w = (slot_w - 2.0).max(2.0);
            for (idx, bucket) in self.buckets.iter().enumerate() {
                let x = idx as f32 * slot_w + 1.0;
                if bucket.growth_bytes > 0 {
                    let bh = ((bucket.growth_bytes as f64 / max_mag) as f32 * up_max).max(2.5);
                    frame.fill_rectangle(Point::new(x, baseline_y - bh), Size::new(bar_w, bh), GROWTH_SIGNAL);
                }
                if bucket.freed_bytes > 0 {
                    let bh = ((bucket.freed_bytes as f64 / max_mag) as f32 * down_max).max(2.5);
                    frame.fill_rectangle(Point::new(x, baseline_y + 1.0), Size::new(bar_w, bh), FREED_SIGNAL);
                }
                if bucket.has_estimated {
                    frame.fill(&Path::circle(Point::new(x + bar_w * 0.5, 6.0), 2.2), ESTIMATE_AMBER);
                }
                if bucket.has_resync_gap {
                    let cx = x + bar_w * 0.5;
                    let gap_line = Path::line(Point::new(cx, 10.0), Point::new(cx, h - 4.0));
                    frame.stroke(&gap_line, Stroke::default().with_color(ESTIMATE_AMBER).with_width(1.5));
                }
            }
        }
        let handle_stroke = Stroke::default().with_color(ACCENT_STEEL).with_width(2.0);
        frame.stroke(&Path::line(Point::new(sel_x0, 0.0), Point::new(sel_x0, h)), handle_stroke);
        frame.stroke(&Path::line(Point::new(sel_x1, 0.0), Point::new(sel_x1, h)), handle_stroke);
        if let Some(pos) = cursor.position_in(bounds) {
            frame.stroke(&Path::line(Point::new(pos.x, 0.0), Point::new(pos.x, h)), Stroke::default().with_color(Color::from_rgba(0.91, 0.93, 0.96, 0.35)).with_width(1.0));
            if !self.buckets.is_empty() {
                let b_idx = ((pos.x / w).clamp(0.0, 0.999) * self.buckets.len() as f32) as usize;
                let bucket = &self.buckets[b_idx.min(self.buckets.len() - 1)];
                let readout = format!("{}  +{} / -{}", format_clock_hm(bucket.start_ts), format_bytes(bucket.growth_bytes as u64), format_bytes(bucket.freed_bytes as u64));
                frame.fill_text(Text { content: readout, position: Point::new(8.0, 4.0), color: INK_PRIMARY, size: iced::Pixels(11.0), font: Font::MONOSPACE, ..Text::default() });
            }
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, state: &Self::State, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if state.drag_anchor_ts.is_some() {
            mouse::Interaction::Grabbing
        } else if cursor.is_over(bounds) {
            mouse::Interaction::Crosshair
        } else {
            mouse::Interaction::default()
        }
    }
}

/// Props passed into `view_timeline_panel` for clean single-struct rendering.
pub struct TimelinePanelProps<'a> {
    pub buckets: &'a [TimelineBucket],
    pub overview: QueryRange,
    pub selected: QueryRange,
    pub active_preset: TimelinePreset,
    pub has_resync_gap: bool,
    pub tracked_delta: i64,
    pub hidden_delta: i64,
    pub lang: AppLanguage,
}

/// Renders the Timeline Scrubber bar with presets, selection readout, Resync Gap chip, and interactive canvas.
pub fn view_timeline_panel<'a>(props: TimelinePanelProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let preset_btn = |label: &'static str, preset: TimelinePreset| {
        button(text(label).size(12)).padding([5, 10]).style(nav_button(props.active_preset == preset)).on_press(Message::SelectPreset(preset))
    };
    let presets = row![
        preset_btn(s.preset_15m, TimelinePreset::Last15m),
        preset_btn(s.preset_1h, TimelinePreset::Last1h),
        preset_btn(s.preset_24h, TimelinePreset::Last24h),
        preset_btn(s.preset_7d, TimelinePreset::Last7d),
        container(text(if props.active_preset == TimelinePreset::Custom { s.preset_custom } else { "" }).size(11).color(ACCENT_STEEL)).padding([0, 4]),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    let range_text = text(format!("{} -> {}", format_clock_hm(props.selected.start_ts), format_clock_hm(props.selected.end_ts)))
        .size(12)
        .font(Font::MONOSPACE)
        .color(INK_PRIMARY);
    let tracked_color = if props.tracked_delta > 0 { GROWTH_SIGNAL } else if props.tracked_delta < 0 { FREED_SIGNAL } else { INK_MUTED };
    let stats = row![
        text(format!("{}: {}", s.label_net_tracked, format_signed_bytes(props.tracked_delta))).size(12).font(Font::MONOSPACE).color(tracked_color),
        text(format!("{}: {}", s.label_hidden_vss, format_signed_bytes(props.hidden_delta))).size(12).font(Font::MONOSPACE).color(INK_MUTED),
    ]
    .spacing(16);
    let mut top_row = row![presets, space::horizontal(), range_text, stats].spacing(12).align_y(Alignment::Center);
    if props.has_resync_gap {
        top_row = top_row.push(container(text(s.label_resync_gap).size(11).color(ESTIMATE_AMBER)).padding([3, 8]).style(badge_style(ESTIMATE_AMBER)));
    }
    let scrubber: Element<'a, Message> = Canvas::new(TimelineScrubber { buckets: props.buckets, overview: props.overview, selected: props.selected }).width(Length::Fill).height(Length::Fixed(78.0)).into();
    container(column![top_row, scrubber].spacing(8).width(Length::Fill)).padding([10, 14]).width(Length::Fill).style(panel_style).into()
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
    fn maps_timeline_coordinates_and_clamps_dragged_selection() {
        let win = QueryRange { start_ts: 1000, end_ts: 4600 };
        assert!((ts_to_x(1000, win, 360.0) - 0.0).abs() < 1e-4);
        assert!((ts_to_x(2800, win, 360.0) - 180.0).abs() < 1e-4);
        assert!((ts_to_x(4600, win, 360.0) - 360.0).abs() < 1e-4);
        assert_eq!(x_to_ts(90.0, win, 360.0), 1900);
        let dragged = normalize_selection(3000, 1500, win);
        assert_eq!(dragged, QueryRange { start_ts: 1500, end_ts: 3000 });
        let tiny = normalize_selection(2000, 2010, win);
        assert_eq!(tiny.end_ts - tiny.start_ts, 60);
    }
}
