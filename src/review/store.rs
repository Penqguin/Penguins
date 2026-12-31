//! Atomic, private outside-repository persistence for Thread review state (Phase 3 & Phase 4).
//!
//! Stores per-Thread review metadata (`threads/<key>.json`) and frozen unfinished snapshots
//! (`snapshots/<key>/<snapshot_id>.json`) outside Git repositories, keyed by
//! `(env_id, project_id, thread_id, worktree)`.
//!
//! # Guarantees
//! - **Atomic & private:** Writes `0600` temp files with `sync_all` + atomic rename inside
//!   `0700` directories, serialized per Thread identity key with advisory `.lock` files.
//! - **Serialized lifecycle:** Reads, snapshot publication, metadata updates, pending delivery,
//!   and pruning/orphan cleanup all serialize under the same per-identity lock without nesting.
//! - **Protected state:** Explicit cleanup and history bounding never discard unfinished
//!   snapshots, unresolved comments, pending deliveries, or the latest full Reviewed baseline.
//! - **Concurrent merge:** Versioned save/action paths perform three-way merges across
//!   comments, viewed progress, and UI state so parallel panes do not clobber each other.

mod cleanup;
mod files;
mod merge;
pub use cleanup::{cleanup_all_review_history_at, cleanup_thread_review_at};
use files::*;

use crate::review::baseline::prefs::worktree_storage_key;
use crate::review::fs_util::{
    ensure_outside_git_dir, ensure_private_dir, validate_worktree_identity, with_file_lock,
    write_private_atomic_bytes,
};
use crate::review::hash::sha256_hex;
use crate::review::reattach::sync_viewed_files_with_snapshot;
use crate::review::types::{
    FileVersionDigest, LoadedThreadReview, NarrowCompletionRecord, PendingReviewDelivery,
    PersistedReviewUiState, PersistedThreadReview, REVIEW_SCHEMA_VERSION, ReviewActionKind,
    ReviewCleanupOptions, ReviewCleanupReport, ReviewComment, ReviewError, ReviewMergeBase,
    ReviewSnapshot, ReviewSummary, WorktreeIdentity, WorktreeReviewPrefs,
};
use merge::{
    is_identical_pending_delivery, merge_comments, merge_ui_state, merge_viewed_files,
    preserve_unincluded_comments, snapshot_already_completed,
    validate_pending_delivery_against_record,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const REVIEW_STORE_DIR_ENV: &str = "PENGUINS_REVIEW_STATE_DIR";
pub const MAX_REVIEW_HISTORY: usize = 25;
pub const MAX_NARROW_COMPLETIONS: usize = 25;

/// Resolves the default outside-repo directory for persistent Thread review state.
pub fn default_review_store_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(REVIEW_STORE_DIR_ENV)
        && !explicit.trim().is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Ok(state_path) = std::env::var("PENGUINS_STATE_PATH")
        && !state_path.trim().is_empty()
    {
        return Some(PathBuf::from(state_path).with_file_name("review-state"));
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("penguins/review-state"));
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".local/state/penguins/review-state"))
}

/// Computes the deterministic storage key scoped to `(env_id, project_id, thread_id, worktree)`.
pub fn thread_review_storage_key(
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
) -> Result<String, ReviewError> {
    validate_identity(env_id, project_id, thread_id, worktree)?;
    let raw = format!(
        "{env_id}\0{project_id}\0{thread_id}\0{}",
        worktree_storage_key(worktree)
    );
    Ok(sha256_hex(raw.as_bytes()))
}

/// Loads persisted review state (and any protected unfinished snapshot) from `store_dir`
/// under the Thread identity lock so concurrent pruning cannot race with snapshot reads.
pub fn load_thread_review_at(
    store_dir: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
) -> Result<Option<LoadedThreadReview>, ReviewError> {
    let key = thread_review_storage_key(env_id, project_id, thread_id, worktree)?;
    ensure_outside_git_dir(store_dir, worktree)?;
    let record_path = thread_record_path(store_dir, &key);

    with_file_lock(&record_path, |locked_path| {
        if !locked_path.exists() {
            return Ok(None);
        }
        let Some(record) = read_record_file(locked_path, env_id, project_id, thread_id, worktree)?
        else {
            return Ok(None);
        };

        let target_snap_id = record
            .pending_delivery
            .as_ref()
            .map(|d| d.snapshot_id.as_str())
            .or(record.active_snapshot_id.as_deref());

        let (unfinished_snapshot, snapshot_recovery_warning) = match target_snap_id {
            Some(sid) => {
                match load_snapshot_file(
                    store_dir, &key, sid, env_id, project_id, thread_id, worktree,
                ) {
                    Ok(snap) => (Some(snap), None),
                    Err(err) => (
                        None,
                        Some(format!(
                            "Could not restore saved review snapshot `{sid}` ({err}); preserved comments and baseline."
                        )),
                    ),
                }
            }
            None => (None, None),
        };

        Ok(Some(LoadedThreadReview {
            record,
            unfinished_snapshot,
            snapshot_recovery_warning,
        }))
    })
}

/// Persists a newly captured or refreshed protected unfinished [`ReviewSnapshot`] alongside
/// UI state, viewed file versions, and unresolved comments.
pub fn save_unfinished_snapshot_at(
    store_dir: &Path,
    snapshot: &ReviewSnapshot,
    ui_state: PersistedReviewUiState,
    viewed_files: BTreeMap<String, FileVersionDigest>,
    comments: Vec<ReviewComment>,
) -> Result<PersistedThreadReview, ReviewError> {
    save_unfinished_snapshot_versioned_at(
        store_dir,
        snapshot,
        ui_state,
        viewed_files,
        comments,
        None,
    )
}

/// Versioned variant of [`save_unfinished_snapshot_at`] that performs a three-way merge against
/// `base` under lock whenever concurrent updates occurred since `base` was loaded.
pub fn save_unfinished_snapshot_versioned_at(
    store_dir: &Path,
    snapshot: &ReviewSnapshot,
    ui_state: PersistedReviewUiState,
    viewed_files: BTreeMap<String, FileVersionDigest>,
    comments: Vec<ReviewComment>,
    base: Option<&ReviewMergeBase>,
) -> Result<PersistedThreadReview, ReviewError> {
    let c = &snapshot.checkout;
    let key = thread_review_storage_key(&c.env_id, &c.project_id, &c.thread_id, &c.worktree)?;
    ensure_outside_git_dir(store_dir, &c.worktree)?;
    validate_snapshot_id(&snapshot.snapshot_id)?;

    let snap_path = snapshot_file_path(store_dir, &key, &snapshot.snapshot_id)?;
    let encoded_snap = serde_json::to_vec(snapshot)
        .map_err(|e| ReviewError::Io(format!("Failed serializing review snapshot: {e}")))?;
    let record_path = thread_record_path(store_dir, &key);

    with_file_lock(&record_path, |locked_path| {
        let mut record = read_or_init_record(
            locked_path,
            &c.env_id,
            &c.project_id,
            &c.thread_id,
            &c.worktree,
        )?;

        // Publish snapshot inside the identity lock before referencing it in metadata so
        // concurrent pruning cannot delete it mid-publication.
        write_private_atomic_bytes(&snap_path, &encoded_snap)?;

        let (merged_viewed, merged_comments, merged_ui) = match base {
            Some(b) if record.revision != b.revision => (
                merge_viewed_files(&b.viewed_files, &record.viewed_files, &viewed_files)
                    .map_err(ReviewError::Conflict)?,
                merge_comments(&b.comments, &record.comments, &comments)
                    .map_err(ReviewError::Conflict)?,
                merge_ui_state(b.ui_state.as_ref(), record.ui_state.as_ref(), &ui_state),
            ),
            _ => (viewed_files, comments, ui_state),
        };

        record.active_snapshot_id = Some(snapshot.snapshot_id.clone());
        record.viewed_files = merged_viewed;
        record.comments = merged_comments;
        let remembered_base = merged_ui.remembered_base.clone().or_else(|| {
            record
                .worktree_prefs
                .as_ref()
                .and_then(|p| p.remembered_base.clone())
        });
        record.worktree_prefs = Some(WorktreeReviewPrefs {
            worktree: c.worktree.clone(),
            remembered_base,
            preferred_scope: Some(merged_ui.scope.clone()),
        });
        record.ui_state = Some(merged_ui);
        record.revision = record.revision.saturating_add(1);
        write_record_atomic(locked_path, &record)?;
        let _ = prune_unreferenced_snapshots_for_key(store_dir, &key, &record);
        Ok(record)
    })
}

/// Atomically updates UI progress (cursor/scroll/navigator), viewed files, and comments under lock
/// without rewriting the heavy snapshot file or clobbering concurrent baseline completions.
#[allow(clippy::too_many_arguments)]
pub fn save_review_progress_at(
    store_dir: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
    expected_active_snapshot_id: Option<&str>,
    ui_state: PersistedReviewUiState,
    viewed_files: BTreeMap<String, FileVersionDigest>,
    comments: Vec<ReviewComment>,
) -> Result<Option<PersistedThreadReview>, ReviewError> {
    save_review_progress_versioned_at(
        store_dir,
        env_id,
        project_id,
        thread_id,
        worktree,
        expected_active_snapshot_id,
        ui_state,
        viewed_files,
        comments,
        None,
    )
}

/// Versioned variant of [`save_review_progress_at`] that performs a three-way merge against `base`
/// under lock so concurrent comment or viewed-file edits on other panes are preserved.
#[allow(clippy::too_many_arguments)]
pub fn save_review_progress_versioned_at(
    store_dir: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
    expected_active_snapshot_id: Option<&str>,
    ui_state: PersistedReviewUiState,
    viewed_files: BTreeMap<String, FileVersionDigest>,
    comments: Vec<ReviewComment>,
    base: Option<&ReviewMergeBase>,
) -> Result<Option<PersistedThreadReview>, ReviewError> {
    let key = thread_review_storage_key(env_id, project_id, thread_id, worktree)?;
    ensure_outside_git_dir(store_dir, worktree)?;
    let record_path = thread_record_path(store_dir, &key);

    with_file_lock(&record_path, |locked_path| {
        let mut record = read_or_init_record(locked_path, env_id, project_id, thread_id, worktree)?;
        if let Some(expected) = expected_active_snapshot_id
            && record.active_snapshot_id.as_deref() != Some(expected)
        {
            // A concurrent completion or refresh already moved past `expected`.
            return Ok(None);
        }

        let (merged_viewed, merged_comments, merged_ui) = match base {
            Some(b) if record.revision != b.revision => (
                merge_viewed_files(&b.viewed_files, &record.viewed_files, &viewed_files)
                    .map_err(ReviewError::Conflict)?,
                merge_comments(&b.comments, &record.comments, &comments)
                    .map_err(ReviewError::Conflict)?,
                merge_ui_state(b.ui_state.as_ref(), record.ui_state.as_ref(), &ui_state),
            ),
            _ => (viewed_files, comments, ui_state),
        };

        record.ui_state = Some(merged_ui);
        record.viewed_files = merged_viewed;
        record.comments = merged_comments;
        record.revision = record.revision.saturating_add(1);
        write_record_atomic(locked_path, &record)?;
        Ok(Some(record))
    })
}

/// Phase 4 API: Records an immediate review action (`SendFeedback`, `RequestChanges`, or
/// `MarkReviewed`) atomically against `snapshot`.
///
/// - Rejects when a [`PendingReviewDelivery`] is outstanding so immediate actions cannot clear
///   or bypass pending reconciliation.
/// - `SendFeedback` keeps the review open (`active_snapshot_id` preserved, baseline unchanged).
/// - `RequestChanges` / `MarkReviewed` finishes the review, advancing `reviewed_baseline` ONLY
///   for full, complete comparisons (`is_full_review_eligible && !incomplete && !files_truncated`),
///   or recording a separate [`NarrowCompletionRecord`] for narrower scopes.
pub fn record_review_action_at(
    store_dir: &Path,
    snapshot: &ReviewSnapshot,
    action: ReviewActionKind,
    remaining_comments: Vec<ReviewComment>,
    finished_at_ms: u64,
) -> Result<PersistedThreadReview, ReviewError> {
    record_review_action_versioned_at(
        store_dir,
        snapshot,
        action,
        remaining_comments,
        finished_at_ms,
        None,
    )
}

/// Versioned variant of [`record_review_action_at`] that three-way merges `remaining_comments`
/// against `base` under lock and rejects when a pending delivery is active.
pub fn record_review_action_versioned_at(
    store_dir: &Path,
    snapshot: &ReviewSnapshot,
    action: ReviewActionKind,
    remaining_comments: Vec<ReviewComment>,
    finished_at_ms: u64,
    base: Option<&ReviewMergeBase>,
) -> Result<PersistedThreadReview, ReviewError> {
    let c = &snapshot.checkout;
    let key = thread_review_storage_key(&c.env_id, &c.project_id, &c.thread_id, &c.worktree)?;
    ensure_outside_git_dir(store_dir, &c.worktree)?;
    let record_path = thread_record_path(store_dir, &key);

    with_file_lock(&record_path, |locked_path| {
        let mut record = read_or_init_record(
            locked_path,
            &c.env_id,
            &c.project_id,
            &c.thread_id,
            &c.worktree,
        )?;
        if let Some(pending) = &record.pending_delivery {
            return Err(ReviewError::Io(format!(
                "Cannot record immediate review action while pending delivery `{}` ({:?}) is awaiting confirmation.",
                pending.client_message_id, pending.action
            )));
        }
        if snapshot_already_completed(&record, &snapshot.snapshot_id) {
            return Err(ReviewError::Conflict(format!(
                "Review snapshot `{}` was already completed in another pane; refresh first.",
                snapshot.snapshot_id
            )));
        }
        let merged_comments = match base {
            Some(b) if record.revision != b.revision => {
                merge_comments(&b.comments, &record.comments, &remaining_comments)
                    .map_err(ReviewError::Conflict)?
            }
            _ => remaining_comments,
        };
        apply_review_action_to_record(
            &mut record,
            snapshot,
            action,
            merged_comments,
            finished_at_ms,
            false,
        );
        record.revision = record.revision.saturating_add(1);
        write_record_atomic(locked_path, &record)?;
        let _ = prune_unreferenced_snapshots_for_key(store_dir, &key, &record);
        Ok(record)
    })
}

/// Phase 4 API: Persists an uncertain/in-flight delivery so the inspected `snapshot` and
/// submitted comments remain protected across restarts until explicitly confirmed or cancelled.
///
/// Identical retries are idempotent and preserve comments; conflicting pending deliveries are
/// rejected under lock without mutating persisted state.
pub fn begin_pending_delivery_at(
    store_dir: &Path,
    snapshot: &ReviewSnapshot,
    delivery: PendingReviewDelivery,
    comments: Vec<ReviewComment>,
) -> Result<PersistedThreadReview, ReviewError> {
    begin_pending_delivery_versioned_at(store_dir, snapshot, delivery, comments, None)
}

/// Versioned variant of [`begin_pending_delivery_at`] that also three-way merges `comments`
/// against `base` on initial pending registration.
pub fn begin_pending_delivery_versioned_at(
    store_dir: &Path,
    snapshot: &ReviewSnapshot,
    delivery: PendingReviewDelivery,
    comments: Vec<ReviewComment>,
    base: Option<&ReviewMergeBase>,
) -> Result<PersistedThreadReview, ReviewError> {
    let c = &snapshot.checkout;
    let key = thread_review_storage_key(&c.env_id, &c.project_id, &c.thread_id, &c.worktree)?;
    ensure_outside_git_dir(store_dir, &c.worktree)?;
    validate_snapshot_id(&snapshot.snapshot_id)?;
    if delivery.snapshot_id != snapshot.snapshot_id {
        return Err(ReviewError::Io(
            "Pending delivery snapshot_id does not match the inspected snapshot.".into(),
        ));
    }
    if delivery.client_message_id.trim().is_empty() {
        return Err(ReviewError::Io(
            "Pending delivery requires a non-empty client_message_id.".into(),
        ));
    }

    let record_path = thread_record_path(store_dir, &key);
    let pending_comment_versions: BTreeMap<String, ReviewComment> = comments
        .iter()
        .map(|comment| (comment.id.clone(), comment.clone()))
        .collect();
    let mut submitted_comment_versions: BTreeMap<String, ReviewComment> = BTreeMap::new();
    for id in &delivery.included_comment_ids {
        let Some(comment) = pending_comment_versions.get(id) else {
            return Err(ReviewError::Conflict(format!(
                "Included comment `{id}` is missing from the submitted review state; refresh before sending."
            )));
        };
        submitted_comment_versions.insert(id.clone(), comment.clone());
    }

    with_file_lock(&record_path, |locked_path| {
        let mut record = read_or_init_record(
            locked_path,
            &c.env_id,
            &c.project_id,
            &c.thread_id,
            &c.worktree,
        )?;

        if let Some(existing) = &record.pending_delivery {
            if is_identical_pending_delivery(existing, &delivery)
                && delivery.included_comment_ids.iter().all(|id| {
                    record.pending_delivery_comment_versions.get(id)
                        == submitted_comment_versions.get(id)
                })
            {
                ensure_snapshot_file(
                    store_dir,
                    &key,
                    snapshot,
                    &c.env_id,
                    &c.project_id,
                    &c.thread_id,
                    &c.worktree,
                )?;
                return Ok(record);
            }
            return Err(ReviewError::Io(format!(
                "Conflicting pending review delivery: `{}` ({:?} on `{}`) is already in flight.",
                existing.client_message_id, existing.action, existing.snapshot_id
            )));
        }

        validate_pending_delivery_against_record(
            &record,
            snapshot,
            &delivery,
            &submitted_comment_versions,
            base,
        )?;

        ensure_snapshot_file(
            store_dir,
            &key,
            snapshot,
            &c.env_id,
            &c.project_id,
            &c.thread_id,
            &c.worktree,
        )?;

        let merged_comments = match base {
            Some(b) if record.revision != b.revision => {
                merge_comments(&b.comments, &record.comments, &comments)
                    .map_err(ReviewError::Conflict)?
            }
            _ => {
                let mut merged: BTreeMap<String, ReviewComment> = record
                    .comments
                    .iter()
                    .cloned()
                    .map(|comment| (comment.id.clone(), comment))
                    .collect();
                for comment in comments {
                    merged.entry(comment.id.clone()).or_insert(comment);
                }
                merged.into_values().collect()
            }
        };
        let replace_active_snapshot = match record.active_snapshot_id.as_deref() {
            None => true,
            Some(active_id) if active_id == snapshot.snapshot_id => false,
            Some(active_id) => load_snapshot_file(
                store_dir,
                &key,
                active_id,
                &c.env_id,
                &c.project_id,
                &c.thread_id,
                &c.worktree,
            )
            .is_ok_and(|active| active.captured_at_ms < snapshot.captured_at_ms),
        };
        if replace_active_snapshot {
            record.active_snapshot_id = Some(snapshot.snapshot_id.clone());
        }
        record.comments = merged_comments;
        record.pending_delivery_comment_versions = pending_comment_versions;
        record.pending_delivery = Some(delivery);
        record.revision = record.revision.saturating_add(1);
        write_record_atomic(locked_path, &record)?;
        Ok(record)
    })
}

/// Phase 4 API: Confirms a previously persisted [`PendingReviewDelivery`] after reconciliation,
/// clearing only the matching pending delivery, keeping `SendFeedback` reviews open, and
/// advancing the baseline only to the originally inspected snapshot.
#[allow(clippy::too_many_arguments)]
pub fn confirm_pending_delivery_at(
    store_dir: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
    client_message_id: &str,
    remaining_comments: Vec<ReviewComment>,
    finished_at_ms: u64,
) -> Result<PersistedThreadReview, ReviewError> {
    confirm_pending_delivery_versioned_at(
        store_dir,
        env_id,
        project_id,
        thread_id,
        worktree,
        client_message_id,
        remaining_comments,
        finished_at_ms,
        None,
    )
}

/// Versioned variant of [`confirm_pending_delivery_at`] that three-way merges
/// `remaining_comments` against `base` (or preserves un-included concurrent comments when `base`
/// is omitted) under lock.
#[allow(clippy::too_many_arguments)]
pub fn confirm_pending_delivery_versioned_at(
    store_dir: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
    client_message_id: &str,
    remaining_comments: Vec<ReviewComment>,
    finished_at_ms: u64,
    base: Option<&ReviewMergeBase>,
) -> Result<PersistedThreadReview, ReviewError> {
    let key = thread_review_storage_key(env_id, project_id, thread_id, worktree)?;
    ensure_outside_git_dir(store_dir, worktree)?;
    let record_path = thread_record_path(store_dir, &key);

    with_file_lock(&record_path, |locked_path| {
        let mut record = read_or_init_record(locked_path, env_id, project_id, thread_id, worktree)?;
        let Some(pending) = record.pending_delivery.clone() else {
            return Err(ReviewError::Io(
                "No pending review delivery exists to confirm.".into(),
            ));
        };
        if pending.client_message_id != client_message_id {
            return Err(ReviewError::Io(format!(
                "Pending delivery client_message_id mismatch (`{}` vs `{client_message_id}`).",
                pending.client_message_id
            )));
        }
        let snapshot = load_snapshot_file(
            store_dir,
            &key,
            &pending.snapshot_id,
            env_id,
            project_id,
            thread_id,
            worktree,
        )?;
        let mut confirmation_comments = remaining_comments;
        for current in &record.comments {
            if pending.included_comment_ids.contains(&current.id)
                && record
                    .pending_delivery_comment_versions
                    .get(&current.id)
                    .is_none_or(|submitted| submitted != current)
                && !confirmation_comments
                    .iter()
                    .any(|comment| comment.id == current.id)
            {
                confirmation_comments.push(current.clone());
            }
        }
        let merged_comments = match base {
            Some(b) if record.revision != b.revision => {
                merge_comments(&b.comments, &record.comments, &confirmation_comments)
                    .map_err(ReviewError::Conflict)?
            }
            Some(_) => confirmation_comments,
            None => preserve_unincluded_comments(
                &record.comments,
                &confirmation_comments,
                &pending.included_comment_ids,
                &record.pending_delivery_comment_versions,
            ),
        };
        apply_review_action_to_record(
            &mut record,
            &snapshot,
            pending.action,
            merged_comments,
            finished_at_ms,
            true,
        );
        record.revision = record.revision.saturating_add(1);
        write_record_atomic(locked_path, &record)?;
        let _ = prune_unreferenced_snapshots_for_key(store_dir, &key, &record);
        Ok(record)
    })
}

/// Phase 4 API: Clears a rejected or cancelled [`PendingReviewDelivery`] while keeping the
/// review open, snapshot frozen, and comments editable.
pub fn cancel_pending_delivery_at(
    store_dir: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
    client_message_id: &str,
) -> Result<PersistedThreadReview, ReviewError> {
    let key = thread_review_storage_key(env_id, project_id, thread_id, worktree)?;
    ensure_outside_git_dir(store_dir, worktree)?;
    let record_path = thread_record_path(store_dir, &key);

    with_file_lock(&record_path, |locked_path| {
        let mut record = read_or_init_record(locked_path, env_id, project_id, thread_id, worktree)?;
        let Some(pending) = &record.pending_delivery else {
            return Ok(record);
        };
        if pending.client_message_id != client_message_id {
            return Err(ReviewError::Io(format!(
                "Pending delivery client_message_id mismatch (`{}` vs `{client_message_id}`).",
                pending.client_message_id
            )));
        }
        record.pending_delivery = None;
        record.pending_delivery_comment_versions.clear();
        record.revision = record.revision.saturating_add(1);
        write_record_atomic(locked_path, &record)?;
        Ok(record)
    })
}

fn apply_review_action_to_record(
    record: &mut PersistedThreadReview,
    snapshot: &ReviewSnapshot,
    action: ReviewActionKind,
    remaining_comments: Vec<ReviewComment>,
    finished_at_ms: u64,
    clear_matching_pending: bool,
) {
    record.comments = remaining_comments;
    record.history.push(ReviewSummary {
        snapshot_id: snapshot.snapshot_id.clone(),
        captured_at_ms: snapshot.captured_at_ms,
        finished_at_ms: Some(finished_at_ms),
        action: Some(action),
        baseline_label: snapshot.comparison.baseline_label.clone(),
        file_count: snapshot.files.len(),
        comment_count: record.comments.len(),
    });
    if record.history.len() > MAX_REVIEW_HISTORY {
        let excess = record.history.len() - MAX_REVIEW_HISTORY;
        record.history.drain(0..excess);
    }

    if clear_matching_pending {
        record.pending_delivery = None;
        record.pending_delivery_comment_versions.clear();
    }

    match action {
        ReviewActionKind::SendFeedback => {
            // SendFeedback keeps the review open and leaves the Thread-wide baseline unchanged.
            if record.active_snapshot_id.is_none() {
                record.active_snapshot_id = Some(snapshot.snapshot_id.clone());
            }
        }
        ReviewActionKind::RequestChanges | ReviewActionKind::MarkReviewed => {
            let completing_active_snapshot =
                record.active_snapshot_id.as_deref() == Some(snapshot.snapshot_id.as_str());
            if completing_active_snapshot {
                record.active_snapshot_id = None;
                record.ui_state = None;
            }
            if snapshot.comparison.is_full_review_eligible
                && !snapshot.integrity.is_incomplete()
                && !snapshot.files_truncated
            {
                let should_advance = record.reviewed_baseline.as_ref().is_none_or(|cur| {
                    cur.snapshot_id == snapshot.snapshot_id
                        || cur.captured_at_ms <= snapshot.captured_at_ms
                });
                if should_advance {
                    record.reviewed_baseline = Some(snapshot.to_reviewed_baseline());
                    if completing_active_snapshot {
                        record.viewed_files.clear();
                    }
                }
            }
            if !snapshot.comparison.is_full_review_eligible {
                let mut viewed_files = record.viewed_files.clone();
                sync_viewed_files_with_snapshot(&mut viewed_files, snapshot);
                record.narrow_completions.push(NarrowCompletionRecord {
                    snapshot_id: snapshot.snapshot_id.clone(),
                    scope: snapshot.comparison.requested_scope.clone(),
                    baseline_source: snapshot.comparison.baseline_source,
                    baseline_label: snapshot.comparison.baseline_label.clone(),
                    head_oid: snapshot.head_oid.clone(),
                    action,
                    completed_at_ms: finished_at_ms,
                    file_count: snapshot.files.len(),
                    comment_count: record.comments.len(),
                    viewed_files,
                });
                if record.narrow_completions.len() > MAX_NARROW_COMPLETIONS {
                    let excess = record.narrow_completions.len() - MAX_NARROW_COMPLETIONS;
                    record.narrow_completions.drain(0..excess);
                }
            }
        }
    }
}

fn apply_cleanup_to_record(
    record: &mut PersistedThreadReview,
    options: ReviewCleanupOptions,
    report: &mut ReviewCleanupReport,
) {
    if record.history.len() > options.keep_recent_history {
        let drop_n = record.history.len() - options.keep_recent_history;
        record.history.drain(0..drop_n);
        report.removed_history_entries += drop_n;
    }
    if record.narrow_completions.len() > options.keep_recent_narrow_completions {
        let drop_n = record.narrow_completions.len() - options.keep_recent_narrow_completions;
        record.narrow_completions.drain(0..drop_n);
        report.removed_narrow_completions += drop_n;
    }
    if record.active_snapshot_id.is_some() {
        report.preserved_unfinished_snapshots += 1;
    }
    report.preserved_unresolved_comments += record.comments.len();
    if record.reviewed_baseline.is_some() {
        report.preserved_reviewed_baselines += 1;
    }
    if record.pending_delivery.is_some() {
        report.preserved_pending_deliveries += 1;
    }
}
