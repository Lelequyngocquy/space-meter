mod commands;
mod format;

use clap::{Parser, Subcommand};
use spacemeter_core::default_data_dir;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "spacemeter-cli", version, about = "SpaceMeter NTFS delta & root-cause CLI")]
struct Cli {
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Lists all local fixed NTFS drives and free space.
    Drives,
    /// Scans an NTFS drive's MFT baseline and stores it in SQLite WAL.
    Scan {
        #[arg(long, default_value = "C:")]
        drive: String,
    },
    /// Runs an incremental USN sync cycle (Estimate-First or Exact).
    Sync {
        #[arg(long, default_value = "C:")]
        drive: String,
        #[arg(long)]
        exact: bool,
    },
    /// Upgrades estimated entries to exact on-disk measurements.
    Confirm {
        #[arg(long, default_value = "C:")]
        drive: String,
        #[arg(long)]
        path: Option<String>,
    },
    /// Queries top folder deltas and notable file events over an interval.
    Query {
        #[arg(long, default_value = "C:")]
        drive: String,
        #[arg(long)]
        last: Option<String>,
        #[arg(long)]
        from: Option<i64>,
        #[arg(long)]
        to: Option<i64>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, default_value_t = 10)]
        files: usize,
    },
    /// Shows database footprint, memory usage, and tracked volume state.
    Status {
        #[arg(long)]
        drive: Option<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    let db_path = cli.db.unwrap_or_else(|| default_data_dir().join("spacemeter.db"));
    let res = match cli.command {
        Commands::Drives => commands::run_drives(cli.json),
        Commands::Scan { drive } => commands::run_scan(&drive, &db_path, cli.json),
        Commands::Sync { drive, exact } => commands::run_sync(&drive, exact, &db_path, cli.json),
        Commands::Confirm { drive, path } => commands::run_confirm(&drive, path.as_deref(), &db_path, cli.json),
        Commands::Query { drive, last, from, to, limit, files } => commands::run_query(
            &commands::QueryParams { drive: &drive, last: last.as_deref(), from, to, limit, file_limit: files },
            &db_path,
            cli.json,
        ),
        Commands::Status { drive } => commands::run_status(drive.as_deref(), &db_path, cli.json),
    };
    if let Err(err) = res {
        eprintln!("Error: {err}");
        std::process::exit(1);
    }
}
