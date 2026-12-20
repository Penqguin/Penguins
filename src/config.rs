//! User configuration loader for `~/.config/penguins/config.toml` (ADR-0006).
//!
//! # Security Contract
//! `config.toml` is strictly secret-free so it can be committed to personal dotfiles.
//! Remote `Environment` bearer tokens are never stored here; they belong in the OS
//! keychain (with a `0600` credential file fallback on headless Linux/WSL).

use crate::keybindings::{CompiledShortcuts, ShortcutsConfig};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Secret-free Penguins configuration stored at `~/.config/penguins/config.toml`.
/// Bearer tokens never live here (OS keychain or `0600` credential file instead).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub mouse: bool,
    pub sidebar_width: u16,
    pub side_chat_width: u16,
    pub narrow_sidebar_cols: u16,
    pub narrow_side_chat_cols: u16,
    pub narrow_diff_cols: u16,
    pub shortcuts: ShortcutsConfig,
    pub environments: Vec<RemoteEnvironmentConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteEnvironmentConfig {
    pub id: String,
    pub label: String,
    pub origin: String,
    pub ssh_host: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mouse: true,
            sidebar_width: 30,
            side_chat_width: 48,
            narrow_sidebar_cols: 100,
            narrow_side_chat_cols: 100,
            narrow_diff_cols: 140,
            shortcuts: ShortcutsConfig::default(),
            environments: Vec::new(),
        }
    }
}

impl Config {
    pub fn compiled_shortcuts(&self) -> CompiledShortcuts {
        CompiledShortcuts::from_config(&self.shortcuts)
    }

    pub fn default_path() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return Some(PathBuf::from(xdg).join("penguins/config.toml"));
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(".config/penguins/config.toml"))
    }

    pub fn load_default() -> Self {
        Self::default_path()
            .and_then(|path| Self::load_from_path(&path).ok())
            .unwrap_or_default()
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| format!("read config: {e}"))?;
        toml::from_str(&raw).map_err(|e| format!("parse config: {e}"))
    }
}
