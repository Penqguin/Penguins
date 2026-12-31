//! Cross-scope viewed-version matching and unambiguous comment reattachment (Phase 3).
//!
//! # Guarantees
//! - **Viewed status:** Matches strictly by resulting file version digest (including a distinct
//!   marker for deleted files) so progress survives scope switches and commits of identical
//!   content, while any edit invalidates viewed status.
//! - **Comment reattachment:** Reattaches line/range comments only when a unique, unambiguous
//!   match exists in the refreshed diff (and full-file context when available). Repeated/ambiguous
//!   blocks or missing/edited lines are flagged `stale = true` with their original excerpt,
//!   target digest, and anchor preserved.

use crate::review::git_ro::ReadOnlyGitContext;
use crate::review::types::{
    CapturedContent, CommentAnchor, CommentAnchorSide, DiffLine, DiffLineKind, FileChangeKind,
    FileMode, FileVersionDigest, ReviewComment, ReviewFileChange, ReviewSnapshot, SnapshotLimits,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

pub const DELETED_VIEWED_MARKER: &str = "<deleted>";

/// Computes the canonical viewed-version digest for `file`, returning `None` when content identity
/// cannot be verified (e.g. unhashed oversized working-tree files).
pub fn viewed_version_digest(file: &ReviewFileChange) -> Option<FileVersionDigest> {
    if file.new_version.is_none() && file.change_kind == FileChangeKind::Deleted {
        return Some(FileVersionDigest {
            mode: FileMode::Regular,
            byte_len: 0,
            sha256: DELETED_VIEWED_MARKER.to_owned(),
            git_blob_oid: String::new(),
            is_binary: false,
        });
    }
    let ver = file.new_version.as_ref()?;
    if ver.sha256.is_empty() && ver.git_blob_oid.is_empty() {
        return None;
    }
    Some(ver.clone())
}

/// Returns `true` iff `file` currently matches a previously persisted viewed `saved` digest.
pub fn file_matches_viewed_digest(file: &ReviewFileChange, saved: &FileVersionDigest) -> bool {
    if saved.sha256 == DELETED_VIEWED_MARKER {
        return file.new_version.is_none() && file.change_kind == FileChangeKind::Deleted;
    }
    let Some(cur) = file.new_version.as_ref() else {
        return false;
    };
    if cur.sha256.is_empty() && cur.git_blob_oid.is_empty() {
        return false;
    }
    cur.sha256 == saved.sha256
        && cur.git_blob_oid == saved.git_blob_oid
        && cur.mode == saved.mode
        && cur.byte_len == saved.byte_len
        && cur.is_binary == saved.is_binary
}

/// Synchronizes persisted `viewed_files` with `snapshot`:
/// - Matching file versions remain viewed in the returned active map.
/// - Files present in `snapshot` with a changed (or unhashable) version are invalidated in
///   `persisted_viewed`.
/// - For full comparisons (`is_full_review_eligible`), paths absent from `snapshot` are pruned from
///   `persisted_viewed`; for narrower scopes, absent paths stay preserved in `persisted_viewed`
///   so switching back to a broader scope retains their state unless edited.
pub fn sync_viewed_files_with_snapshot(
    persisted_viewed: &mut BTreeMap<String, FileVersionDigest>,
    snapshot: &ReviewSnapshot,
) -> BTreeMap<String, Option<FileVersionDigest>> {
    let mut active = BTreeMap::new();
    let mut snapshot_paths = BTreeSet::new();

    for file in &snapshot.files {
        snapshot_paths.insert(file.path.clone());
        if let Some(saved) = persisted_viewed.get(&file.path).cloned() {
            if file_matches_viewed_digest(file, &saved) {
                active.insert(file.path.clone(), Some(saved));
            } else {
                persisted_viewed.remove(&file.path);
            }
        }
    }

    if snapshot.comparison.is_full_review_eligible {
        persisted_viewed.retain(|path, _| snapshot_paths.contains(path));
    }

    active
}

/// Reattaches `comments` against `snapshot`, clearing `stale` when an unambiguous target matches
/// and flagging `stale = true` (preserving original `anchor`, `target_digest`, and `excerpt`)
/// whenever the target is absent, modified, ambiguous (including duplicated/repeated blocks),
/// or lacks reliable full-file uniqueness evidence.
pub fn reattach_comments(comments: &mut [ReviewComment], snapshot: &ReviewSnapshot) {
    let mut evidence = ReattachEvidenceCache::new(snapshot);
    for comment in comments {
        reattach_single_comment(comment, snapshot, &mut evidence);
    }
}

struct ReattachEvidenceCache<'a> {
    snapshot: &'a ReviewSnapshot,
    git_ctx: Option<Result<ReadOnlyGitContext, ()>>,
    blob_text_cache: BTreeMap<(String, String), Option<(FileVersionDigest, String)>>,
}

impl<'a> ReattachEvidenceCache<'a> {
    fn new(snapshot: &'a ReviewSnapshot) -> Self {
        Self {
            snapshot,
            git_ctx: None,
            blob_text_cache: BTreeMap::new(),
        }
    }

    /// Resolves full-file text for the frozen `snapshot` side without reading the live worktree.
    fn full_file_text(
        &mut self,
        file: &ReviewFileChange,
        side: CommentAnchorSide,
    ) -> Option<Cow<'_, str>> {
        match side {
            CommentAnchorSide::New => {
                if let Some(ov) = self.snapshot.working_tree_overrides.get(&file.path) {
                    if !ov.exists {
                        return None;
                    }
                    let (ov_ver, file_ver) = (ov.version.as_ref()?, file.new_version.as_ref()?);
                    if !digests_match(ov_ver, file_ver) {
                        return None;
                    }
                    return ov
                        .content
                        .as_ref()
                        .and_then(extract_text_from_captured)
                        .map(Cow::Borrowed);
                }
                let ver = file.new_version.as_ref()?.clone();
                self.read_committed_blob_text(&ver).map(Cow::Owned)
            }
            CommentAnchorSide::Old => {
                let ver = file.old_version.as_ref()?.clone();
                self.read_committed_blob_text(&ver).map(Cow::Owned)
            }
        }
    }

    fn read_committed_blob_text(&mut self, ver: &FileVersionDigest) -> Option<String> {
        if ver.is_binary || ver.git_blob_oid.is_empty() {
            return None;
        }
        if ver.sha256.is_empty() && ver.mode != FileMode::Gitlink {
            return None;
        }
        if ver.mode == FileMode::Gitlink {
            return Some(ver.git_blob_oid.clone());
        }
        let cache_key = (ver.mode.as_git_mode_str(), ver.git_blob_oid.clone());
        if !self.blob_text_cache.contains_key(&cache_key) {
            let loaded = self.load_blob_uncached(ver);
            self.blob_text_cache.insert(cache_key.clone(), loaded);
        }
        let (cached_digest, cached_text) = self.blob_text_cache.get(&cache_key)?.as_ref()?;
        digests_match(cached_digest, ver).then(|| cached_text.clone())
    }

    fn load_blob_uncached(
        &mut self,
        ver: &FileVersionDigest,
    ) -> Option<(FileVersionDigest, String)> {
        if self.git_ctx.is_none() {
            let limits = evidence_snapshot_limits();
            let opened = ReadOnlyGitContext::open(&self.snapshot.checkout.checkout_path, &limits)
                .map_err(|_| ());
            self.git_ctx = Some(opened);
        }
        let ctx = self.git_ctx.as_ref()?.as_ref().ok()?;
        let limits = evidence_snapshot_limits();
        let mut inline_budget = SnapshotLimits::HARD_MAX_FILE_CONTENT_BYTES;
        let (blob_digest, content) = ctx
            .read_blob_version_and_content(ver.mode, &ver.git_blob_oid, &limits, &mut inline_budget)
            .ok()?;
        if !digests_match(&blob_digest, ver) {
            return None;
        }
        let text = extract_text_from_captured(content.as_ref()?)?.to_owned();
        Some((blob_digest, text))
    }
}

fn evidence_snapshot_limits() -> SnapshotLimits {
    SnapshotLimits {
        max_file_content_bytes: SnapshotLimits::HARD_MAX_FILE_CONTENT_BYTES,
        max_total_inline_bytes: SnapshotLimits::HARD_MAX_TOTAL_INLINE_BYTES,
        ..SnapshotLimits::default()
    }
}

fn extract_text_from_captured(content: &CapturedContent) -> Option<&str> {
    match content {
        CapturedContent::Text { text } => Some(text.as_str()),
        CapturedContent::Symlink { target } => Some(target.as_str()),
        CapturedContent::Gitlink { commit_oid } => Some(commit_oid.as_str()),
        CapturedContent::Binary { .. } | CapturedContent::Oversized { .. } => None,
    }
}

fn digests_match(a: &FileVersionDigest, b: &FileVersionDigest) -> bool {
    if a.mode != b.mode || a.byte_len != b.byte_len || a.is_binary != b.is_binary {
        return false;
    }
    if !a.sha256.is_empty() && !b.sha256.is_empty() && a.sha256 != b.sha256 {
        return false;
    }
    if !a.git_blob_oid.is_empty() && !b.git_blob_oid.is_empty() && a.git_blob_oid != b.git_blob_oid
    {
        return false;
    }
    let sha_ok = !a.sha256.is_empty() && !b.sha256.is_empty() && a.sha256 == b.sha256;
    let oid_ok = !a.git_blob_oid.is_empty()
        && !b.git_blob_oid.is_empty()
        && a.git_blob_oid == b.git_blob_oid;
    sha_ok || oid_ok
}

fn digests_match_optional(
    saved: Option<&FileVersionDigest>,
    current: Option<&FileVersionDigest>,
) -> bool {
    match (saved, current) {
        (Some(a), Some(b)) => digests_match(a, b),
        _ => false,
    }
}

fn reattach_single_comment(
    comment: &mut ReviewComment,
    snapshot: &ReviewSnapshot,
    evidence: &mut ReattachEvidenceCache<'_>,
) {
    let Some(file) = snapshot.files.iter().find(|f| f.path == comment.path) else {
        comment.stale = true;
        comment.stale_reason = Some(format!(
            "File `{}` is not present in the active comparison.",
            comment.path
        ));
        return;
    };

    let current_digest = viewed_version_digest(file);
    let same_file_version = match (&comment.target_digest, &current_digest) {
        (Some(saved), Some(_)) => file_matches_viewed_digest(file, saved),
        _ => false,
    };

    match &comment.anchor {
        CommentAnchor::File => {
            if file.change_kind == FileChangeKind::Deleted
                && comment
                    .target_digest
                    .as_ref()
                    .is_some_and(|d| d.sha256 != DELETED_VIEWED_MARKER)
            {
                comment.stale = true;
                comment.stale_reason = Some("File was deleted after comment was written.".into());
            } else {
                comment.stale = false;
                comment.stale_reason = None;
                if let Some(d) = current_digest {
                    comment.target_digest = Some(d);
                }
            }
        }
        CommentAnchor::Line { side, line } => {
            let is_multiline = comment.excerpt.contains('\n');
            let has_mixed_sigils =
                is_multiline && has_mixed_target_sigils(&parse_range_target(&comment.excerpt));
            let same_target_version = same_file_version
                || (*side == CommentAnchorSide::Old
                    && !has_mixed_sigils
                    && digests_match_optional(
                        comment.target_digest.as_ref(),
                        file.old_version.as_ref(),
                    ));
            if same_target_version {
                let at_coord = if is_multiline {
                    range_exists_at_coordinate(file, *side, *line, *line, &comment.excerpt)
                } else {
                    line_exists_at_coordinate(file, *side, *line, &comment.excerpt)
                };
                if at_coord {
                    comment.stale = false;
                    comment.stale_reason = None;
                    return;
                }
                comment.stale = true;
                comment.stale_reason = Some(format!(
                    "Target line {} is outside the active comparison hunks.",
                    format_side_line(*side, *line)
                ));
                return;
            }
            reattach_span_against_file(
                comment,
                file,
                evidence,
                *side,
                &comment.excerpt.clone(),
                false,
            );
        }
        CommentAnchor::Range {
            side,
            start_line,
            end_line,
        } => {
            let has_mixed_sigils = has_mixed_target_sigils(&parse_range_target(&comment.excerpt));
            let same_target_version = same_file_version
                || (*side == CommentAnchorSide::Old
                    && !has_mixed_sigils
                    && digests_match_optional(
                        comment.target_digest.as_ref(),
                        file.old_version.as_ref(),
                    ));
            if same_target_version {
                if range_exists_at_coordinate(file, *side, *start_line, *end_line, &comment.excerpt)
                {
                    comment.stale = false;
                    comment.stale_reason = None;
                    return;
                }
                comment.stale = true;
                comment.stale_reason = Some(format!(
                    "Target range {} is outside the active comparison hunks.",
                    format_side_range(*side, *start_line, *end_line)
                ));
                return;
            }
            reattach_span_against_file(
                comment,
                file,
                evidence,
                *side,
                &comment.excerpt.clone(),
                true,
            );
        }
    }
}

#[derive(Clone, Debug)]
struct ExpectedTargetLine {
    sigil: Option<char>,
    text: String,
}

fn parse_line_target(excerpt: &str) -> Vec<ExpectedTargetLine> {
    vec![ExpectedTargetLine {
        sigil: None,
        text: sanitize_diff_text(excerpt),
    }]
}

fn parse_range_target(excerpt: &str) -> Vec<ExpectedTargetLine> {
    let raw: Vec<&str> = excerpt.split('\n').collect();
    let all_prefixed = raw.len() > 1
        && raw
            .iter()
            .all(|line| matches!(line.as_bytes().first(), Some(b' ' | b'+' | b'-')));
    raw.into_iter()
        .map(|line| {
            if all_prefixed {
                let mut chars = line.chars();
                let sigil = chars.next();
                ExpectedTargetLine {
                    sigil,
                    text: sanitize_diff_text(chars.as_str()),
                }
            } else {
                ExpectedTargetLine {
                    sigil: None,
                    text: sanitize_diff_text(line),
                }
            }
        })
        .collect()
}

fn has_mixed_target_sigils(target_lines: &[ExpectedTargetLine]) -> bool {
    target_lines.iter().any(|l| l.sigil == Some('-'))
        && target_lines
            .iter()
            .any(|l| matches!(l.sigil, Some('+' | ' ')))
}

fn resolve_hunk_matches(
    file: &ReviewFileChange,
    side: CommentAnchorSide,
    excerpt: &str,
    is_range: bool,
) -> (Vec<ExpectedTargetLine>, bool, Vec<(usize, usize)>) {
    if !is_range && !excerpt.contains('\n') {
        let targets = parse_line_target(excerpt);
        let matches = find_side_hunk_matches(file, side, &targets);
        return (targets, false, matches);
    }

    let targets = parse_range_target(excerpt);
    let has_mixed = has_mixed_target_sigils(&targets);
    let matches = if has_mixed {
        find_mixed_hunk_matches(file, side, &targets)
    } else {
        find_side_hunk_matches(file, side, &targets)
    };
    if !matches.is_empty() {
        return (targets, has_mixed, matches);
    }

    let raw_lines: Vec<&str> = excerpt.split('\n').collect();
    if raw_lines.len() > 1 && raw_lines.iter().all(|l| l.starts_with(' ')) {
        let unstripped: Vec<ExpectedTargetLine> = raw_lines
            .into_iter()
            .map(|line| ExpectedTargetLine {
                sigil: None,
                text: sanitize_diff_text(line),
            })
            .collect();
        let raw_matches = find_side_hunk_matches(file, side, &unstripped);
        if !raw_matches.is_empty() {
            return (unstripped, false, raw_matches);
        }
    }

    (targets, has_mixed, matches)
}

fn reattach_span_against_file(
    comment: &mut ReviewComment,
    file: &ReviewFileChange,
    evidence: &mut ReattachEvidenceCache<'_>,
    side: CommentAnchorSide,
    excerpt: &str,
    is_range: bool,
) {
    if file.hunks.is_empty() {
        comment.stale = true;
        comment.stale_reason = Some("Target lines are unavailable in the updated diff.".into());
        return;
    }

    let (target_lines, has_mixed_sigils, matches) =
        resolve_hunk_matches(file, side, excerpt, is_range);
    if target_lines.is_empty() {
        comment.stale = true;
        comment.stale_reason = Some("Target lines are unavailable in the updated diff.".into());
        return;
    }

    match matches.as_slice() {
        [] => {
            comment.stale = true;
            comment.stale_reason =
                Some("Target lines were modified or removed in the updated diff.".into());
        }
        [(new_start, new_end)] => {
            if has_mixed_sigils && file.diff_truncated {
                comment.stale = true;
                comment.stale_reason = Some(
                    "Updated diff is truncated; reliable reattachment evidence is unavailable."
                        .into(),
                );
                return;
            }

            let Some(full_text) = evidence.full_file_text(file, side) else {
                comment.stale = true;
                comment.stale_reason = Some(
                    "Full file content is unavailable to verify unambiguous reattachment.".into(),
                );
                return;
            };

            if has_mixed_sigils {
                let side_targets: Vec<&str> = target_lines
                    .iter()
                    .filter(|l| match side {
                        CommentAnchorSide::New => l.sigil != Some('-'),
                        CommentAnchorSide::Old => l.sigil != Some('+'),
                    })
                    .map(|l| l.text.as_str())
                    .collect();
                let occurrences = count_block_occurrences_in_text(&full_text, &side_targets);
                if occurrences == 0 {
                    comment.stale = true;
                    comment.stale_reason = Some(
                        "Full file content does not confirm target lines; reattachment aborted."
                            .into(),
                    );
                    return;
                }
                if occurrences > 1 {
                    comment.stale = true;
                    comment.stale_reason = Some(
                        "Target block appears multiple times in file; reattachment is ambiguous."
                            .into(),
                    );
                    return;
                }
            } else {
                let plain_targets: Vec<&str> =
                    target_lines.iter().map(|l| l.text.as_str()).collect();
                let occurrences = count_block_occurrences_in_text(&full_text, &plain_targets);
                if occurrences == 0 {
                    comment.stale = true;
                    comment.stale_reason = Some(
                        "Full file content does not confirm target lines; reattachment aborted."
                            .into(),
                    );
                    return;
                }
                if occurrences > 1 {
                    comment.stale = true;
                    comment.stale_reason = Some(
                        "Target block appears multiple times in file; reattachment is ambiguous."
                            .into(),
                    );
                    return;
                }
            }

            comment.anchor = if !is_range && *new_start == *new_end {
                CommentAnchor::Line {
                    side,
                    line: *new_start,
                }
            } else {
                CommentAnchor::Range {
                    side,
                    start_line: *new_start,
                    end_line: *new_end,
                }
            };
            if let Some(d) = viewed_version_digest(file) {
                comment.target_digest = Some(d);
            }
            comment.stale = false;
            comment.stale_reason = None;
        }
        many => {
            comment.stale = true;
            comment.stale_reason = Some(format!(
                "Target block appears {} times in updated diff; reattachment is ambiguous.",
                many.len()
            ));
        }
    }
}

fn line_exists_at_coordinate(
    file: &ReviewFileChange,
    side: CommentAnchorSide,
    line: usize,
    excerpt: &str,
) -> bool {
    let clean_excerpt = sanitize_diff_text(excerpt);
    let expected = strip_optional_single_sigil(excerpt);
    for hunk in &file.hunks {
        for dl in &hunk.lines {
            let coord_matches = match side {
                CommentAnchorSide::New => {
                    dl.new_line == Some(line) && dl.kind != DiffLineKind::Removed
                }
                CommentAnchorSide::Old => {
                    dl.old_line == Some(line) && dl.kind == DiffLineKind::Removed
                }
            };
            if coord_matches {
                let actual = sanitize_diff_text(&dl.text);
                if actual == clean_excerpt || actual == expected {
                    return true;
                }
            }
        }
    }
    false
}

fn range_exists_at_coordinate(
    file: &ReviewFileChange,
    side: CommentAnchorSide,
    start_line: usize,
    end_line: usize,
    excerpt: &str,
) -> bool {
    if start_line == end_line
        && !excerpt.contains('\n')
        && line_exists_at_coordinate(file, side, start_line, excerpt)
    {
        return true;
    }
    let targets = parse_range_target(excerpt);
    let has_mixed = has_mixed_target_sigils(&targets);
    let matches = if has_mixed {
        find_mixed_hunk_matches(file, side, &targets)
    } else {
        find_side_hunk_matches(file, side, &targets)
    };
    if matches.contains(&(start_line, end_line)) {
        return true;
    }

    let raw_lines: Vec<&str> = excerpt.split('\n').collect();
    if raw_lines.len() > 1 && raw_lines.iter().all(|l| l.starts_with(' ')) {
        let unstripped: Vec<ExpectedTargetLine> = raw_lines
            .into_iter()
            .map(|line| ExpectedTargetLine {
                sigil: None,
                text: sanitize_diff_text(line),
            })
            .collect();
        return find_side_hunk_matches(file, side, &unstripped).contains(&(start_line, end_line));
    }
    false
}

fn strip_optional_single_sigil(excerpt: &str) -> String {
    let clean = sanitize_diff_text(excerpt);
    match clean.as_bytes().first() {
        Some(b'+' | b'-' | b' ') => clean[1..].to_owned(),
        _ => clean,
    }
}

fn find_side_hunk_matches(
    file: &ReviewFileChange,
    side: CommentAnchorSide,
    targets: &[ExpectedTargetLine],
) -> Vec<(usize, usize)> {
    let k = targets.len();
    if k == 0 {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for hunk in &file.hunks {
        let side_lines: Vec<(usize, &DiffLine)> = hunk
            .lines
            .iter()
            .filter_map(|dl| match side {
                CommentAnchorSide::New if dl.kind != DiffLineKind::Removed => {
                    dl.new_line.map(|n| (n, dl))
                }
                CommentAnchorSide::Old if dl.kind == DiffLineKind::Removed => {
                    dl.old_line.map(|o| (o, dl))
                }
                _ => None,
            })
            .collect();
        if side_lines.len() < k {
            continue;
        }
        for win in side_lines.windows(k) {
            let consecutive = win.windows(2).all(|pair| pair[0].0 + 1 == pair[1].0);
            if !consecutive {
                continue;
            }
            let text_ok = win
                .iter()
                .zip(targets.iter())
                .all(|((_, dl), exp)| sanitize_diff_text(&dl.text) == exp.text);
            if text_ok {
                let span = (win[0].0, win[k - 1].0);
                if !matches.contains(&span) {
                    matches.push(span);
                }
            }
        }
    }
    matches
}

fn find_mixed_hunk_matches(
    file: &ReviewFileChange,
    side: CommentAnchorSide,
    targets: &[ExpectedTargetLine],
) -> Vec<(usize, usize)> {
    let k = targets.len();
    if k == 0 {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for hunk in &file.hunks {
        if hunk.lines.len() < k {
            continue;
        }
        for win in hunk.lines.windows(k) {
            let ok = win.iter().zip(targets.iter()).all(|(dl, exp)| {
                let sigil_ok = match exp.sigil {
                    Some(' ') => dl.kind == DiffLineKind::Context,
                    Some('+') => dl.kind == DiffLineKind::Added,
                    Some('-') => dl.kind == DiffLineKind::Removed,
                    _ => true,
                };
                sigil_ok && sanitize_diff_text(&dl.text) == exp.text
            });
            if !ok {
                continue;
            }
            let coords: Vec<usize> = win
                .iter()
                .filter_map(|dl| match side {
                    CommentAnchorSide::New => dl.new_line,
                    CommentAnchorSide::Old => dl.old_line,
                })
                .collect();
            if let (Some(&lo), Some(&hi)) = (coords.iter().min(), coords.iter().max()) {
                let span = (lo, hi);
                if !matches.contains(&span) {
                    matches.push(span);
                }
            }
        }
    }
    matches
}

fn split_diff_lines_for_match(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let mut end = idx;
            if end > start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            lines.push(sanitize_diff_text(&text[start..end]));
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        lines.push(sanitize_diff_text(&text[start..]));
    }
    lines
}

fn count_block_occurrences_in_text(text: &str, target_lines: &[&str]) -> usize {
    let k = target_lines.len();
    if k == 0 {
        return 0;
    }
    let lines = split_diff_lines_for_match(text);
    if lines.len() < k {
        return 0;
    }
    lines
        .windows(k)
        .filter(|win| win.iter().zip(target_lines.iter()).all(|(a, b)| a == b))
        .count()
}

pub(crate) fn sanitize_diff_text(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            '\t' => ' ',
            c if c.is_control() => '?',
            c => c,
        })
        .collect()
}

fn format_side_line(side: CommentAnchorSide, line: usize) -> String {
    match side {
        CommentAnchorSide::Old => format!("old L{line}"),
        CommentAnchorSide::New => format!("L{line}"),
    }
}

fn format_side_range(side: CommentAnchorSide, start: usize, end: usize) -> String {
    match side {
        CommentAnchorSide::Old => format!("old L{start}-{end}"),
        CommentAnchorSide::New => format!("L{start}-{end}"),
    }
}
