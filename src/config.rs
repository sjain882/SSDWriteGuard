use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn default_poll_interval_secs() -> u64 {
    2
}

fn default_single_process_daily_gb_threshold() -> f64 {
    25.0
}

fn default_daily_gb_threshold() -> f64 {
    75.0
}

fn default_daily_leak_step_gb() -> f64 {
    10.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    pub sustained_mbps_threshold: f64,
    pub sustained_seconds: u64,
    #[serde(default = "default_single_process_daily_gb_threshold")]
    pub single_process_daily_gb_threshold: f64,
    #[serde(default = "default_daily_gb_threshold")]
    pub daily_gb_threshold: f64,
    #[serde(default = "default_daily_leak_step_gb")]
    pub daily_leak_step_gb: f64,
    pub cooldown_minutes: u64,
    pub allowlist: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_leak_multiplier: Option<f64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            poll_interval_secs: default_poll_interval_secs(),
            sustained_mbps_threshold: 25.0,
            sustained_seconds: 30,
            single_process_daily_gb_threshold: default_single_process_daily_gb_threshold(),
            daily_gb_threshold: default_daily_gb_threshold(),
            daily_leak_step_gb: default_daily_leak_step_gb(),
            cooldown_minutes: 5,
            allowlist: vec![
                "Steam.exe".to_string(),
                "qbittorrent.exe".to_string(),
                "robocopy.exe".to_string(),
                "TiWorker.exe".to_string(),
                "TrustedInstaller.exe".to_string(),
            ],
            test_leak_multiplier: None,
        }
    }
}

impl Config {
    pub fn is_allowlisted(&self, process_name: &str) -> bool {
        self.allowlist
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(process_name))
    }
}

pub fn app_data_dir() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
        && !local_app_data.is_empty()
    {
        return PathBuf::from(local_app_data).join("SSDWriteGuard");
    }
    if let Ok(user_profile) = std::env::var("USERPROFILE")
        && !user_profile.is_empty()
    {
        return PathBuf::from(user_profile)
            .join("AppData")
            .join("Local")
            .join("SSDWriteGuard");
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("SSDWriteGuard")
}

pub fn config_file_path() -> PathBuf {
    app_data_dir().join("config.json")
}

pub fn alert_log_path() -> PathBuf {
    app_data_dir().join("alerts.log")
}

pub struct ConfigWatcher {
    path: PathBuf,
    last_modified: Option<SystemTime>,
    current: Config,
}

impl ConfigWatcher {
    pub fn load_or_create() -> Self {
        let path = config_file_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let current = if path.exists() {
            read_config(&path).unwrap_or_default()
        } else {
            let default_cfg = Config::default();
            if let Ok(json) = serde_json::to_string_pretty(&default_cfg) {
                let _ = fs::write(&path, format!("{json}\n"));
            }
            default_cfg
        };

        let last_modified = fs::metadata(&path).ok().and_then(|m| m.modified().ok());

        Self {
            path,
            last_modified,
            current,
        }
    }

    pub fn current(&self) -> &Config {
        &self.current
    }

    /// Checks `config.json`'s modification timestamp and reloads automatically if changed.
    /// Keeps the previously loaded valid config if the file is temporarily unreadable or invalid JSON.
    pub fn reload_if_changed(&mut self) -> bool {
        let modified = match fs::metadata(&self.path).ok().and_then(|m| m.modified().ok()) {
            Some(m) => m,
            None => return false,
        };

        if self.last_modified == Some(modified) {
            return false;
        }

        if let Some(new_cfg) = read_config(&self.path) {
            self.current = new_cfg;
            self.last_modified = Some(modified);
            return true;
        }
        false
    }
}

fn read_config(path: &Path) -> Option<Config> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim_start_matches('\u{feff}');
    let mut cfg: Config = serde_json::from_str(trimmed).ok()?;
    if cfg.poll_interval_secs == 0 {
        cfg.poll_interval_secs = default_poll_interval_secs();
    }
    if !cfg.sustained_mbps_threshold.is_finite() || cfg.sustained_mbps_threshold <= 0.0 {
        cfg.sustained_mbps_threshold = 25.0;
    }
    if cfg.sustained_seconds == 0 {
        cfg.sustained_seconds = 30;
    }
    if !cfg.single_process_daily_gb_threshold.is_finite()
        || cfg.single_process_daily_gb_threshold <= 0.0
    {
        cfg.single_process_daily_gb_threshold = default_single_process_daily_gb_threshold();
    }
    if !cfg.daily_gb_threshold.is_finite() || cfg.daily_gb_threshold <= 0.0 {
        cfg.daily_gb_threshold = default_daily_gb_threshold();
    }
    if !cfg.daily_leak_step_gb.is_finite() || cfg.daily_leak_step_gb <= 0.0 {
        cfg.daily_leak_step_gb = default_daily_leak_step_gb();
    }
    if cfg.cooldown_minutes == 0 {
        cfg.cooldown_minutes = 5;
    }
    if let Some(m) = cfg.test_leak_multiplier
        && (!m.is_finite() || m < 1.0)
    {
        cfg.test_leak_multiplier = None;
    }
    Some(cfg)
}
