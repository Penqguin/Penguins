//! Lazy, key-scoped capability probing and sticky runtime rejection merging for [`super::LocalCliAdapter`].

use super::desktop::probe_desktop_help;
use super::integration::{cap_slot_mut, cap_slot_ref, merge_capability_source};
use super::runner::{classify_nonzero_for_kind, decode_status_json, run_bounded};
use super::{AdapterInner, LocalCliConfig, LocalCliError};
use crate::env::capabilities::{
    CapabilityKey, CapabilitySource, EnvironmentCapabilities, compute_version_mismatch,
    normalize_version,
};
use std::path::Path;

const ALL_PROBE_SLOTS: &[&str] = &[
    "usage.limits",
    "usage.tokens",
    "usage.cost",
    "projects.rename",
    "projects.remove",
    "workflows.list",
    "workflows.show",
    "workflows.questions",
    "workflows.resume",
    "workflows.cancel",
    "workflows.signal",
    "workflows.withdraw",
    "desktop.browser_open",
    "desktop.settings_read",
    "desktop.settings_write",
    "desktop.theme",
];

pub(super) fn probe_capabilities(
    inner: &AdapterInner,
    env_id: &str,
    binary: &Path,
    binary_id: String,
    base_dir_str: Option<String>,
) -> Result<EnvironmentCapabilities, LocalCliError> {
    let (initial_epoch, known_server) = inner
        .state
        .lock()
        .ok()
        .map(|s| {
            (
                s.version_epochs.get(env_id).copied().unwrap_or(0),
                s.server_versions.get(env_id).cloned().flatten(),
            )
        })
        .unwrap_or((0, None));

    let version_out = run_bounded(
        binary,
        &["--version".to_owned()],
        &inner.config,
        false,
        None,
        false,
    )?;
    if !version_out.status.success() {
        return Err(classify_nonzero_for_kind(
            version_out.status,
            &version_out.stderr,
            &version_out.stdout,
            false,
        ));
    }
    let cli_version = {
        let raw = String::from_utf8_lossy(&version_out.stdout);
        let norm = normalize_version(&raw);
        (!norm.is_empty()).then_some(norm)
    };

    // A successful status response supersedes the cached version, including
    // an absent version. Only a failed status probe may use the recorded value.
    let observed_server = match run_bounded(
        binary,
        &["status".to_owned(), "--json".to_owned()],
        &inner.config,
        true,
        None,
        false,
    ) {
        Ok(out) if out.status.success() => decode_status_json(&out.stdout).ok().map(|info| {
            info.service
                .and_then(|svc| svc.installed_version)
                .map(|v| normalize_version(&v))
                .filter(|v| !v.is_empty())
        }),
        _ => None,
    };
    let server_version = observed_server.clone().unwrap_or(known_server);

    let key = CapabilityKey {
        binary_id,
        base_dir: base_dir_str,
        server_version: server_version.clone(),
    };
    let mut probed = EnvironmentCapabilities::local_unknown(env_id);
    probed.cli_version = cli_version;
    probed.server_version = server_version;
    probed.version_mismatch = compute_version_mismatch(
        probed.cli_version.as_deref(),
        probed.server_version.as_deref(),
    );
    probed.key = Some(key.clone());

    probe_help_group(
        binary,
        &inner.config,
        "usage",
        &[
            ("limits", "usage.limits"),
            ("tokens", "usage.tokens"),
            ("cost", "usage.cost"),
        ],
        &mut probed,
    );
    probe_help_group(
        binary,
        &inner.config,
        "project",
        &[("rename", "projects.rename"), ("remove", "projects.remove")],
        &mut probed,
    );
    probe_help_group(
        binary,
        &inner.config,
        "workflow",
        &[
            ("list", "workflows.list"),
            ("show", "workflows.show"),
            ("questions", "workflows.questions"),
            ("resume", "workflows.resume"),
            ("cancel", "workflows.cancel"),
            ("signal", "workflows.signal"),
            ("withdraw", "workflows.withdraw"),
        ],
        &mut probed,
    );

    let top_help = help_stdout(binary, &inner.config, &["--help".to_owned()]);
    let browser_help = help_stdout(
        binary,
        &inner.config,
        &["browser".to_owned(), "--help".to_owned()],
    );
    let theme_help = help_stdout(
        binary,
        &inner.config,
        &["theme".to_owned(), "--help".to_owned()],
    );
    if let Some(top) = top_help.as_deref() {
        let desktop_probe = probe_desktop_help(top, browser_help.as_deref(), theme_help.as_deref());
        probed.desktop.settings_read = bool_source(
            desktop_probe.status_read,
            "`t3 status` is not advertised by the installed CLI.",
        );
        probed.desktop.browser_open = bool_source(
            desktop_probe.browser_open,
            "`t3 browser open` is not advertised by the installed CLI.",
        );
        probed.desktop.theme = bool_source(
            desktop_probe.theme_show || desktop_probe.theme_set || desktop_probe.theme_clear,
            "`t3 theme` is not advertised by the installed CLI.",
        );
        probed.desktop.settings_write = if desktop_probe.settings_cli {
            CapabilitySource::LocalCli
        } else {
            CapabilitySource::Unsupported {
                reason: "Installed `t3` CLI has no `settings` subcommand.".into(),
            }
        };
    }

    let mut state = inner.state.lock().map_err(|_| LocalCliError::Io {
        reason: "Local CLI adapter lock unavailable.".into(),
    })?;
    let current_epoch = state.version_epochs.get(env_id).copied().unwrap_or(0);
    if current_epoch != initial_epoch {
        return Err(LocalCliError::Busy {
            reason: "Local CLI capabilities changed during probing; retry the probe.".into(),
        });
    }
    if let Some(fresh) = observed_server
        && state.server_versions.get(env_id) != Some(&fresh)
    {
        state.cache.invalidate_env(env_id);
        state.runtime_rejected.retain(|(id, _, _)| id != env_id);
        state.server_versions.insert(env_id.to_owned(), fresh);
        super::bump_version_epoch(&mut state, env_id);
    }
    let merged = match state.cache.get(env_id, &key).cloned() {
        Some(mut existing) => {
            existing.cli_version = probed.cli_version.clone();
            existing.server_version = probed.server_version.clone();
            existing.version_mismatch = probed.version_mismatch;
            existing.key = Some(key.clone());
            for slot in ALL_PROBE_SLOTS {
                let rejected =
                    state
                        .runtime_rejected
                        .contains(&(env_id.to_owned(), key.clone(), *slot));
                if let (Some(dst), Some(src)) = (
                    cap_slot_mut(&mut existing, slot),
                    cap_slot_ref(&probed, slot),
                ) {
                    *dst = merge_capability_source(dst, src.clone(), rejected);
                }
            }
            existing
        }
        None => probed,
    };
    state.cache.insert(env_id, key, merged.clone());
    Ok(merged)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn update_cached_cap(
    inner: &AdapterInner,
    env_id: &str,
    expected_epoch: u64,
    binary_id: &str,
    base_dir: Option<&str>,
    slot: &'static str,
    source: CapabilitySource,
    is_runtime_rejection: bool,
) {
    let Ok(mut state) = inner.state.lock() else {
        return;
    };
    if state.version_epochs.get(env_id).copied().unwrap_or(0) != expected_epoch {
        return;
    }
    let server_version = state.server_versions.get(env_id).cloned().flatten();
    let key = CapabilityKey {
        binary_id: binary_id.to_owned(),
        base_dir: base_dir.map(str::to_owned),
        server_version: server_version.clone(),
    };
    let mut caps = state.cache.get(env_id, &key).cloned().unwrap_or_else(|| {
        let mut fresh = EnvironmentCapabilities::local_unknown(env_id);
        fresh.server_version = server_version;
        fresh.key = Some(key.clone());
        fresh
    });
    if is_runtime_rejection {
        state
            .runtime_rejected
            .insert((env_id.to_owned(), key.clone(), slot));
    }
    let sticky_rejected = state
        .runtime_rejected
        .contains(&(env_id.to_owned(), key.clone(), slot));
    if let Some(dst) = cap_slot_mut(&mut caps, slot) {
        *dst = if is_runtime_rejection {
            source
        } else {
            merge_capability_source(dst, source, sticky_rejected)
        };
    }
    state.cache.insert(env_id, key, caps);
}

fn bool_source(ok: bool, reason: &str) -> CapabilitySource {
    if ok {
        CapabilitySource::LocalCli
    } else {
        CapabilitySource::Unsupported {
            reason: reason.into(),
        }
    }
}

fn help_stdout(binary: &Path, config: &LocalCliConfig, args: &[String]) -> Option<String> {
    let out = run_bounded(binary, args, config, false, None, false).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn probe_help_group(
    binary: &Path,
    config: &LocalCliConfig,
    group: &str,
    entries: &[(&str, &str)],
    caps: &mut EnvironmentCapabilities,
) {
    match run_bounded(
        binary,
        &[group.to_owned(), "--help".to_owned()],
        config,
        false,
        None,
        false,
    ) {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            for (sub, slot) in entries {
                if let Some(dst) = cap_slot_mut(caps, slot) {
                    *dst = probe_subcommand_source(&text, group, sub);
                }
            }
        }
        Ok(out) => {
            let reason =
                classify_nonzero_for_kind(out.status, &out.stderr, &out.stdout, false).to_string();
            for (_, slot) in entries {
                if let Some(dst) = cap_slot_mut(caps, slot) {
                    *dst = CapabilitySource::Unsupported {
                        reason: reason.clone(),
                    };
                }
            }
        }
        Err(err) => {
            let reason = err.to_string();
            for (_, slot) in entries {
                if let Some(dst) = cap_slot_mut(caps, slot) {
                    *dst = CapabilitySource::Unsupported {
                        reason: reason.clone(),
                    };
                }
            }
        }
    }
}

fn probe_subcommand_source(help_text: &str, group: &str, name: &str) -> CapabilitySource {
    let found = help_text.lines().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|first| first == name)
    });
    if found {
        CapabilitySource::LocalCli
    } else {
        CapabilitySource::Unsupported {
            reason: format!("`t3 {group} {name}` is not advertised by the installed CLI."),
        }
    }
}
