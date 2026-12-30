//! Hub-trusted Thread checkout resolution, shared-worktree detection, and Turn attribution.
//!
//! Enforces strict local-only review boundaries:
//! - Remote or non-local Environments fail closed with zero local fallback.
//! - Explicit `worktree_path` failures, inaccessible parent checkouts, unrelated Git repositories,
//!   branch mismatches, and conflicting shell metadata fail closed without substituting `project_root`.
//! - Shared worktrees surface a prominent warning, checkout path, participating Threads,
//!   and explicit attribution limits while disabling unreliable Turn scope.
//! - Turn scope requires exact before/after file-version evidence on an exclusive checkout;
//!   recorded paths, timing, or shell commands alone never suffice, so Turn scope is disabled
//!   unless exact before/after evidence exists.

use super::git_ro::ReadOnlyGitContext;
use super::types::{
    ParticipatingThread, ResolvedThreadCheckout, ReviewError, SharedWorktreeWarning,
    SnapshotLimits, TurnAttributionState, TurnAttributionSummary,
};
use crate::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use crate::protocol::{ActivityEntryKind, EnvironmentKind, ThreadMeta, ThreadSnapshotData};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Resolves the originating Thread's actual local Git checkout and inspects shared-worktree
/// participation across active Threads in `shell`.
pub fn resolve_thread_checkout(
    env_id: &str,
    env_kind: EnvironmentKind,
    thread: &ThreadSnapshotData,
    shell: &ShellSnapshot,
    limits: &SnapshotLimits,
) -> Result<(ResolvedThreadCheckout, ReadOnlyGitContext), ReviewError> {
    if env_kind != EnvironmentKind::Local || env_id != "local" {
        return Err(ReviewError::UnsupportedEnvironment(format!(
            "Local review is unavailable for Environment `{env_id}` (remote review is deferred; zero local fallback)."
        )));
    }
    if thread.meta.env_id != env_id {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Thread `{}` belongs to Environment `{}`, expected `{env_id}`.",
            thread.meta.thread_id, thread.meta.env_id
        )));
    }
    validate_thread_meta_internal(&thread.meta)?;

    let project = resolve_shell_project(env_id, &thread.meta.project_id, shell)?;
    validate_shell_thread_record(env_id, &thread.meta, shell)?;

    let canonical_project_root = resolve_project_root_path(project, &thread.project_root)?;
    let explicit_worktree = thread.meta.worktree_path.is_some();

    let checkout_candidate = if let Some(raw_wt) = thread.meta.worktree_path.as_deref() {
        // Never silently substitute `project_root` when an explicit worktree path is present.
        validate_raw_checkout_path(raw_wt, "Thread worktree_path")?
    } else {
        validate_ancestor_worktrees(env_id, &thread.meta, shell, &canonical_project_root)?;
        canonical_project_root.clone()
    };

    let ctx = ReadOnlyGitContext::open(&checkout_candidate, limits)?;
    verify_shared_git_common_dir(
        &ctx,
        &canonical_project_root,
        &thread.meta.project_id,
        limits,
    )?;
    verify_branch_matches(&ctx, &thread.meta, explicit_worktree)?;

    let shared_worktree = detect_shared_worktree(env_id, &thread.meta, &ctx.checkout_path, shell);

    let resolved = ResolvedThreadCheckout {
        env_id: env_id.to_owned(),
        thread_id: thread.meta.thread_id.clone(),
        thread_title: thread.meta.title.clone(),
        project_id: thread.meta.project_id.clone(),
        project_root: canonical_project_root,
        checkout_path: ctx.checkout_path.clone(),
        thread_branch: thread.meta.branch.clone(),
        explicit_worktree,
        worktree: ctx.worktree.clone(),
        shared_worktree,
    };

    Ok((resolved, ctx))
}

fn validate_thread_meta_internal(meta: &ThreadMeta) -> Result<(), ReviewError> {
    if meta.thread_id.trim().is_empty() || meta.project_id.trim().is_empty() {
        return Err(ReviewError::CheckoutUnavailable(
            "Thread metadata is missing `thread_id` or `project_id`.".into(),
        ));
    }
    if let (Some(p1), Some(p2)) = (
        meta.parent_thread_id.as_deref(),
        meta.lineage.parent_thread_id.as_deref(),
    ) && p1 != p2
    {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Conflicting parent metadata on Thread `{}` (`{p1}` vs `{p2}`).",
            meta.thread_id
        )));
    }
    if let Some(branch) = meta.branch.as_deref()
        && branch.trim().is_empty()
    {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Thread `{}` has empty branch metadata.",
            meta.thread_id
        )));
    }
    Ok(())
}

fn resolve_shell_project<'a>(
    env_id: &str,
    project_id: &str,
    shell: &'a ShellSnapshot,
) -> Result<&'a ProjectRecord, ReviewError> {
    let matches: Vec<&ProjectRecord> = shell
        .projects
        .iter()
        .filter(|p| p.id == project_id)
        .collect();
    let project = match matches.as_slice() {
        [] => {
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Project `{project_id}` is not registered in Environment `{env_id}`."
            )));
        }
        [only] => *only,
        _ => {
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Conflicting shell metadata: multiple Projects share id `{project_id}` in Environment `{env_id}`."
            )));
        }
    };
    if project.archived {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Project `{}` is archived; cannot inspect checkout.",
            project.id
        )));
    }
    Ok(project)
}

fn validate_shell_thread_record(
    env_id: &str,
    meta: &ThreadMeta,
    shell: &ShellSnapshot,
) -> Result<(), ReviewError> {
    let matches: Vec<&ThreadShellRecord> = shell
        .threads
        .iter()
        .filter(|t| t.meta.thread_id == meta.thread_id)
        .collect();
    if matches.len() > 1 {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Conflicting shell metadata: duplicate records for Thread `{}`.",
            meta.thread_id
        )));
    }
    let Some(record) = matches.first().copied() else {
        return Ok(());
    };
    if record.meta.env_id != env_id {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Conflicting shell metadata: Thread `{}` belongs to Environment `{}`, expected `{env_id}`.",
            meta.thread_id, record.meta.env_id
        )));
    }
    if record.meta.project_id != meta.project_id {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Conflicting shell metadata: Thread `{}` project_id `{}` disagrees with shell `{}`.",
            meta.thread_id, meta.project_id, record.meta.project_id
        )));
    }
    if record.meta.branch != meta.branch {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Conflicting shell metadata: Thread `{}` branch `{:?}` disagrees with shell `{:?}`.",
            meta.thread_id, meta.branch, record.meta.branch
        )));
    }
    if record.meta.effective_parent_id() != meta.effective_parent_id()
        || record.meta.lineage.root_thread_id != meta.lineage.root_thread_id
    {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Conflicting shell metadata: Thread `{}` parent/root lineage disagrees with shell.",
            meta.thread_id
        )));
    }
    match (
        meta.worktree_path.as_deref(),
        record.meta.worktree_path.as_deref(),
    ) {
        (Some(a), Some(b)) => {
            let ca = validate_raw_checkout_path(a, "Thread worktree_path")?;
            let cb = validate_raw_checkout_path(b, "Shell Thread worktree_path")?;
            if ca != cb {
                return Err(ReviewError::CheckoutUnavailable(format!(
                    "Conflicting shell metadata: Thread `{}` worktree_path `{}` disagrees with shell `{}`.",
                    meta.thread_id,
                    ca.display(),
                    cb.display()
                )));
            }
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Conflicting shell metadata: Thread `{}` worktree_path disagrees with shell record.",
                meta.thread_id
            )));
        }
        (None, None) => {}
    }
    Ok(())
}

fn validate_ancestor_worktrees(
    env_id: &str,
    meta: &ThreadMeta,
    shell: &ShellSnapshot,
    canonical_project_root: &Path,
) -> Result<(), ReviewError> {
    let mut pending = Vec::new();
    if let Some(parent_id) = meta.effective_parent_id() {
        pending.push((parent_id.to_owned(), true));
    }
    if let Some(root_id) = meta.lineage.root_thread_id.as_deref() {
        pending.push((root_id.to_owned(), false));
    }

    let mut visited = BTreeSet::new();
    visited.insert(meta.thread_id.clone());

    while let Some((ancestor_id, required)) = pending.pop() {
        if !visited.insert(ancestor_id.clone()) {
            continue;
        }
        let matches: Vec<&ThreadShellRecord> = shell
            .threads
            .iter()
            .filter(|t| t.meta.thread_id == ancestor_id)
            .collect();
        if matches.len() > 1 {
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Conflicting shell metadata: duplicate records for parent Thread `{ancestor_id}`."
            )));
        }
        let Some(ancestor) = matches.first().copied() else {
            if required {
                return Err(ReviewError::CheckoutUnavailable(format!(
                    "Parent Thread `{ancestor_id}` is inaccessible in shell metadata while Thread `{}` has no `worktree_path`; refusing to substitute Project root.",
                    meta.thread_id
                )));
            }
            continue;
        };
        if ancestor.meta.env_id != env_id || ancestor.meta.project_id != meta.project_id {
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Conflicting shell metadata: parent Thread `{ancestor_id}` belongs to `{}/{}` instead of `{env_id}/{}`.",
                ancestor.meta.env_id, ancestor.meta.project_id, meta.project_id
            )));
        }
        if let Some(parent_wt) = ancestor.meta.worktree_path.as_deref() {
            let parent_canon =
                validate_raw_checkout_path(parent_wt, "Parent Thread worktree_path")?;
            if parent_canon != canonical_project_root {
                return Err(ReviewError::CheckoutUnavailable(format!(
                    "Thread `{}` is missing `worktree_path` while parent `{ancestor_id}` uses `{}`; refusing to substitute Project root.",
                    meta.thread_id,
                    parent_canon.display()
                )));
            }
        }
        if let Some(gp) = ancestor.meta.effective_parent_id() {
            pending.push((gp.to_owned(), true));
        }
        if let Some(gr) = ancestor.meta.lineage.root_thread_id.as_deref() {
            pending.push((gr.to_owned(), false));
        }
    }
    Ok(())
}

fn verify_shared_git_common_dir(
    ctx: &ReadOnlyGitContext,
    canonical_project_root: &Path,
    project_id: &str,
    limits: &SnapshotLimits,
) -> Result<(), ReviewError> {
    if ctx.checkout_path == canonical_project_root {
        return Ok(());
    }
    let project_ctx = ReadOnlyGitContext::open(canonical_project_root, limits)?;
    if ctx.worktree.git_common_dir != project_ctx.worktree.git_common_dir {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Checkout `{}` (Git common dir `{}`) is unrelated to Project `{project_id}` repository `{}` (Git common dir `{}`); refusing unrelated checkout.",
            ctx.checkout_path.display(),
            ctx.worktree.git_common_dir.display(),
            canonical_project_root.display(),
            project_ctx.worktree.git_common_dir.display(),
        )));
    }
    Ok(())
}

fn verify_branch_matches(
    ctx: &ReadOnlyGitContext,
    meta: &ThreadMeta,
    explicit_worktree: bool,
) -> Result<(), ReviewError> {
    let Some(expected_branch) = meta.branch.as_deref() else {
        return Ok(());
    };
    let status = ctx.read_status()?;
    if status.head.head_branch.as_deref() == Some(expected_branch) {
        return Ok(());
    }
    if !explicit_worktree {
        let worktrees = ctx.list_worktrees()?;
        if let Some(other_wt) = worktrees.iter().find(|wt| {
            wt.branch.as_deref() == Some(expected_branch)
                && fs::canonicalize(&wt.path).ok().as_ref() != Some(&ctx.checkout_path)
        }) {
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Thread `{}` targets branch `{expected_branch}` checked out at `{}`, but `worktree_path` is unset; refusing to substitute Project root `{}`.",
                meta.thread_id,
                other_wt.path.display(),
                ctx.checkout_path.display()
            )));
        }
    }
    let actual_desc = if status.head.detached {
        "detached HEAD".to_owned()
    } else if let Some(actual) = status.head.head_branch.as_deref() {
        format!("branch `{actual}`")
    } else {
        "unborn/unknown HEAD".to_owned()
    };
    Err(ReviewError::CheckoutUnavailable(format!(
        "Thread `{}` expects branch `{expected_branch}`, but checkout `{}` is on {actual_desc}; refusing branch mismatch.",
        meta.thread_id,
        ctx.checkout_path.display()
    )))
}

fn resolve_project_root_path(
    project: &ProjectRecord,
    thread_project_root: &str,
) -> Result<PathBuf, ReviewError> {
    let proj_dir = validate_raw_checkout_path(&project.workspace_root, "Project workspace_root")?;
    if thread_project_root.is_empty() {
        return Ok(proj_dir);
    }
    let thread_dir = validate_raw_checkout_path(thread_project_root, "Thread project_root")?;
    if proj_dir != thread_dir {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Registered project root `{}` disagrees with Thread project_root `{}`; refusing ambiguous checkout.",
            proj_dir.display(),
            thread_dir.display()
        )));
    }
    Ok(proj_dir)
}

fn validate_raw_checkout_path(raw: &str, label: &str) -> Result<PathBuf, ReviewError> {
    if raw.trim().is_empty() || raw.chars().any(char::is_control) {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "Invalid {label}: empty or contains control characters."
        )));
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "{label} `{raw}` must be an absolute path."
        )));
    }
    let canonical = fs::canonicalize(path).map_err(|e| {
        ReviewError::CheckoutUnavailable(format!("{label} `{raw}` is inaccessible: {e}"))
    })?;
    if !canonical.is_dir() {
        return Err(ReviewError::CheckoutUnavailable(format!(
            "{label} `{}` is not a directory.",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn thread_checkout_for_shell_record(
    record: &ThreadShellRecord,
    projects: &[ProjectRecord],
) -> Option<PathBuf> {
    if let Some(raw_wt) = record.meta.worktree_path.as_deref() {
        return fs::canonicalize(raw_wt).ok();
    }
    let proj = projects.iter().find(|p| p.id == record.meta.project_id)?;
    fs::canonicalize(&proj.workspace_root).ok()
}

fn to_participating_thread(meta: &ThreadMeta) -> ParticipatingThread {
    ParticipatingThread {
        thread_id: meta.thread_id.clone(),
        title: meta.title.clone(),
        kind_label: meta.kind_label().to_owned(),
        status: meta.status.clone(),
        active_run_id: meta.active_run_id.clone(),
        branch: meta.branch.clone(),
        updated_at: meta.updated_at.clone(),
    }
}

fn detect_shared_worktree(
    env_id: &str,
    origin: &ThreadMeta,
    checkout_path: &Path,
    shell: &ShellSnapshot,
) -> Option<SharedWorktreeWarning> {
    let mut participants: BTreeMap<String, ParticipatingThread> = BTreeMap::new();
    participants.insert(origin.thread_id.clone(), to_participating_thread(origin));

    for record in &shell.threads {
        if record.meta.env_id != env_id || record.meta.thread_id == origin.thread_id {
            continue;
        }
        if let Some(path) = thread_checkout_for_shell_record(record, &shell.projects)
            && path == checkout_path
        {
            participants.insert(
                record.meta.thread_id.clone(),
                to_participating_thread(&record.meta),
            );
        }
    }

    if participants.len() <= 1 {
        return None;
    }

    let other_names: Vec<String> = participants
        .values()
        .filter(|p| p.thread_id != origin.thread_id)
        .map(|p| format!("{} ({})", p.title, p.thread_id))
        .collect();
    let count = participants.len();
    let warning = format!(
        "Shared worktree warning: {count} active Threads share `{}` (including {}). All changes in scope are shown; per-Thread and per-Turn authorship cannot be isolated.",
        checkout_path.display(),
        other_names.join(", ")
    );
    let attribution_limits = vec![
        "All uncommitted and branch changes in this shared checkout are shown together.".into(),
        "Git working-tree edits, staged files, and untracked files do not carry Thread identity."
            .into(),
        "Per-Turn review scope is disabled while multiple Threads share this worktree.".into(),
    ];

    Some(SharedWorktreeWarning {
        checkout_path: checkout_path.to_path_buf(),
        originating_thread_id: origin.thread_id.clone(),
        participating_threads: participants.into_values().collect(),
        warning,
        attribution_limits,
    })
}

/// Evaluates whether Turns in `thread` have reliable, non-invented file-change attribution.
///
/// Paths, command timing, or shared checkouts alone never establish per-Turn authorship without
/// exact before/after file-version evidence, so Phase 1 marks every Turn unavailable.
pub fn evaluate_turn_attributions(
    checkout: &ResolvedThreadCheckout,
    thread: &ThreadSnapshotData,
) -> Vec<TurnAttributionSummary> {
    let mut run_order: Vec<String> = Vec::new();
    let mut seen_runs: BTreeSet<String> = BTreeSet::new();
    for entry in &thread.activity {
        if !entry.run_id.trim().is_empty() && seen_runs.insert(entry.run_id.clone()) {
            run_order.push(entry.run_id.clone());
        }
    }
    for msg in &thread.messages {
        if let Some(run_id) = msg.run_id.as_deref()
            && !run_id.trim().is_empty()
            && seen_runs.insert(run_id.to_owned())
        {
            run_order.push(run_id.to_owned());
        }
    }

    if let Some(shared) = &checkout.shared_worktree {
        return run_order
            .into_iter()
            .map(|run_id| TurnAttributionSummary {
                status: run_status(&run_id, thread),
                run_id,
                state: TurnAttributionState::Unavailable {
                    reason: format!(
                        "Checkout `{}` is shared by {} Threads; a shared checkout or timing alone cannot establish Turn authorship.",
                        shared.checkout_path.display(),
                        shared.participating_threads.len()
                    ),
                },
            })
            .collect();
    }

    let mut runs_with_file_changes: BTreeSet<String> = BTreeSet::new();
    for entry in &thread.activity {
        if let ActivityEntryKind::FileChange { paths, .. } = &entry.kind
            && !paths.is_empty()
            && !matches!(
                entry.status.to_ascii_lowercase().as_str(),
                "failed" | "error" | "cancelled" | "rejected"
            )
        {
            runs_with_file_changes.insert(entry.run_id.clone());
        }
    }

    run_order
        .into_iter()
        .map(|run_id| {
            let status = run_status(&run_id, thread);
            let reason = if runs_with_file_changes.contains(&run_id) {
                "Turn scope is disabled: recorded FileChange paths alone cannot establish Turn authorship without exact before/after file-version evidence.".into()
            } else {
                "Turn scope is disabled: no exact before/after file-version evidence links edits to this Turn (timing, command runs, or paths alone cannot establish authorship).".into()
            };
            TurnAttributionSummary {
                run_id,
                status,
                state: TurnAttributionState::Unavailable { reason },
            }
        })
        .collect()
}

fn run_status(run_id: &str, thread: &ThreadSnapshotData) -> String {
    if thread.meta.active_run_id.as_deref() == Some(run_id) {
        return "running".into();
    }
    thread
        .activity
        .iter()
        .rev()
        .find(|a| a.run_id == run_id)
        .map(|a| a.status.clone())
        .unwrap_or_else(|| "unknown".into())
}
