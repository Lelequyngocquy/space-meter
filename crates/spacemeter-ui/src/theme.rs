use iced::border::Radius;
use iced::theme::Palette;
use iced::widget::{button, container, text_input};
use iced::{Background, Border, Color, Shadow, Theme};

/// Deep Slate Telemetry palette (SSOT for all SpaceMeter UI surfaces and semantic signals).
pub const CANVAS_BG: Color = Color::from_rgb(0.059, 0.078, 0.106);
pub const SURFACE: Color = Color::from_rgb(0.086, 0.118, 0.161);
pub const SURFACE_ELEVATED: Color = Color::from_rgb(0.118, 0.157, 0.212);
pub const BORDER: Color = Color::from_rgb(0.165, 0.212, 0.278);
pub const INK_PRIMARY: Color = Color::from_rgb(0.910, 0.933, 0.961);
pub const INK_MUTED: Color = Color::from_rgb(0.545, 0.608, 0.690);
pub const GROWTH_SIGNAL: Color = Color::from_rgb(0.941, 0.392, 0.286);
pub const FREED_SIGNAL: Color = Color::from_rgb(0.176, 0.776, 0.561);
pub const ACCENT_STEEL: Color = Color::from_rgb(0.294, 0.612, 0.886);
pub const ESTIMATE_AMBER: Color = Color::from_rgb(0.902, 0.663, 0.231);

/// Builds the custom SpaceMeter `iced::Theme` anchored to the Deep Slate Telemetry palette.
pub fn spacemeter_theme() -> Theme {
    Theme::custom(
        "SpaceMeter Slate".to_string(),
        Palette {
            background: CANVAS_BG,
            text: INK_PRIMARY,
            primary: ACCENT_STEEL,
            success: FREED_SIGNAL,
            warning: ESTIMATE_AMBER,
            danger: GROWTH_SIGNAL,
        },
    )
}

/// Flat surface card with subtle 1px hairline border and no noisy drop shadow.
pub fn panel_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(SURFACE)),
        border: Border { color: BORDER, width: 1.0, radius: Radius::from(8.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Elevated strip container used for top command bar, subheaders, and banners.
pub fn strip_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(SURFACE_ELEVATED)),
        border: Border { color: BORDER, width: 1.0, radius: Radius::from(6.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Tinted amber alert strip for `~Est` confirmation banners and Resync Gap notices.
pub fn amber_banner_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(Color::from_rgba(0.902, 0.663, 0.231, 0.14))),
        border: Border { color: Color::from_rgba(0.902, 0.663, 0.231, 0.55), width: 1.0, radius: Radius::from(6.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Subtle badge container colored by semantic signal (`accent`).
pub fn badge_style(accent: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        text_color: Some(accent),
        background: Some(Background::Color(Color { a: 0.16, ..accent })),
        border: Border { color: Color { a: 0.45, ..accent }, width: 1.0, radius: Radius::from(4.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Primary cobalt action button (e.g. Scan now, Save).
pub fn primary_button(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered => Color::from_rgb(0.365, 0.675, 0.933),
        button::Status::Pressed => Color::from_rgb(0.220, 0.510, 0.780),
        button::Status::Disabled => BORDER,
        button::Status::Active => ACCENT_STEEL,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: CANVAS_BG,
        border: Border { color: bg, width: 1.0, radius: Radius::from(6.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Amber emphasis button reserved for Confirm exact measurement and Admin UAC actions.
pub fn amber_button(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered => Color::from_rgb(0.945, 0.725, 0.310),
        button::Status::Pressed => Color::from_rgb(0.790, 0.560, 0.170),
        button::Status::Disabled => BORDER,
        button::Status::Active => ESTIMATE_AMBER,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: CANVAS_BG,
        border: Border { color: bg, width: 1.0, radius: Radius::from(6.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Quiet navigation / toolbar button with active selection state.
pub fn nav_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let (bg, border, text_color) = if active {
            (Color::from_rgba(0.294, 0.612, 0.886, 0.18), ACCENT_STEEL, INK_PRIMARY)
        } else {
            match status {
                button::Status::Hovered => (SURFACE_ELEVATED, BORDER, INK_PRIMARY),
                button::Status::Pressed => (SURFACE, ACCENT_STEEL, INK_PRIMARY),
                button::Status::Disabled => (SURFACE, BORDER, INK_MUTED),
                button::Status::Active => (SURFACE, BORDER, INK_MUTED),
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color,
            border: Border { color: border, width: 1.0, radius: Radius::from(6.0) },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

/// Compact dark slate text input style.
pub fn slate_input(_theme: &Theme, status: text_input::Status) -> text_input::Style {
    let border_color = match status {
        text_input::Status::Focused { .. } => ACCENT_STEEL,
        text_input::Status::Hovered => INK_MUTED,
        _ => BORDER,
    };
    text_input::Style {
        background: Background::Color(CANVAS_BG),
        border: Border { color: border_color, width: 1.0, radius: Radius::from(6.0) },
        icon: INK_MUTED,
        placeholder: INK_MUTED,
        value: INK_PRIMARY,
        selection: Color::from_rgba(0.294, 0.612, 0.886, 0.35),
    }
}

/// Returns semantic delta color (coral growth, mint freed, muted zero).
pub const fn delta_color(delta_bytes: i64) -> Color {
    if delta_bytes > 0 {
        GROWTH_SIGNAL
    } else if delta_bytes < 0 {
        FREED_SIGNAL
    } else {
        INK_MUTED
    }
}
