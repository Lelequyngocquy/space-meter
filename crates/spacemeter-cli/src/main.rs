use clap::{Parser, Subcommand};
use serde::Serialize;
use spacemeter_core::{
    current_process_memory_bytes, default_data_dir, enumerate_fixed_ntfs_volumes, normalize_drive_letter, CoreError,
    NtfsBackend, PathExcluder, Storage, SyncKind, VolumeBackend, VolumeInfo, VolumeSnapshot,
};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
}

#[derive(Debug, Serialize)]
struct ScanOutput {
    drive: String,
    files: u64,
    directories: u64,
    allocated_bytes: u64,
    volume_total_bytes: u64,
    volume_free_bytes: u64,
    volume_used_bytes: u64,
    hidden_system_bytes: i64,
    elapsed_ms: u128,
    working_set_bytes: u64,
    peak_ram_bytes: u64,
    db_size_bytes: u64,
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn format_bytes(bytes: i64) -> String {
    let sign = if bytes < 0 { "-" } else { "" };
    let abs = bytes.unsigned_abs() as f64;
    if abs >= 1_073_741_824.0 {
        format!("{sign}{:.2} GiB", abs / 1_073_741_824.0)
    } else if abs >= 1_048_576.0 {
        format!("{sign}{:.2} MiB", abs / 1_048_576.0)
    } else if abs >= 1024.0 {
        format!("{sign}{:.2} KiB", abs / 1024.0)
    } else {
        format!("{sign}{} B", bytes.unsigned_abs())
    }
}

fn run_drives(as_json: bool) -> Result<(), CoreError> {
    let volumes = enumerate_fixed_ntfs_volumes()?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&volumes).unwrap_or_default());
        return Ok(());
    }
    println!("{:<8} {:<8} {:>14} {:>14} {:>10}", "Drive", "FS", "Total", "Free", "Cluster");
    for vol in volumes {
        println!(
            "{:<8} {:<8} {:>14} {:>14} {:>8} B",
            vol.drive_letter,
            vol.filesystem,
            format_bytes(vol.space.total_bytes as i64),
            format_bytes(vol.space.free_bytes as i64),
            vol.space.cluster_size
        );
    }
    Ok(())
}

fn run_scan(drive: &str, db_path: PathBuf, as_json: bool) -> Result<(), CoreError> {
    let start = Instant::now();
    let drive_norm = normalize_drive_letter(drive);
    let backend = NtfsBackend::new();
    let space = backend.query_space(&drive_norm)?;
    let journal = backend.query_usn_journal(&drive_norm)?;
    let raw_entries = backend.scan_baseline(&drive_norm)?;
    let excluder = PathExcluder::with_default_data_dir();
    let entries = excluder.filter_baseline_entries(&drive_norm, raw_entries);
    let now = unix_now();
    let guid = spacemeter_core::ntfs::volume::query_volume_guid(&drive_norm).unwrap_or_else(|_| drive_norm.clone());
    let vol_info = VolumeInfo {
        volume_id: 0,
        drive_letter: drive_norm.clone(),
        volume_guid: guid,
        journal_id: journal.journal_id,
        last_usn: journal.next_usn,
        cluster_size: space.cluster_size,
        enabled: true,
        last_sync_ts: now,
    };
    let mut storage = Storage::open(&db_path)?;
    let allocated_bytes: u64 = entries.iter().map(|e| e.allocated_clusters.to_bytes(space.cluster_size)).sum();
    let volume_used = space.total_bytes.saturating_sub(space.free_bytes);
    let hidden_bytes = (volume_used as i64).saturating_sub(allocated_bytes as i64);
    let snapshot = VolumeSnapshot {
        volume_id: 0,
        ts: now,
        total_bytes: space.total_bytes,
        free_bytes: space.free_bytes,
        tracked_delta_bytes: 0,
        hidden_delta_bytes: hidden_bytes,
        sync_kind: SyncKind::Scheduled,
    };
    let vol_id = storage.replace_baseline(&vol_info, &entries, &snapshot)?;
    let (files, directories, stored_alloc, _) = storage.volume_index_stats(vol_id, space.cluster_size)?;
    let (ws, peak) = current_process_memory_bytes();
    let out = ScanOutput {
        drive: drive_norm,
        files,
        directories,
        allocated_bytes: stored_alloc,
        volume_total_bytes: space.total_bytes,
        volume_free_bytes: space.free_bytes,
        volume_used_bytes: volume_used,
        hidden_system_bytes: hidden_bytes,
        elapsed_ms: start.elapsed().as_millis(),
        working_set_bytes: ws,
        peak_ram_bytes: peak,
        db_size_bytes: storage.db_size_bytes()?,
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        println!("Baseline scan completed for {} in {} ms", out.drive, out.elapsed_ms);
        println!("  Indexed:   {} files, {} directories", out.files, out.directories);
        println!("  Allocated: {} (on-disk tracked)", format_bytes(out.allocated_bytes as i64));
        println!("  Used/OS:   {} (free: {})", format_bytes(out.volume_used_bytes as i64), format_bytes(out.volume_free_bytes as i64));
        println!("  Hidden/OS: {} (VSS / MFT / system overhead)", format_bytes(out.hidden_system_bytes));
        println!("  Memory:    {} working set / {} peak | DB: {}", format_bytes(out.working_set_bytes as i64), format_bytes(out.peak_ram_bytes as i64), format_bytes(out.db_size_bytes as i64));
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let db_path = cli.db.unwrap_or_else(|| default_data_dir().join("spacemeter.db"));
    let res = match cli.command {
        Commands::Drives => run_drives(cli.json),
        Commands::Scan { drive } => run_scan(&drive, db_path, cli.json),
    };
    if let Err(err) = res {
        eprintln!("Error: {err}");
        std::process::exit(1);
    }
}
