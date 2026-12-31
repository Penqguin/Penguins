//! Pure unified diff display row model and search/navigation indexing (Phase 2).
//!
//! Renders one unified diff stream across all files in a [`ReviewSnapshot`], accounting for
//! every change: collapsed generated/lockfiles/oversized/binary entries still show their header,
//! stats, and bounded metadata/previews when expanded, and local comments appear inline under
//! their anchored line or file.

use crate::one_line;
use crate::review::reattach::sanitize_diff_text as shared_sanitize_diff_text;
use crate::review::{
    CapturedContent, CollapseHint, CommentAnchor, CommentAnchorSide, DiffLineKind, FileChangeKind,
    ReviewComment, ReviewFileChange, ReviewSnapshot,
};
use std::collections::{BTreeSet, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffRowKind {
    FileHeader,
    FileMeta,
    CollapsedHint,
    HunkHeader,
    DiffLine {
        kind: DiffLineKind,
        old_line: Option<usize>,
        new_line: Option<usize>,
        no_trailing_newline: bool,
    },
    InlineComment {
        comment_id: String,
    },
    Spacer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffDisplayRow {
    pub file_idx: usize,
    pub path: String,
    pub kind: DiffRowKind,
    pub text: String,
    pub search_text: String,
    pub comment_anchor: Option<CommentAnchor>,
    pub comment_excerpt: String,
}

impl DiffDisplayRow {
    pub fn is_hunk_header(&self) -> bool {
        matches!(self.kind, DiffRowKind::HunkHeader)
    }

    pub fn is_file_header(&self) -> bool {
        matches!(self.kind, DiffRowKind::FileHeader)
    }

    pub fn is_diff_line(&self) -> bool {
        matches!(self.kind, DiffRowKind::DiffLine { .. })
    }
}

pub fn change_badge(kind: FileChangeKind) -> &'static str {
    match kind {
        FileChangeKind::Added => "A",
        FileChangeKind::Modified => "M",
        FileChangeKind::Deleted => "D",
        FileChangeKind::Renamed => "R",
        FileChangeKind::Copied => "C",
        FileChangeKind::ModeChanged => "T",
        FileChangeKind::TypeChanged => "Y",
    }
}

pub fn collapse_reason_label(file: &ReviewFileChange) -> Option<&'static str> {
    match file.collapse_hint {
        CollapseHint::None => None,
        CollapseHint::GeneratedOrLockfile => Some("generated/lockfile"),
        CollapseHint::Oversized => Some("oversized"),
        CollapseHint::Binary => Some("binary"),
    }
}

pub fn file_display_name(file: &ReviewFileChange) -> String {
    match file.old_path.as_deref() {
        Some(old) if old != file.path => {
            format!("{} -> {}", one_line(old), one_line(&file.path))
        }
        _ => one_line(&file.path),
    }
}

/// Builds the flat unified diff display stream for `snapshot`, respecting `collapsed_files`
/// and interleaving local `comments` inline at their anchor targets (or visibly under file
/// headers / unattached stale section when stale).
pub fn build_diff_rows(
    snapshot: &ReviewSnapshot,
    collapsed_files: &BTreeSet<String>,
    comments: &[ReviewComment],
) -> Vec<DiffDisplayRow> {
    let mut rows = Vec::new();
    let snapshot_paths: HashSet<&str> = snapshot.files.iter().map(|f| f.path.as_str()).collect();
    let unattached: Vec<&ReviewComment> = comments
        .iter()
        .filter(|c| !snapshot_paths.contains(c.path.as_str()))
        .collect();
    if !unattached.is_empty() {
        let hdr = format!(
            "Unattached / Stale Comments ({} outside active diff — press c to edit/remove)",
            unattached.len()
        );
        rows.push(DiffDisplayRow {
            file_idx: usize::MAX,
            path: String::new(),
            kind: DiffRowKind::FileMeta,
            search_text: hdr.to_ascii_lowercase(),
            text: hdr,
            comment_anchor: None,
            comment_excerpt: String::new(),
        });
        for comment in unattached {
            push_comment_row(&mut rows, usize::MAX, &comment.path, comment);
        }
        rows.push(spacer(usize::MAX, ""));
    }

    for (file_idx, file) in snapshot.files.iter().enumerate() {
        let collapsed = collapsed_files.contains(&file.path);
        let display_name = file_display_name(file);
        rows.push(DiffDisplayRow {
            file_idx,
            path: file.path.clone(),
            kind: DiffRowKind::FileHeader,
            text: display_name.clone(),
            search_text: display_name.to_ascii_lowercase(),
            comment_anchor: Some(CommentAnchor::File),
            comment_excerpt: display_name.clone(),
        });

        // Inline file-level comments and any stale/unattached line comments right below the file header.
        push_matching_comments(&mut rows, file_idx, &file.path, comments, |c| {
            matches!(c.anchor, CommentAnchor::File) || c.stale
        });

        if collapsed {
            let reason = collapse_reason_label(file).unwrap_or("collapsed");
            let note = file
                .preview_note
                .as_deref()
                .map(one_line)
                .unwrap_or_default();
            let hidden_inline = comments
                .iter()
                .filter(|c| {
                    c.path == file.path && !c.stale && !matches!(c.anchor, CommentAnchor::File)
                })
                .count();
            let comment_suffix = if hidden_inline > 0 {
                format!(" ({hidden_inline} inline comment(s))")
            } else {
                String::new()
            };
            let text = if note.is_empty() {
                format!("Collapsed ({reason}){comment_suffix} — press Enter or z to expand")
            } else {
                format!("Collapsed ({reason}): {note}{comment_suffix} — press Enter or z to expand")
            };
            rows.push(DiffDisplayRow {
                file_idx,
                path: file.path.clone(),
                kind: DiffRowKind::CollapsedHint,
                search_text: text.to_ascii_lowercase(),
                text,
                comment_anchor: Some(CommentAnchor::File),
                comment_excerpt: display_name,
            });
            rows.push(spacer(file_idx, &file.path));
            continue;
        }

        // Metadata for binary, oversized, mode/rename, or truncated files.
        push_file_metadata_rows(&mut rows, file_idx, file, snapshot);

        if file.hunks.is_empty() {
            if file.collapse_hint == CollapseHint::None
                && file.preview_note.is_none()
                && !matches!(
                    file.change_kind,
                    FileChangeKind::Renamed | FileChangeKind::ModeChanged
                )
            {
                let text = "(no textual line changes)".to_owned();
                rows.push(DiffDisplayRow {
                    file_idx,
                    path: file.path.clone(),
                    kind: DiffRowKind::FileMeta,
                    search_text: text.to_ascii_lowercase(),
                    text,
                    comment_anchor: Some(CommentAnchor::File),
                    comment_excerpt: display_name.clone(),
                });
            }
            rows.push(spacer(file_idx, &file.path));
            continue;
        }

        for hunk in &file.hunks {
            let header = one_line(&hunk.header);
            rows.push(DiffDisplayRow {
                file_idx,
                path: file.path.clone(),
                kind: DiffRowKind::HunkHeader,
                search_text: header.to_ascii_lowercase(),
                text: header,
                comment_anchor: Some(CommentAnchor::File),
                comment_excerpt: display_name.clone(),
            });

            for line in &hunk.lines {
                let anchor = line
                    .new_line
                    .map(|ln| CommentAnchor::Line {
                        side: CommentAnchorSide::New,
                        line: ln,
                    })
                    .or_else(|| {
                        line.old_line.map(|ln| CommentAnchor::Line {
                            side: CommentAnchorSide::Old,
                            line: ln,
                        })
                    });
                let clean = shared_sanitize_diff_text(&line.text);
                rows.push(DiffDisplayRow {
                    file_idx,
                    path: file.path.clone(),
                    kind: DiffRowKind::DiffLine {
                        kind: line.kind,
                        old_line: line.old_line,
                        new_line: line.new_line,
                        no_trailing_newline: line.no_trailing_newline,
                    },
                    search_text: clean.to_ascii_lowercase(),
                    text: clean.clone(),
                    comment_anchor: anchor,
                    comment_excerpt: clean,
                });

                push_matching_comments(&mut rows, file_idx, &file.path, comments, |c| {
                    !c.stale
                        && anchor_matches_diff_line(
                            &c.anchor,
                            line.kind,
                            line.old_line,
                            line.new_line,
                        )
                });
            }
        }

        rows.push(spacer(file_idx, &file.path));
    }
    rows
}

fn push_file_metadata_rows(
    rows: &mut Vec<DiffDisplayRow>,
    file_idx: usize,
    file: &ReviewFileChange,
    snapshot: &ReviewSnapshot,
) {
    let is_binary = file.collapse_hint == CollapseHint::Binary
        || file.old_version.as_ref().is_some_and(|v| v.is_binary)
        || file.new_version.as_ref().is_some_and(|v| v.is_binary);
    let is_oversized = file.collapse_hint == CollapseHint::Oversized || file.diff_truncated;

    if let Some(note) = &file.preview_note {
        let clean = one_line(note);
        rows.push(meta_row(file_idx, &file.path, clean));
    }

    if is_binary || is_oversized {
        let old_desc = file
            .old_version
            .as_ref()
            .map(|v| format!("{} bytes ({})", v.byte_len, v.mode.as_git_mode_str()))
            .unwrap_or_else(|| "absent".into());
        let new_desc = file
            .new_version
            .as_ref()
            .map(|v| format!("{} bytes ({})", v.byte_len, v.mode.as_git_mode_str()))
            .unwrap_or_else(|| "absent".into());
        rows.push(meta_row(
            file_idx,
            &file.path,
            format!("Metadata: old {old_desc} -> new {new_desc}"),
        ));

        if let Some(digest) = file.new_version.as_ref().or(file.old_version.as_ref()) {
            let sha_short = &digest.sha256[..digest.sha256.len().min(12)];
            let blob_short = &digest.git_blob_oid[..digest.git_blob_oid.len().min(12)];
            let mut id_parts = Vec::new();
            if !sha_short.is_empty() {
                id_parts.push(format!("sha256:{sha_short}"));
            }
            if !blob_short.is_empty() {
                id_parts.push(format!("blob:{blob_short}"));
            }
            if !id_parts.is_empty() {
                rows.push(meta_row(
                    file_idx,
                    &file.path,
                    format!("Digest: {}", id_parts.join(" · ")),
                ));
            }
        }

        if let Some(entry) = snapshot.working_tree_overrides.get(&file.path)
            && let Some(content) = &entry.content
        {
            match content {
                CapturedContent::Binary { preview_hex } if !preview_hex.is_empty() => {
                    let bounded: String = preview_hex.chars().take(96).collect();
                    let ellipsis = if preview_hex.chars().count() > 96 {
                        "…"
                    } else {
                        ""
                    };
                    rows.push(meta_row(
                        file_idx,
                        &file.path,
                        format!("Binary preview (hex): {bounded}{ellipsis}"),
                    ));
                }
                CapturedContent::Oversized {
                    preview_text: Some(text),
                    preview_truncated,
                } => {
                    let suffix = if *preview_truncated {
                        " (bounded preview)"
                    } else {
                        ""
                    };
                    rows.push(meta_row(
                        file_idx,
                        &file.path,
                        format!("Oversized preview{suffix}:"),
                    ));
                    for line in text.lines().take(12) {
                        rows.push(meta_row(
                            file_idx,
                            &file.path,
                            format!("  {}", sanitize_diff_text(line)),
                        ));
                    }
                }
                CapturedContent::Text { text } if file.hunks.is_empty() && is_oversized => {
                    rows.push(meta_row(
                        file_idx,
                        &file.path,
                        "Oversized preview (bounded):".to_owned(),
                    ));
                    for line in text.lines().take(12) {
                        rows.push(meta_row(
                            file_idx,
                            &file.path,
                            format!("  {}", sanitize_diff_text(line)),
                        ));
                    }
                }
                _ => {}
            }
        }
    }
}

fn push_matching_comments(
    rows: &mut Vec<DiffDisplayRow>,
    file_idx: usize,
    path: &str,
    comments: &[ReviewComment],
    predicate: impl Fn(&ReviewComment) -> bool,
) {
    for comment in comments {
        if comment.path == path && predicate(comment) {
            push_comment_row(rows, file_idx, path, comment);
        }
    }
}

fn push_comment_row(
    rows: &mut Vec<DiffDisplayRow>,
    file_idx: usize,
    path: &str,
    comment: &ReviewComment,
) {
    let anchor_tag = format_anchor_tag(&comment.anchor);
    let text = if comment.stale {
        let path_prefix = if file_idx == usize::MAX {
            format!("{} ", one_line(path))
        } else {
            String::new()
        };
        let reason = comment
            .stale_reason
            .as_deref()
            .map(one_line)
            .unwrap_or_else(|| "target changed".into());
        let excerpt_preview = one_line(&comment.excerpt);
        if excerpt_preview.is_empty() {
            format!(
                "[{path_prefix}{anchor_tag} STALE] {} ({reason})",
                one_line(&comment.body)
            )
        } else {
            format!(
                "[{path_prefix}{anchor_tag} STALE] {} ({reason}; excerpt: \"{excerpt_preview}\")",
                one_line(&comment.body)
            )
        }
    } else {
        format!("[{anchor_tag}] {}", one_line(&comment.body))
    };
    rows.push(DiffDisplayRow {
        file_idx,
        path: path.to_owned(),
        kind: DiffRowKind::InlineComment {
            comment_id: comment.id.clone(),
        },
        search_text: text.to_ascii_lowercase(),
        text,
        comment_anchor: Some(comment.anchor.clone()),
        comment_excerpt: comment.excerpt.clone(),
    });
}

fn anchor_matches_diff_line(
    anchor: &CommentAnchor,
    kind: DiffLineKind,
    old_line: Option<usize>,
    new_line: Option<usize>,
) -> bool {
    match anchor {
        CommentAnchor::File => false,
        CommentAnchor::Line { side, line } => match side {
            CommentAnchorSide::New => new_line == Some(*line) && kind != DiffLineKind::Removed,
            CommentAnchorSide::Old => old_line == Some(*line) && kind == DiffLineKind::Removed,
        },
        CommentAnchor::Range { side, end_line, .. } => match side {
            CommentAnchorSide::New => new_line == Some(*end_line) && kind != DiffLineKind::Removed,
            CommentAnchorSide::Old => old_line == Some(*end_line) && kind == DiffLineKind::Removed,
        },
    }
}

pub fn format_anchor_tag(anchor: &CommentAnchor) -> String {
    match anchor {
        CommentAnchor::File => "file".to_owned(),
        CommentAnchor::Line { side, line } => {
            let prefix = match side {
                CommentAnchorSide::Old => "old L",
                CommentAnchorSide::New => "L",
            };
            format!("{prefix}{line}")
        }
        CommentAnchor::Range {
            side,
            start_line,
            end_line,
        } => {
            let prefix = match side {
                CommentAnchorSide::Old => "old L",
                CommentAnchorSide::New => "L",
            };
            format!("{prefix}{start_line}-{end_line}")
        }
    }
}

fn meta_row(file_idx: usize, path: &str, text: String) -> DiffDisplayRow {
    DiffDisplayRow {
        file_idx,
        path: path.to_owned(),
        kind: DiffRowKind::FileMeta,
        search_text: text.to_ascii_lowercase(),
        text,
        comment_anchor: Some(CommentAnchor::File),
        comment_excerpt: String::new(),
    }
}

fn spacer(file_idx: usize, path: &str) -> DiffDisplayRow {
    DiffDisplayRow {
        file_idx,
        path: path.to_owned(),
        kind: DiffRowKind::Spacer,
        text: String::new(),
        search_text: String::new(),
        comment_anchor: None,
        comment_excerpt: String::new(),
    }
}

fn sanitize_diff_text(raw: &str) -> String {
    shared_sanitize_diff_text(raw)
}

/// Resolves a [`CommentAnchor`] and excerpt across a range of `DiffDisplayRow` indices `[a..=b]`.
pub fn resolve_range_anchor(
    rows: &[DiffDisplayRow],
    a: usize,
    b: usize,
) -> Option<(String, CommentAnchor, String)> {
    let lo = a.min(b);
    let hi = a.max(b);
    let anchor_row = rows.get(lo)?;
    let path = anchor_row.path.clone();
    let mut new_lines = Vec::new();
    let mut old_lines = Vec::new();
    let mut excerpts = Vec::new();

    for row in rows.get(lo..=hi)? {
        if row.path != path {
            break;
        }
        if let DiffRowKind::DiffLine {
            kind,
            old_line,
            new_line,
            ..
        } = row.kind
        {
            let sigil = match kind {
                DiffLineKind::Context => ' ',
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
            };
            excerpts.push(format!("{sigil}{}", row.text));
            if let Some(n) = new_line {
                new_lines.push(n);
            }
            if let Some(o) = old_line {
                old_lines.push(o);
            }
        }
    }

    if let (Some(&min_n), Some(&max_n)) = (new_lines.iter().min(), new_lines.iter().max()) {
        let (anchor, excerpt) = if min_n == max_n {
            let excerpt = if excerpts.len() == 1 {
                anchor_row.comment_excerpt.clone()
            } else {
                excerpts.join("\n")
            };
            (
                CommentAnchor::Line {
                    side: CommentAnchorSide::New,
                    line: min_n,
                },
                excerpt,
            )
        } else {
            (
                CommentAnchor::Range {
                    side: CommentAnchorSide::New,
                    start_line: min_n,
                    end_line: max_n,
                },
                excerpts.join("\n"),
            )
        };
        return Some((path, anchor, excerpt));
    }

    if let (Some(&min_o), Some(&max_o)) = (old_lines.iter().min(), old_lines.iter().max()) {
        let (anchor, excerpt) = if min_o == max_o {
            let excerpt = if excerpts.len() == 1 {
                anchor_row.comment_excerpt.clone()
            } else {
                excerpts.join("\n")
            };
            (
                CommentAnchor::Line {
                    side: CommentAnchorSide::Old,
                    line: min_o,
                },
                excerpt,
            )
        } else {
            (
                CommentAnchor::Range {
                    side: CommentAnchorSide::Old,
                    start_line: min_o,
                    end_line: max_o,
                },
                excerpts.join("\n"),
            )
        };
        return Some((path, anchor, excerpt));
    }

    Some((
        path,
        CommentAnchor::File,
        anchor_row.comment_excerpt.clone(),
    ))
}
