//! Lazy per-Environment capability model and cache (ADR-0016).
//!
//! Capabilities are scoped strictly to `(env_id, binary_id, base_dir, server_version)`
//! so CLI/server skew is explicit and local capability probes never leak into remote
//! Environments or survive a binary/service version change.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// How a capability is backed for an Environment.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CapabilitySource {
    #[default]
    Unknown,
    Rpc,
    LocalCli,
    Unsupported {
        reason: String,
    },
}

impl CapabilitySource {
    /// Returns `true` when the capability has a verified usable backend (`Rpc` or `LocalCli`).
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Rpc | Self::LocalCli)
    }

    /// Returns the explicit denial reason when `Unsupported`.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Unsupported { reason } => Some(reason.as_str()),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Rpc => "rpc",
            Self::LocalCli => "local cli",
            Self::Unsupported { .. } => "unsupported",
        }
    }
}

/// Cache key binding probed capabilities to one CLI binary, data directory, and server version.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CapabilityKey {
    pub binary_id: String,
    pub base_dir: Option<String>,
    pub server_version: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCapabilities {
    pub limits: CapabilitySource,
    pub tokens: CapabilitySource,
    pub cost: CapabilitySource,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCapabilities {
    pub add: CapabilitySource,
    pub rename: CapabilitySource,
    pub remove: CapabilitySource,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowCapabilities {
    pub snapshot: CapabilitySource,
    pub list: CapabilitySource,
    pub show: CapabilitySource,
    pub questions: CapabilitySource,
    pub resume: CapabilitySource,
    pub cancel: CapabilitySource,
    pub signal: CapabilitySource,
    pub withdraw: CapabilitySource,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopCapabilities {
    pub git_read: CapabilitySource,
    pub browser_open: CapabilitySource,
    pub settings_read: CapabilitySource,
    pub settings_write: CapabilitySource,
    pub theme: CapabilitySource,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCapabilities {
    pub tls_transport: CapabilitySource,
    pub writes_enabled: CapabilitySource,
}

/// Per-Environment capability snapshot surfaced to Hub and TUI layers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentCapabilities {
    pub env_id: String,
    pub cli_version: Option<String>,
    pub server_version: Option<String>,
    pub version_mismatch: bool,
    pub key: Option<CapabilityKey>,
    pub usage: UsageCapabilities,
    pub projects: ProjectCapabilities,
    pub workflows: WorkflowCapabilities,
    pub desktop: DesktopCapabilities,
    pub remote: RemoteCapabilities,
}

impl EnvironmentCapabilities {
    /// Returns a capability snapshot with unknown local CLI probes (never assumes support).
    pub fn local_unknown(env_id: impl Into<String>) -> Self {
        Self {
            env_id: env_id.into(),
            cli_version: None,
            server_version: None,
            version_mismatch: false,
            key: None,
            usage: UsageCapabilities::default(),
            projects: ProjectCapabilities::default(),
            workflows: WorkflowCapabilities::default(),
            desktop: DesktopCapabilities::default(),
            remote: RemoteCapabilities::default(),
        }
    }

    /// Returns a fail-closed capability snapshot for remote Environments (zero local CLI fallback).
    pub fn unsupported_remote(env_id: impl Into<String>, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let denied = || CapabilitySource::Unsupported {
            reason: reason.clone(),
        };
        Self {
            env_id: env_id.into(),
            cli_version: None,
            server_version: None,
            version_mismatch: false,
            key: None,
            usage: UsageCapabilities {
                limits: denied(),
                tokens: denied(),
                cost: denied(),
            },
            projects: ProjectCapabilities {
                add: denied(),
                rename: denied(),
                remove: denied(),
            },
            workflows: WorkflowCapabilities {
                snapshot: CapabilitySource::Rpc,
                list: denied(),
                show: denied(),
                questions: denied(),
                resume: denied(),
                cancel: denied(),
                signal: denied(),
                withdraw: denied(),
            },
            desktop: DesktopCapabilities {
                git_read: CapabilitySource::Unknown,
                browser_open: denied(),
                settings_read: denied(),
                settings_write: denied(),
                theme: denied(),
            },
            remote: RemoteCapabilities {
                tls_transport: denied(),
                writes_enabled: denied(),
            },
        }
    }

    /// Updates `version_mismatch` from the current `cli_version` and `server_version`.
    pub fn refresh_mismatch(&mut self) {
        self.version_mismatch =
            compute_version_mismatch(self.cli_version.as_deref(), self.server_version.as_deref());
    }

    /// Formats a concise warning banner when CLI and running server versions differ.
    pub fn mismatch_banner(&self) -> Option<String> {
        if !self.version_mismatch {
            return None;
        }
        let cli = self.cli_version.as_deref().unwrap_or("unknown");
        let srv = self.server_version.as_deref().unwrap_or("unknown");
        Some(format!("CLI {cli} != server {srv} (version mismatch)"))
    }
}

/// Normalizes version strings such as `"t3 v0.1.18-nightly.20261222.6640"` to `"0.1.18-nightly.20261222.6640"`.
pub fn normalize_version(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_bin = trimmed
        .strip_prefix("t3 ")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    without_bin
        .strip_prefix('v')
        .unwrap_or(without_bin)
        .trim()
        .to_owned()
}

/// Returns `true` only when both versions are present and differ after normalization.
pub fn compute_version_mismatch(cli_version: Option<&str>, server_version: Option<&str>) -> bool {
    match (cli_version, server_version) {
        (Some(cli), Some(srv)) => {
            let cli_norm = normalize_version(cli);
            let srv_norm = normalize_version(srv);
            !cli_norm.is_empty() && !srv_norm.is_empty() && cli_norm != srv_norm
        }
        _ => false,
    }
}

/// Cache of capability snapshots strictly isolated per `env_id` and [`CapabilityKey`].
#[derive(Clone, Debug, Default)]
pub struct CapabilityCache {
    entries: HashMap<(String, CapabilityKey), EnvironmentCapabilities>,
    latest_key: HashMap<String, CapabilityKey>,
}

impl CapabilityCache {
    pub fn get(&self, env_id: &str, key: &CapabilityKey) -> Option<&EnvironmentCapabilities> {
        self.entries.get(&(env_id.to_owned(), key.clone()))
    }

    pub fn latest_for_env(&self, env_id: &str) -> Option<&EnvironmentCapabilities> {
        let key = self.latest_key.get(env_id)?;
        self.entries.get(&(env_id.to_owned(), key.clone()))
    }

    pub fn insert(&mut self, env_id: &str, key: CapabilityKey, caps: EnvironmentCapabilities) {
        self.latest_key.insert(env_id.to_owned(), key.clone());
        self.entries.insert((env_id.to_owned(), key), caps);
    }

    pub fn invalidate_env(&mut self, env_id: &str) {
        self.entries.retain(|(id, _), _| id != env_id);
        self.latest_key.remove(env_id);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.latest_key.clear();
    }
}
