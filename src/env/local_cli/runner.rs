//! Bounded subprocess execution, lazy capability probing, and status decoding for [`super::LocalCliAdapter`].

use super::desktop::{DesktopGitConfig, decode_desktop_operation_output, run_local_git_query};
use super::integration::{
    desktop_cap_slot, format_desktop_result, format_git_report, format_project_reconciliation,
    format_workflow_result, is_mutating_workflow_argv, project_cap_slot, workflow_cap_slot,
};
use super::probe::{probe_capabilities, update_cached_cap};
use super::projects::{self, ProjectOperation};
use super::workflows::{self, WorkflowRawOutput};
use super::{
    AdapterInner, CliServiceStatus, CliStatusInfo, CliVersionInfo, JobContext, LocalCliConfig,
    LocalCliError, LocalCliOpKind, LocalCliOperation, LocalCliResult, UsageKind,
    decode_usage_output,
};
use crate::env::capabilities::{CapabilitySource, normalize_version};
use crate::env::remote::sanitize_diagnostic;
use crate::protocol::EnvironmentKind;
use crate::t3_cli;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::UNIX_EPOCH;

#[allow(clippy::large_enum_variant)]
pub(super) enum ExecutionOutcome {
    Completed(LocalCliResult),
    PendingProjectReconcile(ProjectOperation),
}

pub(super) fn current_binary_identity(config: &LocalCliConfig) -> Option<String> {
    resolve_binary(config).ok().map(|p| binary_identity(&p))
}

pub(super) fn execute_operation(
    inner: &AdapterInner,
    env_id: &str,
    op: &LocalCliOperation,
    ctx: &JobContext,
) -> Result<ExecutionOutcome, LocalCliError> {
    if let LocalCliOperation::Git(query) = op {
        let Some(ref root) = ctx.trusted_git_root else {
            return Err(LocalCliError::InvalidInput {
                reason: "Git queries require a Hub-resolved trusted local project root.".into(),
            });
        };
        let git_cfg = DesktopGitConfig {
            timeout: inner.config.timeout,
            max_output_bytes: inner.config.max_output_bytes,
            ..DesktopGitConfig::default()
        };
        let report = run_local_git_query(root, query, &git_cfg)?;
        return Ok(ExecutionOutcome::Completed(LocalCliResult::Admin {
            lines: format_git_report(&report),
        }));
    }

    let binary = resolve_binary(&inner.config)?;
    let binary_id = binary_identity(&binary);
    let base_dir_str = inner
        .config
        .base_dir
        .as_ref()
        .map(|p| p.display().to_string());
    let initial_epoch = inner
        .state
        .lock()
        .ok()
        .and_then(|s| s.version_epochs.get(env_id).copied())
        .unwrap_or(0);

    match op {
        LocalCliOperation::ProbeVersion => {
            let out = run_bounded(
                &binary,
                &["--version".to_owned()],
                &inner.config,
                false,
                None,
                false,
            )?;
            let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !out.status.success() {
                return Err(classify_nonzero_for_kind(
                    out.status,
                    &out.stderr,
                    &out.stdout,
                    false,
                ));
            }
            if raw.is_empty() {
                return Err(LocalCliError::ParseError {
                    reason: "`t3 --version` returned empty output.".into(),
                });
            }
            let version = normalize_version(&raw);
            Ok(ExecutionOutcome::Completed(LocalCliResult::Version(
                CliVersionInfo { raw, version },
            )))
        }
        LocalCliOperation::ProbeStatus => {
            let out = run_bounded(
                &binary,
                &["status".to_owned(), "--json".to_owned()],
                &inner.config,
                true,
                None,
                false,
            )?;
            if !out.status.success() {
                return Err(classify_nonzero_for_kind(
                    out.status,
                    &out.stderr,
                    &out.stdout,
                    false,
                ));
            }
            let info = decode_status_json(&out.stdout)?;
            Ok(ExecutionOutcome::Completed(LocalCliResult::Status(info)))
        }
        LocalCliOperation::ProbeCapabilities => {
            let caps = probe_capabilities(inner, env_id, &binary, binary_id, base_dir_str)?;
            Ok(ExecutionOutcome::Completed(LocalCliResult::Capabilities(
                caps,
            )))
        }
        LocalCliOperation::Usage(query) => {
            query.validate()?;
            let args = query.args();
            let slot = usage_cap_slot(query.kind);
            let out = run_bounded(&binary, &args, &inner.config, true, None, false)?;
            if !out.status.success() {
                let err = classify_nonzero_for_kind(out.status, &out.stderr, &out.stdout, false);
                if let LocalCliError::Unsupported { ref reason } = err {
                    update_cached_cap(
                        inner,
                        env_id,
                        initial_epoch,
                        &binary_id,
                        base_dir_str.as_deref(),
                        slot,
                        CapabilitySource::Unsupported {
                            reason: reason.clone(),
                        },
                        true,
                    );
                }
                return Err(err);
            }
            let report = decode_usage_output(query.kind, &out.stdout)?;
            update_cached_cap(
                inner,
                env_id,
                initial_epoch,
                &binary_id,
                base_dir_str.as_deref(),
                slot,
                CapabilitySource::LocalCli,
                false,
            );
            Ok(ExecutionOutcome::Completed(LocalCliResult::Usage(report)))
        }
        LocalCliOperation::Project(project_op) => {
            let slot = project_cap_slot(project_op);
            if let Some(ref fetcher) = ctx.project_shell_fetcher {
                let rec = projects::execute_project_operation(
                    project_op,
                    env_id,
                    EnvironmentKind::Local,
                    || fetcher(),
                    |argv| {
                        run_project_once(
                            inner,
                            env_id,
                            initial_epoch,
                            &binary,
                            &binary_id,
                            base_dir_str.as_deref(),
                            slot,
                            argv,
                        )
                    },
                )
                .map_err(env_err_to_local_cli)?;
                Ok(ExecutionOutcome::Completed(LocalCliResult::Admin {
                    lines: format_project_reconciliation(&rec),
                }))
            } else if ctx.await_external_reconcile {
                let argv = project_op.args_for(env_id, EnvironmentKind::Local)?;
                run_project_once(
                    inner,
                    env_id,
                    initial_epoch,
                    &binary,
                    &binary_id,
                    base_dir_str.as_deref(),
                    slot,
                    &argv,
                )?;
                Ok(ExecutionOutcome::PendingProjectReconcile(
                    (**project_op).clone(),
                ))
            } else {
                Err(LocalCliError::InvalidInput {
                    reason:
                        "Project mutations require fresh shell RPC preflight and reconciliation."
                            .into(),
                })
            }
        }
        LocalCliOperation::Workflow(wf_op) => {
            wf_op.validate()?;
            let slot = workflow_cap_slot(wf_op);
            let res = workflows::run_workflow_operation(wf_op, |argv| {
                let is_mut = is_mutating_workflow_argv(argv);
                let out = run_bounded(&binary, argv, &inner.config, true, None, is_mut)?;
                if !out.status.success() && is_mut && out.status.code().is_none() {
                    return Err(signal_unconfirmed_error(
                        out.status,
                        &out.stderr,
                        &out.stdout,
                    ));
                }
                Ok(WorkflowRawOutput {
                    exit_code: out.status.code(),
                    success: out.status.success(),
                    stdout: out.stdout,
                    stderr: out.stderr,
                })
            });
            match res {
                Ok(wf_result) => {
                    if let Some(slot) = slot {
                        update_cached_cap(
                            inner,
                            env_id,
                            initial_epoch,
                            &binary_id,
                            base_dir_str.as_deref(),
                            slot,
                            CapabilitySource::LocalCli,
                            false,
                        );
                    }
                    Ok(ExecutionOutcome::Completed(LocalCliResult::Admin {
                        lines: format_workflow_result(&wf_result),
                    }))
                }
                Err(err) => {
                    if let (Some(slot), LocalCliError::Unsupported { reason }) = (slot, &err) {
                        update_cached_cap(
                            inner,
                            env_id,
                            initial_epoch,
                            &binary_id,
                            base_dir_str.as_deref(),
                            slot,
                            CapabilitySource::Unsupported {
                                reason: reason.clone(),
                            },
                            true,
                        );
                    }
                    Err(err)
                }
            }
        }
        LocalCliOperation::Desktop {
            project_id: _,
            operation,
        } => {
            let is_mut = matches!(operation.kind(), LocalCliOpKind::Mutating { .. });
            let argv = operation.args()?;
            let slot = desktop_cap_slot(operation);
            let out = run_bounded(
                &binary,
                &argv,
                &inner.config,
                operation.include_base_dir(),
                ctx.trusted_cwd.as_deref(),
                is_mut,
            )?;
            if !out.status.success() {
                let err = classify_nonzero_for_kind(out.status, &out.stderr, &out.stdout, is_mut);
                if let LocalCliError::Unsupported { ref reason } = err {
                    update_cached_cap(
                        inner,
                        env_id,
                        initial_epoch,
                        &binary_id,
                        base_dir_str.as_deref(),
                        slot,
                        CapabilitySource::Unsupported {
                            reason: reason.clone(),
                        },
                        true,
                    );
                }
                return Err(err);
            }
            let decoded =
                decode_desktop_operation_output(operation, &out.stdout, inner.config.max_output_bytes, None)
                    .map_err(|err| {
                        if is_mut && matches!(err, LocalCliError::ParseError { .. } | LocalCliError::OutputTooLarge { .. }) {
                            LocalCliError::Unconfirmed {
                                reason: format!("Desktop mutation response could not be confirmed (do not auto-retry): {err}"),
                            }
                        } else {
                            err
                        }
                    })?;
            update_cached_cap(
                inner,
                env_id,
                initial_epoch,
                &binary_id,
                base_dir_str.as_deref(),
                slot,
                CapabilitySource::LocalCli,
                false,
            );
            Ok(ExecutionOutcome::Completed(LocalCliResult::Admin {
                lines: format_desktop_result(&decoded),
            }))
        }
        LocalCliOperation::Git(_) => unreachable!("handled before resolving t3 binary"),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_project_once(
    inner: &AdapterInner,
    env_id: &str,
    initial_epoch: u64,
    binary: &Path,
    binary_id: &str,
    base_dir_str: Option<&str>,
    slot: &'static str,
    argv: &[String],
) -> Result<(), LocalCliError> {
    let out = run_bounded(
        binary,
        argv,
        &inner.config,
        projects::PROJECT_OP_INCLUDE_BASE_DIR,
        None,
        true,
    )?;
    if !out.status.success() {
        let err = classify_nonzero_for_kind(out.status, &out.stderr, &out.stdout, true);
        if let LocalCliError::Unsupported { ref reason } = err {
            update_cached_cap(
                inner,
                env_id,
                initial_epoch,
                binary_id,
                base_dir_str,
                slot,
                CapabilitySource::Unsupported {
                    reason: reason.clone(),
                },
                true,
            );
        }
        return Err(err);
    }
    update_cached_cap(
        inner,
        env_id,
        initial_epoch,
        binary_id,
        base_dir_str,
        slot,
        CapabilitySource::LocalCli,
        false,
    );
    Ok(())
}

fn env_err_to_local_cli(err: crate::env::EnvironmentError) -> LocalCliError {
    match err {
        crate::env::EnvironmentError::Unsupported(reason) => LocalCliError::Unsupported { reason },
        crate::env::EnvironmentError::Unconfirmed(reason)
        | crate::env::EnvironmentError::Transport(reason) => LocalCliError::Unconfirmed { reason },
        crate::env::EnvironmentError::Rejected(reason)
        | crate::env::EnvironmentError::Auth(reason) => LocalCliError::Rejected {
            exit_code: None,
            reason,
        },
        other => LocalCliError::Io {
            reason: other.to_string(),
        },
    }
}

fn usage_cap_slot(kind: UsageKind) -> &'static str {
    match kind {
        UsageKind::Limits => "usage.limits",
        UsageKind::Tokens => "usage.tokens",
        UsageKind::Cost => "usage.cost",
    }
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(default)]
    service: Option<CliServiceStatusRaw>,
    #[serde(default)]
    connect: Option<RawEnabled>,
    #[serde(default)]
    lan: Option<RawEnabled>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CliServiceStatusRaw {
    #[serde(default)]
    supported: bool,
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    installed_version: Option<String>,
    #[serde(default)]
    other_base_dir: Option<String>,
}

#[derive(Deserialize)]
struct RawEnabled {
    #[serde(default)]
    enabled: Option<bool>,
}

pub(super) fn decode_status_json(stdout: &[u8]) -> Result<CliStatusInfo, LocalCliError> {
    let raw: RawStatus =
        serde_json::from_slice(stdout).map_err(|err| LocalCliError::ParseError {
            reason: format!("Invalid `t3 status --json` payload: {err}"),
        })?;
    Ok(CliStatusInfo {
        service: raw.service.map(|svc| CliServiceStatus {
            supported: svc.supported,
            installed: svc.installed,
            installed_version: svc.installed_version,
            other_base_dir: svc.other_base_dir,
        }),
        connect_enabled: raw.connect.and_then(|c| c.enabled),
        lan_enabled: raw.lan.and_then(|l| l.enabled),
    })
}

fn resolve_binary(config: &LocalCliConfig) -> Result<PathBuf, LocalCliError> {
    if let Some(ref override_path) = config.binary_override {
        if override_path.is_file() {
            return Ok(override_path.clone());
        }
        return Err(LocalCliError::Unsupported {
            reason: format!(
                "Configured T3 CLI binary `{}` was not found.",
                override_path.display()
            ),
        });
    }
    let current_exe = std::env::current_exe().ok();
    t3_cli::resolve_t3_executable(std::env::var_os("PATH").as_deref(), current_exe.as_deref())
        .map_err(|reason| LocalCliError::Unsupported { reason })
}

fn binary_identity(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(meta) = fs::metadata(&canonical) else {
        return canonical.display().to_string();
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}:{}",
            canonical.display(),
            meta.dev(),
            meta.ino(),
            meta.len(),
            mtime
        )
    }
    #[cfg(not(unix))]
    {
        format!("{}:{}:{}", canonical.display(), meta.len(), mtime)
    }
}

mod process;
#[cfg(target_os = "linux")]
pub(super) use process::kill_process_group;
#[cfg(windows)]
pub(super) use process::pipe_available;
pub(super) use process::run_bounded;
#[cfg(unix)]
pub(super) use process::set_pipe_nonblocking;

fn signal_unconfirmed_error(status: ExitStatus, stderr: &[u8], stdout: &[u8]) -> LocalCliError {
    let raw = if !stderr.is_empty() {
        String::from_utf8_lossy(stderr).into_owned()
    } else {
        String::from_utf8_lossy(stdout).into_owned()
    };
    let clean = sanitize_diagnostic(raw.trim(), None);
    #[cfg(unix)]
    let sig_desc = {
        use std::os::unix::process::ExitStatusExt;
        status
            .signal()
            .map_or_else(|| "signal".into(), |s| format!("signal {s}"))
    };
    #[cfg(not(unix))]
    let sig_desc = format!("status {status}");
    let reason = if clean.is_empty() {
        format!(
            "Mutating local CLI command terminated by {sig_desc}; outcome is unconfirmed (do not auto-retry)."
        )
    } else {
        format!(
            "Mutating local CLI command terminated by {sig_desc}; outcome is unconfirmed (do not auto-retry): {clean}"
        )
    };
    LocalCliError::Unconfirmed { reason }
}

pub(super) fn classify_nonzero_for_kind(
    status: ExitStatus,
    stderr: &[u8],
    stdout: &[u8],
    is_mutating: bool,
) -> LocalCliError {
    if is_mutating && status.code().is_none() {
        return signal_unconfirmed_error(status, stderr, stdout);
    }
    let raw = if !stderr.is_empty() {
        String::from_utf8_lossy(stderr).into_owned()
    } else {
        String::from_utf8_lossy(stdout).into_owned()
    };
    let clean = sanitize_diagnostic(raw.trim(), None);
    let reason = if clean.is_empty() {
        format!("Local CLI exited with status {status}.")
    } else {
        clean
    };
    let lower = reason.to_ascii_lowercase();
    let is_unsupported = status.code().is_some()
        && (lower.contains("unknown subcommand")
            || lower.contains("unknown command")
            || lower.contains("unknown flag")
            || lower.contains("unrecognized option")
            || lower.contains("not supported")
            || lower.contains("unsupported"));
    if is_unsupported {
        LocalCliError::Unsupported { reason }
    } else {
        LocalCliError::Rejected {
            exit_code: status.code(),
            reason,
        }
    }
}
