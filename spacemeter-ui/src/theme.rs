use iced::border::Radius;
use iced::overlay::menu;
use iced::theme::Palette;
use iced::widget::{button, container, pick_list, text_input};
use iced::{Background, Border, Color, Shadow, Theme, Vector};

/// Exact Windows 11 Fluent Dark palette specified in `docs/ui.txt` (SSOT).
/// Semantic convention: Red `#F85149` = Growth (`+bytes`), Green `#3FB950` = Reduction (`-bytes`).
pub const CANVAS_BG: Color = Color::from_rgb(0.051, 0.067, 0.090);
pub const SURFACE: Color = Color::from_rgb(0.086, 0.106, 0.133);
pub const SURFACE_ELEVATED: Color = Color::from_rgb(0.118, 0.141, 0.173);
pub const SURFACE_HOVER: Color = Color::from_rgb(0.149, 0.176, 0.216);
pub const BORDER: Color = Color::from_rgb(0.188, 0.212, 0.239);
pub const INK_PRIMARY: Color = Color::from_rgb(0.902, 0.929, 0.953);
pub const INK_MUTED: Color = Color::from_rgb(0.545, 0.580, 0.620);
pub const GROWTH_RED: Color = Color::from_rgb(0.9725, 0.3176, 0.2863);
pub const REDUCTION_GREEN: Color = Color::from_rgb(0.247, 0.725, 0.314);
pub const DELETED_CYAN: Color = Color::from_rgb(0.224, 0.773, 0.812);
pub const SELECTION_BLUE: Color = Color::from_rgb(0.345, 0.651, 1.000);
pub const ESTIMATE_AMBER: Color = Color::from_rgb(0.890, 0.702, 0.255);
pub const FOLDER_GOLD: Color = Color::from_rgb(0.898, 0.725, 0.298);

/// High-contrast 16-color palette for optional multi-folder line overlays.
pub const SERIES_PALETTE: [Color; 16] = [
    GROWTH_RED,
    Color::from_rgb(0.345, 0.651, 1.000),
    Color::from_rgb(0.247, 0.725, 0.314),
    Color::from_rgb(0.890, 0.702, 0.255),
    Color::from_rgb(0.737, 0.549, 1.000),
    Color::from_rgb(0.984, 0.573, 0.235),
    Color::from_rgb(0.224, 0.773, 0.733),
    Color::from_rgb(0.969, 0.471, 0.718),
    Color::from_rgb(0.639, 0.902, 0.208),
    Color::from_rgb(0.475, 0.753, 1.000),
    Color::from_rgb(0.973, 0.443, 0.443),
    Color::from_rgb(0.337, 0.827, 0.392),
    Color::from_rgb(0.824, 0.659, 1.000),
    Color::from_rgb(0.988, 0.827, 0.302),
    Color::from_rgb(0.133, 0.827, 0.933),
    Color::from_rgb(0.992, 0.643, 0.686),
];

/// Returns a deterministic color for index `idx`.
pub const fn series_color(idx: usize) -> Color {
    SERIES_PALETTE[idx % SERIES_PALETTE.len()]
}

/// Builds the Fluent Dark `iced::Theme` matching `#0D1117` / `#161B22` / `#58A6FF`.
pub fn spacemeter_theme() -> Theme {
    Theme::custom(
        "SpaceMeter Fluent Dark".to_string(),
        Palette {
            background: CANVAS_BG,
            text: INK_PRIMARY,
            primary: SELECTION_BLUE,
            success: REDUCTION_GREEN,
            warning: ESTIMATE_AMBER,
            danger: GROWTH_RED,
        },
    )
}

/// Main rounded Fluent Dark card (`#161B22` with `1px` `#30363D` border).
pub fn panel_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(SURFACE)),
        border: Border { color: BORDER, width: 1.0, radius: Radius::from(10.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Semi-transparent dark scrim dimming the main dashboard behind modal popups.
pub fn modal_backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: None,
        background: Some(Background::Color(Color::from_rgba(0.020, 0.027, 0.043, 0.72))),
        border: Border::default(),
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Elevated Fluent Dark modal card floating over the dimmed dashboard (`70%` viewport popup).
pub fn modal_panel_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(Color::from_rgb(0.067, 0.086, 0.114))),
        border: Border { color: Color::from_rgba(0.345, 0.651, 1.000, 0.38), width: 1.0, radius: Radius::from(12.0) },
        shadow: Shadow { color: Color::from_rgba(0.0, 0.0, 0.0, 0.65), offset: Vector::new(0.0, 14.0), blur_radius: 36.0 },
        snap: true,
    }
}

/// Elevated control strip / stat card (`#1C2128` or `#161B22`, `8px` radius).
pub fn strip_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(SURFACE_ELEVATED)),
        border: Border { color: BORDER, width: 1.0, radius: Radius::from(8.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Compact dark tag pill used for Root-Cause Tags in Delta Tree Explorer.
pub fn tag_pill_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(Color::from_rgb(0.133, 0.161, 0.200))),
        border: Border { color: Color::from_rgb(0.243, 0.278, 0.329), width: 1.0, radius: Radius::from(5.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Tinted amber alert strip for `~Est` confirmation banners and Resync Gap notices.
pub fn amber_banner_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(INK_PRIMARY),
        background: Some(Background::Color(Color::from_rgba(0.890, 0.702, 0.255, 0.14))),
        border: Border { color: Color::from_rgba(0.890, 0.702, 0.255, 0.55), width: 1.0, radius: Radius::from(8.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Subtle badge container colored by semantic signal (`accent`).
pub fn badge_style(accent: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        text_color: Some(accent),
        background: Some(Background::Color(Color { a: 0.16, ..accent })),
        border: Border { color: Color { a: 0.45, ..accent }, width: 1.0, radius: Radius::from(5.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Subtle 1px vertical hairline divider inside the Top Bar Stat Card strip.
pub fn divider_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: None,
        background: Some(Background::Color(BORDER)),
        border: Border::default(),
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Sleek Fluent Dark action button (matches `Scan Now` in mockup).
pub fn primary_button(_theme: &Theme, status: button::Status) -> button::Style {
    let (bg, border) = match status {
        button::Status::Hovered => (SURFACE_HOVER, SELECTION_BLUE),
        button::Status::Pressed => (SURFACE, SELECTION_BLUE),
        button::Status::Disabled => (SURFACE, BORDER),
        button::Status::Active => (SURFACE_ELEVATED, Color::from_rgb(0.275, 0.310, 0.353)),
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: INK_PRIMARY,
        border: Border { color: border, width: 1.0, radius: Radius::from(7.0) },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Amber emphasis button reserved for Confirm exact measurement and Admin UAC actions.
pub fn amber_button(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered => Color::from_rgb(0.945, 0.765, 0.340),
        button::Status::Pressed => Color::from_rgb(0.790, 0.580, 0.180),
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

/// Quiet toolbar/navigation button with subtle blue active selection state.
pub fn nav_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let (bg, border, text_color) = if active {
            (Color::from_rgba(0.345, 0.651, 1.000, 0.18), SELECTION_BLUE, INK_PRIMARY)
        } else {
            match status {
                button::Status::Hovered => (SURFACE_HOVER, Color::from_rgb(0.275, 0.310, 0.353), INK_PRIMARY),
                button::Status::Pressed => (SURFACE, SELECTION_BLUE, INK_PRIMARY),
                button::Status::Disabled => (SURFACE, BORDER, INK_MUTED),
                button::Status::Active => (SURFACE_ELEVATED, BORDER, INK_MUTED),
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

/// Borderless row highlight button used inside the Delta Tree Explorer grid.
pub fn tree_row_button(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = if selected {
            Color::from_rgba(0.345, 0.651, 1.000, 0.14)
        } else {
            match status {
                button::Status::Hovered => Color::from_rgba(0.345, 0.651, 1.000, 0.07),
                _ => Color::TRANSPARENT,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: INK_PRIMARY,
            border: Border { color: if selected { Color::from_rgba(0.345, 0.651, 1.000, 0.35) } else { Color::TRANSPARENT }, width: 1.0, radius: Radius::from(5.0) },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

/// Fluent Dark `pick_list` field style for Drives and Quick Preset dropdowns.
pub fn fluent_pick_list(_theme: &Theme, status: pick_list::Status) -> pick_list::Style {
    let border_color = match status {
        pick_list::Status::Hovered | pick_list::Status::Opened { .. } => SELECTION_BLUE,
        pick_list::Status::Active => BORDER,
    };
    pick_list::Style {
        text_color: INK_PRIMARY,
        placeholder_color: INK_MUTED,
        handle_color: INK_MUTED,
        background: Background::Color(SURFACE_ELEVATED),
        border: Border { color: border_color, width: 1.0, radius: Radius::from(7.0) },
    }
}

/// Fluent Dark dropdown popup menu style matching Windows 11 dark menus.
pub fn fluent_menu(_theme: &Theme) -> menu::Style {
    menu::Style {
        background: Background::Color(Color::from_rgb(0.118, 0.141, 0.173)),
        border: Border { color: Color::from_rgb(0.243, 0.278, 0.329), width: 1.0, radius: Radius::from(8.0) },
        text_color: INK_PRIMARY,
        selected_text_color: INK_PRIMARY,
        selected_background: Background::Color(Color::from_rgba(0.345, 0.651, 1.000, 0.22)),
        shadow: Shadow::default(),
    }
}

/// Compact dark slate text input style.
pub fn slate_input(_theme: &Theme, status: text_input::Status) -> text_input::Style {
    let border_color = match status {
        text_input::Status::Focused { .. } => SELECTION_BLUE,
        text_input::Status::Hovered => INK_MUTED,
        _ => BORDER,
    };
    text_input::Style {
        background: Background::Color(CANVAS_BG),
        border: Border { color: border_color, width: 1.0, radius: Radius::from(6.0) },
        icon: INK_MUTED,
        placeholder: INK_MUTED,
        value: INK_PRIMARY,
        selection: Color::from_rgba(0.345, 0.651, 1.000, 0.35),
    }
}

/// Returns semantic delta color per `docs/ui.txt`: Red `#F85149` for Growth (`+`), Green `#3FB950` for Reduction (`-`).
pub const fn delta_color(delta_bytes: i64) -> Color {
    if delta_bytes > 0 {
        GROWTH_RED
    } else if delta_bytes < 0 {
        REDUCTION_GREEN
    } else {
        INK_MUTED
    }
}
