use crate::app::Message;
use crate::format::{format_clock_hm, format_signed_bytes};
use crate::i18n::strings;
use crate::theme::{
    badge_style, delta_color, nav_button, series_color, strip_style, ACCENT_STEEL, ADDED_GREEN, CANVAS_BG,
    ESTIMATE_AMBER, INK_MUTED, INK_PRIMARY, REMOVED_RED,
};
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Frame, Geometry, Path, Stroke, Text};
use iced::widget::{button, checkbox, column, container, row, scrollable, space, text};
use iced::{Alignment, Color, Element, Event, Font, Length, Point, Rectangle, Renderer, Size, Theme};
use spacemeter_core::{AppLanguage, EstimateStatus, FolderSeriesReport};
use std::collections::HashSet;

const PAD_LEFT: f32 = 82.0;
const PAD_RIGHT: f32 = 16.0;
const PAD_TOP: f32 = 34.0;
const PAD_BOTTOM: f32 = 24.0;

/// Y-axis aggregation mode for the Multi-Line Folder Delta chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineAxisMode {
    Cumulative,
    PerBucket,
}

/// Prepared single-folder polyline rendered on `FolderLinesCanvas`.
#[derive(Debug, Clone, PartialEq)]
pub struct PlottedSeries {
    pub path: String,
    pub label: String,
    pub color: Color,
    pub values: Vec<i64>,
    pub net_delta_bytes: i64,
    pub moved_bytes: i64,
    pub is_estimated: bool,
    pub root_cause_id: Option<String>,
}

/// Single hovered readout item grouped cleanly by value band and sorted alphabetically.
#[derive(Debug, Clone, PartialEq)]
pub struct HoverRowItem {
    pub path: String,
    pub label: String,
    pub value: i64,
    pub color: Color,
}

/// Builds alphabetically ordered, color-coded plotted folder lines from `report`.
pub fn build_plotted_series(
    report: &FolderSeriesReport,
    axis_mode: LineAxisMode,
    search_query: &str,
    hidden_paths: &HashSet<String>,
) -> Vec<PlottedSeries> {
    let query = search_query.trim().to_ascii_lowercase();
    let mut items: Vec<&spacemeter_core::FolderSeriesDto> = report
        .series
        .iter()
        .filter(|s| query.is_empty() || s.path.to_ascii_lowercase().contains(&query))
        .collect();
    items.sort_by_key(|a| a.path.to_ascii_lowercase());
    items
        .into_iter()
        .enumerate()
        .filter(|(_, dto)| !hidden_paths.contains(&dto.path))
        .map(|(idx, dto)| {
            let values = match axis_mode {
                LineAxisMode::Cumulative => {
                    let mut acc = 0i64;
                    dto.bucket_deltas
                        .iter()
                        .map(|&d| {
                            acc = acc.saturating_add(d);
                            acc
                        })
                        .collect()
                }
                LineAxisMode::PerBucket => dto.bucket_deltas.clone(),
            };
            PlottedSeries {
                path: dto.path.clone(),
                label: compact_folder_label(&dto.path),
                color: series_color(idx),
                values,
                net_delta_bytes: dto.net_delta_bytes,
                moved_bytes: dto.moved_bytes,
                is_estimated: dto.estimate_status == EstimateStatus::Estimated,
                root_cause_id: dto.root_cause_id.clone(),
            }
        })
        .collect()
}

/// Groups active series at `bucket_idx` into horizontal rows ordered by value descending,
/// sorting overlapping/equal-value folders strictly in alphabetical order on the same row.
pub fn group_hover_rows_alphabetical(series: &[PlottedSeries], bucket_idx: usize, y_tolerance_bytes: i64) -> Vec<Vec<HoverRowItem>> {
    let mut active: Vec<HoverRowItem> = series
        .iter()
        .filter_map(|s| {
            let val = *s.values.get(bucket_idx)?;
            if val == 0 && s.net_delta_bytes == 0 {
                return None;
            }
            Some(HoverRowItem { path: s.path.clone(), label: s.label.clone(), value: val, color: s.color })
        })
        .collect();
    active.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase())));
    let tol = y_tolerance_bytes.max(0);
    let mut rows: Vec<Vec<HoverRowItem>> = Vec::new();
    for item in active {
        if let Some(last_row) = rows.last_mut() {
            if (last_row[0].value - item.value).abs() <= tol {
                last_row.push(item);
                continue;
            }
        }
        rows.push(vec![item]);
    }
    for row_group in &mut rows {
        row_group.sort_by_key(|a| a.path.to_ascii_lowercase());
    }
    rows
}

fn compact_folder_label(path: &str) -> String {
    let parts: Vec<&str> = path.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 3 {
        path.to_string()
    } else {
        format!("{}\\...\\{}\\{}", parts[0], parts[parts.len() - 2], parts[parts.len() - 1])
    }
}

fn y_bounds(series: &[PlottedSeries]) -> (f64, f64) {
    let mut min_v = 0i64;
    let mut max_v = 0i64;
    for s in series {
        for &v in &s.values {
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
    }
    if min_v == 0 && max_v == 0 {
        (-1_048_576.0, 1_048_576.0)
    } else {
        let pad_hi = ((max_v as f64) * 0.12).max(1024.0);
        let pad_lo = ((min_v.abs() as f64) * 0.12).max(1024.0);
        ((min_v as f64) - pad_lo, (max_v as f64) + pad_hi)
    }
}

fn val_to_y(val: i64, min_v: f64, max_v: f64, plot_top: f32, plot_h: f32) -> f32 {
    let span = (max_v - min_v).max(1.0);
    let norm = ((val as f64 - min_v) / span).clamp(0.0, 1.0);
    plot_top + plot_h * (1.0 - norm as f32)
}

fn slot_to_x(idx: usize, count: usize, plot_left: f32, plot_w: f32) -> f32 {
    if count <= 1 {
        plot_left + plot_w * 0.5
    } else {
        plot_left + (idx as f32 / (count - 1) as f32) * plot_w
    }
}

/// Interactive multi-line canvas widget for a single drive panel.
pub struct FolderLinesCanvas {
    pub drive: String,
    pub timestamps: Vec<i64>,
    pub series: Vec<PlottedSeries>,
    pub resync_gaps: Vec<i64>,
    pub selected_path: Option<String>,
}

impl FolderLinesCanvas {
    fn hit_test_line(&self, pos: Point, bounds: Rectangle) -> Option<(usize, String)> {
        let count = self.timestamps.len();
        if count == 0 || self.series.is_empty() {
            return None;
        }
        let plot_w = (bounds.width - PAD_LEFT - PAD_RIGHT).max(20.0);
        let plot_h = (bounds.height - PAD_TOP - PAD_BOTTOM).max(20.0);
        let frac = ((pos.x - PAD_LEFT) / plot_w).clamp(0.0, 1.0);
        let slot = ((frac * (count.saturating_sub(1) as f32)).round() as usize).min(count - 1);
        let (min_v, max_v) = y_bounds(&self.series);
        let mut best: Option<(f32, &PlottedSeries)> = None;
        for s in &self.series {
            if let Some(&val) = s.values.get(slot) {
                let y = val_to_y(val, min_v, max_v, PAD_TOP, plot_h);
                let dist = (pos.y - y).abs();
                let is_better = match best {
                    None => dist <= 20.0,
                    Some((bd, bs)) => dist + 1.0 < bd || ((dist - bd).abs() <= 1.0 && s.path.to_ascii_lowercase() < bs.path.to_ascii_lowercase()),
                };
                if is_better {
                    best = Some((dist, s));
                }
            }
        }
        best.map(|(_, s)| (slot, s.path.clone()))
    }
}

impl canvas::Program<Message> for FolderLinesCanvas {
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
                let (_, path) = self.hit_test_line(pos, bounds)?;
                Some(canvas::Action::publish(Message::SelectInspectFolder { drive: self.drive.clone(), path }).and_capture())
            }
            _ => None,
        }
    }

    fn draw(&self, _state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, cursor: mouse::Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), CANVAS_BG);
        let plot_w = (bounds.width - PAD_LEFT - PAD_RIGHT).max(20.0);
        let plot_h = (bounds.height - PAD_TOP - PAD_BOTTOM).max(20.0);
        let count = self.timestamps.len();
        let (min_v, max_v) = y_bounds(&self.series);
        let zero_y = val_to_y(0, min_v, max_v, PAD_TOP, plot_h);
        for tick_val in [max_v as i64, (max_v * 0.5) as i64, 0, (min_v * 0.5) as i64, min_v as i64] {
            let y = val_to_y(tick_val, min_v, max_v, PAD_TOP, plot_h);
            let line_col = if tick_val == 0 { Color::from_rgba(0.545, 0.608, 0.690, 0.55) } else { Color::from_rgba(0.165, 0.212, 0.278, 0.65) };
            let lw = if tick_val == 0 { 1.3 } else { 0.8 };
            frame.stroke(&Path::line(Point::new(PAD_LEFT, y), Point::new(PAD_LEFT + plot_w, y)), Stroke::default().with_color(line_col).with_width(lw));
            let label_col = if tick_val > 0 { ADDED_GREEN } else if tick_val < 0 { REMOVED_RED } else { INK_MUTED };
            frame.fill_text(Text { content: format_signed_bytes(tick_val), position: Point::new(6.0, y - 6.0), color: label_col, size: iced::Pixels(10.0), font: Font::MONOSPACE, ..Text::default() });
        }
        if count >= 2 {
            let tick_steps = 5usize.min(count);
            for i in 0..tick_steps {
                let idx = (i * (count - 1)) / (tick_steps - 1).max(1);
                let x = slot_to_x(idx, count, PAD_LEFT, plot_w);
                frame.fill_text(Text { content: format_clock_hm(self.timestamps[idx]), position: Point::new((x - 16.0).max(PAD_LEFT), PAD_TOP + plot_h + 6.0), color: INK_MUTED, size: iced::Pixels(10.0), font: Font::MONOSPACE, ..Text::default() });
            }
            let first_ts = self.timestamps[0];
            let last_ts = self.timestamps[count - 1];
            let ts_span = (last_ts - first_ts).max(1) as f64;
            for &gap_ts in &self.resync_gaps {
                if gap_ts >= first_ts && gap_ts <= last_ts {
                    let gx = PAD_LEFT + (((gap_ts - first_ts) as f64 / ts_span) as f32) * plot_w;
                    frame.stroke(&Path::line(Point::new(gx, PAD_TOP), Point::new(gx, PAD_TOP + plot_h)), Stroke::default().with_color(ESTIMATE_AMBER).with_width(1.2));
                }
            }
        }
        let hover_pos = cursor.position_in(bounds).filter(|p| p.x >= PAD_LEFT && p.x <= PAD_LEFT + plot_w && p.y >= PAD_TOP && p.y <= PAD_TOP + plot_h);
        let hovered_hit = hover_pos.and_then(|p| self.hit_test_line(p, bounds));
        let focus_path = hovered_hit.as_ref().map(|(_, p)| p.as_str()).or(self.selected_path.as_deref());
        for s in &self.series {
            if s.values.len() < 2 {
                continue;
            }
            let is_focused = focus_path.is_none_or(|fp| fp == s.path.as_str());
            let stroke_col = if is_focused { s.color } else { Color { a: 0.20, ..s.color } };
            let stroke_w = if focus_path == Some(s.path.as_str()) { 3.0 } else { 1.8 };
            let poly = Path::new(|b| {
                for (idx, &val) in s.values.iter().enumerate() {
                    let pt = Point::new(slot_to_x(idx, count, PAD_LEFT, plot_w), val_to_y(val, min_v, max_v, PAD_TOP, plot_h));
                    if idx == 0 {
                        b.move_to(pt);
                    } else {
                        b.line_to(pt);
                    }
                }
            });
            frame.stroke(&poly, Stroke::default().with_color(stroke_col).with_width(stroke_w));
            if focus_path == Some(s.path.as_str()) {
                for (idx, &val) in s.values.iter().enumerate() {
                    if val != 0 {
                        let pt = Point::new(slot_to_x(idx, count, PAD_LEFT, plot_w), val_to_y(val, min_v, max_v, PAD_TOP, plot_h));
                        frame.fill(&Path::circle(pt, 3.0), s.color);
                    }
                }
            }
        }
        if let Some(pos) = hover_pos {
            if count > 0 {
                let frac = ((pos.x - PAD_LEFT) / plot_w).clamp(0.0, 1.0);
                let slot = ((frac * (count.saturating_sub(1) as f32)).round() as usize).min(count - 1);
                let cx = slot_to_x(slot, count, PAD_LEFT, plot_w);
                frame.stroke(&Path::line(Point::new(cx, PAD_TOP), Point::new(cx, PAD_TOP + plot_h)), Stroke::default().with_color(Color::from_rgba(0.91, 0.93, 0.96, 0.35)).with_width(1.0));
                let y_tol = ((max_v - min_v) * 0.04) as i64;
                let grouped = group_hover_rows_alphabetical(&self.series, slot, y_tol);
                let clock = format_clock_hm(self.timestamps[slot]);
                let mut banner_parts = vec![clock];
                for row_group in grouped.iter().take(2) {
                    let inline: Vec<String> = row_group.iter().take(4).map(|item| format!("{} ({})", item.label, format_signed_bytes(item.value))).collect();
                    banner_parts.push(inline.join("  |  "));
                }
                let header_line = banner_parts.join("   ");
                frame.fill_rectangle(Point::new(PAD_LEFT, 4.0), Size::new(plot_w, 22.0), Color::from_rgba(0.086, 0.118, 0.161, 0.92));
                frame.stroke(&Path::rectangle(Point::new(PAD_LEFT, 4.0), Size::new(plot_w, 22.0)), Stroke::default().with_color(ACCENT_STEEL).with_width(0.8));
                frame.fill_text(Text { content: header_line, position: Point::new(PAD_LEFT + 8.0, 9.0), color: INK_PRIMARY, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
            }
        } else {
            let _ = zero_y;
            frame.fill_text(Text { content: format!("{} lines", self.series.len()), position: Point::new(PAD_LEFT + 6.0, 8.0), color: INK_MUTED, size: iced::Pixels(10.5), font: Font::MONOSPACE, ..Text::default() });
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, _state: &Self::State, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if cursor.is_over(bounds) {
            mouse::Interaction::Crosshair
        } else {
            mouse::Interaction::default()
        }
    }
}

/// Props passed into `view_drive_lines` to keep rendering concise and clippy-clean.
pub struct DriveLinesProps<'a> {
    pub drive: &'a str,
    pub report: Option<&'a FolderSeriesReport>,
    pub axis_mode: LineAxisMode,
    pub search_query: &'a str,
    pub hidden_paths: &'a HashSet<String>,
    pub selected_path: Option<&'a str>,
    pub lang: AppLanguage,
}

/// Renders one drive's multi-line delta chart alongside its alphabetically ordered interactive legend.
pub fn view_drive_lines<'a>(props: DriveLinesProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let Some(rep) = props.report else {
        return text(s.label_no_changes).size(12).color(INK_MUTED).into();
    };
    let plotted = build_plotted_series(rep, props.axis_mode, props.search_query, props.hidden_paths);
    let q = props.search_query.trim().to_ascii_lowercase();
    let mut all_sorted: Vec<(usize, &spacemeter_core::FolderSeriesDto)> = rep
        .series
        .iter()
        .filter(|dto| q.is_empty() || dto.path.to_ascii_lowercase().contains(&q))
        .enumerate()
        .collect();
    all_sorted.sort_by_key(|a| a.1.path.to_ascii_lowercase());
    if all_sorted.is_empty() {
        return text(s.label_no_changes).size(12).color(INK_MUTED).into();
    }
    let chart: Element<'a, Message> = Canvas::new(FolderLinesCanvas {
        drive: props.drive.to_string(),
        timestamps: rep.bucket_timestamps.clone(),
        series: plotted,
        resync_gaps: rep.resync_gaps.clone(),
        selected_path: props.selected_path.map(ToString::to_string),
    })
    .width(Length::FillPortion(7))
    .height(Length::Fixed(270.0))
    .into();
    let mut legend = column![text(format!("{} ({})", s.viz_changed_folders, all_sorted.len())).size(12).color(INK_MUTED)].spacing(5);
    for (alpha_idx, (_, dto)) in all_sorted.into_iter().enumerate() {
        let visible = !props.hidden_paths.contains(&dto.path);
        let line_col = series_color(alpha_idx);
        let is_selected = props.selected_path == Some(dto.path.as_str());
        let p_toggle = dto.path.clone();
        let p_select = dto.path.clone();
        let drv = props.drive.to_string();
        let mut item_row = row![
            checkbox(visible).on_toggle(move |_| Message::ToggleSeriesVisibility(p_toggle.clone())).size(14),
            text("●").size(12).color(line_col),
            button(text(compact_folder_label(&dto.path)).size(11).font(Font::MONOSPACE).color(INK_PRIMARY))
                .padding([2, 6])
                .style(nav_button(is_selected))
                .on_press(Message::SelectInspectFolder { drive: drv, path: p_select }),
            space::horizontal(),
            text(format_signed_bytes(dto.net_delta_bytes)).size(11).font(Font::MONOSPACE).color(delta_color(dto.net_delta_bytes)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        if dto.estimate_status == EstimateStatus::Estimated {
            item_row = item_row.push(container(text(s.label_est_badge).size(9).font(Font::MONOSPACE).color(ESTIMATE_AMBER)).padding([1, 4]).style(badge_style(ESTIMATE_AMBER)));
        }
        legend = legend.push(item_row);
    }
    let legend_box = container(scrollable(legend).height(Length::Fixed(258.0))).padding(8).width(Length::FillPortion(4)).style(strip_style);
    row![chart, legend_box].spacing(10).width(Length::Fill).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacemeter_core::{FolderSeriesDto, Frn, QueryRange};

    #[test]
    fn computes_cumulative_vs_per_bucket_and_sorts_overlapping_folders_alphabetically() {
        let rep = FolderSeriesReport {
            volume_id: 1,
            range: QueryRange { start_ts: 1000, end_ts: 2200 },
            max_depth: 5,
            bucket_timestamps: vec![1000, 1400, 1800, 2200],
            series: vec![
                FolderSeriesDto { path: r"C:\Zeta".to_string(), dir_frn: Frn(2), net_delta_bytes: 200, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None, bucket_deltas: vec![100, 100, 0, 0] },
                FolderSeriesDto { path: r"C:\Alpha".to_string(), dir_frn: Frn(1), net_delta_bytes: 200, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None, bucket_deltas: vec![100, 100, 0, 0] },
                FolderSeriesDto { path: r"C:\Beta".to_string(), dir_frn: Frn(3), net_delta_bytes: -50, moved_bytes: 0, estimate_status: EstimateStatus::Exact, root_cause_id: None, bucket_deltas: vec![0, -50, 0, 0] },
            ],
            tracked_delta_bytes: 350,
            hidden_delta_bytes: 0,
            resync_gaps: Vec::new(),
            has_estimated: false,
        };
        let cum = build_plotted_series(&rep, LineAxisMode::Cumulative, "", &HashSet::new());
        assert_eq!(cum[0].path, r"C:\Alpha");
        assert_eq!(cum[0].values, vec![100, 200, 200, 200]);
        assert_eq!(cum[1].path, r"C:\Beta");
        assert_eq!(cum[1].values, vec![0, -50, -50, -50]);
        let per = build_plotted_series(&rep, LineAxisMode::PerBucket, "", &HashSet::new());
        assert_eq!(per[0].values, vec![100, 100, 0, 0]);
        let hover_rows = group_hover_rows_alphabetical(&cum, 1, 10);
        assert_eq!(hover_rows.len(), 2);
        assert_eq!(hover_rows[0].len(), 2);
        assert_eq!(hover_rows[0][0].path, r"C:\Alpha");
        assert_eq!(hover_rows[0][1].path, r"C:\Zeta");
        assert_eq!(hover_rows[1][0].path, r"C:\Beta");
    }
}
