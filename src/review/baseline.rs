//! Baseline preference selection, reliability validation, and skipped-baseline explanations.

#[path = "prefs.rs"]
pub mod prefs;

use super::git_ro::{HeadState, ReadOnlyGitContext, resolve_safe_rel_path};
use super::types::{
    BaselineSource, CapturedFileEntry, REVIEW_SCHEMA_VERSION, ResolvedThreadCheckout, ReviewError,
    ReviewScope, ReviewSnapshotRequest, ReviewedBaseline, SkippedBaseline, TurnAttributionState,
    TurnAttributionSummary,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct SelectedBaseline {
    pub(super) source: BaselineSource,
    pub(super) label: String,
    pub(super) base_ref: Option<String>,
    pub(super) base_commit_oid: Option<String>,
    pub(super) baseline_snapshot_id: Option<String>,
    pub(super) previous_overrides: BTreeMap<String, CapturedFileEntry>,
    pub(super) is_automatic_fallback: bool,
    pub(super) is_full_review_eligible: bool,
    pub(super) skipped_baselines: Vec<SkippedBaseline>,
    pub(super) turn_filter_paths: Option<(String, BTreeSet<String>)>,
}

pub(super) fn select_baseline(
    ctx: &ReadOnlyGitContext,
    checkout: &ResolvedThreadCheckout,
    head: &HeadState,
    request: &ReviewSnapshotRequest,
    available_turns: &[TurnAttributionSummary],
) -> Result<SelectedBaseline, ReviewError> {
    let mut skipped = Vec::new();
    let configured_ref = resolve_configured_base_ref(ctx, checkout, head, request, &mut skipped);

    match &request.scope {
        ReviewScope::SinceReview => {
            let prev = request.previous_reviewed.as_ref().ok_or_else(|| {
                ReviewError::BaselineUnavailable(
                    "No previous Reviewed snapshot exists for this Thread.".into(),
                )
            })?;
            match validate_reviewed_baseline(ctx, checkout, head, prev)? {
                Ok(selected) => Ok(selected),
                Err(reason) => Err(ReviewError::BaselineUnavailable(reason)),
            }
        }
        ReviewScope::Branch { base_ref } => {
            let explicit_ref = base_ref
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(ref_name) = explicit_ref {
                let selected = resolve_branch_baseline(
                    ctx,
                    head,
                    &ref_name,
                    BaselineSource::ConfiguredBase,
                    skipped,
                )?
                .map_err(ReviewError::BaselineUnavailable)?;
                if prefs::default_prefs_path().is_some() {
                    prefs::save_manual_base(&checkout.worktree, &ref_name)?;
                }
                return Ok(selected);
            }
            if let Some(ref_name) = configured_ref {
                match resolve_branch_baseline(
                    ctx,
                    head,
                    &ref_name,
                    BaselineSource::ConfiguredBase,
                    skipped.clone(),
                )? {
                    Ok(selected) => return Ok(selected),
                    Err(reason) => skipped.push(SkippedBaseline {
                        source: BaselineSource::ConfiguredBase,
                        label: format!("Configured base `{ref_name}`"),
                        reason,
                    }),
                }
            }
            if let Some(selected) = try_branch_divergence(ctx, head, &mut skipped)? {
                return Ok(selected);
            }
            Err(ReviewError::BaselineUnavailable(format!(
                "No usable base branch or divergence point found{}.",
                head.head_branch
                    .as_deref()
                    .map(|b| format!(" for `{b}`"))
                    .unwrap_or_default()
            )))
        }
        ReviewScope::Uncommitted => Ok(SelectedBaseline {
            source: BaselineSource::HeadUncommitted,
            label: head_uncommitted_label(head, false),
            base_ref: head.head_branch.clone(),
            base_commit_oid: head.head_oid.clone(),
            baseline_snapshot_id: None,
            previous_overrides: BTreeMap::new(),
            is_automatic_fallback: false,
            is_full_review_eligible: false,
            skipped_baselines: skipped,
            turn_filter_paths: None,
        }),
        ReviewScope::Turn { run_id } => {
            if let Some(shared) = &checkout.shared_worktree {
                return Err(ReviewError::AttributionUnavailable(format!(
                    "Turn scope `{run_id}` is unavailable on shared worktree `{}`.",
                    shared.checkout_path.display()
                )));
            }
            let summary = available_turns
                .iter()
                .find(|t| &t.run_id == run_id)
                .ok_or_else(|| {
                    ReviewError::AttributionUnavailable(format!(
                        "Turn `{run_id}` has no recorded activity in Thread `{}`.",
                        checkout.thread_id
                    ))
                })?;
            match &summary.state {
                TurnAttributionState::Unavailable { reason } => {
                    Err(ReviewError::AttributionUnavailable(reason.clone()))
                }
                TurnAttributionState::Reliable { .. } => Err(ReviewError::AttributionUnavailable(
                    "Turn scope is disabled: exact before/after file-version evidence is required; paths alone cannot isolate Turn changes."
                        .into(),
                )),
            }
        }
        ReviewScope::Auto => {
            select_auto_full_baseline(ctx, checkout, head, request, configured_ref, skipped)
        }
    }
}

fn select_auto_full_baseline(
    ctx: &ReadOnlyGitContext,
    checkout: &ResolvedThreadCheckout,
    head: &HeadState,
    request: &ReviewSnapshotRequest,
    configured_ref: Option<String>,
    pre_skipped: Vec<SkippedBaseline>,
) -> Result<SelectedBaseline, ReviewError> {
    let mut skipped = Vec::new();

    // Tier 1: previous Reviewed snapshot
    match request.previous_reviewed.as_ref() {
        None => skipped.push(SkippedBaseline {
            source: BaselineSource::ReviewedSnapshot,
            label: "Previous Reviewed snapshot".into(),
            reason: "No previous Reviewed snapshot exists for this Thread.".into(),
        }),
        Some(prev) => match validate_reviewed_baseline(ctx, checkout, head, prev)? {
            Ok(mut selected) => {
                selected.skipped_baselines = skipped;
                return Ok(selected);
            }
            Err(reason) => skipped.push(SkippedBaseline {
                source: BaselineSource::ReviewedSnapshot,
                label: format!("Reviewed snapshot {}", short_id(&prev.snapshot_id)),
                reason,
            }),
        },
    }

    skipped.extend(pre_skipped);

    // Tier 2: configured or remembered per-worktree base
    match configured_ref {
        None => {
            if !skipped
                .iter()
                .any(|s| s.source == BaselineSource::ConfiguredBase)
            {
                skipped.push(SkippedBaseline {
                    source: BaselineSource::ConfiguredBase,
                    label: "Configured base".into(),
                    reason: "No configured or remembered base branch/commit for this worktree."
                        .into(),
                });
            }
        }
        Some(ref_name) => {
            match resolve_branch_baseline(
                ctx,
                head,
                &ref_name,
                BaselineSource::ConfiguredBase,
                skipped.clone(),
            )? {
                Ok(selected) => return Ok(selected),
                Err(reason) => skipped.push(SkippedBaseline {
                    source: BaselineSource::ConfiguredBase,
                    label: format!("Configured base `{ref_name}`"),
                    reason,
                }),
            }
        }
    }

    // Tier 3: branch divergence
    if let Some(selected) = try_branch_divergence(ctx, head, &mut skipped)? {
        return Ok(selected);
    }

    // Tier 4: automatic full-review fallback to uncommitted changes alone
    Ok(SelectedBaseline {
        source: BaselineSource::UncommittedFallback,
        label: head_uncommitted_label(head, true),
        base_ref: head.head_branch.clone(),
        base_commit_oid: head.head_oid.clone(),
        baseline_snapshot_id: None,
        previous_overrides: BTreeMap::new(),
        is_automatic_fallback: true,
        is_full_review_eligible: true,
        skipped_baselines: skipped,
        turn_filter_paths: None,
    })
}

fn validate_reviewed_baseline(
    ctx: &ReadOnlyGitContext,
    checkout: &ResolvedThreadCheckout,
    head: &HeadState,
    prev: &ReviewedBaseline,
) -> Result<Result<SelectedBaseline, String>, ReviewError> {
    if prev.schema_version != REVIEW_SCHEMA_VERSION {
        return Ok(Err(format!(
            "Previous Reviewed snapshot schema version {} is unsupported (expected {REVIEW_SCHEMA_VERSION}).",
            prev.schema_version
        )));
    }
    if prev.snapshot_id.trim().is_empty() {
        return Ok(Err(
            "Previous Reviewed snapshot has an empty snapshot_id.".into()
        ));
    }
    if prev.env_id != checkout.env_id {
        return Ok(Err(format!(
            "Previous Reviewed snapshot belongs to Environment `{}`, expected `{}`.",
            prev.env_id, checkout.env_id
        )));
    }
    if prev.project_id != checkout.project_id {
        return Ok(Err(format!(
            "Previous Reviewed snapshot belongs to Project `{}`, expected `{}`.",
            prev.project_id, checkout.project_id
        )));
    }
    if prev.thread_id != checkout.thread_id {
        return Ok(Err(format!(
            "Previous Reviewed snapshot belongs to Thread `{}`, expected `{}`.",
            prev.thread_id, checkout.thread_id
        )));
    }
    if prev.worktree != checkout.worktree {
        return Ok(Err(
            "Previous Reviewed snapshot belongs to a different worktree.".into(),
        ));
    }
    if !prev.full_review_eligible
        || matches!(
            prev.baseline_source,
            BaselineSource::HeadUncommitted | BaselineSource::TurnScoped
        )
    {
        return Ok(Err(
            "Previous Reviewed snapshot is not full-review eligible and cannot serve as a Thread-wide baseline.".into(),
        ));
    }
    if prev.incomplete {
        return Ok(Err(
            "Previous Reviewed snapshot was incomplete (concurrent changes or truncated capture)."
                .into(),
        ));
    }
    for (path, entry) in &prev.file_overrides {
        if entry.path != *path || resolve_safe_rel_path(&checkout.checkout_path, path).is_none() {
            return Ok(Err(format!(
                "Previous Reviewed snapshot contains invalid file override path `{path}`."
            )));
        }
        if entry.exists && entry.version.is_none() {
            return Ok(Err(format!(
                "Previous Reviewed snapshot override `{path}` is missing its version digest."
            )));
        }
    }
    if let Some(prev_oid) = prev.head_oid.as_deref() {
        if !is_valid_oid_hex(prev_oid) {
            return Ok(Err(format!(
                "Previous Reviewed snapshot has invalid base commit ID `{prev_oid}`."
            )));
        }
        if !ctx.commit_exists(prev_oid)? {
            return Ok(Err(format!(
                "Base commit {} of previous Reviewed snapshot is missing from repository.",
                short_id(prev_oid)
            )));
        }
        let Some(cur_oid) = head.head_oid.as_deref() else {
            return Ok(Err("Repository HEAD is unborn.".into()));
        };
        if prev_oid != cur_oid && !ctx.is_ancestor(prev_oid, cur_oid)? {
            return Ok(Err(format!(
                "Base commit {} of previous Reviewed snapshot is no longer an ancestor of HEAD (branch rebased or switched).",
                short_id(prev_oid)
            )));
        }
    }

    Ok(Ok(SelectedBaseline {
        source: BaselineSource::ReviewedSnapshot,
        label: format!("Reviewed snapshot {}", short_id(&prev.snapshot_id)),
        base_ref: prev.head_branch.clone(),
        base_commit_oid: prev.head_oid.clone(),
        baseline_snapshot_id: Some(prev.snapshot_id.clone()),
        previous_overrides: prev.file_overrides.clone(),
        is_automatic_fallback: false,
        is_full_review_eligible: true,
        skipped_baselines: Vec::new(),
        turn_filter_paths: None,
    }))
}

fn is_valid_oid_hex(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_configured_base_ref(
    ctx: &ReadOnlyGitContext,
    checkout: &ResolvedThreadCheckout,
    head: &HeadState,
    request: &ReviewSnapshotRequest,
    skipped: &mut Vec<SkippedBaseline>,
) -> Option<String> {
    if let Some(manual) = request
        .remembered_base
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(manual.to_owned());
    }
    match prefs::load_manual_base(&checkout.worktree) {
        Ok(Some(saved)) => return Some(saved),
        Ok(None) => {}
        Err(err) => skipped.push(SkippedBaseline {
            source: BaselineSource::ConfiguredBase,
            label: "Remembered worktree base".into(),
            reason: err.to_string(),
        }),
    }
    if let Some(branch) = head.head_branch.as_deref()
        && let Some(val) = ctx.read_local_config(&format!("branch.{branch}.gh-merge-base"))
    {
        return Some(val);
    }
    ctx.read_local_config("penguins.base")
}

fn resolve_branch_baseline(
    ctx: &ReadOnlyGitContext,
    head: &HeadState,
    base_ref: &str,
    source: BaselineSource,
    skipped_baselines: Vec<SkippedBaseline>,
) -> Result<Result<SelectedBaseline, String>, ReviewError> {
    let Some(head_oid) = head.head_oid.as_deref() else {
        return Ok(Err("Repository has no commits yet (unborn HEAD).".into()));
    };
    let resolved_oid = match ctx.resolve_commit_oid(base_ref) {
        Ok(Some(oid)) => oid,
        Ok(None) => {
            return Ok(Err(format!(
                "Base `{base_ref}` could not be resolved to a commit."
            )));
        }
        Err(ReviewError::BaselineUnavailable(reason)) => return Ok(Err(reason)),
        Err(other) => return Err(other),
    };
    let Some(mb) = ctx.merge_base(&resolved_oid, head_oid)? else {
        return Ok(Err(format!(
            "Base `{base_ref}` shares no common history with HEAD."
        )));
    };
    let label = if mb == resolved_oid {
        format!("Base {base_ref} ({})", short_id(&mb))
    } else {
        format!("Base {base_ref} (merge-base {})", short_id(&mb))
    };
    Ok(Ok(SelectedBaseline {
        source,
        label,
        base_ref: Some(base_ref.to_owned()),
        base_commit_oid: Some(mb),
        baseline_snapshot_id: None,
        previous_overrides: BTreeMap::new(),
        is_automatic_fallback: false,
        is_full_review_eligible: true,
        skipped_baselines,
        turn_filter_paths: None,
    }))
}

fn try_branch_divergence(
    ctx: &ReadOnlyGitContext,
    head: &HeadState,
    skipped: &mut Vec<SkippedBaseline>,
) -> Result<Option<SelectedBaseline>, ReviewError> {
    let Some(head_oid) = head.head_oid.as_deref() else {
        skipped.push(SkippedBaseline {
            source: BaselineSource::BranchDivergence,
            label: "Branch divergence".into(),
            reason: "Repository has no commits yet (unborn HEAD).".into(),
        });
        return Ok(None);
    };

    let current_branch = head.head_branch.as_deref();
    let is_default_branch = matches!(current_branch, Some("main" | "master" | "trunk"));

    let mut candidates: Vec<String> = Vec::new();
    if is_default_branch {
        if let Some(up) = head.upstream.as_deref() {
            candidates.push(up.to_owned());
        }
    } else {
        if let Some(origin_head) = ctx.read_origin_head_branch() {
            let short = origin_head
                .strip_prefix("origin/")
                .unwrap_or(&origin_head)
                .to_owned();
            if Some(short.as_str()) != current_branch {
                candidates.push(short);
            }
            candidates.push(origin_head);
        }
        for name in [
            "main",
            "master",
            "trunk",
            "origin/main",
            "origin/master",
            "origin/trunk",
        ] {
            if Some(name) != current_branch && !candidates.iter().any(|c| c == name) {
                candidates.push(name.to_owned());
            }
        }
        if let Some(up) = head.upstream.as_deref() {
            let own_remote = current_branch.map(|b| format!("origin/{b}"));
            if Some(up) != own_remote.as_deref() && !candidates.iter().any(|c| c == up) {
                candidates.push(up.to_owned());
            }
        }
    }

    for cand in candidates {
        let Ok(Some(cand_oid)) = ctx.resolve_commit_oid(&cand) else {
            continue;
        };
        if let Some(mb) = ctx.merge_base(&cand_oid, head_oid)? {
            let label = if mb == cand_oid {
                format!("Branch divergence from {cand} ({})", short_id(&mb))
            } else {
                format!(
                    "Branch divergence from {cand} (merge-base {})",
                    short_id(&mb)
                )
            };
            return Ok(Some(SelectedBaseline {
                source: BaselineSource::BranchDivergence,
                label,
                base_ref: Some(cand),
                base_commit_oid: Some(mb),
                baseline_snapshot_id: None,
                previous_overrides: BTreeMap::new(),
                is_automatic_fallback: false,
                is_full_review_eligible: true,
                skipped_baselines: skipped.clone(),
                turn_filter_paths: None,
            }));
        }
    }

    let reason = match current_branch {
        Some(branch) if is_default_branch => {
            format!("On `{branch}` with no upstream tracking branch or base ref.")
        }
        Some(branch) => format!("No base branch or merge-base found for `{branch}`."),
        None => "Detached HEAD has no identifiable base branch.".into(),
    };
    skipped.push(SkippedBaseline {
        source: BaselineSource::BranchDivergence,
        label: "Branch divergence".into(),
        reason,
    });
    Ok(None)
}

fn head_uncommitted_label(head: &HeadState, auto_fallback: bool) -> String {
    let target = if head.unborn {
        "unborn repository".to_owned()
    } else if let Some(b) = head.head_branch.as_deref() {
        format!("HEAD on `{b}`")
    } else if let Some(oid) = head.head_oid.as_deref() {
        format!("HEAD {}", short_id(oid))
    } else {
        "HEAD".to_owned()
    };
    if auto_fallback {
        format!("Uncommitted changes on {target} (auto full-review fallback)")
    } else {
        format!("Uncommitted changes vs {target}")
    }
}

fn short_id(id: &str) -> &str {
    &id[..id.floor_char_boundary(7)]
}

#[test]
fn short_id_preserves_utf8_boundaries() {
    assert_eq!(short_id("123456éx"), "123456");
    assert_eq!(short_id("abcdefghi"), "abcdefg");
    assert_eq!(short_id("abc"), "abc");
}
