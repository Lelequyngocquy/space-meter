use clap::{Parser, Subcommand};
use spacemeter_core::ipc::DEFAULT_PIPE_NAME;
use spacemeter_service::{install_service, run_service_dispatcher, service::run_service_loop, uninstall_service};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[derive(Debug, Parser)]
#[command(name = "spacemeter-service", version, about = "SpaceMeter Windows Background Service")]
struct ServiceCli {
    #[arg(long)]
    service: bool,
    #[command(subcommand)]
    command: Option<ServiceCommand>,
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    /// Installs SpaceMeterService in Windows Service Control Manager (Admin).
    Install,
    /// Stops and removes SpaceMeterService from Windows SCM (Admin).
    Uninstall,
    /// Runs the service loop in the foreground console for local debugging.
    RunConsole,
}

fn main() {
    let cli = ServiceCli::parse();
    let res = match cli.command {
        Some(ServiceCommand::Install) => install_service(),
        Some(ServiceCommand::Uninstall) => uninstall_service(),
        Some(ServiceCommand::RunConsole) => run_service_loop(Arc::new(AtomicBool::new(false)), DEFAULT_PIPE_NAME),
        None if cli.service => run_service_dispatcher(),
        None => run_service_dispatcher(),
    };
    if let Err(err) = res {
        eprintln!("SpaceMeter Service error: {err}");
        std::process::exit(1);
    }
}
