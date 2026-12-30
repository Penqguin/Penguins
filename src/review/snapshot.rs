//! Stable review snapshot capture, baseline resolution, and content-based comparisons.
//!
//! Preserves uncommitted and untracked file versions outside Git (zero Git writes),
//! detects concurrent changes during capture, explains skipped baselines, and distinguishes
//! automatic full-review fallback from explicitly narrowed scopes.

mod changes;

use super::baseline::select_baseline;
use super::checkout::{evaluate_turn_attributions, resolve_thread_checkout};
use super::git_ro::{
    CaptureBudgets, FileStatFingerprint, ReadOnlyGitContext, StatusSnapshot, WorkingFileOutcome,
};
use super::hash::sha256_hex;
use super::types::{
    ActiveComparison, CaptureIntegrity, CapturedContent, CapturedFileEntry, FileMode,
    FileVersionDigest, REVIEW_SCHEMA_VERSION, ResolvedThreadCheckout, ReviewError, ReviewScope,
    ReviewSnapshot, ReviewSnapshotRequest, SnapshotLimits, TurnAttributionState,
    TurnAttributionSummary,
};
use crate::env::ShellSnapshot;
use crate::protocol::{EnvironmentKind, ThreadSnapshotData};
use changes::build_file_changes;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Resolves the Thread's checkout through the trusted Environment/Shell view and captures a
/// frozen read-only [`ReviewSnapshot`].
pub fn capture_review_snapshot(
    env_id: &str,
    env_kind: EnvironmentKind,
    thread: &ThreadSnapshotData,
    shell: &ShellSnapshot,
    request: &ReviewSnapshotRequest,
) -> Result<ReviewSnapshot, ReviewError> {
    capture_review_snapshot_with_hook(env_id, env_kind, thread, shell, request, |_| {})
}

/// Same as [`capture_review_snapshot`], invoking `mid_capture_hook` between capture and
/// post-capture consistency verification (for deterministic concurrent-mutation tests).
pub fn capture_review_snapshot_with_hook<F>(
    env_id: &str,
    env_kind: EnvironmentKind,
    thread: &ThreadSnapshotData,
    shell: &ShellSnapshot,
    request: &ReviewSnapshotRequest,
    mid_capture_hook: F,
) -> Result<ReviewSnapshot, ReviewError>
where
    F: FnOnce(&Path),
{
    let limits = request.limits.clamped();
    let (checkout, ctx) = resolve_thread_checkout(env_id, env_kind, thread, shell, &limits)?;
    capture_on_resolved_checkout(&checkout, &ctx, thread, request, mid_capture_hook)
}

pub fn capture_on_resolved_checkout<F>(
    checkout: &ResolvedThreadCheckout,
    ctx: &ReadOnlyGitContext,
    thread: &ThreadSnapshotData,
    request: &ReviewSnapshotRequest,
    mid_capture_hook: F,
) -> Result<ReviewSnapshot, ReviewError>
where
    F: FnOnce(&Path),
{
    // Enforce server hard ceilings before processing overrides, budgets, or baselines.
    let limits = request.limits.clamped();
    let available_turns = evaluate_turn_attributions(checkout, thread);
    let turn_paths_hint = turn_filter_hint(&request.scope, &available_turns);

    let pre_index = ctx.read_index_fingerprint();
    let pre_status = ctx.read_status()?;
    let pre_head_oid = pre_status.head.head_oid.clone();

    let mut budgets = CaptureBudgets::from_limits(&limits);
    let wt = capture_working_tree_overrides(
        ctx,
        &pre_status,
        &limits,
        &mut budgets,
        turn_paths_hint.as_ref(),
    )?;

    mid_capture_hook(&ctx.checkout_path);

    let selected = select_baseline(ctx, checkout, &pre_status.head, request, &available_turns)?;
    let built = build_file_changes(
        ctx,
        pre_head_oid.as_deref(),
        &wt.overrides,
        &selected,
        &limits,
        &mut budgets,
    )?;

    let post_index = ctx.read_index_fingerprint();
    let post_status = ctx.read_status()?;
    let mut incomplete_reasons = wt.incomplete_reasons;
    incomplete_reasons.extend(built.incomplete_reasons);

    if pre_head_oid != post_status.head.head_oid {
        incomplete_reasons.push("HEAD commit changed during snapshot capture.".into());
    }
    if pre_index != post_index {
        incomplete_reasons.push("Git index changed during snapshot capture.".into());
    }
    if pre_status.raw_bytes != post_status.raw_bytes {
        incomplete_reasons
            .push("Working tree or staging status changed during snapshot capture.".into());
    }
    for (path, pre_stat) in &wt.stats {
        let post_stat = ctx.stat_working_file_checked(path)?;
        if &post_stat != pre_stat {
            incomplete_reasons.push(format!("File `{path}` changed during snapshot capture."));
        }
    }
    for (path, pre_oid) in &wt.submodule_oids {
        match ctx.verify_submodule_head(path)? {
            Ok(post_oid) if &post_oid != pre_oid => {
                incomplete_reasons.push(format!(
                    "Submodule `{path}` revision changed during snapshot capture."
                ));
            }
            Ok(_) => {}
            Err(reason) => incomplete_reasons.push(reason),
        }
    }

    let integrity = if incomplete_reasons.is_empty() {
        CaptureIntegrity::Complete
    } else {
        CaptureIntegrity::Incomplete {
            reasons: incomplete_reasons,
        }
    };

    let comparison = ActiveComparison {
        requested_scope: request.scope.clone(),
        baseline_source: selected.source,
        baseline_label: selected.label,
        base_ref: selected.base_ref,
        base_commit_oid: selected.base_commit_oid,
        baseline_snapshot_id: selected.baseline_snapshot_id,
        head_oid: pre_head_oid.clone(),
        head_branch: pre_status.head.head_branch.clone(),
        is_detached: pre_status.head.detached,
        is_automatic_fallback: selected.is_automatic_fallback,
        is_full_review_eligible: selected.is_full_review_eligible,
        skipped_baselines: selected.skipped_baselines,
    };

    let captured_at_ms = now_ms();
    let snapshot_id = generate_snapshot_id(&checkout.thread_id, captured_at_ms);

    Ok(ReviewSnapshot {
        schema_version: REVIEW_SCHEMA_VERSION,
        snapshot_id,
        captured_at_ms,
        checkout: checkout.clone(),
        comparison,
        head_oid: pre_head_oid,
        head_branch: pre_status.head.head_branch,
        working_tree_overrides: wt.overrides,
        files: built.files,
        total_stats: built.total_stats,
        files_truncated: built.files_truncated || wt.overrides_truncated,
        integrity,
        available_turns,
    })
}

fn turn_filter_hint(
    scope: &ReviewScope,
    available_turns: &[TurnAttributionSummary],
) -> Option<BTreeSet<String>> {
    let ReviewScope::Turn { run_id } = scope else {
        return None;
    };
    let summary = available_turns.iter().find(|t| &t.run_id == run_id)?;
    match &summary.state {
        TurnAttributionState::Reliable { paths, .. } => Some(paths.iter().cloned().collect()),
        TurnAttributionState::Unavailable { .. } => None,
    }
}

struct CapturedWorkingTree {
    overrides: BTreeMap<String, CapturedFileEntry>,
    stats: BTreeMap<String, FileStatFingerprint>,
    submodule_oids: BTreeMap<String, String>,
    incomplete_reasons: Vec<String>,
    overrides_truncated: bool,
}

fn capture_working_tree_overrides(
    ctx: &ReadOnlyGitContext,
    status: &StatusSnapshot,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
    turn_paths_hint: Option<&BTreeSet<String>>,
) -> Result<CapturedWorkingTree, ReviewError> {
    let mut overrides = BTreeMap::new();
    let mut stats = BTreeMap::new();
    let mut submodule_oids = BTreeMap::new();
    let mut incomplete_reasons = Vec::new();
    let mut overrides_truncated = false;
    let mut processed_entries = 0usize;

    let mut explicit_paths: BTreeSet<String> = BTreeSet::new();
    for entry in &status.entries {
        explicit_paths.insert(entry.path.clone());
    }

    for entry in &status.entries {
        if let Some(allowed) = turn_paths_hint
            && !allowed.contains(&entry.path)
            && entry
                .orig_path
                .as_deref()
                .is_none_or(|orig| !allowed.contains(orig))
        {
            continue;
        }
        if processed_entries >= limits.max_files {
            overrides_truncated = true;
            incomplete_reasons.push(format!(
                "Working tree capture reached max_files limit ({}); snapshot is incomplete.",
                limits.max_files
            ));
            break;
        }
        processed_entries += 1;

        if entry.untracked {
            let stat_before = ctx.stat_working_file_checked(&entry.path)?;
            stats.insert(entry.path.clone(), stat_before);
            match ctx.read_working_file_with_budgets(&entry.path, None, limits, budgets)? {
                WorkingFileOutcome::Captured {
                    digest,
                    content,
                    comparison_unavailable_reason,
                    ..
                } => {
                    if let Some(reason) = comparison_unavailable_reason {
                        incomplete_reasons.push(reason);
                    }
                    overrides.insert(
                        entry.path.clone(),
                        CapturedFileEntry {
                            path: entry.path.clone(),
                            exists: true,
                            version: Some(digest),
                            content,
                            from_untracked: true,
                            staged: false,
                            unstaged: true,
                        },
                    );
                }
                WorkingFileOutcome::Unavailable { reason, .. } => {
                    incomplete_reasons.push(reason);
                }
                WorkingFileOutcome::Missing | WorkingFileOutcome::Directory => {}
            }
            continue;
        }

        if let Some(orig) = entry.orig_path.as_deref()
            && !explicit_paths.contains(orig)
        {
            overrides
                .entry(orig.to_owned())
                .or_insert_with(|| CapturedFileEntry {
                    path: orig.to_owned(),
                    exists: false,
                    version: None,
                    content: None,
                    from_untracked: false,
                    staged: entry.x != '.',
                    unstaged: false,
                });
        }

        let staged = entry.x != '.' && entry.x != '?';
        let unstaged = entry.y != '.' && entry.y != '?';
        let deleted_in_wt = entry.y == 'D' || (entry.x == 'D' && entry.y == '.');
        let stat_before = ctx.stat_working_file_checked(&entry.path)?;
        stats.insert(entry.path.clone(), stat_before);

        if deleted_in_wt {
            overrides.insert(
                entry.path.clone(),
                CapturedFileEntry {
                    path: entry.path.clone(),
                    exists: false,
                    version: None,
                    content: None,
                    from_untracked: false,
                    staged,
                    unstaged,
                },
            );
            continue;
        }

        if entry.worktree_mode == Some(FileMode::Gitlink) {
            match ctx.verify_submodule_head(&entry.path)? {
                Ok(oid) => {
                    submodule_oids.insert(entry.path.clone(), oid.clone());
                    let digest = FileVersionDigest {
                        mode: FileMode::Gitlink,
                        byte_len: 0,
                        sha256: sha256_hex(oid.as_bytes()),
                        git_blob_oid: oid.clone(),
                        is_binary: false,
                    };
                    overrides.insert(
                        entry.path.clone(),
                        CapturedFileEntry {
                            path: entry.path.clone(),
                            exists: true,
                            version: Some(digest),
                            content: Some(CapturedContent::Gitlink { commit_oid: oid }),
                            from_untracked: false,
                            staged,
                            unstaged,
                        },
                    );
                }
                Err(reason) => {
                    incomplete_reasons.push(reason);
                }
            }
            continue;
        }

        match ctx.read_working_file_with_budgets(
            &entry.path,
            entry.worktree_mode,
            limits,
            budgets,
        )? {
            WorkingFileOutcome::Captured {
                digest,
                content,
                comparison_unavailable_reason,
                ..
            } => {
                if let Some(reason) = comparison_unavailable_reason {
                    incomplete_reasons.push(reason);
                }
                overrides.insert(
                    entry.path.clone(),
                    CapturedFileEntry {
                        path: entry.path.clone(),
                        exists: true,
                        version: Some(digest),
                        content,
                        from_untracked: false,
                        staged,
                        unstaged,
                    },
                );
            }
            WorkingFileOutcome::Missing => {
                overrides.insert(
                    entry.path.clone(),
                    CapturedFileEntry {
                        path: entry.path.clone(),
                        exists: false,
                        version: None,
                        content: None,
                        from_untracked: false,
                        staged,
                        unstaged,
                    },
                );
            }
            WorkingFileOutcome::Directory => {
                incomplete_reasons.push(format!(
                    "Expected file at `{}` is a directory; comparison unavailable.",
                    entry.path
                ));
            }
            WorkingFileOutcome::Unavailable { reason, .. } => {
                incomplete_reasons.push(reason);
            }
        }
    }

    Ok(CapturedWorkingTree {
        overrides,
        stats,
        submodule_oids,
        incomplete_reasons,
        overrides_truncated,
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn generate_snapshot_id(thread_id: &str, captured_at_ms: u64) -> String {
    let seq = NEXT_SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let raw = format!("{thread_id}:{captured_at_ms}:{}:{seq}", std::process::id());
    format!("rev-{}", &sha256_hex(raw.as_bytes())[..16])
}
