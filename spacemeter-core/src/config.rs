use crate::error::{CoreError, Result};
use crate::path_filter::default_data_dir;
use crate::retention::RetentionPolicy;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Supported UI and notification display languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppLanguage {
    #[default]
    Vi,
    En,
}

/// Auto-update behavior (enabled automatically by default; user-configurable in Settings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoUpdateMode {
    #[default]
    Auto,
    NotifyOnly,
    Disabled,
}

const fn default_alerts_enabled() -> bool {
    true
}

/// User-editable preferences modifiable without Administrator/UAC elevation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSettings {
    pub language: AppLanguage,
    pub sync_interval_secs: u64,
    pub idle_confirm_enabled: bool,
    pub idle_threshold_secs: u64,
    #[serde(default = "default_alerts_enabled")]
    pub alerts_enabled: bool,
    pub alert_spike_bytes: u64,
    pub alert_spike_window_secs: i64,
    pub alert_low_free_pct: u8,
    pub alert_low_free_bytes: u64,
    pub alert_cooldown_secs: i64,
    pub auto_update_mode: AutoUpdateMode,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            language: AppLanguage::Vi,
            sync_interval_secs: 900,
            idle_confirm_enabled: true,
            idle_threshold_secs: 300,
            alerts_enabled: true,
            alert_spike_bytes: 2 * 1_073_741_824,
            alert_spike_window_secs: 900,
            alert_low_free_pct: 10,
            alert_low_free_bytes: 15 * 1_073_741_824,
            alert_cooldown_secs: 1800,
            auto_update_mode: AutoUpdateMode::Auto,
        }
    }
}

/// System-wide service settings requiring Administrator privileges to modify.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemSettings {
    pub enabled_drives: Vec<String>,
    pub disabled_drives: Vec<String>,
    pub watchdog_interval_secs: u64,
    pub watchdog_drop_threshold_bytes: u64,
    pub max_db_bytes: u64,
}

impl Default for SystemSettings {
    fn default() -> Self {
        Self {
            enabled_drives: Vec::new(),
            disabled_drives: Vec::new(),
            watchdog_interval_secs: 60,
            watchdog_drop_threshold_bytes: 512 * 1_048_576,
            max_db_bytes: 150 * 1024 * 1024,
        }
    }
}

/// Single source of truth for SpaceMeter configuration persisted as TOML.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub user: UserSettings,
    #[serde(default)]
    pub system: SystemSettings,
}

impl AppConfig {
    /// Builds a retention policy honoring `system.max_db_bytes`.
    pub fn retention_policy(&self) -> RetentionPolicy {
        RetentionPolicy { max_db_bytes: self.system.max_db_bytes, ..RetentionPolicy::default() }
    }

    /// Returns true if a fixed NTFS drive letter is enabled by system settings.
    pub fn is_drive_enabled(&self, drive_letter: &str) -> bool {
        let norm = crate::storage::normalize_drive_letter(drive_letter);
        if self.system.disabled_drives.iter().any(|d| crate::storage::normalize_drive_letter(d) == norm) {
            return false;
        }
        if self.system.enabled_drives.is_empty() {
            return true;
        }
        self.system.enabled_drives.iter().any(|d| crate::storage::normalize_drive_letter(d) == norm)
    }

    /// Loads config from TOML, falling back cleanly to defaults if missing or malformed.
    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else { return Self::default(); };
        toml::from_str(&raw).unwrap_or_default()
    }

    /// Persists config to disk atomically creating parent directories as needed.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let body = toml::to_string_pretty(self).map_err(|e| CoreError::Storage(e.to_string()))?;
        std::fs::write(path, body)?;
        Ok(())
    }
}

/// Returns default configuration file path (`%ProgramData%\SpaceMeter\config.toml`).
pub fn default_config_path() -> PathBuf {
    default_data_dir().join("config.toml")
}
