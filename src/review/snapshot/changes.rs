//! Content-based file change assembly, rename pairing, and bounded diff generation.

use super::super::baseline::SelectedBaseline;
use super::super::diff::{collapse_hint_for_path, compute_unified_diff_bounded};
use super::super::git_ro::{
    CaptureBudgets, RawBlobData, ReadOnlyGitContext, TreeEntry, materialize_blob,
};
use super::super::types::{
    CapturedContent, CapturedFileEntry, DiffLineStats, FileChangeKind, FileMode, FileVersionDigest,
    ReviewError, ReviewFileChange, SnapshotLimits,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Debug)]
enum ResolvedFileState {
    Absent,
    Unavailable {
        reason: String,
    },
    Present {
        digest: FileVersionDigest,
        content: Option<CapturedContent>,
    },
}

#[derive(Clone)]
enum PlannedSide {
    Absent,
    Inline {
        digest: FileVersionDigest,
        content: Option<CapturedContent>,
    },
    TreeBlob {
        mode: FileMode,
        oid: String,
    },
}

impl PlannedSide {
    fn oid(&self) -> Option<&str> {
        match self {
            Self::Inline { digest, .. } if !digest.git_blob_oid.is_empty() => {
                Some(digest.git_blob_oid.as_str())
            }
            Self::TreeBlob { oid, .. } => Some(oid.as_str()),
            _ => None,
        }
    }

    fn sha256(&self) -> Option<&str> {
        match self {
            Self::Inline { digest, .. } if !digest.sha256.is_empty() => {
                Some(digest.sha256.as_str())
            }
            _ => None,
        }
    }

    fn known_byte_len(&self) -> Option<u64> {
        match self {
            Self::Inline { digest, .. } => Some(digest.byte_len),
            _ => None,
        }
    }

    fn tree_blob(&self) -> Option<(FileMode, &str)> {
        match self {
            Self::TreeBlob { mode, oid } => Some((*mode, oid.as_str())),
            _ => None,
        }
    }
}

struct PlannedChange {
    path: String,
    old_path: Option<String>,
    change_kind: FileChangeKind,
    before: PlannedSide,
    after: PlannedSide,
    needs_digest_verify: bool,
    untracked: bool,
    staged: bool,
    unstaged: bool,
    attributed_runs: Vec<String>,
}

struct PendingChange {
    path: String,
    change_kind: FileChangeKind,
    old_digest: Option<FileVersionDigest>,
    old_content: Option<CapturedContent>,
    new_digest: Option<FileVersionDigest>,
    new_content: Option<CapturedContent>,
    untracked: bool,
    staged: bool,
    unstaged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DigestComparison {
    Equal,
    Different,
    Unavailable,
}

pub(super) struct BuiltFileChanges {
    pub(super) files: Vec<ReviewFileChange>,
    pub(super) total_stats: DiffLineStats,
    pub(super) files_truncated: bool,
    pub(super) incomplete_reasons: Vec<String>,
}

pub(super) fn build_file_changes(
    ctx: &ReadOnlyGitContext,
    head_oid: Option<&str>,
    working_tree_overrides: &BTreeMap<String, CapturedFileEntry>,
    selected: &SelectedBaseline,
    limits: &SnapshotLimits,
    budgets: &mut CaptureBudgets,
) -> Result<BuiltFileChanges, ReviewError> {
    let base_oid = selected.base_commit_oid.as_deref();
    let mut candidate_paths: BTreeSet<String> = BTreeSet::new();
    for path in selected.previous_overrides.keys() {
        candidate_paths.insert(path.clone());
    }
    for path in working_tree_overrides.keys() {
        candidate_paths.insert(path.clone());
    }

    let mut base_tree: BTreeMap<String, TreeEntry> = BTreeMap::new();
    let mut head_tree: BTreeMap<String, TreeEntry> = BTreeMap::new();

    match (base_oid, head_oid) {
        (Some(b), Some(h)) if b != h => {
            let diff_raw = ctx.diff_trees_raw(b, h)?;
            let mut diff_paths = BTreeSet::new();
            for entry in diff_raw {
                diff_paths.insert(entry.path.clone());
                candidate_paths.insert(entry.path.clone());
                if let (Some(mode), Some(oid)) = (entry.old_mode, entry.old_oid) {
                    base_tree.insert(
                        entry.path.clone(),
                        TreeEntry {
                            path: entry.path.clone(),
                            mode,
                            oid,
                        },
                    );
                }
                if let (Some(mode), Some(oid)) = (entry.new_mode, entry.new_oid) {
                    head_tree.insert(
                        entry.path.clone(),
                        TreeEntry {
                            path: entry.path,
                            mode,
                            oid,
                        },
                    );
                }
            }
            let has_override_outside_diff = candidate_paths.iter().any(|p| !diff_paths.contains(p));
            if has_override_outside_diff {
                base_tree = ctx.list_tree_entries(b)?;
                head_tree = ctx.list_tree_entries(h)?;
            }
        }
        (None, Some(h)) => {
            let tree = ctx.list_tree_entries(h)?;
            for path in tree.keys() {
                candidate_paths.insert(path.clone());
            }
            head_tree = tree;
        }
        (Some(b), None) => {
            let tree = ctx.list_tree_entries(b)?;
            for path in tree.keys() {
                candidate_paths.insert(path.clone());
            }
            base_tree = tree;
        }
        (Some(same), Some(_)) => {
            if !candidate_paths.is_empty() {
                let tree = ctx.list_tree_entries(same)?;
                base_tree = tree.clone();
                head_tree = tree;
            }
        }
        (None, None) => {}
    }

    if let Some((_, turn_paths)) = &selected.turn_filter_paths {
        candidate_paths.retain(|p| turn_paths.contains(p));
    }

    let mut incomplete_reasons = Vec::new();
    let mut planned = Vec::new();

    for path in candidate_paths {
        let prev_ov = selected.previous_overrides.get(&path);
        let wt_ov = working_tree_overrides.get(&path);
        let base_te = base_tree.get(&path);
        let head_te = head_tree.get(&path);

        if can_skip_unchanged(prev_ov, wt_ov, base_te, head_te) {
            continue;
        }

        let before = match plan_side(&path, prev_ov, base_te) {
            Ok(side) => side,
            Err(reason) => {
                incomplete_reasons.push(reason);
                continue;
            }
        };
        let after = match plan_side(&path, wt_ov, head_te) {
            Ok(side) => side,
            Err(reason) => {
                incomplete_reasons.push(reason);
                continue;
            }
        };

        let (untracked, staged, unstaged) = match wt_ov {
            Some(e) => (e.from_untracked, e.staged, e.unstaged),
            None => (false, false, false),
        };
        let attributed_runs = selected
            .turn_filter_paths
            .as_ref()
            .map(|(run_id, _)| vec![run_id.clone()])
            .unwrap_or_default();

        let (change_kind, needs_digest_verify) = match (&before, &after) {
            (PlannedSide::Absent, PlannedSide::Absent) => continue,
            (PlannedSide::Absent, _) => (FileChangeKind::Added, false),
            (_, PlannedSide::Absent) => (FileChangeKind::Deleted, false),
            (
                PlannedSide::Inline { digest: old_d, .. },
                PlannedSide::Inline { digest: new_d, .. },
            ) => match compare_digests(old_d, new_d) {
                DigestComparison::Equal if old_d.mode == new_d.mode => continue,
                DigestComparison::Equal => (mode_change_kind(old_d.mode, new_d.mode), false),
                DigestComparison::Different => (FileChangeKind::Modified, false),
                DigestComparison::Unavailable => {
                    incomplete_reasons.push(format!(
                        "Comparison unavailable for `{path}` because stable digest could not be verified."
                    ));
                    (FileChangeKind::Modified, false)
                }
            },
            (
                PlannedSide::TreeBlob {
                    mode: old_m,
                    oid: old_o,
                },
                PlannedSide::TreeBlob {
                    mode: new_m,
                    oid: new_o,
                },
            ) => {
                if old_o == new_o {
                    (mode_change_kind(*old_m, *new_m), false)
                } else {
                    (FileChangeKind::Modified, false)
                }
            }
            (
                PlannedSide::Inline { digest, .. },
                PlannedSide::TreeBlob {
                    mode: tree_m,
                    oid: tree_o,
                },
            ) => classify_inline_vs_tree(digest, digest.mode, *tree_m, tree_o),
            (
                PlannedSide::TreeBlob {
                    mode: tree_m,
                    oid: tree_o,
                },
                PlannedSide::Inline { digest, .. },
            ) => classify_inline_vs_tree(digest, *tree_m, digest.mode, tree_o),
        };

        planned.push(PlannedChange {
            path,
            old_path: None,
            change_kind,
            before,
            after,
            needs_digest_verify,
            untracked,
            staged,
            unstaged,
            attributed_runs,
        });
    }

    let (mut paired, known_sizes) = pair_planned_renames(ctx, planned)?;
    let files_truncated = paired.len() > limits.max_files;
    if files_truncated {
        paired.truncate(limits.max_files);
        incomplete_reasons.push(format!(
            "File changes reached max_files limit ({}); snapshot is incomplete.",
            limits.max_files
        ));
    }

    let blob_requests = collect_planned_blobs(&paired);
    let raw_blobs = ctx.batch_read_blobs_with_sizes(
        &blob_requests,
        Some(&known_sizes),
        limits,
        limits.max_total_inline_bytes,
        budgets.remaining_preview_bytes,
    )?;

    let mut blob_inline_budget = limits.max_total_inline_bytes;
    let mut changes = Vec::with_capacity(paired.len());
    let mut total_stats = DiffLineStats::default();
    let mut diff_lines_budget = limits
        .max_diff_lines_per_file
        .saturating_mul(limits.max_files)
        .min(SnapshotLimits::HARD_MAX_TOTAL_DIFF_LINES);
    let mut diff_bytes_budget = SnapshotLimits::HARD_MAX_TOTAL_DIFF_BYTES;

    for mut item in paired {
        let (before_state, after_state) = if is_shared_identical_blob_pair(&item) {
            let old_mode = match &item.before {
                PlannedSide::TreeBlob { mode, .. } => *mode,
                _ => FileMode::Regular,
            };
            let after_state = resolve_planned_side(
                &item.path,
                item.after,
                &raw_blobs,
                limits,
                &mut blob_inline_budget,
                &mut budgets.remaining_preview_bytes,
            );
            let before_state = match &after_state {
                ResolvedFileState::Present { digest, content } => {
                    let mut old_digest = digest.clone();
                    old_digest.mode = old_mode;
                    ResolvedFileState::Present {
                        digest: old_digest,
                        content: content.clone(),
                    }
                }
                other => other.clone(),
            };
            (before_state, after_state)
        } else {
            let before_state = resolve_planned_side(
                &item.path,
                item.before,
                &raw_blobs,
                limits,
                &mut blob_inline_budget,
                &mut budgets.remaining_preview_bytes,
            );
            let after_state = resolve_planned_side(
                &item.path,
                item.after,
                &raw_blobs,
                limits,
                &mut blob_inline_budget,
                &mut budgets.remaining_preview_bytes,
            );
            (before_state, after_state)
        };

        let pending_item = match (before_state, after_state) {
            (ResolvedFileState::Unavailable { reason }, _)
            | (_, ResolvedFileState::Unavailable { reason }) => {
                incomplete_reasons.push(reason);
                continue;
            }
            (ResolvedFileState::Absent, ResolvedFileState::Present { digest, content }) => {
                PendingChange {
                    path: item.path,
                    change_kind: item.change_kind,
                    old_digest: None,
                    old_content: None,
                    new_digest: Some(digest),
                    new_content: content,
                    untracked: item.untracked,
                    staged: item.staged,
                    unstaged: item.unstaged,
                }
            }
            (ResolvedFileState::Present { digest, content }, ResolvedFileState::Absent) => {
                PendingChange {
                    path: item.path,
                    change_kind: item.change_kind,
                    old_digest: Some(digest),
                    old_content: content,
                    new_digest: None,
                    new_content: None,
                    untracked: item.untracked,
                    staged: item.staged,
                    unstaged: item.unstaged,
                }
            }
            (
                ResolvedFileState::Present {
                    digest: old_digest,
                    content: old_content,
                },
                ResolvedFileState::Present {
                    digest: new_digest,
                    content: new_content,
                },
            ) => {
                if item.needs_digest_verify {
                    match compare_digests(&old_digest, &new_digest) {
                        DigestComparison::Equal if old_digest.mode == new_digest.mode => continue,
                        DigestComparison::Equal => {
                            item.change_kind = mode_change_kind(old_digest.mode, new_digest.mode);
                        }
                        DigestComparison::Different => {}
                        DigestComparison::Unavailable => {
                            incomplete_reasons.push(format!(
                                "Comparison unavailable for `{}` because stable digest could not be verified.",
                                item.path
                            ));
                        }
                    }
                }
                PendingChange {
                    path: item.path,
                    change_kind: item.change_kind,
                    old_digest: Some(old_digest),
                    old_content,
                    new_digest: Some(new_digest),
                    new_content,
                    untracked: item.untracked,
                    staged: item.staged,
                    unstaged: item.unstaged,
                }
            }
            (ResolvedFileState::Absent, ResolvedFileState::Absent) => continue,
        };

        let (change, missing_content_reason) = finalize_file_change(
            pending_item,
            item.old_path,
            item.attributed_runs,
            limits,
            &mut diff_lines_budget,
            &mut diff_bytes_budget,
        );
        if let Some(reason) = missing_content_reason {
            incomplete_reasons.push(reason);
        }
        total_stats.added_lines += change.stats.added_lines;
        total_stats.removed_lines += change.stats.removed_lines;
        changes.push(change);
    }

    Ok(BuiltFileChanges {
        files: changes,
        total_stats,
        files_truncated,
        incomplete_reasons,
    })
}

fn mode_change_kind(old_mode: FileMode, new_mode: FileMode) -> FileChangeKind {
    if old_mode == FileMode::Symlink || new_mode == FileMode::Symlink {
        FileChangeKind::TypeChanged
    } else {
        FileChangeKind::ModeChanged
    }
}

fn classify_inline_vs_tree(
    digest: &FileVersionDigest,
    old_mode: FileMode,
    new_mode: FileMode,
    tree_oid: &str,
) -> (FileChangeKind, bool) {
    if digest.git_blob_oid.is_empty() {
        (FileChangeKind::Modified, true)
    } else if digest.git_blob_oid == tree_oid {
        (mode_change_kind(old_mode, new_mode), false)
    } else {
        (FileChangeKind::Modified, false)
    }
}

fn plan_side(
    path: &str,
    override_entry: Option<&CapturedFileEntry>,
    tree_entry: Option<&TreeEntry>,
) -> Result<PlannedSide, String> {
    if let Some(entry) = override_entry {
        if !entry.exists {
            return Ok(PlannedSide::Absent);
        }
        if let Some(digest) = entry.version.clone() {
            return Ok(PlannedSide::Inline {
                digest,
                content: entry.content.clone(),
            });
        }
        return Err(format!(
            "Override entry `{path}` is missing its version digest."
        ));
    }

    let Some(te) = tree_entry else {
        return Ok(PlannedSide::Absent);
    };
    if te.mode == FileMode::Gitlink {
        let digest = FileVersionDigest {
            mode: FileMode::Gitlink,
            byte_len: 0,
            sha256: super::super::hash::sha256_hex(te.oid.as_bytes()),
            git_blob_oid: te.oid.clone(),
            is_binary: false,
        };
        return Ok(PlannedSide::Inline {
            digest,
            content: Some(CapturedContent::Gitlink {
                commit_oid: te.oid.clone(),
            }),
        });
    }
    Ok(PlannedSide::TreeBlob {
        mode: te.mode,
        oid: te.oid.clone(),
    })
}

fn can_skip_unchanged(
    prev_ov: Option<&CapturedFileEntry>,
    wt_ov: Option<&CapturedFileEntry>,
    base_te: Option<&TreeEntry>,
    head_te: Option<&TreeEntry>,
) -> bool {
    match (prev_ov, wt_ov) {
        (None, None) => match (base_te, head_te) {
            (None, None) => true,
            (Some(b), Some(h)) => b.mode == h.mode && b.oid == h.oid,
            _ => false,
        },
        (Some(ov), None) => entry_matches_tree(ov, head_te),
        (None, Some(ov)) => entry_matches_tree(ov, base_te),
        (Some(_), Some(_)) => false,
    }
}

fn entry_matches_tree(entry: &CapturedFileEntry, tree: Option<&TreeEntry>) -> bool {
    match (entry.exists, entry.version.as_ref(), tree) {
        (false, _, None) => true,
        (true, Some(d), Some(te)) => {
            d.mode == te.mode && !d.git_blob_oid.is_empty() && d.git_blob_oid == te.oid
        }
        _ => false,
    }
}

fn is_shared_identical_blob_pair(item: &PlannedChange) -> bool {
    matches!(
        item.change_kind,
        FileChangeKind::Renamed | FileChangeKind::ModeChanged
    ) && matches!(
        (&item.before, &item.after),
        (
            PlannedSide::TreeBlob { mode: bm, oid: bo },
            PlannedSide::TreeBlob { mode: am, oid: ao }
        ) if bo == ao && (*bm == FileMode::Symlink) == (*am == FileMode::Symlink)
    )
}

fn collect_planned_blobs(planned: &[PlannedChange]) -> Vec<(FileMode, String)> {
    let mut needed = Vec::new();
    for item in planned {
        if is_shared_identical_blob_pair(item) {
            if let Some((mode, oid)) = item.after.tree_blob() {
                needed.push((mode, oid.to_owned()));
            }
            continue;
        }
        if let Some((mode, oid)) = item.before.tree_blob() {
            needed.push((mode, oid.to_owned()));
        }
        if let Some((mode, oid)) = item.after.tree_blob() {
            needed.push((mode, oid.to_owned()));
        }
    }
    needed
}

fn resolve_planned_side(
    path: &str,
    side: PlannedSide,
    raw_blobs: &BTreeMap<String, RawBlobData>,
    limits: &SnapshotLimits,
    blob_inline_budget: &mut usize,
    preview_budget: &mut usize,
) -> ResolvedFileState {
    match side {
        PlannedSide::Absent => ResolvedFileState::Absent,
        PlannedSide::Inline { digest, content } => ResolvedFileState::Present { digest, content },
        PlannedSide::TreeBlob { mode, oid } => {
            let Some(raw) = raw_blobs.get(&oid) else {
                return ResolvedFileState::Unavailable {
                    reason: format!("Blob `{oid}` for `{path}` was not returned by Git."),
                };
            };
            let mut budgets = CaptureBudgets {
                remaining_inline_bytes: *blob_inline_budget,
                remaining_preview_bytes: *preview_budget,
            };
            let (digest, content) = materialize_blob(mode, &oid, raw, limits, &mut budgets);
            *blob_inline_budget = budgets.remaining_inline_bytes;
            *preview_budget = budgets.remaining_preview_bytes;
            ResolvedFileState::Present { digest, content }
        }
    }
}

fn compare_digests(a: &FileVersionDigest, b: &FileVersionDigest) -> DigestComparison {
    if a.byte_len != b.byte_len || a.is_binary != b.is_binary {
        return DigestComparison::Different;
    }
    if !a.sha256.is_empty() && !b.sha256.is_empty() {
        return if a.sha256 == b.sha256 {
            DigestComparison::Equal
        } else {
            DigestComparison::Different
        };
    }
    if !a.git_blob_oid.is_empty() && !b.git_blob_oid.is_empty() {
        return if a.git_blob_oid == b.git_blob_oid {
            DigestComparison::Equal
        } else {
            DigestComparison::Different
        };
    }
    DigestComparison::Unavailable
}

fn pair_planned_renames(
    ctx: &ReadOnlyGitContext,
    pending: Vec<PlannedChange>,
) -> Result<(Vec<PlannedChange>, BTreeMap<String, u64>), ReviewError> {
    let mut deleted_by_oid: BTreeMap<String, VecDeque<usize>> = BTreeMap::new();
    let mut deleted_by_sha256: BTreeMap<String, VecDeque<usize>> = BTreeMap::new();
    let mut added_indices: Vec<usize> = Vec::new();

    for (idx, item) in pending.iter().enumerate() {
        match item.change_kind {
            FileChangeKind::Deleted => {
                if item.before.known_byte_len() == Some(0) {
                    continue;
                }
                if let Some(oid) = item.before.oid() {
                    deleted_by_oid
                        .entry(oid.to_owned())
                        .or_default()
                        .push_back(idx);
                } else if let Some(sha) = item.before.sha256() {
                    deleted_by_sha256
                        .entry(sha.to_owned())
                        .or_default()
                        .push_back(idx);
                }
            }
            FileChangeKind::Added => added_indices.push(idx),
            _ => {}
        }
    }

    let mut need_size_check: BTreeSet<String> = BTreeSet::new();
    for &add_idx in &added_indices {
        let add_side = &pending[add_idx].after;
        if add_side.known_byte_len() == Some(0) {
            continue;
        }
        if let Some(oid) = add_side.oid()
            && let Some(del_queue) = deleted_by_oid.get(oid)
        {
            let any_known = add_side.known_byte_len().is_some()
                || del_queue
                    .iter()
                    .any(|&di| pending[di].before.known_byte_len().is_some());
            if !any_known {
                need_size_check.insert(oid.to_owned());
            }
        }
    }

    let known_sizes = if need_size_check.is_empty() {
        BTreeMap::new()
    } else {
        let oids: Vec<String> = need_size_check.into_iter().collect();
        ctx.batch_check_blobs(&oids)?
    };

    let mut consumed_deleted: BTreeSet<usize> = BTreeSet::new();
    let mut paired_old_by_add: BTreeMap<usize, usize> = BTreeMap::new();

    for &add_idx in &added_indices {
        let add_side = &pending[add_idx].after;
        if add_side.known_byte_len() == Some(0) {
            continue;
        }
        let matched_del = if let Some(oid) = add_side.oid() {
            let mut found = None;
            if let Some(queue) = deleted_by_oid.get_mut(oid) {
                while let Some(&del_idx) = queue.front() {
                    if consumed_deleted.contains(&del_idx) {
                        queue.pop_front();
                        continue;
                    }
                    let del_side = &pending[del_idx].before;
                    let byte_len = add_side
                        .known_byte_len()
                        .or_else(|| del_side.known_byte_len())
                        .or_else(|| known_sizes.get(oid).copied())
                        .unwrap_or(0);
                    if byte_len == 0 {
                        break;
                    }
                    if let (
                        PlannedSide::Inline { digest: dd, .. },
                        PlannedSide::Inline { digest: ad, .. },
                    ) = (del_side, add_side)
                        && compare_digests(dd, ad) != DigestComparison::Equal
                    {
                        queue.pop_front();
                        continue;
                    }
                    queue.pop_front();
                    found = Some(del_idx);
                    break;
                }
            }
            found
        } else if let Some(sha) = add_side.sha256() {
            let mut found = None;
            if let Some(queue) = deleted_by_sha256.get_mut(sha) {
                while let Some(&del_idx) = queue.front() {
                    if consumed_deleted.contains(&del_idx) {
                        queue.pop_front();
                        continue;
                    }
                    let del_side = &pending[del_idx].before;
                    if let (
                        PlannedSide::Inline { digest: dd, .. },
                        PlannedSide::Inline { digest: ad, .. },
                    ) = (del_side, add_side)
                        && dd.byte_len > 0
                        && compare_digests(dd, ad) == DigestComparison::Equal
                    {
                        queue.pop_front();
                        found = Some(del_idx);
                        break;
                    }
                    queue.pop_front();
                }
            }
            found
        } else {
            None
        };

        if let Some(del_idx) = matched_del {
            consumed_deleted.insert(del_idx);
            paired_old_by_add.insert(add_idx, del_idx);
        }
    }

    let mut before_slots: Vec<Option<(String, PlannedSide)>> = pending
        .iter()
        .map(|item| Some((item.path.clone(), item.before.clone())))
        .collect();

    let mut out = Vec::with_capacity(pending.len().saturating_sub(consumed_deleted.len()));
    for (idx, mut item) in pending.into_iter().enumerate() {
        if consumed_deleted.contains(&idx) {
            continue;
        }
        if let Some(del_idx) = paired_old_by_add.remove(&idx)
            && let Some((old_path, old_before)) = before_slots[del_idx].take()
        {
            item.change_kind = FileChangeKind::Renamed;
            item.old_path = Some(old_path);
            item.before = old_before;
        }
        out.push(item);
    }

    Ok((out, known_sizes))
}

fn finalize_file_change(
    item: PendingChange,
    old_path: Option<String>,
    attributed_runs: Vec<String>,
    limits: &SnapshotLimits,
    diff_lines_budget: &mut usize,
    diff_bytes_budget: &mut usize,
) -> (ReviewFileChange, Option<String>) {
    let is_binary = item.old_digest.as_ref().is_some_and(|d| d.is_binary)
        || item.new_digest.as_ref().is_some_and(|d| d.is_binary);
    let is_oversized = matches!(
        item.old_content.as_ref(),
        Some(CapturedContent::Oversized { .. })
    ) || matches!(
        item.new_content.as_ref(),
        Some(CapturedContent::Oversized { .. })
    );
    let content_missing = (item.old_digest.is_some() && item.old_content.is_none())
        || (item.new_digest.is_some() && item.new_content.is_none());

    let mut missing_reason = None;
    let (hunks, stats, diff_truncated, preview_note) = match (
        item.change_kind,
        item.old_content.as_ref(),
        item.new_content.as_ref(),
    ) {
        (FileChangeKind::Renamed | FileChangeKind::ModeChanged, _, _) => (
            Vec::new(),
            DiffLineStats::default(),
            false,
            Some(match item.change_kind {
                FileChangeKind::Renamed => "Renamed with identical contents.".into(),
                _ => format!(
                    "Mode changed ({} -> {}).",
                    item.old_digest
                        .as_ref()
                        .map(|d| d.mode.as_git_mode_str())
                        .unwrap_or_default(),
                    item.new_digest
                        .as_ref()
                        .map(|d| d.mode.as_git_mode_str())
                        .unwrap_or_default()
                ),
            }),
        ),
        (_, _, _) if is_binary => (
            Vec::new(),
            DiffLineStats::default(),
            false,
            Some("Binary file changed; diff omitted.".into()),
        ),
        (
            _,
            Some(CapturedContent::Symlink { target: old_t }),
            Some(CapturedContent::Symlink { target: new_t }),
        ) => run_bounded_diff(old_t, new_t, limits, diff_lines_budget, diff_bytes_budget),
        (_, None, Some(CapturedContent::Symlink { target })) => {
            run_bounded_diff("", target, limits, diff_lines_budget, diff_bytes_budget)
        }
        (_, Some(CapturedContent::Symlink { target }), None) => {
            run_bounded_diff(target, "", limits, diff_lines_budget, diff_bytes_budget)
        }
        (
            _,
            Some(CapturedContent::Gitlink { commit_oid: old_c }),
            Some(CapturedContent::Gitlink { commit_oid: new_c }),
        ) => run_bounded_diff(old_c, new_c, limits, diff_lines_budget, diff_bytes_budget),
        (_, None, Some(CapturedContent::Gitlink { commit_oid })) => {
            run_bounded_diff("", commit_oid, limits, diff_lines_budget, diff_bytes_budget)
        }
        (_, Some(CapturedContent::Gitlink { commit_oid }), None) => {
            run_bounded_diff(commit_oid, "", limits, diff_lines_budget, diff_bytes_budget)
        }
        _ if content_missing => {
            missing_reason = Some(format!(
                "Diff comparison unavailable for `{}` because stable content could not be captured.",
                item.path
            ));
            (
                Vec::new(),
                DiffLineStats::default(),
                true,
                Some("Content unavailable for diff comparison.".into()),
            )
        }
        _ if is_oversized => {
            let note = preview_note_for_oversized(
                item.old_digest.as_ref(),
                item.new_digest.as_ref(),
                item.new_content.as_ref().or(item.old_content.as_ref()),
            );
            (Vec::new(), DiffLineStats::default(), true, Some(note))
        }
        _ => {
            let old_text = match item.old_content.as_ref() {
                Some(CapturedContent::Text { text }) => text.as_str(),
                _ => "",
            };
            let new_text = match item.new_content.as_ref() {
                Some(CapturedContent::Text { text }) => text.as_str(),
                _ => "",
            };
            run_bounded_diff(
                old_text,
                new_text,
                limits,
                diff_lines_budget,
                diff_bytes_budget,
            )
        }
    };

    let collapse_hint =
        collapse_hint_for_path(&item.path, is_binary, is_oversized || diff_truncated);

    (
        ReviewFileChange {
            path: item.path,
            old_path,
            change_kind: item.change_kind,
            old_version: item.old_digest,
            new_version: item.new_digest,
            hunks,
            stats,
            collapse_hint,
            diff_truncated,
            preview_note,
            untracked: item.untracked,
            staged: item.staged,
            unstaged: item.unstaged,
            attributed_runs,
        },
        missing_reason,
    )
}

fn run_bounded_diff(
    old_text: &str,
    new_text: &str,
    limits: &SnapshotLimits,
    diff_lines_budget: &mut usize,
    diff_bytes_budget: &mut usize,
) -> (
    Vec<super::super::types::DiffHunk>,
    DiffLineStats,
    bool,
    Option<String>,
) {
    let aggregate_exhausted = *diff_lines_budget == 0 || *diff_bytes_budget == 0;
    let file_line_budget = limits.max_diff_lines_per_file.min(*diff_lines_budget);
    let computed =
        compute_unified_diff_bounded(old_text, new_text, file_line_budget, *diff_bytes_budget);
    let used_lines: usize = computed.hunks.iter().map(|h| h.lines.len()).sum();
    let used_bytes: usize = computed
        .hunks
        .iter()
        .map(|h| h.header.len() + h.lines.iter().map(|l| l.text.len() + 1).sum::<usize>())
        .sum();
    *diff_lines_budget = diff_lines_budget.saturating_sub(used_lines);
    *diff_bytes_budget = diff_bytes_budget.saturating_sub(used_bytes);
    let note = if computed.truncated {
        Some(if aggregate_exhausted {
            "Snapshot exceeded aggregate diff budget.".to_owned()
        } else {
            "Diff exceeded line or byte budget.".to_owned()
        })
    } else {
        None
    };
    (computed.hunks, computed.stats, computed.truncated, note)
}

fn preview_note_for_oversized(
    old_digest: Option<&FileVersionDigest>,
    new_digest: Option<&FileVersionDigest>,
    content: Option<&CapturedContent>,
) -> String {
    let old_len = old_digest.map(|d| d.byte_len).unwrap_or(0);
    let new_len = new_digest.map(|d| d.byte_len).unwrap_or(0);
    let has_preview = matches!(
        content,
        Some(CapturedContent::Oversized {
            preview_text: Some(_),
            ..
        })
    );
    if has_preview {
        format!("Oversized change ({old_len} -> {new_len} bytes); bounded preview retained.")
    } else {
        format!("Oversized change ({old_len} -> {new_len} bytes); diff omitted.")
    }
}
