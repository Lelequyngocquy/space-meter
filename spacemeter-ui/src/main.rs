#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use iced::{window, Font, Size};
use spacemeter_core::ipc::DEFAULT_PIPE_NAME;
use spacemeter_ui::{apply_system_config_file, load_window_icon, LaunchOptions, SpaceMeterApp};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "spacemeter-ui", version, about = "SpaceMeter Native Desktop UI")]
struct UiCli {
    #[arg(long)]
    settings: bool,
    #[arg(long)]
    drive: Option<String>,
    #[arg(long)]
    path: Option<String>,
    #[arg(long, default_value = DEFAULT_PIPE_NAME)]
    pipe: String,
    #[arg(long)]
    apply_system_config: Option<PathBuf>,
}

fn main() -> iced::Result {
    let cli = UiCli::parse();
    if let Some(payload_path) = cli.apply_system_config {
        if let Err(err) = apply_system_config_file(&payload_path, &cli.pipe) {
            eprintln!("SpaceMeter elevated system config error: {err}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let options = LaunchOptions { pipe_name: cli.pipe, open_settings: cli.settings, focus_drive: cli.drive, focus_path: cli.path };
    let window_settings = window::Settings {
        size: Size::new(1360.0, 820.0),
        position: window::Position::Centered,
        icon: load_window_icon(),
        exit_on_close_request: true,
        ..Default::default()
    };
    iced::application(move || SpaceMeterApp::boot(options.clone()), SpaceMeterApp::update, SpaceMeterApp::view)
        .title(SpaceMeterApp::title)
        .theme(SpaceMeterApp::theme)
        .subscription(SpaceMeterApp::subscription)
        .window(window_settings)
        .antialiasing(true)
        .default_font(Font::with_name("Segoe UI"))
        .run()
}
