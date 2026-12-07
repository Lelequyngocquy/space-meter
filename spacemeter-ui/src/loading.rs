use crate::app::Message;
use crate::i18n::strings;
use crate::theme::{
    amber_button, badge_style, panel_style, primary_button, strip_style, BORDER, ESTIMATE_AMBER, GROWTH_RED, INK_MUTED,
    INK_PRIMARY, REDUCTION_GREEN, SELECTION_BLUE,
};
use iced::alignment::Horizontal;
use iced::border::Radius;
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Frame, Geometry, LineCap, Path, Stroke};
use iced::widget::{button, column, container, row, space, text};
use iced::{Alignment, Background, Border, Color, Element, Font, Length, Point, Rectangle, Renderer, Shadow, Size, Theme};
use spacemeter_core::AppLanguage;
use std::f32::consts::TAU;

/// Rotating Windows 11 Fluent circular spinner rendered smoothly on `Canvas`.
pub struct FluentSpinner {
    pub phase: f32,
}

impl canvas::Program<Message> for FluentSpinner {
    type State = ();

    fn draw(&self, _state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, _cursor: mouse::Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let center = Point::new(bounds.width * 0.5, bounds.height * 0.5);
        let radius = (bounds.width.min(bounds.height) * 0.5 - 3.0).max(4.0);
        frame.stroke(&Path::circle(center, radius), Stroke::default().with_color(Color { a: 0.45, ..BORDER }).with_width(2.4));
        let start_a = self.phase * TAU;
        let sweep = TAU * 0.68;
        let steps = 28usize;
        let arc = Path::new(|b| {
            for i in 0..=steps {
                let a = start_a + sweep * (i as f32 / steps as f32);
                let pt = Point::new(center.x + radius * a.cos(), center.y + radius * a.sin());
                if i == 0 { b.move_to(pt); } else { b.line_to(pt); }
            }
        });
        frame.stroke(&arc, Stroke::default().with_color(SELECTION_BLUE).with_width(2.6).with_line_cap(LineCap::Round));
        vec![frame.into_geometry()]
    }
}

/// Sleek Windows 11 Fluent indeterminate horizontal progress bar gliding smoothly across the panel top.
pub struct IndeterminateBar {
    pub phase: f32,
}

impl canvas::Program<Message> for IndeterminateBar {
    type State = ();

    fn draw(&self, _state: &Self::State, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, _cursor: mouse::Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let track = Path::rounded_rectangle(Point::ORIGIN, bounds.size(), Radius::from(2.0));
        frame.fill(&track, Color { a: 0.35, ..BORDER });
        let seg_w = (bounds.width * 0.28).max(48.0);
        let travel = bounds.width + seg_w;
        let x = (self.phase.fract() * travel) - seg_w;
        let clamped_x = x.max(0.0);
        let clamped_end = (x + seg_w).min(bounds.width);
        if clamped_end > clamped_x {
            let pill = Path::rounded_rectangle(Point::new(clamped_x, 0.0), Size::new(clamped_end - clamped_x, bounds.height), Radius::from(2.0));
            frame.fill(&pill, SELECTION_BLUE);
        }
        vec![frame.into_geometry()]
    }
}

/// Renders a centered Fluent spinner with descriptive loading label inside an empty/loading panel.
pub fn view_panel_loading<'a>(label: &'a str, phase: f32) -> Element<'a, Message> {
    let spinner: Element<'a, Message> = Canvas::new(FluentSpinner { phase }).width(Length::Fixed(28.0)).height(Length::Fixed(28.0)).into();
    container(column![spinner, text(label).size(12).color(INK_MUTED)].spacing(10).align_x(Alignment::Center))
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
}

/// Semantic visual state for the fixed-height status strip above the Hero Line Chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusStripTone {
    Loading,
    Estimated,
    PreInstallHistory,
    Ready,
}

/// Props controlling the fixed-height status strip above the Hero Line Chart.
#[derive(Clone)]
pub struct StatusStripProps<'a> {
    pub loading_label: Option<&'a str>,
    pub confirm_drive: Option<String>,
    pub has_cold_start_history: bool,
    pub is_confirming: bool,
    pub last_sync_info: String,
    pub phase: f32,
    pub lang: AppLanguage,
}

/// Resolves which single status strip tone is active (`Loading > Estimated > PreInstallHistory > Ready`).
pub fn resolve_status_strip_tone(props: &StatusStripProps<'_>) -> StatusStripTone {
    if props.loading_label.is_some() {
        StatusStripTone::Loading
    } else if props.confirm_drive.is_some() {
        StatusStripTone::Estimated
    } else if props.has_cold_start_history {
        StatusStripTone::PreInstallHistory
    } else {
        StatusStripTone::Ready
    }
}

fn solid_strip_bar<'a>(accent: Color) -> Element<'a, Message> {
    container(space::horizontal())
        .width(Length::Fill)
        .height(Length::Fixed(3.0))
        .style(move |_theme: &Theme| container::Style {
            text_color: None,
            background: Some(Background::Color(Color { a: 0.80, ..accent })),
            border: Border { color: Color::TRANSPARENT, width: 0.0, radius: Radius::from(2.0) },
            shadow: Shadow::default(),
            snap: true,
        })
        .into()
}

fn status_summary_row<'a>(leading: Option<Element<'a, Message>>, accent: Color, label: String, last_sync_info: String) -> Element<'a, Message> {
    let mut items = row![].spacing(6).align_y(Alignment::Center);
    if let Some(el) = leading {
        items = items.push(el);
    }
    items = items
        .push(text("●").size(10.5).color(accent))
        .push(text(label).size(11.5).color(accent))
        .push(text(last_sync_info).size(11.0).color(INK_MUTED));
    items.into()
}

/// Props configuring the centered connection, initial-scan, or error state card.
pub struct StateCardProps<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub hint: Option<String>,
    pub show_retry: bool,
    pub show_spinner: bool,
    pub phase: f32,
    pub lang: AppLanguage,
}

/// Renders a centered, symmetrical Fluent Dark state card for Connecting, InitialScanning, Offline, or Error.
pub fn view_state_card<'a>(props: StateCardProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let badge_el: Element<'a, Message> = if props.show_spinner {
        Canvas::new(FluentSpinner { phase: props.phase }).width(Length::Fixed(36.0)).height(Length::Fixed(36.0)).into()
    } else {
        container(text("!").size(16).font(Font::MONOSPACE).color(GROWTH_RED))
            .center_x(Length::Fixed(36.0))
            .center_y(Length::Fixed(36.0))
            .style(badge_style(GROWTH_RED))
            .into()
    };
    let mut inner = column![
        badge_el,
        text(props.title).size(19).color(INK_PRIMARY).align_x(Horizontal::Center).width(Length::Fill),
        text(props.body).size(13.5).color(INK_MUTED).align_x(Horizontal::Center).width(Length::Fill),
    ]
    .spacing(12)
    .align_x(Alignment::Center)
    .width(Length::Fill);
    if props.show_spinner {
        let bar: Element<'a, Message> = Canvas::new(IndeterminateBar { phase: props.phase }).width(Length::Fill).height(Length::Fixed(4.0)).into();
        inner = inner.push(bar);
    } else if let Some(code_hint) = props.hint {
        inner = inner.push(
            container(text(code_hint).size(11.5).font(Font::MONOSPACE).color(INK_PRIMARY).align_x(Horizontal::Center).width(Length::Fill))
                .padding([10, 14])
                .width(Length::Fill)
                .style(strip_style),
        );
    }
    if props.show_retry {
        inner = inner.push(
            container(button(text(s.btn_retry).size(13)).padding([8, 20]).style(primary_button).on_press(Message::RefreshNow))
                .padding(iced::Padding { top: 4.0, right: 0.0, bottom: 0.0, left: 0.0 }),
        );
    } else {
        inner = inner.push(
            container(text(format!("●  {}", s.status_auto_polling)).size(11.5).color(SELECTION_BLUE))
                .padding([5, 12])
                .style(badge_style(SELECTION_BLUE)),
        );
    }
    container(container(inner).padding([26, 30]).width(Length::Fixed(540.0)).style(panel_style))
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// Renders a fixed-height Fluent status/loading strip under the Top Bar (zero vertical layout shift).
pub fn view_fixed_status_strip<'a>(props: StatusStripProps<'a>) -> Element<'a, Message> {
    let s = strings(props.lang);
    let tone = resolve_status_strip_tone(&props);
    let (top_bar, status_row): (Element<'a, Message>, Element<'a, Message>) = match tone {
        StatusStripTone::Loading => {
            let active = props.loading_label.unwrap_or(s.loading_ready);
            let bar: Element<'a, Message> = Canvas::new(IndeterminateBar { phase: props.phase }).width(Length::Fill).height(Length::Fixed(3.0)).into();
            let spinner: Element<'a, Message> = Canvas::new(FluentSpinner { phase: props.phase }).width(Length::Fixed(14.0)).height(Length::Fixed(14.0)).into();
            let line: Element<'a, Message> = row![spinner, text(active).size(11.5).color(SELECTION_BLUE)].spacing(6).align_y(Alignment::Center).into();
            (bar, line)
        }
        StatusStripTone::Estimated => {
            let btn_label = if props.is_confirming { s.btn_confirming } else { s.btn_confirm_exact };
            let mut confirm_btn = button(text(btn_label).size(10.5)).padding([2, 8]).style(amber_button);
            if !props.is_confirming {
                if let Some(drive) = props.confirm_drive {
                    confirm_btn = confirm_btn.on_press(Message::TriggerConfirm { drive, path: None });
                }
            }
            let est_text = format!("{}: {}", s.label_est_badge, s.label_estimated_banner);
            (solid_strip_bar(ESTIMATE_AMBER), status_summary_row(Some(confirm_btn.into()), ESTIMATE_AMBER, est_text, props.last_sync_info))
        }
        StatusStripTone::PreInstallHistory => {
            let cs_text = format!("{}: {}", s.label_est_badge, s.label_cold_start_banner);
            (solid_strip_bar(ESTIMATE_AMBER), status_summary_row(None, ESTIMATE_AMBER, cs_text, props.last_sync_info))
        }
        StatusStripTone::Ready => {
            (solid_strip_bar(REDUCTION_GREEN), status_summary_row(None, REDUCTION_GREEN, s.loading_ready.to_string(), props.last_sync_info))
        }
    };
    let row_wrap = container(status_row).width(Length::Fill).height(Length::Fill).align_y(Alignment::Center);
    container(column![top_bar, row_wrap].spacing(4).width(Length::Fill))
        .height(Length::Fixed(28.0))
        .width(Length::Fill)
        .into()
}

/// Advances normalized animation phase cleanly within `[0.0, 1.0)` per tick.
pub fn advance_loading_phase(phase: f32) -> f32 {
    (phase + 0.065) % 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advances_loading_phase_within_unit_interval() {
        let mut p = 0.0;
        for _ in 0..40 {
            p = advance_loading_phase(p);
            assert!((0.0..1.0).contains(&p));
        }
    }

    #[test]
    fn resolves_status_strip_tone_precedence() {
        let loading_with_est = StatusStripProps {
            loading_label: Some("Syncing"),
            confirm_drive: Some("C:".to_string()),
            has_cold_start_history: true,
            is_confirming: false,
            last_sync_info: String::new(),
            phase: 0.0,
            lang: AppLanguage::Vi,
        };
        let estimated = StatusStripProps { loading_label: None, ..loading_with_est.clone() };
        let cold_start = StatusStripProps { confirm_drive: None, ..estimated.clone() };
        let ready = StatusStripProps { has_cold_start_history: false, ..cold_start.clone() };
        assert_eq!(resolve_status_strip_tone(&loading_with_est), StatusStripTone::Loading);
        assert_eq!(resolve_status_strip_tone(&estimated), StatusStripTone::Estimated);
        assert_eq!(resolve_status_strip_tone(&cold_start), StatusStripTone::PreInstallHistory);
        assert_eq!(resolve_status_strip_tone(&ready), StatusStripTone::Ready);
    }
}
