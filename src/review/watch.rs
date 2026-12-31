//! Lightweight read-only checkout change detection for frozen Review snapshots (ADR-0017).
//!
//! Runs strictly read-only Git status and bounded file checks outside the render path so users
//! are notified when newer edits arrive without mutating or blocking the frozen reading view.

use crate::review::git_ro::ReadOnlyGitContext;
use crate::review::types::{
    FileMode, FileVersionDigest, ReviewScope, ReviewSnapshot, SnapshotLimits,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Human-readable notification that newer edits exist on disk compared to a frozen snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewerChangesNotice {
    pub summary: String,
}

/// Lightweight metadata entry needed by background change probes (excludes diff hunks and inline blobs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchOverrideEntry {
    pub version: Option<FileVersionDigest>,
    pub from_untracked: bool,
    pub staged: bool,
    pub unstaged: bool,
    pub exists: bool,
}

/// Thin immutable probe target shared via `Arc` on the UI thread without cloning [`ReviewSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewWatchTarget {
    pub snapshot_id: String,
    pub checkout_path: PathBuf,
    pub head_oid: Option<String>,
    pub requested_scope: ReviewScope,
    pub working_tree_overrides: BTreeMap<String, WatchOverrideEntry>,
}

impl ReviewWatchTarget {
    /// Extracts the minimal probe metadata from `snapshot` once per capture/load.
    pub fn from_snapshot(snapshot: &ReviewSnapshot) -> Self {
        let working_tree_overrides = snapshot
            .working_tree_overrides
            .iter()
            .map(|(path, entry)| {
                (
                    path.clone(),
                    WatchOverrideEntry {
                        version: entry.version.clone(),
                        from_untracked: entry.from_untracked,
                        staged: entry.staged,
                        unstaged: entry.unstaged,
                        exists: entry.exists,
                    },
                )
            })
            .collect();
        Self {
            snapshot_id: snapshot.snapshot_id.clone(),
            checkout_path: snapshot.checkout.checkout_path.clone(),
            head_oid: snapshot.head_oid.clone(),
            requested_scope: snapshot.comparison.requested_scope.clone(),
            working_tree_overrides,
        }
    }
}

/// Inspects `snapshot.checkout.checkout_path` read-only and returns a [`NewerChangesNotice`]
/// if HEAD, staging, untracked files, or working-tree file contents have changed since capture.
pub fn detect_newer_changes(snapshot: &ReviewSnapshot) -> Option<NewerChangesNotice> {
    let target = ReviewWatchTarget::from_snapshot(snapshot);
    detect_newer_changes_for_target(&target)
}

/// Inspects `target.checkout_path` read-only without needing the full [`ReviewSnapshot`].
pub fn detect_newer_changes_for_target(target: &ReviewWatchTarget) -> Option<NewerChangesNotice> {
    let limits = SnapshotLimits::default();
    let ctx = ReadOnlyGitContext::open(&target.checkout_path, &limits).ok()?;
    let status = ctx.read_status().ok()?;

    if status.head.head_oid != target.head_oid {
        return Some(NewerChangesNotice {
            summary: "HEAD commit moved".into(),
        });
    }

    let mut status_by_path = BTreeMap::new();
    for entry in &status.entries {
        status_by_path.insert(entry.path.as_str(), entry);
    }

    let mut new_dirty = 0usize;
    let mut updated_dirty = 0usize;
    let mut cleared_dirty = 0usize;
    let mut budget = limits.max_total_inline_bytes;

    for (path, entry) in &status_by_path {
        if matches!(&target.requested_scope, ReviewScope::Turn { .. })
            && !target.working_tree_overrides.contains_key(*path)
        {
            continue;
        }
        let Some(captured) = target.working_tree_overrides.get(*path) else {
            new_dirty += 1;
            continue;
        };

        let staged = entry.x != '.' && entry.x != '?';
        let unstaged = entry.untracked || (entry.y != '.' && entry.y != '?');
        let deleted_in_wt = entry.y == 'D' || (entry.x == 'D' && entry.y == '.');

        if entry.untracked != captured.from_untracked
            || staged != captured.staged
            || unstaged != captured.unstaged
            || deleted_in_wt == captured.exists
        {
            updated_dirty += 1;
            continue;
        }

        if deleted_in_wt {
            continue;
        }

        if entry.worktree_mode == Some(FileMode::Gitlink) {
            if let Ok(Ok(oid)) = ctx.verify_submodule_head(path)
                && captured
                    .version
                    .as_ref()
                    .is_some_and(|v| v.git_blob_oid != oid)
            {
                updated_dirty += 1;
            }
            continue;
        }

        match ctx.read_working_file(path, entry.worktree_mode, &limits, &mut budget) {
            Ok(Some((digest, _, _))) => {
                let changed = match &captured.version {
                    Some(prev) => {
                        if !prev.sha256.is_empty() && !digest.sha256.is_empty() {
                            prev.sha256 != digest.sha256 || prev.mode != digest.mode
                        } else {
                            prev.byte_len != digest.byte_len || prev.mode != digest.mode
                        }
                    }
                    None => true,
                };
                if changed {
                    updated_dirty += 1;
                }
            }
            Ok(None) => {
                if captured.exists {
                    updated_dirty += 1;
                }
            }
            Err(_) => {}
        }
    }

    for path in target.working_tree_overrides.keys() {
        if !status_by_path.contains_key(path.as_str()) {
            cleared_dirty += 1;
        }
    }

    if new_dirty == 0 && updated_dirty == 0 && cleared_dirty == 0 {
        return None;
    }

    let mut parts = Vec::new();
    if updated_dirty > 0 {
        parts.push(format!("{updated_dirty} updated"));
    }
    if new_dirty > 0 {
        parts.push(format!("{new_dirty} new"));
    }
    if cleared_dirty > 0 {
        parts.push(format!("{cleared_dirty} reverted/staged"));
    }
    Some(NewerChangesNotice {
        summary: parts.join(", "),
    })
}
