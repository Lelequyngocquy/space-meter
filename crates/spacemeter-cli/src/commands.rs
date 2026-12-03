use crate::format::{format_bytes, format_signed_bytes, parse_duration_secs, render_interval_report};
use serde::Serialize;
use spacemeter_core::{
    current_process_memory_bytes, enumerate_fixed_ntfs_volumes, normalize_drive_letter, CoreError, NtfsBackend,
    PathExcluder, QueryRange, Storage, SyncConfig, SyncEngine, SyncKind, VolumeBackend,
};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
    last_usn: i64,
    elapsed_ms: u128,
    working_set_bytes: u64,
    peak_ram_bytes: u64,
    db_size_bytes: u64,
}

#[derive(Debug, Serialize)]
struct VolumeStatusEntry {
    drive: String,
    last_usn: i64,
    last_sync_ts: i64,
    files: u64,
    directories: u64,
    estimated_entries: u64,
    allocated_bytes: u64,
    free_bytes: Option<u64>,
    last_hidden_delta_bytes: Option<i64>,
}

#[derive(Debug, Serialize)]
struct StatusOutput {
    db_path: String,
    db_size_bytes: u64,
    working_set_bytes: u64,
    peak_ram_bytes: u64,
    volumes: Vec<VolumeStatusEntry>,
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn build_excluder(db_path: &Path) -> PathExcluder {
    let mut excluder = PathExcluder::with_default_data_dir();
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            excluder.add_prefix(&parent.to_string_lossy());
        }
    }
    excluder
}

/// Lists all local fixed NTFS drives discovered on this machine.
pub fn run_drives(as_json: bool) -> Result<(), CoreError> {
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

/// Executes an MFT baseline scan via `SyncEngine` and prints resource benchmarks.
pub fn run_scan(drive: &str, db_path: &Path, as_json: bool) -> Result<(), CoreError> {
    let start = Instant::now();
    let drive_norm = normalize_drive_letter(drive);
    let backend = NtfsBackend::new();
    let space = backend.query_space(&drive_norm)?;
    let guid = spacemeter_core::ntfs::volume::query_volume_guid(&drive_norm).unwrap_or_else(|_| drive_norm.clone());
    let mut storage = Storage::open(db_path)?;
    let mut engine = SyncEngine::new(&backend, &mut storage, build_excluder(db_path), SyncConfig::default());
    let vol = engine.scan_baseline(&drive_norm, guid, None)?;
    let (files, directories, stored_alloc, _) = engine.storage().volume_index_stats(vol.volume_id, vol.cluster_size)?;
    let volume_used = space.total_bytes.saturating_sub(space.free_bytes);
    let hidden_bytes = (volume_used as i64).saturating_sub(stored_alloc as i64);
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
        last_usn: vol.last_usn,
        elapsed_ms: start.elapsed().as_millis(),
        working_set_bytes: ws,
        peak_ram_bytes: peak,
        db_size_bytes: engine.storage().db_size_bytes()?,
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        println!("Baseline scan completed for {} in {} ms", out.drive, out.elapsed_ms);
        println!("  Indexed:   {} files, {} directories (last_usn: {})", out.files, out.directories, out.last_usn);
        println!("  Allocated: {} (on-disk tracked)", format_bytes(out.allocated_bytes as i64));
        println!("  Used/OS:   {} (free: {})", format_bytes(out.volume_used_bytes as i64), format_bytes(out.volume_free_bytes as i64));
        println!("  Hidden/OS: {} (VSS / MFT / system overhead)", format_bytes(out.hidden_system_bytes));
        println!("  Memory:    {} working set / {} peak | DB: {}", format_bytes(out.working_set_bytes as i64), format_bytes(out.peak_ram_bytes as i64), format_bytes(out.db_size_bytes as i64));
    }
    Ok(())
}

/// Runs an incremental USN sync cycle (Estimate-First by default, or Exact with `--exact`).
pub fn run_sync(drive: &str, exact: bool, db_path: &Path, as_json: bool) -> Result<(), CoreError> {
    let start = Instant::now();
    let drive_norm = normalize_drive_letter(drive);
    let backend = NtfsBackend::new();
    let mut storage = Storage::open(db_path)?;
    let mut engine = SyncEngine::new(&backend, &mut storage, build_excluder(db_path), SyncConfig::default());
    let summary = engine.sync_volume_with_mode(&drive_norm, SyncKind::Live, exact, None)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&summary).unwrap_or_default());
    } else {
        let mode = if exact { "exact" } else { "adaptive" };
        println!("Sync ({mode}, {:?}) completed for {} in {} ms", summary.sync_kind, summary.drive_letter, start.elapsed().as_millis());
        println!("  Tracked Delta: {} | Hidden/OS: {}", format_signed_bytes(summary.tracked_delta_bytes), format_signed_bytes(summary.hidden_delta_bytes));
        println!("  Folders: {} | Files >= 1 MiB: {} | Cancelled Temp: {} | Estimated: {}", summary.folder_deltas_count, summary.file_events_count, summary.cancelled_transient_count, summary.estimated_entries);
    }
    Ok(())
}

/// Upgrades estimated entries to exact measurements for the whole drive or a specific folder.
pub fn run_confirm(drive: &str, target_path: Option<&str>, db_path: &Path, as_json: bool) -> Result<(), CoreError> {
    let start = Instant::now();
    let drive_norm = normalize_drive_letter(drive);
    let backend = NtfsBackend::new();
    let mut storage = Storage::open(db_path)?;
    let vol = storage.get_volume_by_drive(&drive_norm)?.ok_or_else(|| CoreError::VolumeNotFound(drive_norm.clone()))?;
    let target_frn = match target_path {
        Some(path) => {
            let found = storage.find_dir_frn_by_path(vol.volume_id, &drive_norm, path)?;
            if found.is_none() {
                return Err(CoreError::Storage(format!("directory path not indexed: {path}")));
            }
            found
        }
        None => None,
    };
    let mut engine = SyncEngine::new(&backend, &mut storage, build_excluder(db_path), SyncConfig::default());
    let summary = engine.confirm_estimates(&drive_norm, target_frn, None)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&summary).unwrap_or_default());
    } else {
        println!("Confirmed {} entries ({} missing removed) on {} in {} ms", summary.confirmed_frns, summary.removed_missing_frns, summary.drive_letter, start.elapsed().as_millis());
        println!("  Correction Delta: {}", format_signed_bytes(summary.correction_delta_bytes));
    }
    Ok(())
}

/// Structured parameters for interval delta queries.
pub struct QueryParams<'a> {
    pub drive: &'a str,
    pub last: Option<&'a str>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub limit: usize,
    pub file_limit: usize,
}

/// Queries top folder deltas and notable file events in `[T1 -> T2]` or `--last <duration>`.
pub fn run_query(params: &QueryParams<'_>, db_path: &Path, as_json: bool) -> Result<(), CoreError> {
    let drive_norm = normalize_drive_letter(params.drive);
    let storage = Storage::open(db_path)?;
    let vol = storage.get_volume_by_drive(&drive_norm)?.ok_or_else(|| CoreError::VolumeNotFound(drive_norm.clone()))?;
    let now = unix_now();
    let range = match (params.from, params.to) {
        (Some(start_ts), end_opt) => QueryRange::new(start_ts, end_opt.unwrap_or(now))?,
        (None, Some(end_ts)) => {
            let dur = parse_duration_secs(params.last.unwrap_or("1h")).map_err(CoreError::Storage)?;
            QueryRange::new(end_ts.saturating_sub(dur), end_ts)?
        }
        (None, None) => {
            let dur = parse_duration_secs(params.last.unwrap_or("1h")).map_err(CoreError::Storage)?;
            QueryRange::new(now.saturating_sub(dur), now)?
        }
    };
    let report = storage.query_interval(vol.volume_id, range, params.limit, params.file_limit)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    } else {
        print!("{}", render_interval_report(&drive_norm, &report));
    }
    Ok(())
}

/// Displays database footprint, process memory, and status of tracked volumes.
pub fn run_status(drive_filter: Option<&str>, db_path: &Path, as_json: bool) -> Result<(), CoreError> {
    let storage = Storage::open(db_path)?;
    let mut vols = storage.list_volumes()?;
    if let Some(d) = drive_filter {
        let norm = normalize_drive_letter(d);
        vols.retain(|v| v.drive_letter == norm);
    }
    let mut entries = Vec::with_capacity(vols.len());
    for vol in vols {
        let (files, directories, allocated_bytes, estimated_entries) = storage.volume_index_stats(vol.volume_id, vol.cluster_size)?;
        let snap = storage.latest_snapshot(vol.volume_id)?;
        entries.push(VolumeStatusEntry {
            drive: vol.drive_letter,
            last_usn: vol.last_usn,
            last_sync_ts: vol.last_sync_ts,
            files,
            directories,
            estimated_entries,
            allocated_bytes,
            free_bytes: snap.as_ref().map(|s| s.free_bytes),
            last_hidden_delta_bytes: snap.as_ref().map(|s| s.hidden_delta_bytes),
        });
    }
    let (ws, peak) = current_process_memory_bytes();
    let out = StatusOutput {
        db_path: db_path.display().to_string(),
        db_size_bytes: storage.db_size_bytes()?,
        working_set_bytes: ws,
        peak_ram_bytes: peak,
        volumes: entries,
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return Ok(());
    }
    println!("SpaceMeter Status");
    println!("  Database: {} ({})", out.db_path, format_bytes(out.db_size_bytes as i64));
    println!("  Memory:   {} working set / {} peak", format_bytes(out.working_set_bytes as i64), format_bytes(out.peak_ram_bytes as i64));
    if out.volumes.is_empty() {
        println!("  Volumes:  (none indexed yet — run `spacemeter-cli scan --drive C:` as Administrator)");
    } else {
        for v in out.volumes {
            println!(
                "  {}  files={} dirs={} est={} alloc={} last_usn={} hidden={}",
                v.drive,
                v.files,
                v.directories,
                v.estimated_entries,
                format_bytes(v.allocated_bytes as i64),
                v.last_usn,
                format_signed_bytes(v.last_hidden_delta_bytes.unwrap_or(0))
            );
        }
    }
    Ok(())
}
