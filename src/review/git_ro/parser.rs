//! Checked NUL-delimited Git output parsers and ref/OID validators.
//!
//! Rejects unsupported non-UTF-8 paths explicitly with `ReviewError::CheckoutUnavailable`
//! instead of silently applying lossy UTF-8 replacement characters.

use super::super::types::{FileMode, ReviewError};
use super::{GitStatusEntry, HeadState, StatusSnapshot, WorktreeEntry};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub mode: FileMode,
    pub oid: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiffTreeRawEntry {
    pub path: String,
    pub old_mode: Option<FileMode>,
    pub new_mode: Option<FileMode>,
    pub old_oid: Option<String>,
    pub new_oid: Option<String>,
}

pub fn validate_git_ref(raw: &str) -> Result<(), ReviewError> {
    if raw.is_empty()
        || raw.len() > 256
        || raw.starts_with('-')
        || raw.contains("..")
        || raw.contains("@{")
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(ReviewError::BaselineUnavailable(format!(
            "Unsafe or invalid Git ref `{raw}`."
        )));
    }
    Ok(())
}

pub(crate) fn validate_oid(oid: &str) -> Result<(), ReviewError> {
    if (oid.len() != 40 && oid.len() != 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ReviewError::GitFailed(format!(
            "Invalid Git object ID `{oid}`."
        )));
    }
    Ok(())
}

fn require_utf8_path(bytes: &[u8], context: &str) -> Result<String, ReviewError> {
    std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| {
        ReviewError::CheckoutUnavailable(format!("Unsupported non-UTF-8 path in {context}."))
    })
}

pub(crate) fn parse_status_porcelain_v2_z_checked(
    raw: &[u8],
) -> Result<StatusSnapshot, ReviewError> {
    let mut head = HeadState {
        head_oid: None,
        head_branch: None,
        upstream: None,
        detached: false,
        unborn: false,
    };
    let mut entries = Vec::new();
    let mut it = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
    while let Some(chunk) = it.next() {
        let line = require_utf8_path(chunk, "`git status` output")?;
        let Some((tag, rest)) = line.split_once(' ') else {
            continue;
        };
        match tag {
            "#" => {
                if let Some((hk, hv)) = rest.split_once(' ') {
                    match hk {
                        "branch.oid" => {
                            if hv == "(initial)" {
                                head.unborn = true;
                            } else {
                                head.head_oid = Some(hv.to_owned());
                            }
                        }
                        "branch.head" => {
                            if hv == "(detached)" {
                                head.detached = true;
                            } else {
                                head.head_branch = Some(hv.to_owned());
                            }
                        }
                        "branch.upstream" => {
                            head.upstream = Some(hv.to_owned());
                        }
                        _ => {}
                    }
                }
            }
            "1" => {
                let mut parts = rest.splitn(8, ' ');
                let (
                    Some(xy),
                    Some(_sub),
                    Some(mh),
                    Some(mi),
                    Some(mw),
                    Some(hh),
                    Some(hi),
                    Some(path),
                ) = (
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                )
                else {
                    continue;
                };
                let mut xy_chars = xy.chars();
                entries.push(GitStatusEntry {
                    x: xy_chars.next().unwrap_or('.'),
                    y: xy_chars.next().unwrap_or('.'),
                    path: path.to_owned(),
                    orig_path: None,
                    head_mode: FileMode::from_git_mode_str(mh),
                    index_mode: FileMode::from_git_mode_str(mi),
                    worktree_mode: FileMode::from_git_mode_str(mw),
                    head_oid: non_zero_oid(hh),
                    index_oid: non_zero_oid(hi),
                    untracked: false,
                    unmerged: false,
                });
            }
            "2" => {
                let orig = match it.next() {
                    Some(bytes) => Some(require_utf8_path(bytes, "`git status` rename source")?),
                    None => None,
                };
                let mut parts = rest.splitn(9, ' ');
                let (
                    Some(xy),
                    Some(_sub),
                    Some(mh),
                    Some(mi),
                    Some(mw),
                    Some(hh),
                    Some(hi),
                    Some(_score),
                    Some(path),
                ) = (
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                )
                else {
                    continue;
                };
                let mut xy_chars = xy.chars();
                entries.push(GitStatusEntry {
                    x: xy_chars.next().unwrap_or('.'),
                    y: xy_chars.next().unwrap_or('.'),
                    path: path.to_owned(),
                    orig_path: orig,
                    head_mode: FileMode::from_git_mode_str(mh),
                    index_mode: FileMode::from_git_mode_str(mi),
                    worktree_mode: FileMode::from_git_mode_str(mw),
                    head_oid: non_zero_oid(hh),
                    index_oid: non_zero_oid(hi),
                    untracked: false,
                    unmerged: false,
                });
            }
            "u" => {
                let mut parts = rest.splitn(10, ' ');
                let (
                    Some(xy),
                    Some(_sub),
                    Some(_m1),
                    Some(_m2),
                    Some(_m3),
                    Some(mw),
                    Some(_h1),
                    Some(_h2),
                    Some(_h3),
                    Some(path),
                ) = (
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    parts.next(),
                )
                else {
                    continue;
                };
                let mut xy_chars = xy.chars();
                entries.push(GitStatusEntry {
                    x: xy_chars.next().unwrap_or('U'),
                    y: xy_chars.next().unwrap_or('U'),
                    path: path.to_owned(),
                    orig_path: None,
                    head_mode: None,
                    index_mode: None,
                    worktree_mode: FileMode::from_git_mode_str(mw),
                    head_oid: None,
                    index_oid: None,
                    untracked: false,
                    unmerged: true,
                });
            }
            "?" if !rest.ends_with('/') => {
                entries.push(GitStatusEntry {
                    x: '?',
                    y: '?',
                    path: rest.to_owned(),
                    orig_path: None,
                    head_mode: None,
                    index_mode: None,
                    worktree_mode: None,
                    head_oid: None,
                    index_oid: None,
                    untracked: true,
                    unmerged: false,
                });
            }
            _ => {}
        }
    }
    Ok(StatusSnapshot {
        head,
        entries,
        raw_bytes: raw.to_vec(),
    })
}

pub fn parse_status_porcelain_v2_z(raw: &[u8]) -> StatusSnapshot {
    parse_status_porcelain_v2_z_checked(raw).unwrap_or_else(|_| StatusSnapshot {
        head: HeadState {
            head_oid: None,
            head_branch: None,
            upstream: None,
            detached: false,
            unborn: false,
        },
        entries: Vec::new(),
        raw_bytes: raw.to_vec(),
    })
}

pub(crate) fn parse_worktree_list_z_checked(raw: &[u8]) -> Result<Vec<WorktreeEntry>, ReviewError> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;

    for token in raw.split(|&b| b == 0) {
        if token.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        let line = require_utf8_path(token, "`git worktree list` output")?;
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeEntry {
                path: PathBuf::from(path),
                head_oid: None,
                branch: None,
                detached: false,
                bare: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(oid) = line.strip_prefix("HEAD ") {
                entry.head_oid = Some(oid.to_owned());
            } else if let Some(branch) = line.strip_prefix("branch ") {
                entry.branch = Some(
                    branch
                        .strip_prefix("refs/heads/")
                        .unwrap_or(branch)
                        .to_owned(),
                );
            } else if line == "detached" {
                entry.detached = true;
            } else if line == "bare" {
                entry.bare = true;
            }
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    Ok(entries)
}

pub(crate) fn parse_tree_entries_z(
    stdout: &[u8],
) -> Result<BTreeMap<String, TreeEntry>, ReviewError> {
    let mut map = BTreeMap::new();
    for record in stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = std::str::from_utf8(&record[..tab_pos])
            .map_err(|_| ReviewError::GitFailed("Non-UTF-8 metadata in `git ls-tree`.".into()))?;
        let path = require_utf8_path(&record[tab_pos + 1..], "`git ls-tree`")?;
        let mut parts = meta.split_whitespace();
        let Some(mode_str) = parts.next() else {
            continue;
        };
        let _kind = parts.next();
        let Some(oid) = parts.next() else {
            continue;
        };
        if let Some(mode) = FileMode::from_git_mode_str(mode_str) {
            map.insert(
                path.clone(),
                TreeEntry {
                    path,
                    mode,
                    oid: oid.to_owned(),
                },
            );
        }
    }
    Ok(map)
}

pub(crate) fn parse_diff_tree_paths_z(stdout: &[u8]) -> Result<Vec<String>, ReviewError> {
    let mut out = Vec::new();
    for raw in stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        out.push(require_utf8_path(raw, "`git diff-tree`")?);
    }
    Ok(out)
}

pub(crate) fn parse_diff_tree_raw_z(stdout: &[u8]) -> Result<Vec<DiffTreeRawEntry>, ReviewError> {
    let mut out = Vec::new();
    let mut it = stdout.split(|&b| b == 0).filter(|s| !s.is_empty());
    while let Some(meta_bytes) = it.next() {
        let meta = std::str::from_utf8(meta_bytes)
            .map_err(|_| ReviewError::GitFailed("Non-UTF-8 metadata in `git diff-tree`.".into()))?;
        let Some(rest) = meta.strip_prefix(':') else {
            continue;
        };
        let Some(path_bytes) = it.next() else {
            break;
        };
        let path = require_utf8_path(path_bytes, "`git diff-tree`")?;
        let mut parts = rest.split_whitespace();
        let (Some(old_mode_s), Some(new_mode_s), Some(old_oid_s), Some(new_oid_s), Some(_status)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        out.push(DiffTreeRawEntry {
            path,
            old_mode: FileMode::from_git_mode_str(old_mode_s),
            new_mode: FileMode::from_git_mode_str(new_mode_s),
            old_oid: non_zero_oid(old_oid_s),
            new_oid: non_zero_oid(new_oid_s),
        });
    }
    Ok(out)
}

fn non_zero_oid(raw: &str) -> Option<String> {
    if raw.bytes().all(|b| b == b'0') {
        None
    } else {
        Some(raw.to_owned())
    }
}
