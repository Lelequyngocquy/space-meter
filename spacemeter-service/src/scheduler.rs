use crate::idle::IdleDetector;
use spacemeter_core::{
    apply_retention, default_data_dir, evaluate_alerts, normalize_drive_letter, AlertEvent, AppConfig,
    BackgroundPriorityGuard, ConfirmSummary, Frn, PathExcluder, Result, RootCauseMatcher, SemVer, Storage,
    SyncConfig, SyncEngine, SyncKind, SyncSummary, SystemCurlTransport, UpdateManager, UpdateOutcome, VolumeBackend,
    DEFAULT_MANIFEST_URL,
};
use std::collections::{HashMap, HashSet};

const RETENTION_INTERVAL_SECS: i64 = 3600;

/// Summary produced by a single scheduler tick across all monitored drives.
#[derive(Debug, Default)]
pub struct TickReport {
    pub watchdog_wakes: Vec<String>,
    pub syncs: Vec<SyncSummary>,
    pub idle_confirmations: Vec<ConfirmSummary>,
    pub alerts: Vec<AlertEvent>,
    pub retention_ran: bool,
    pub update_outcome: Option<UpdateOutcome>,
}

/// Multi-volume adaptive scheduler implementing O(1) Watchdog, 10m/30m Sync, Idle Confirm, and Alerts.
pub struct MultiVolumeScheduler<B: VolumeBackend, I: IdleDetector> {
    backend: B,
    idle_detector: I,
    storage: Storage,
    config: AppConfig,
    excluder: PathExcluder,
    root_cause: RootCauseMatcher,
    monitored_drives: Vec<String>,
    last_watchdog_free: HashMap<String, u64>,
    last_sync_ts: HashMap<String, i64>,
    dirty_open_files: HashMap<String, HashSet<Frn>>,
    last_retention_ts: i64,
    updater: UpdateManager<SystemCurlTransport>,
    enable_network_updater: bool,
    paused: bool,
}

impl<B: VolumeBackend, I: IdleDetector> MultiVolumeScheduler<B, I> {
    /// Creates a scheduler managing the supplied fixed NTFS drive list.
    pub fn new(
        backend: B,
        idle_detector: I,
        storage: Storage,
        config: AppConfig,
        excluder: PathExcluder,
        root_cause: RootCauseMatcher,
        drives: Vec<String>,
    ) -> Self {
        let monitored_drives = drives.into_iter().map(|d| normalize_drive_letter(&d)).collect();
        let current_ver = SemVer::parse(env!("CARGO_PKG_VERSION")).unwrap_or(SemVer { major: 0, minor: 1, patch: 0 });
        let data_dir = storage.db_path().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_else(default_data_dir);
        Self {
            backend,
            idle_detector,
            storage,
            config,
            excluder,
            root_cause,
            monitored_drives,
            last_watchdog_free: HashMap::new(),
            last_sync_ts: HashMap::new(),
            dirty_open_files: HashMap::new(),
            last_retention_ts: 0,
            updater: UpdateManager::new(SystemCurlTransport, DEFAULT_MANIFEST_URL, current_ver, data_dir),
            enable_network_updater: false,
            paused: false,
        }
    }

    /// Enables live daily background auto-update checks in production Windows Service runs.
    pub fn with_auto_updater_enabled(mut self, enabled: bool) -> Self {
        self.enable_network_updater = enabled;
        self
    }

    /// Returns read-only access to the underlying storage.
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Returns mutable access to the underlying storage.
    pub fn storage_mut(&mut self) -> &mut Storage {
        &mut self.storage
    }

    /// Returns the active configuration snapshot.
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Updates active configuration at runtime.
    pub fn set_config(&mut self, config: AppConfig) {
        self.config = config;
    }

    /// Pauses or resumes background monitoring.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Returns whether background monitoring is paused.
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Initializes baseline indexes for any enabled drive not yet present in storage.
    pub fn ensure_baselines(&mut self, now_ts: i64) -> Result<()> {
        let drives = self.monitored_drives.clone();
        for drive in drives {
            if !self.config.is_drive_enabled(&drive) {
                continue;
            }
            if self.storage.get_volume_by_drive(&drive)?.is_none() {
                let space = self.backend.query_space(&drive)?;
                let mut engine = SyncEngine::new(&self.backend, &mut self.storage, self.excluder.clone(), SyncConfig::default())
                    .with_root_cause_matcher(self.root_cause.clone());
                let _ = engine.scan_baseline(&drive, format!("vol-{drive}"), Some(now_ts))?;
                self.last_watchdog_free.insert(drive.clone(), space.free_bytes);
                self.last_sync_ts.insert(drive, now_ts);
            } else {
                if self.storage.volume_needs_baseline_refresh(&drive)? {
                    let mut engine = SyncEngine::new(&self.backend, &mut self.storage, self.excluder.clone(), SyncConfig::default())
                        .with_root_cause_matcher(self.root_cause.clone());
                    let _ = engine.refresh_baseline_preserving_history(&drive)?;
                }
                if let Some(snap) = self.storage.get_volume_by_drive(&drive)?.and_then(|v| self.storage.latest_snapshot(v.volume_id).ok().flatten()) {
                    self.last_watchdog_free.entry(drive.clone()).or_insert(snap.free_bytes);
                    self.last_sync_ts.entry(drive).or_insert(snap.ts);
                }
            }
        }
        Ok(())
    }

    /// Executes one O(1) Watchdog + Adaptive Sync + Idle Confirm + Alert cycle at `now_ts`.
    pub fn tick(&mut self, now_ts: i64) -> Result<TickReport> {
        let mut report = TickReport::default();
        if self.paused {
            return Ok(report);
        }
        let drives = self.monitored_drives.clone();
        let sync_interval = self.config.user.sync_interval_secs as i64;
        let watchdog_drop = self.config.system.watchdog_drop_threshold_bytes;
        for drive in drives {
            if !self.config.is_drive_enabled(&drive) {
                continue;
            }
            let space = self.backend.query_space(&drive)?;
            let prev_free = self.last_watchdog_free.get(&drive).copied().unwrap_or(space.free_bytes);
            let free_drop = prev_free.saturating_sub(space.free_bytes);
            let last_sync = self.last_sync_ts.get(&drive).copied().unwrap_or(0);
            let watchdog_triggered = free_drop >= watchdog_drop;
            let scheduled_due = now_ts.saturating_sub(last_sync) >= sync_interval;
            if watchdog_triggered || scheduled_due {
                let kind = if watchdog_triggered {
                    report.watchdog_wakes.push(drive.clone());
                    SyncKind::Watchdog
                } else {
                    SyncKind::Scheduled
                };
                let (summary, updated_dirty) = {
                    let prev_dirty = self.dirty_open_files.remove(&drive).unwrap_or_default();
                    let mut engine = SyncEngine::new(&self.backend, &mut self.storage, self.excluder.clone(), SyncConfig::default())
                        .with_root_cause_matcher(self.root_cause.clone())
                        .with_dirty_open_files(prev_dirty);
                    let res = engine.sync_volume(&drive, kind, Some(now_ts))?;
                    (res, engine.into_dirty_open_files())
                };
                self.dirty_open_files.insert(drive.clone(), updated_dirty);
                self.last_watchdog_free.insert(drive.clone(), space.free_bytes);
                self.last_sync_ts.insert(drive.clone(), now_ts);
                report.syncs.push(summary);
                if let Some(vol) = self.storage.get_volume_by_drive(&drive)? {
                    let alerts = evaluate_alerts(&mut self.storage, &vol, &space, now_ts, &self.config.user, &self.root_cause)?;
                    report.alerts.extend(alerts);
                }
            }
            if self.config.user.idle_confirm_enabled && self.idle_detector.idle_seconds() >= self.config.user.idle_threshold_secs {
                if let Some(vol) = self.storage.get_volume_by_drive(&drive)? {
                    let est_count = self.storage.count_estimated_frns(vol.volume_id)?;
                    if est_count > 0 {
                        let _bg_guard = BackgroundPriorityGuard::enter_thread_background();
                        let confirmed = {
                            let mut engine = SyncEngine::new(&self.backend, &mut self.storage, self.excluder.clone(), SyncConfig::default())
                                .with_root_cause_matcher(self.root_cause.clone());
                            engine.confirm_estimates(&drive, None, Some(now_ts))?
                        };
                        report.idle_confirmations.push(confirmed);
                    }
                }
            }
        }
        if now_ts.saturating_sub(self.last_retention_ts) >= RETENTION_INTERVAL_SECS {
            let _bg_guard = BackgroundPriorityGuard::enter_thread_background();
            let policy = self.config.retention_policy();
            let _ = apply_retention(&mut self.storage, now_ts, &policy)?;
            self.last_retention_ts = now_ts;
            report.retention_ran = true;
        }
        if self.enable_network_updater {
            if let Ok(outcome) = self.updater.check_and_stage(self.config.user.auto_update_mode, now_ts) {
                report.update_outcome = Some(outcome);
            }
        }
        Ok(report)
    }

    /// Triggers an on-demand Live Sync for `drive_letter` immediately.
    pub fn trigger_live_sync(&mut self, drive_letter: &str, exact: bool, now_ts: i64) -> Result<(SyncSummary, Vec<AlertEvent>)> {
        let drive = normalize_drive_letter(drive_letter);
        let space = self.backend.query_space(&drive)?;
        let (summary, updated_dirty) = {
            let prev_dirty = self.dirty_open_files.remove(&drive).unwrap_or_default();
            let mut engine = SyncEngine::new(&self.backend, &mut self.storage, self.excluder.clone(), SyncConfig::default())
                .with_root_cause_matcher(self.root_cause.clone())
                .with_dirty_open_files(prev_dirty);
            let res = engine.sync_volume_with_mode(&drive, SyncKind::Live, exact, Some(now_ts))?;
            (res, engine.into_dirty_open_files())
        };
        self.dirty_open_files.insert(drive.clone(), updated_dirty);
        self.last_watchdog_free.insert(drive.clone(), space.free_bytes);
        self.last_sync_ts.insert(drive.clone(), now_ts);
        let alerts = if let Some(vol) = self.storage.get_volume_by_drive(&drive)? {
            evaluate_alerts(&mut self.storage, &vol, &space, now_ts, &self.config.user, &self.root_cause)?
        } else {
            Vec::new()
        };
        Ok((summary, alerts))
    }

    /// Triggers on-demand exact confirmation for `drive_letter` and optional directory path.
    pub fn trigger_confirm(&mut self, drive_letter: &str, target_path: Option<&str>, now_ts: i64) -> Result<ConfirmSummary> {
        let drive = normalize_drive_letter(drive_letter);
        let target_frn = match target_path {
            Some(path) => {
                let vol = self.storage.get_volume_by_drive(&drive)?.ok_or_else(|| spacemeter_core::CoreError::VolumeNotFound(drive.clone()))?;
                self.storage.find_dir_frn_by_path(vol.volume_id, &drive, path)?
            }
            None => None,
        };
        let mut engine = SyncEngine::new(&self.backend, &mut self.storage, self.excluder.clone(), SyncConfig::default())
            .with_root_cause_matcher(self.root_cause.clone());
        engine.confirm_estimates(&drive, target_frn, Some(now_ts))
    }
}
