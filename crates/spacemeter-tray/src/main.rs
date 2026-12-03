#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use spacemeter_core::ipc::DEFAULT_PIPE_NAME;
use spacemeter_tray::{run_tray_loop, TrayController, WindowsUiLauncher};

#[derive(Debug, Parser)]
#[command(name = "spacemeter-tray", version, about = "SpaceMeter Pure-Win32 System Tray Stub")]
struct TrayCli {
    #[arg(long, default_value = DEFAULT_PIPE_NAME)]
    pipe: String,
    /// Handles a `spacemeter://` callback URI triggered from a Windows Toast button.
    #[arg(long)]
    action: Option<String>,
}

fn main() {
    let cli = TrayCli::parse();
    let res = if let Some(uri) = cli.action {
        let controller = TrayController::new(cli.pipe, WindowsUiLauncher);
        controller.handle_toast_uri(&uri).map(|_| ())
    } else {
        run_tray_loop(cli.pipe)
    };
    if let Err(err) = res {
        eprintln!("SpaceMeter Tray error: {err}");
        std::process::exit(1);
    }
}
