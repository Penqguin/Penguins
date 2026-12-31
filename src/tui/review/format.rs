//! Concise, deterministic outgoing message formatter for Thread review feedback (Phase 4).
//!
//! Formats comments grouped by relative path with originating Thread identity, requested action,
//! frozen snapshot identity, line ranges, only relevant excerpts, and stale-context warnings.

use super::diff_view::format_anchor_tag;
use crate::one_line;
use crate::review::{
    CommentAnchor, CommentAnchorSide, ReviewActionKind, ReviewComment, ReviewSnapshot,
};
use std::collections::{BTreeMap, BTreeSet};

const MAX_EXCERPT_LINES: usize = 6;
const MAX_EXCERPT_LINE_CHARS: usize = 160;

/// Returns a short display prefix for a snapshot ID (up to 12 characters).
pub(super) fn short_snapshot_id(snapshot_id: &str) -> &str {
    let end = snapshot_id.len().min(12);
    &snapshot_id[..end]
}

/// Returns a human-readable label for a [`ReviewActionKind`].
pub(super) fn action_label(action: ReviewActionKind) -> &'static str {
    match action {
        ReviewActionKind::SendFeedback => "Review feedback",
        ReviewActionKind::RequestChanges => "Request changes",
        ReviewActionKind::MarkReviewed => "Mark reviewed",
    }
}

/// Explains whether finishing with `action` advances the Thread-wide baseline.
pub(super) fn baseline_advancement_note(
    snapshot: &ReviewSnapshot,
    action: ReviewActionKind,
) -> String {
    let short_id = short_snapshot_id(&snapshot.snapshot_id);
    match action {
        ReviewActionKind::SendFeedback => {
            "Keeps review open · Thread-wide baseline unchanged".to_owned()
        }
        ReviewActionKind::RequestChanges | ReviewActionKind::MarkReviewed => {
            if snapshot.integrity.is_incomplete() || snapshot.files_truncated {
                "Finishes review · Incomplete snapshot — Thread-wide baseline NOT advanced"
                    .to_owned()
            } else if snapshot.comparison.is_full_review_eligible {
                if snapshot.comparison.is_automatic_fallback {
                    format!(
                        "Finishes review · Advances Thread-wide baseline to `{short_id}` (auto full fallback)"
                    )
                } else {
                    format!("Finishes review · Advances Thread-wide baseline to `{short_id}`")
                }
            } else {
                "Finishes review · Narrow scope — records separate completion; Thread-wide baseline NOT advanced"
                    .to_owned()
            }
        }
    }
}

/// Formats the exact outgoing message sent to the originating Thread for `SendFeedback` or
/// `RequestChanges`, grouping included comments by relative path.
pub(super) fn format_outgoing_message(
    snapshot: &ReviewSnapshot,
    action: ReviewActionKind,
    comments: &[ReviewComment],
    included_ids: &BTreeSet<String>,
    original_context_ids: &BTreeSet<String>,
) -> String {
    let mut out = String::new();
    let title = one_line(&snapshot.checkout.thread_title);
    let thread_id = one_line(&snapshot.checkout.thread_id);
    let short_snap = short_snapshot_id(&snapshot.snapshot_id);
    let baseline = one_line(&snapshot.comparison.baseline_label);
    let head_part = snapshot
        .comparison
        .head_oid
        .as_deref()
        .map(|o| format!(" @ {}", &o[..o.len().min(7)]))
        .unwrap_or_default();

    out.push_str(&format!(
        "{} — Thread: {} ({})\n",
        action_label(action),
        title,
        thread_id
    ));
    out.push_str(&format!("Snapshot: {short_snap} ({baseline}{head_part})\n"));

    if snapshot.integrity.is_incomplete() || snapshot.files_truncated {
        out.push_str("Note: Captured snapshot is incomplete.\n");
    }
    if snapshot.checkout.shared_worktree.is_some() {
        out.push_str(
            "Note: Shared worktree checkout; changes may belong to participating Threads.\n",
        );
    }

    let selected: Vec<&ReviewComment> = comments
        .iter()
        .filter(|c| included_ids.contains(&c.id))
        .collect();
    let stale_included = selected
        .iter()
        .filter(|c| c.stale || original_context_ids.contains(&c.id))
        .count();
    if stale_included > 0 {
        out.push_str(&format!(
            "Warning: Includes {stale_included} stale comment(s) sent with original context.\n"
        ));
    }

    if selected.is_empty() {
        out.push('\n');
        return out;
    }

    let mut grouped: BTreeMap<&str, Vec<&ReviewComment>> = BTreeMap::new();
    for comment in selected {
        grouped
            .entry(comment.path.as_str())
            .or_default()
            .push(comment);
    }

    for (path, mut group) in grouped {
        group.sort_by_key(|c| anchor_sort_key(&c.anchor));
        out.push('\n');
        out.push_str(&one_line(path));
        out.push('\n');
        for comment in group {
            let tag = format_anchor_tag(&comment.anchor);
            let stale_tag = if comment.stale || original_context_ids.contains(&comment.id) {
                let reason = comment
                    .stale_reason
                    .as_deref()
                    .map(one_line)
                    .unwrap_or_else(|| "target changed".into());
                format!(" [STALE — original context: {reason}]")
            } else {
                String::new()
            };
            let body = comment.body.trim();
            let mut body_lines = body.lines();
            let first = body_lines.next().unwrap_or_default();
            out.push_str(&format!("- {tag}{stale_tag}: {first}\n"));
            for cont in body_lines {
                out.push_str(&format!("  {cont}\n"));
            }
            let excerpt = bounded_excerpt(&comment.excerpt);
            for line in excerpt {
                out.push_str(&format!("  > {line}\n"));
            }
        }
    }

    out
}

fn anchor_sort_key(anchor: &CommentAnchor) -> (u8, usize, usize) {
    match anchor {
        CommentAnchor::File => (0, 0, 0),
        CommentAnchor::Line { side, line } => {
            let s = match side {
                CommentAnchorSide::Old => 1,
                CommentAnchorSide::New => 2,
            };
            (s, *line, *line)
        }
        CommentAnchor::Range {
            side,
            start_line,
            end_line,
        } => {
            let s = match side {
                CommentAnchorSide::Old => 1,
                CommentAnchorSide::New => 2,
            };
            (s, *start_line, *end_line)
        }
    }
}

fn bounded_excerpt(raw: &str) -> Vec<String> {
    let trimmed = raw.trim_matches('\n');
    if trimmed.trim().is_empty() {
        return Vec::new();
    }
    let all_lines: Vec<&str> = trimmed.lines().collect();
    let mut out: Vec<String> = all_lines
        .iter()
        .take(MAX_EXCERPT_LINES)
        .map(|line| {
            let cleaned = one_line(line);
            if cleaned.chars().count() > MAX_EXCERPT_LINE_CHARS {
                let mut truncated: String = cleaned.chars().take(MAX_EXCERPT_LINE_CHARS).collect();
                truncated.push('…');
                truncated
            } else {
                cleaned
            }
        })
        .collect();
    if all_lines.len() > MAX_EXCERPT_LINES {
        out.push(format!(
            "… ({} more line(s))",
            all_lines.len() - MAX_EXCERPT_LINES
        ));
    }
    out
}
