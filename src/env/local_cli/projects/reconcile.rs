//! Mutation error classification, snapshot reconciliation, and single-shot execution.

use super::{
    LocalCliError, ProjectOperation, check_target_env_matches, ensure_local_allowed,
    sanitize_display,
};
use crate::env::{
    EnvironmentError, ProjectRecord, ReconcileShellSnapshot, ShellSnapshot, ThreadShellRecord,
};
use crate::protocol::EnvironmentKind;
use std::collections::BTreeSet;

/// Outcome confirmed strictly by a fresh [`ShellSnapshot`] read after CLI acceptance.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProjectReconciliation {
    Renamed {
        project_id: String,
        previous_title: String,
        title: String,
        workspace_root: String,
    },
    Removed {
        project_id: String,
        previous_title: String,
        workspace_root: String,
        forced: bool,
    },
}

/// Reclassifies ambiguous post-dispatch errors on mutating project operations as
/// [`LocalCliError::Unconfirmed`] so callers never auto-retry a possibly applied mutation.
pub fn classify_mutation_error(err: LocalCliError) -> LocalCliError {
    match err {
        LocalCliError::OutputTooLarge { limit_bytes } => LocalCliError::Unconfirmed {
            reason: format!(
                "Project mutation output exceeded {limit_bytes}-byte limit; outcome is unconfirmed (do not auto-retry)."
            ),
        },
        LocalCliError::ParseError { reason } => LocalCliError::Unconfirmed {
            reason: format!(
                "Project mutation response could not be parsed; outcome is unconfirmed (do not auto-retry): {reason}"
            ),
        },
        LocalCliError::Io { reason } => LocalCliError::Unconfirmed {
            reason: format!(
                "Project mutation I/O failed; outcome may be unconfirmed (do not auto-retry): {reason}"
            ),
        },
        LocalCliError::Rejected { exit_code, reason }
            if is_ambiguous_rejected(exit_code, &reason) =>
        {
            LocalCliError::Unconfirmed {
                reason: format!(
                    "Project mutation failed without a definitive rejection; outcome is unconfirmed (do not auto-retry): {reason}"
                ),
            }
        }
        other => other,
    }
}

fn is_ambiguous_rejected(exit_code: Option<i32>, reason: &str) -> bool {
    // Missing exit codes (e.g. Unix signal termination) and signal-style exit codes are ambiguous.
    if exit_code.is_none_or(|code| !(0..128).contains(&code)) {
        return true;
    }
    let lower = reason.to_ascii_lowercase();
    [
        "exited with status signal",
        "terminated by signal",
        "killed by signal",
        "signal: ",
        "timed out",
        "connection reset",
        "connection closed",
        "broken pipe",
        "interrupted",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_valid_snapshot_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

struct ReconcileInput<'a> {
    shell: &'a ShellSnapshot,
    archived_threads: Option<&'a [ThreadShellRecord]>,
    require_archived: bool,
    projects_invalid_title: &'a [String],
    projects_error: Option<&'a str>,
    threads_error: Option<&'a str>,
    archived_error: Option<&'a str>,
}

/// Reconciles an accepted mutation strictly against a fresh [`ShellSnapshot`].
/// Never accepts or inspects CLI stdout/stderr.
pub fn reconcile_project_operation(
    op: &ProjectOperation,
    env_id: &str,
    env_kind: EnvironmentKind,
    fresh_snapshot: &ShellSnapshot,
) -> Result<ProjectReconciliation, LocalCliError> {
    reconcile_inner(
        op,
        env_id,
        env_kind,
        ReconcileInput {
            shell: fresh_snapshot,
            archived_threads: None,
            require_archived: false,
            projects_invalid_title: &[],
            projects_error: None,
            threads_error: None,
            archived_error: None,
        },
    )
}

/// Reconciles an accepted mutation against a fresh [`ReconcileShellSnapshot`] with targeted
/// strictness: rename rejects missing/null/invalid target titles; remove requires valid
/// `projects`, `threads`, and `archivedThreads` with zero remaining target threads.
pub fn reconcile_project_snapshot(
    op: &ProjectOperation,
    env_id: &str,
    env_kind: EnvironmentKind,
    fresh: &ReconcileShellSnapshot,
) -> Result<ProjectReconciliation, LocalCliError> {
    reconcile_inner(
        op,
        env_id,
        env_kind,
        ReconcileInput {
            shell: &fresh.shell,
            archived_threads: fresh.archived_threads.as_deref(),
            require_archived: true,
            projects_invalid_title: &fresh.projects_invalid_title,
            projects_error: fresh.projects_error.as_deref(),
            threads_error: fresh.threads_error.as_deref(),
            archived_error: fresh.archived_error.as_deref(),
        },
    )
}

fn validate_threads_absent(
    threads: &[ThreadShellRecord],
    target_id: &str,
    label: &str,
) -> Result<(), LocalCliError> {
    for t in threads {
        if !is_valid_snapshot_id(&t.meta.thread_id) || !is_valid_snapshot_id(&t.meta.project_id) {
            return Err(LocalCliError::Unconfirmed {
                reason: format!(
                    "Removal of project `{}` could not be confirmed: fresh snapshot contains a malformed {label} record (do not auto-retry).",
                    sanitize_display(target_id)
                ),
            });
        }
        if t.meta.project_id == target_id {
            return Err(LocalCliError::Unconfirmed {
                reason: format!(
                    "Removal of project `{}` was accepted, but related {label} `{}` is still present in the fresh snapshot (do not auto-retry).",
                    sanitize_display(target_id),
                    sanitize_display(&t.meta.thread_id)
                ),
            });
        }
    }
    Ok(())
}

fn reconcile_inner(
    op: &ProjectOperation,
    env_id: &str,
    env_kind: EnvironmentKind,
    input: ReconcileInput<'_>,
) -> Result<ProjectReconciliation, LocalCliError> {
    ensure_local_allowed(env_id, env_kind)?;
    check_target_env_matches(op.target(), env_id)?;
    let unconfirmed = |reason: String| Err(LocalCliError::Unconfirmed { reason });

    match op {
        ProjectOperation::Rename(req) => {
            let pid = sanitize_display(&req.target.project_id);
            if let Some(err) = input.projects_error {
                return unconfirmed(format!(
                    "Rename of project `{pid}` could not be confirmed: {err} (do not auto-retry)."
                ));
            }
            if input
                .projects_invalid_title
                .iter()
                .any(|id| id == &req.target.project_id)
            {
                return unconfirmed(format!(
                    "Rename of project `{pid}` could not be confirmed: fresh snapshot has a missing or invalid title (do not auto-retry)."
                ));
            }
            let matches: Vec<&ProjectRecord> = input
                .shell
                .projects
                .iter()
                .filter(|p| p.id == req.target.project_id)
                .collect();
            let current = match matches.as_slice() {
                [] => {
                    return unconfirmed(format!(
                        "Rename of project `{pid}` was accepted, but it is missing from the fresh snapshot (do not auto-retry)."
                    ));
                }
                [only] => *only,
                _ => {
                    return unconfirmed(format!(
                        "Rename of project `{pid}` could not be confirmed: duplicate project id in fresh snapshot (do not auto-retry)."
                    ));
                }
            };
            if current.workspace_root != req.target.workspace_root {
                return unconfirmed(format!(
                    "Rename of project `{pid}` could not be confirmed: workspace root changed in fresh snapshot (do not auto-retry)."
                ));
            }
            if current.archived != req.target.archived {
                return unconfirmed(format!(
                    "Rename of project `{pid}` could not be confirmed: archived state changed in fresh snapshot (do not auto-retry)."
                ));
            }
            if current.title != req.new_title {
                return unconfirmed(format!(
                    "Rename of project `{pid}` was accepted, but fresh snapshot shows title `{}` instead of `{}` (do not auto-retry).",
                    sanitize_display(&current.title),
                    sanitize_display(&req.new_title)
                ));
            }
            Ok(ProjectReconciliation::Renamed {
                project_id: current.id.clone(),
                previous_title: req.target.title.clone(),
                title: current.title.clone(),
                workspace_root: current.workspace_root.clone(),
            })
        }
        ProjectOperation::Remove(req) => {
            let pid = sanitize_display(&req.target.project_id);
            if let Some(err) = input
                .projects_error
                .or(input.threads_error)
                .or(input.archived_error)
            {
                return unconfirmed(format!(
                    "Removal of project `{pid}` could not be confirmed: {err} (do not auto-retry)."
                ));
            }
            let mut seen_ids = BTreeSet::new();
            for p in &input.shell.projects {
                if !is_valid_snapshot_id(&p.id) || p.workspace_root.trim().is_empty() {
                    return unconfirmed(format!(
                        "Removal of project `{pid}` could not be confirmed: fresh snapshot contains a malformed project record (do not auto-retry)."
                    ));
                }
                if !seen_ids.insert(p.id.as_str()) {
                    return unconfirmed(format!(
                        "Removal of project `{pid}` could not be confirmed: duplicate project id `{}` in fresh snapshot (do not auto-retry).",
                        sanitize_display(&p.id)
                    ));
                }
                if p.id == req.target.project_id {
                    return unconfirmed(format!(
                        "Removal of project `{pid}` was accepted, but it is still present in the fresh snapshot (do not auto-retry)."
                    ));
                }
            }
            validate_threads_absent(&input.shell.threads, &req.target.project_id, "thread")?;
            match input.archived_threads {
                Some(archived) => {
                    validate_threads_absent(archived, &req.target.project_id, "archived thread")?
                }
                None if input.require_archived => {
                    return unconfirmed(format!(
                        "Removal of project `{pid}` could not be confirmed: fresh snapshot is missing `archivedThreads` (do not auto-retry)."
                    ));
                }
                None => {}
            }
            Ok(ProjectReconciliation::Removed {
                project_id: req.target.project_id.clone(),
                previous_title: req.target.title.clone(),
                workspace_root: req.target.workspace_root.clone(),
                forced: req.force,
            })
        }
    }
}

/// Performs a single fresh `fetch_shell` read and reconciles `op` without retrying.
pub fn reconcile_with_fetch_shell(
    op: &ProjectOperation,
    env_id: &str,
    env_kind: EnvironmentKind,
    fetch_shell: impl FnOnce() -> Result<ShellSnapshot, EnvironmentError>,
) -> Result<ProjectReconciliation, EnvironmentError> {
    ensure_local_allowed(env_id, env_kind).map_err(|err| err.to_environment_error())?;
    check_target_env_matches(op.target(), env_id).map_err(|err| err.to_environment_error())?;
    let snapshot = fetch_shell().map_err(|err| {
        EnvironmentError::Unconfirmed(format!(
            "Project mutation was accepted, but fresh shell reconciliation failed (do not auto-retry): {err}"
        ))
    })?;
    reconcile_project_operation(op, env_id, env_kind, &snapshot)
        .map_err(|err| err.to_environment_error())
}

/// Runs preflight validation, single-shot dispatch, and fresh `fetch_shell` reconciliation.
///
/// `dispatch_once` is `FnOnce` and returns `()` on acceptance so stdout can never be parsed
/// for authoritative state and automatic retries are prevented at compile time.
pub fn execute_project_operation(
    op: &ProjectOperation,
    env_id: &str,
    env_kind: EnvironmentKind,
    mut fetch_shell: impl FnMut() -> Result<ShellSnapshot, EnvironmentError>,
    dispatch_once: impl FnOnce(&[String]) -> Result<(), LocalCliError>,
) -> Result<ProjectReconciliation, EnvironmentError> {
    ensure_local_allowed(env_id, env_kind).map_err(|err| err.to_environment_error())?;
    check_target_env_matches(op.target(), env_id).map_err(|err| err.to_environment_error())?;
    op.validate().map_err(|err| err.to_environment_error())?;

    let preflight = fetch_shell()?;
    op.validate_against_snapshot(env_id, env_kind, &preflight)
        .map_err(|err| err.to_environment_error())?;
    let argv = op
        .args_for(env_id, env_kind)
        .map_err(|err| err.to_environment_error())?;

    if let Err(err) = dispatch_once(&argv) {
        return Err(classify_mutation_error(err).to_environment_error());
    }

    reconcile_with_fetch_shell(op, env_id, env_kind, fetch_shell)
}
