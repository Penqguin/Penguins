//! Three-way merge and conflict/idempotency helpers for persistent Thread review state.

use crate::review::types::{
    FileVersionDigest, PendingReviewDelivery, PersistedReviewUiState, PersistedThreadReview,
    ReviewActionKind, ReviewComment, ReviewError, ReviewMergeBase, ReviewSnapshot,
};
use std::collections::{BTreeMap, BTreeSet};

/// Returns `true` when `snapshot_id` has already been finished by a completing action
/// (`RequestChanges` or `MarkReviewed`), preventing stale panes from re-opening or re-sending.
pub(super) fn snapshot_already_completed(
    record: &PersistedThreadReview,
    snapshot_id: &str,
) -> bool {
    record
        .reviewed_baseline
        .as_ref()
        .is_some_and(|b| b.snapshot_id == snapshot_id)
        || record
            .narrow_completions
            .iter()
            .any(|c| c.snapshot_id == snapshot_id)
        || record.history.iter().any(|entry| {
            entry.snapshot_id == snapshot_id
                && matches!(
                    entry.action,
                    Some(ReviewActionKind::RequestChanges | ReviewActionKind::MarkReviewed)
                )
        })
}

/// Validates under the per-identity store lock that `delivery` is not stale relative to completed
/// snapshots, concurrent comment edits/deletes, or prior `SendFeedback` deliveries on the same
/// snapshot.
pub(super) fn validate_pending_delivery_against_record(
    record: &PersistedThreadReview,
    snapshot: &ReviewSnapshot,
    delivery: &PendingReviewDelivery,
    submitted_comment_versions: &BTreeMap<String, ReviewComment>,
    base: Option<&ReviewMergeBase>,
) -> Result<(), ReviewError> {
    if snapshot_already_completed(record, &snapshot.snapshot_id) {
        return Err(ReviewError::Conflict(format!(
            "Review snapshot `{}` was already completed in another pane; refresh before sending.",
            snapshot.snapshot_id
        )));
    }
    if let Some(b) = base
        && record.revision != b.revision
        && record.active_snapshot_id.is_none()
    {
        return Err(ReviewError::Conflict(format!(
            "Review snapshot `{}` is no longer active; refresh before sending.",
            snapshot.snapshot_id
        )));
    }

    let record_by_id: BTreeMap<&str, &ReviewComment> = record
        .comments
        .iter()
        .map(|comment| (comment.id.as_str(), comment))
        .collect();
    let base_ids: BTreeSet<&str> = base
        .into_iter()
        .flat_map(|b| b.comments.iter().map(|c| c.id.as_str()))
        .collect();
    let snapshot_has_history = record
        .history
        .iter()
        .any(|entry| entry.snapshot_id == snapshot.snapshot_id);

    for id in &delivery.included_comment_ids {
        let Some(submitted) = submitted_comment_versions.get(id) else {
            return Err(ReviewError::Conflict(format!(
                "Included comment `{id}` is missing from the submitted review state; refresh before sending."
            )));
        };
        match record_by_id.get(id.as_str()) {
            Some(current) if *current != submitted => {
                return Err(ReviewError::Conflict(format!(
                    "Included comment `{id}` changed in another pane; refresh and reopen the preview before sending."
                )));
            }
            None if base_ids.contains(id.as_str()) || snapshot_has_history => {
                return Err(ReviewError::Conflict(format!(
                    "Included comment `{id}` was already delivered or deleted in another pane; refresh before sending."
                )));
            }
            Some(_) | None => {}
        }
    }

    if let Some(b) = base
        && record.revision != b.revision
        && delivery.included_comment_ids.is_empty()
        && record.history.iter().any(|entry| {
            entry.snapshot_id == snapshot.snapshot_id
                && entry.action == Some(ReviewActionKind::SendFeedback)
        })
    {
        return Err(ReviewError::Conflict(format!(
            "Feedback was already sent for snapshot `{}` in another pane; refresh before sending again.",
            snapshot.snapshot_id
        )));
    }

    Ok(())
}

/// Returns `true` when `incoming` is an identical retry of `existing` (ignoring retry wall-clock
/// timestamps while matching action, snapshot, message ID, payload, and included comments).
pub(super) fn is_identical_pending_delivery(
    existing: &PendingReviewDelivery,
    incoming: &PendingReviewDelivery,
) -> bool {
    existing.client_message_id == incoming.client_message_id
        && existing.action == incoming.action
        && existing.snapshot_id == incoming.snapshot_id
        && existing.payload_text == incoming.payload_text
        && existing.included_comment_ids == incoming.included_comment_ids
}

/// Three-way merges `comments` by `id` across `(base, current, desired)` so concurrent adds,
/// edits, and deletions on other panes are preserved rather than clobbered by stale snapshots.
pub(super) fn merge_comments(
    base: &[ReviewComment],
    current: &[ReviewComment],
    desired: &[ReviewComment],
) -> Result<Vec<ReviewComment>, String> {
    let base_map: BTreeMap<&str, &ReviewComment> =
        base.iter().map(|c| (c.id.as_str(), c)).collect();
    let current_map: BTreeMap<&str, &ReviewComment> =
        current.iter().map(|c| (c.id.as_str(), c)).collect();
    let desired_map: BTreeMap<&str, &ReviewComment> =
        desired.iter().map(|c| (c.id.as_str(), c)).collect();

    let mut merged = Vec::new();
    let mut seen = BTreeSet::new();

    for cur in current {
        let id = cur.id.as_str();
        seen.insert(id.to_owned());
        match (base_map.get(id), desired_map.get(id)) {
            (Some(b), None) => {
                // Honor a deletion only while the persisted comment still matches its base.
                // Any concurrent edit wins over a stale pane's delete.
                if *cur == **b {
                    continue;
                }
                return Err(format!(
                    "Comment `{id}` changed in another pane while this pane deleted it. Refresh and resolve the comment before saving."
                ));
            }
            (Some(b), Some(des)) => {
                if *des == *b {
                    merged.push(cur.clone());
                } else if *cur == **b {
                    merged.push((*des).clone());
                } else {
                    // Merge independent field changes and prefer the already-persisted value for
                    // fields both panes changed differently, so a stale pane cannot win a race.
                    merged.push(merge_comment_fields(b, cur, des)?);
                }
            }
            (None, Some(des)) => {
                if cur == *des {
                    merged.push(cur.clone());
                } else {
                    return Err(format!(
                        "Comment `{id}` was added differently in another pane. Refresh and resolve the conflict before saving."
                    ));
                }
            }
            (None, None) => {
                // Added concurrently on disk after `base`: preserve it.
                merged.push(cur.clone());
            }
        }
    }

    for des in desired {
        let id = des.id.as_str();
        if !seen.insert(id.to_owned()) {
            continue;
        }
        debug_assert!(!current_map.contains_key(id));
        match base_map.get(id) {
            None => {
                // Newly added by `desired`.
                merged.push(des.clone());
            }
            Some(b) => {
                // Deletion wins only while the stale pane's desired comment still matches base.
                if *des != **b {
                    return Err(format!(
                        "Comment `{id}` was deleted in another pane while this pane edited it. Refresh and resolve the comment before saving."
                    ));
                }
            }
        }
    }

    Ok(merged)
}

fn merge_comment_fields(
    base: &ReviewComment,
    current: &ReviewComment,
    desired: &ReviewComment,
) -> Result<ReviewComment, String> {
    let mut conflicted = false;
    fn choose<T: Clone + PartialEq>(
        base: &T,
        current: &T,
        desired: &T,
        conflicted: &mut bool,
    ) -> T {
        if desired == base || current == desired {
            current.clone()
        } else if current == base {
            desired.clone()
        } else {
            *conflicted = true;
            current.clone()
        }
    }

    let merged = ReviewComment {
        id: base.id.clone(),
        path: choose(&base.path, &current.path, &desired.path, &mut conflicted),
        anchor: choose(
            &base.anchor,
            &current.anchor,
            &desired.anchor,
            &mut conflicted,
        ),
        target_digest: choose(
            &base.target_digest,
            &current.target_digest,
            &desired.target_digest,
            &mut conflicted,
        ),
        excerpt: choose(
            &base.excerpt,
            &current.excerpt,
            &desired.excerpt,
            &mut conflicted,
        ),
        body: choose(&base.body, &current.body, &desired.body, &mut conflicted),
        stale: choose(&base.stale, &current.stale, &desired.stale, &mut conflicted),
        stale_reason: choose(
            &base.stale_reason,
            &current.stale_reason,
            &desired.stale_reason,
            &mut conflicted,
        ),
        created_at_ms: base.created_at_ms,
    };
    if conflicted {
        Err(format!(
            "Comment `{}` was edited differently in another pane. Refresh and resolve the conflict before saving.",
            base.id
        ))
    } else {
        Ok(merged)
    }
}

/// Preserves comments in `current` that were added concurrently (neither in `remaining` nor in
/// `included_ids` of the confirmed pending delivery) when no merge base was supplied.
pub(super) fn preserve_unincluded_comments(
    current: &[ReviewComment],
    remaining: &[ReviewComment],
    included_ids: &[String],
    submitted_versions: &BTreeMap<String, ReviewComment>,
) -> Vec<ReviewComment> {
    let included: BTreeSet<&str> = included_ids.iter().map(String::as_str).collect();
    let current_by_id: BTreeMap<&str, &ReviewComment> = current
        .iter()
        .map(|comment| (comment.id.as_str(), comment))
        .collect();
    let mut out: Vec<ReviewComment> = remaining
        .iter()
        .filter(|comment| {
            let id = comment.id.as_str();
            let delivered = included.contains(id) && submitted_versions.get(id) == Some(*comment);
            let deleted = submitted_versions.contains_key(id) && !current_by_id.contains_key(id);
            !(delivered || deleted)
        })
        .cloned()
        .collect();
    // The persisted version is authoritative for ids still present on disk. This prevents a
    // stale confirmation payload from replacing an edit made after submission.
    for cur in current {
        let id = cur.id.as_str();
        let unchanged_submitted = included.contains(id)
            && submitted_versions
                .get(id)
                .is_some_and(|submitted| submitted == cur);
        if let Some(existing) = out.iter_mut().find(|comment| comment.id == cur.id) {
            *existing = cur.clone();
        } else if !unchanged_submitted {
            out.push(cur.clone());
        }
    }
    out
}

/// Three-way merges `viewed_files` across `(base, current, desired)`.
pub(super) fn merge_viewed_files(
    base: &BTreeMap<String, FileVersionDigest>,
    current: &BTreeMap<String, FileVersionDigest>,
    desired: &BTreeMap<String, FileVersionDigest>,
) -> Result<BTreeMap<String, FileVersionDigest>, String> {
    let mut keys = BTreeSet::new();
    keys.extend(base.keys().cloned());
    keys.extend(current.keys().cloned());
    keys.extend(desired.keys().cloned());

    let mut out = BTreeMap::new();
    for path in keys {
        match (base.get(&path), current.get(&path), desired.get(&path)) {
            (None, Some(c), None) => {
                out.insert(path, c.clone());
            }
            (None, None, Some(d)) => {
                out.insert(path, d.clone());
            }
            (None, Some(_), Some(d)) => {
                // Concurrent panes independently added a viewed version; retain the persisted
                // one when they disagree rather than replacing it with a stale pane's value.
                let c = current.get(&path).expect("matched Some above");
                if c == d {
                    out.insert(path, d.clone());
                } else {
                    return Err(format!(
                        "Viewed version for `{path}` changed in another pane. Refresh before saving."
                    ));
                }
            }
            (Some(b), Some(c), Some(d)) => {
                if c != b && d != b && c != d {
                    return Err(format!(
                        "Viewed version for `{path}` changed differently in another pane. Refresh before saving."
                    ));
                } else if d == b {
                    out.insert(path, c.clone());
                } else {
                    out.insert(path, d.clone());
                }
            }
            (Some(b), None, Some(d)) => {
                if d != b {
                    return Err(format!(
                        "Viewed version for `{path}` was removed in another pane while this pane updated it. Refresh before saving."
                    ));
                }
            }
            (Some(b), Some(c), None) => {
                if c != b {
                    return Err(format!(
                        "Viewed version for `{path}` changed in another pane while this pane removed it. Refresh before saving."
                    ));
                }
            }
            (Some(_), None, None) | (None, None, None) => {}
        }
    }
    Ok(out)
}

/// Three-way merges UI cursor/scroll/collapse state so scrolling in one pane does not overwrite
/// concurrent file collapse changes or untouched fields from another pane.
pub(super) fn merge_ui_state(
    base: Option<&PersistedReviewUiState>,
    current: Option<&PersistedReviewUiState>,
    desired: &PersistedReviewUiState,
) -> PersistedReviewUiState {
    let Some(cur) = current else {
        return desired.clone();
    };
    let Some(b) = base else {
        return desired.clone();
    };
    if desired == b {
        return cur.clone();
    }

    let mut merged = cur.clone();
    if desired.scope != b.scope {
        merged.scope = desired.scope.clone();
    }
    if desired.remembered_base != b.remembered_base {
        merged.remembered_base = desired.remembered_base.clone();
    }
    if desired.fallback_turn_id != b.fallback_turn_id {
        merged.fallback_turn_id = desired.fallback_turn_id.clone();
    }
    if desired.selected_path != b.selected_path {
        merged.selected_path = desired.selected_path.clone();
    }
    if desired.selected_file_idx != b.selected_file_idx {
        merged.selected_file_idx = desired.selected_file_idx;
    }
    if desired.focus != b.focus {
        merged.focus = desired.focus;
    }
    if desired.nav_scroll != b.nav_scroll {
        merged.nav_scroll = desired.nav_scroll;
    }
    if desired.diff_scroll != b.diff_scroll {
        merged.diff_scroll = desired.diff_scroll;
    }
    if desired.diff_cursor != b.diff_cursor {
        merged.diff_cursor = desired.diff_cursor;
    }
    if desired.navigator_open != b.navigator_open {
        merged.navigator_open = desired.navigator_open;
    }
    merged.collapsed_files = merge_string_set(
        &b.collapsed_files,
        &cur.collapsed_files,
        &desired.collapsed_files,
    );
    if desired.scope != b.scope {
        merged.known_paths = desired.known_paths.clone();
    } else {
        merged
            .known_paths
            .extend(desired.known_paths.iter().cloned());
    }
    merged
}

fn merge_string_set(
    base: &BTreeSet<String>,
    current: &BTreeSet<String>,
    desired: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    keys.extend(base.iter().cloned());
    keys.extend(current.iter().cloned());
    keys.extend(desired.iter().cloned());

    let mut out = BTreeSet::new();
    for k in keys {
        match (
            base.contains(&k),
            current.contains(&k),
            desired.contains(&k),
        ) {
            (false, true, _) | (false, _, true) => {
                out.insert(k);
            }
            (true, true, true) => {
                out.insert(k);
            }
            _ => {}
        }
    }
    out
}
