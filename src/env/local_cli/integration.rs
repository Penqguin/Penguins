//! Shared L3/L4/L5 backend integration helpers for [`super::LocalCliAdapter`], Hub, and Standalone.
//!
//! Keeps display output sanitized and bounded, merges capability probes without overwriting
//! runtime rejections, and provides trusted local project resolution for desktop/git helpers.

use super::desktop::{
    self, DesktopGitConfig, DesktopGitQuery, DesktopGitReport, DesktopOperation,
    DesktopOperationResult, HubProjectRef, TrustedProjectRoot, sanitize_bounded_line,
};
use super::projects::{ProjectOperation, ProjectReconciliation};
use super::workflows::{WorkflowOperation, WorkflowResult};
use super::{LocalCliError, LocalCliOpKind, LocalCliOperation};
use crate::env::ProjectRecord;
use crate::env::capabilities::{CapabilitySource, EnvironmentCapabilities};
use crate::protocol::EnvironmentKind;

pub const MAX_ADMIN_LINES: usize = 200;
pub const MAX_ADMIN_LINE_BYTES: usize = 512;
pub const MAX_ADMIN_TOTAL_BYTES: usize = 32 * 1024;
const ADMIN_TRUNCATED_MARKER: &str = "... [truncated]";

/// Sanitizes and bounds display lines returned in [`super::LocalCliResult::Admin`].
pub fn bound_admin_lines(lines: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;

    for raw in lines {
        if out.len() >= MAX_ADMIN_LINES {
            truncated = true;
            break;
        }
        let clean = sanitize_bounded_line(&raw, MAX_ADMIN_LINE_BYTES, None);
        if clean.is_empty() {
            continue;
        }
        let next_bytes = total_bytes.saturating_add(clean.len() + 1);
        if next_bytes > MAX_ADMIN_TOTAL_BYTES {
            truncated = true;
            break;
        }
        total_bytes = next_bytes;
        out.push(clean);
    }

    if truncated {
        out.push(ADMIN_TRUNCATED_MARKER.into());
    }
    out
}

/// Validates an optional `project_id` carried by `LocalCliOperation::Desktop`.
pub fn validate_optional_project_id(project_id: Option<&str>) -> Result<(), LocalCliError> {
    let Some(id) = project_id else {
        return Ok(());
    };
    if id.is_empty() || id.len() > 256 || id.starts_with('-') || id.chars().any(char::is_control) {
        return Err(LocalCliError::InvalidInput {
            reason: "Invalid project id for desktop operation.".into(),
        });
    }
    Ok(())
}

/// Resolves a canonical project cwd exclusively from registered local Hub project records.
///
/// Rejects remote/secondary Environments immediately before inspecting project records.
pub fn resolve_trusted_local_project_root(
    env_id: &str,
    env_kind: EnvironmentKind,
    project_id: &str,
    projects: &[ProjectRecord],
) -> Result<TrustedProjectRoot, LocalCliError> {
    super::LocalCliAdapter::ensure_local_allowed(env_id, env_kind)?;
    let refs = projects.iter().map(|p| HubProjectRef {
        id: &p.id,
        workspace_root: &p.workspace_root,
        archived: p.archived,
    });
    TrustedProjectRoot::resolve_from_hub(project_id, refs)
}

/// Executes a read-only local git query against a Hub-registered local project root.
pub fn run_trusted_local_git_query(
    env_id: &str,
    env_kind: EnvironmentKind,
    query: &DesktopGitQuery,
    projects: &[ProjectRecord],
    config: &DesktopGitConfig,
) -> Result<Vec<String>, LocalCliError> {
    let root = resolve_trusted_local_project_root(env_id, env_kind, query.project_id(), projects)?;
    let report = desktop::run_local_git_query(&root, query, config)?;
    Ok(format_git_report(&report))
}

/// Returns `true` when `argv` invokes a mutating `t3 workflow` subcommand.
pub fn is_mutating_workflow_argv(argv: &[String]) -> bool {
    matches!(
        (
            argv.first().map(String::as_str),
            argv.get(1).map(String::as_str)
        ),
        (
            Some("workflow"),
            Some("start" | "resume" | "cancel" | "withdraw" | "signal")
        )
    )
}

/// Returns `true` when `op` mutates external state and must never auto-retry.
pub fn is_mutating_op(op: &LocalCliOperation) -> bool {
    matches!(op.kind(), LocalCliOpKind::Mutating { .. })
}

/// Formats a fresh-snapshot-reconciled project mutation into sanitized bounded lines.
pub fn format_project_reconciliation(rec: &ProjectReconciliation) -> Vec<String> {
    let lines = match rec {
        ProjectReconciliation::Renamed {
            project_id,
            previous_title,
            title,
            workspace_root,
        } => vec![
            format!("Renamed project `{previous_title}` to `{title}` ({project_id})."),
            format!("workspace: {workspace_root}"),
        ],
        ProjectReconciliation::Removed {
            project_id,
            previous_title,
            workspace_root,
            forced,
        } => {
            let mode = if *forced { " (forced)" } else { "" };
            vec![
                format!("Removed project `{previous_title}` ({project_id}){mode}."),
                format!("workspace: {workspace_root}"),
            ]
        }
    };
    bound_admin_lines(lines)
}

/// Formats a decoded workflow operation result into sanitized bounded display lines.
pub fn format_workflow_result(res: &WorkflowResult) -> Vec<String> {
    let mut lines = match res {
        WorkflowResult::List(page) => {
            let mut out = super::workflows::format_list_lines(page);
            for notice in &page.notices {
                if !notice.contains("--before ") {
                    out.push(format!("notice: {notice}"));
                }
            }
            out
        }
        WorkflowResult::Show(detail) => super::workflows::format_detail_lines(detail),
        WorkflowResult::Questions(qs) => super::workflows::format_question_lines(qs),
        WorkflowResult::Action(outcome) => super::workflows::format_action_lines(outcome),
    };
    if lines.is_empty() {
        lines.push("No workflow output.".into());
    }
    bound_admin_lines(lines)
}

/// Formats a decoded desktop operation result into sanitized bounded display lines.
pub fn format_desktop_result(res: &DesktopOperationResult) -> Vec<String> {
    let lines = match res {
        DesktopOperationResult::Status(report) => {
            let status = &report.status;
            let mut out = Vec::new();
            if let Some(svc) = &status.service {
                out.push(format!(
                    "service: supported={} installed={} version={}",
                    svc.supported,
                    svc.installed,
                    svc.installed_version.as_deref().unwrap_or("unknown")
                ));
                if let Some(other) = &svc.other_base_dir {
                    out.push(format!("other base dir: {other}"));
                }
            } else {
                out.push("service: unavailable".into());
            }
            out.push(format!(
                "connect: {} | lan: {}",
                fmt_opt_bool(status.connect_enabled),
                fmt_opt_bool(status.lan_enabled)
            ));
            out.extend(report.notes.iter().cloned());
            out
        }
        DesktopOperationResult::ThemeShow(theme) => {
            let mut out: Vec<String> = theme.text.lines().map(str::to_owned).collect();
            if out.is_empty() {
                out.push("No local theme configured.".into());
            }
            if theme.truncated {
                out.push("... [output truncated]".into());
            }
            out
        }
        DesktopOperationResult::Accepted {
            action,
            target,
            message,
            reconcile_target,
        } => {
            let mut out = vec![format!("{action}: {target}"), message.clone()];
            if let Some(reconcile) = reconcile_target {
                out.push(format!("reconcile: {reconcile}"));
            }
            out
        }
    };
    bound_admin_lines(lines)
}

/// Formats a read-only local git report into sanitized bounded display lines.
pub fn format_git_report(report: &DesktopGitReport) -> Vec<String> {
    let lines = match report {
        DesktopGitReport::Status(status) => {
            let branch = if status.detached {
                "DETACHED".to_owned()
            } else {
                status.branch.clone().unwrap_or_else(|| "unknown".into())
            };
            let mut out = vec![format!(
                "git status [{}] branch={branch} clean={}",
                status.project_id, status.clean
            )];
            if let Some(up) = &status.upstream {
                out.push(format!(
                    "upstream: {up} (+{}/-{})",
                    status.ahead.unwrap_or(0),
                    status.behind.unwrap_or(0)
                ));
            }
            for entry in &status.entries {
                if let Some(orig) = &entry.orig_path {
                    out.push(format!("{} {orig} -> {}", entry.code, entry.path));
                } else {
                    out.push(format!("{} {}", entry.code, entry.path));
                }
            }
            if status.truncated {
                out.push("... [entries truncated]".into());
            }
            out
        }
        DesktopGitReport::Diff(diff) => {
            let mut out = vec![format!(
                "git diff [{}] stat_only={}",
                diff.project_id, diff.stat_only
            )];
            out.extend(diff.text.lines().map(str::to_owned));
            if diff.truncated {
                out.push("... [diff truncated]".into());
            }
            out
        }
        DesktopGitReport::Branches(branches) => {
            let mut out = Vec::new();
            for b in &branches.branches {
                let mark = if b.is_head { "*" } else { " " };
                let kind = if b.is_remote { "remote" } else { "local" };
                let oid = b.short_oid.as_deref().unwrap_or("-");
                out.push(format!("{mark} {} [{kind}] {oid}", b.name));
            }
            if out.is_empty() {
                out.push("No branches found.".into());
            }
            if branches.truncated {
                out.push("... [branches truncated]".into());
            }
            out
        }
    };
    bound_admin_lines(lines)
}

fn fmt_opt_bool(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    }
}

/// Stable capability slot identifier used to track sticky runtime rejections per key.
pub fn project_cap_slot(op: &ProjectOperation) -> &'static str {
    match op {
        ProjectOperation::Rename(_) => "projects.rename",
        ProjectOperation::Remove(_) => "projects.remove",
    }
}

pub fn workflow_cap_slot(op: &WorkflowOperation) -> Option<&'static str> {
    match op {
        WorkflowOperation::List(_) => Some("workflows.list"),
        WorkflowOperation::Show(_) => Some("workflows.show"),
        WorkflowOperation::Questions(_) => Some("workflows.questions"),
        WorkflowOperation::Resume(_) => Some("workflows.resume"),
        WorkflowOperation::Cancel(_) => Some("workflows.cancel"),
        WorkflowOperation::Signal(_) => Some("workflows.signal"),
        WorkflowOperation::Withdraw(_) => Some("workflows.withdraw"),
        WorkflowOperation::Start(_) => None,
    }
}

pub fn desktop_cap_slot(op: &DesktopOperation) -> &'static str {
    match op {
        DesktopOperation::BrowserOpen { .. } => "desktop.browser_open",
        DesktopOperation::Status => "desktop.settings_read",
        DesktopOperation::ThemeShow
        | DesktopOperation::ThemeSet { .. }
        | DesktopOperation::ThemeClear { .. } => "desktop.theme",
    }
}

/// Merges a probed capability value without overwriting runtime rejections or `Rpc`.
pub fn merge_capability_source(
    existing: &CapabilitySource,
    probed: CapabilitySource,
    runtime_rejected: bool,
) -> CapabilitySource {
    if runtime_rejected && matches!(existing, CapabilitySource::Unsupported { .. }) {
        return existing.clone();
    }
    if matches!(existing, CapabilitySource::Rpc) {
        return existing.clone();
    }
    probed
}

/// Reads the capability slot on `caps` matching `slot`.
pub fn cap_slot_ref<'a>(
    caps: &'a EnvironmentCapabilities,
    slot: &str,
) -> Option<&'a CapabilitySource> {
    Some(match slot {
        "usage.limits" => &caps.usage.limits,
        "usage.tokens" => &caps.usage.tokens,
        "usage.cost" => &caps.usage.cost,
        "projects.add" => &caps.projects.add,
        "projects.rename" => &caps.projects.rename,
        "projects.remove" => &caps.projects.remove,
        "workflows.snapshot" => &caps.workflows.snapshot,
        "workflows.list" => &caps.workflows.list,
        "workflows.show" => &caps.workflows.show,
        "workflows.questions" => &caps.workflows.questions,
        "workflows.resume" => &caps.workflows.resume,
        "workflows.cancel" => &caps.workflows.cancel,
        "workflows.signal" => &caps.workflows.signal,
        "workflows.withdraw" => &caps.workflows.withdraw,
        "desktop.git_read" => &caps.desktop.git_read,
        "desktop.browser_open" => &caps.desktop.browser_open,
        "desktop.settings_read" => &caps.desktop.settings_read,
        "desktop.settings_write" => &caps.desktop.settings_write,
        "desktop.theme" => &caps.desktop.theme,
        _ => return None,
    })
}

/// Returns a mutable reference to the capability slot on `caps` matching `slot`.
pub fn cap_slot_mut<'a>(
    caps: &'a mut EnvironmentCapabilities,
    slot: &str,
) -> Option<&'a mut CapabilitySource> {
    Some(match slot {
        "usage.limits" => &mut caps.usage.limits,
        "usage.tokens" => &mut caps.usage.tokens,
        "usage.cost" => &mut caps.usage.cost,
        "projects.add" => &mut caps.projects.add,
        "projects.rename" => &mut caps.projects.rename,
        "projects.remove" => &mut caps.projects.remove,
        "workflows.snapshot" => &mut caps.workflows.snapshot,
        "workflows.list" => &mut caps.workflows.list,
        "workflows.show" => &mut caps.workflows.show,
        "workflows.questions" => &mut caps.workflows.questions,
        "workflows.resume" => &mut caps.workflows.resume,
        "workflows.cancel" => &mut caps.workflows.cancel,
        "workflows.signal" => &mut caps.workflows.signal,
        "workflows.withdraw" => &mut caps.workflows.withdraw,
        "desktop.git_read" => &mut caps.desktop.git_read,
        "desktop.browser_open" => &mut caps.desktop.browser_open,
        "desktop.settings_read" => &mut caps.desktop.settings_read,
        "desktop.settings_write" => &mut caps.desktop.settings_write,
        "desktop.theme" => &mut caps.desktop.theme,
        _ => return None,
    })
}

/// Reconciles an accepted deferred project mutation via a fresh `fetch_shell_for_reconcile()` call.
pub fn reconcile_project_to_status(
    env_id: &str,
    env_kind: EnvironmentKind,
    op: &ProjectOperation,
    fetch_reconcile: impl FnOnce() -> Result<
        crate::env::ReconcileShellSnapshot,
        crate::env::EnvironmentError,
    >,
) -> (Option<crate::env::ShellSnapshot>, super::LocalCliJobStatus) {
    match fetch_reconcile() {
        Ok(fresh) => {
            let status =
                match super::projects::reconcile_project_snapshot(op, env_id, env_kind, &fresh) {
                    Ok(rec) => super::LocalCliJobStatus::Completed {
                        result: super::LocalCliResult::Admin {
                            lines: format_project_reconciliation(&rec),
                        },
                    },
                    Err(error) => super::LocalCliJobStatus::Failed { error },
                };
            (Some(fresh.shell), status)
        }
        Err(err) => (
            None,
            super::LocalCliJobStatus::Failed {
                error: LocalCliError::Unconfirmed {
                    reason: format!(
                        "Project mutation accepted, but fresh shell reconciliation failed (do not auto-retry): {err}"
                    ),
                },
            },
        ),
    }
}

/// Returns `true` when `caps` came from a different binary/base_dir or conflicting server version.
pub fn cached_key_matches(
    cached: &EnvironmentCapabilities,
    binary_id: &str,
    base_dir: Option<&str>,
    known_server_version: Option<&str>,
) -> bool {
    let Some(ref key) = cached.key else {
        return false;
    };
    if key.binary_id != binary_id || key.base_dir.as_deref() != base_dir {
        return false;
    }
    match known_server_version {
        Some(srv) => key.server_version.as_deref() == Some(srv),
        None => true,
    }
}
