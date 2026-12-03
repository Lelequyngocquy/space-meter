use crate::app::Message;
use crate::theme::{BORDER, INK_MUTED, REDUCTION_GREEN, SELECTION_BLUE};
use iced::border::Radius;
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Frame, Geometry, LineCap, Path, Stroke};
use iced::widget::{column, container, row, space, text};
use iced::{Alignment, Background, Border, Color, Element, Length, Point, Rectangle, Renderer, Shadow, Size, Theme};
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

/// Renders a fixed-height Fluent status/loading strip under the Top Bar (zero vertical layout shift).
pub fn view_fixed_status_strip<'a>(
    loading_label: Option<&'a str>,
    ready_label: &'a str,
    last_sync_info: String,
    phase: f32,
) -> Element<'a, Message> {
    let (top_bar, status_row): (Element<'a, Message>, Element<'a, Message>) = if let Some(active) = loading_label {
        let bar: Element<'a, Message> = Canvas::new(IndeterminateBar { phase }).width(Length::Fill).height(Length::Fixed(3.0)).into();
        let spinner: Element<'a, Message> = Canvas::new(FluentSpinner { phase }).width(Length::Fixed(14.0)).height(Length::Fixed(14.0)).into();
        let line: Element<'a, Message> = row![spinner, text(active).size(11.5).color(SELECTION_BLUE)].spacing(6).align_y(Alignment::Center).into();
        (bar, line)
    } else {
        let done_bar: Element<'a, Message> = container(space::horizontal())
            .width(Length::Fill)
            .height(Length::Fixed(3.0))
            .style(|_theme: &Theme| container::Style {
                text_color: None,
                background: Some(Background::Color(Color { a: 0.75, ..REDUCTION_GREEN })),
                border: Border { color: Color::TRANSPARENT, width: 0.0, radius: Radius::from(2.0) },
                shadow: Shadow::default(),
                snap: true,
            })
            .into();
        let line: Element<'a, Message> = row![
            text("●").size(10.5).color(REDUCTION_GREEN),
            text(ready_label).size(11.5).color(REDUCTION_GREEN),
            text(last_sync_info).size(11.0).color(INK_MUTED),
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .into();
        (done_bar, line)
    };
    container(column![top_bar, status_row].spacing(4).width(Length::Fill))
        .height(Length::Fixed(24.0))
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
}
