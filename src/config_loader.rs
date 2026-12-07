//! Config path resolution, loading, validation, and mtime-based hot reload.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{anyhow, Result};
use niri_config::{Config, ConfigPath};

/// Resolves the makiwm config path:
/// 1. Explicit CLI `--config`
/// 2. `$MAKIWM_CONFIG`
/// 3. `$XDG_CONFIG_HOME/makiwm/config.kdl` or `~/.config/makiwm/config.kdl`
/// 4. `/etc/makiwm/config.kdl` as system fallback
pub fn resolve_config_path(explicit: Option<PathBuf>) -> ConfigPath {
    if let Some(p) = explicit {
        return ConfigPath::Explicit(p);
    }
    if let Ok(env_path) = std::env::var("MAKIWM_CONFIG") {
        if !env_path.is_empty() {
            return ConfigPath::Explicit(PathBuf::from(env_path));
        }
    }
    let user_path = xdg_config_dir().join("makiwm").join("config.kdl");
    let system_path = PathBuf::from("/etc/makiwm/config.kdl");
    ConfigPath::Regular {
        user_path,
        system_path,
    }
}

fn xdg_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config");
    }
    directories::BaseDirs::new()
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Tracks the config file and any `include`d files for lightweight mtime-based hot reload.
pub struct ConfigWatcher {
    config_path: ConfigPath,
    watched_files: Vec<(PathBuf, Option<SystemTime>)>,
}

impl ConfigWatcher {
    /// Loads the config (creating default `~/.config/makiwm/config.kdl` when `create_if_missing`
    /// is true) and initializes file mtime tracking.
    pub fn load(
        config_path: ConfigPath,
        create_if_missing: bool,
    ) -> Result<(Config, Self)> {
        let res = if create_if_missing {
            let (created, res) = config_path.load_or_create();
            if let Some(path) = created {
                tracing::info!("created default config at {}", path.display());
            }
            res
        } else {
            config_path.load()
        };

        let config = match res.config {
            Ok(cfg) => cfg,
            Err(err) => {
                if !create_if_missing && !path_exists(&config_path) {
                    tracing::info!("no config file found; using built-in default config");
                    return Ok((
                        Config::load_default(),
                        Self {
                            config_path,
                            watched_files: Vec::new(),
                        },
                    ));
                }
                return Err(anyhow!("{err:?}"));
            }
        };

        let watched_files = collect_watched(&config_path, &res.includes);
        Ok((
            config,
            Self {
                config_path,
                watched_files,
            },
        ))
    }

    /// Checks whether any watched config file's mtime changed; if so, attempts to reload.
    pub fn poll_reload(&mut self) -> Option<Result<Config>> {
        let changed = self.watched_files.iter().any(|(path, old_mtime)| {
            let cur = file_mtime(path);
            cur != *old_mtime
        });
        if !changed {
            return None;
        }

        let res = self.config_path.load();
        // Always refresh recorded mtimes so a syntax error doesn't spam reloads every tick.
        self.watched_files = collect_watched(&self.config_path, &res.includes);
        match res.config {
            Ok(cfg) => Some(Ok(cfg)),
            Err(err) => Some(Err(anyhow!("{err:?}"))),
        }
    }

    /// Forces an immediate reload (e.g. via `makiwm msg action load-config-file`).
    pub fn force_reload(&mut self) -> Result<Config> {
        let res = self.config_path.load();
        self.watched_files = collect_watched(&self.config_path, &res.includes);
        res.config.map_err(|err| anyhow!("{err:?}"))
    }
}

fn path_exists(cp: &ConfigPath) -> bool {
    match cp {
        ConfigPath::Explicit(p) => p.exists(),
        ConfigPath::Regular {
            user_path,
            system_path,
        } => user_path.exists() || system_path.exists(),
    }
}

fn active_path(cp: &ConfigPath) -> Option<PathBuf> {
    match cp {
        ConfigPath::Explicit(p) => Some(p.clone()),
        ConfigPath::Regular {
            user_path,
            system_path,
        } => {
            if user_path.exists() {
                Some(user_path.clone())
            } else if system_path.exists() {
                Some(system_path.clone())
            } else {
                Some(user_path.clone())
            }
        }
    }
}

fn collect_watched(cp: &ConfigPath, includes: &[PathBuf]) -> Vec<(PathBuf, Option<SystemTime>)> {
    let mut files = Vec::new();
    if let Some(p) = active_path(cp) {
        files.push((p.clone(), file_mtime(&p)));
    }
    for inc in includes {
        files.push((inc.clone(), file_mtime(inc)));
    }
    files
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}
