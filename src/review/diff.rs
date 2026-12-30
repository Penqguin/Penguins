//! Pure-Rust unified diff generation and generated/lockfile classification.
//!
//! Generates standard unified diff hunks with exact 1-based old/new line coordinates
//! directly in memory so untracked files and uncommitted baselines can be diffed without
//! writing Git objects or temporary index entries.

use super::types::{CollapseHint, DiffHunk, DiffLine, DiffLineKind, DiffLineStats};
use std::path::Path;

const DEFAULT_CONTEXT_LINES: usize = 3;
const MAX_MYERS_LINES: usize = 12_000;
const MAX_MYERS_EDIT_SCRIPT: usize = 4_000;

#[derive(Clone, Copy, Debug)]
struct TextLine<'a> {
    text: &'a str,
    missing_eof_newline: bool,
}

fn split_text_lines(text: &str) -> Vec<TextLine<'_>> {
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
            lines.push(TextLine {
                text: &text[start..end],
                missing_eof_newline: false,
            });
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        lines.push(TextLine {
            text: &text[start..],
            missing_eof_newline: true,
        });
    }
    lines
}

/// Counts lines in `text` without allocating line slices.
pub fn count_text_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let bytes = text.as_bytes();
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

fn myers_diff<'a>(old: &[TextLine<'a>], new: &[TextLine<'a>]) -> Option<Vec<EditOp>> {
    let n = old.len();
    let m = new.len();
    if n == 0 && m == 0 {
        return Some(Vec::new());
    }
    if n + m > MAX_MYERS_LINES {
        return None;
    }
    let buf_len = (MAX_MYERS_EDIT_SCRIPT / 2 + 2) * 2 + 3;
    let mut vf = vec![0isize; buf_len];
    let mut vb = vec![0isize; buf_len];
    let mut ops = Vec::with_capacity(n.max(m));
    myers_linear(
        old,
        0,
        new,
        0,
        MAX_MYERS_EDIT_SCRIPT,
        &mut vf,
        &mut vb,
        &mut ops,
    )?;
    Some(ops)
}

#[allow(clippy::too_many_arguments)]
fn myers_linear<'a>(
    old: &[TextLine<'a>],
    old_off: usize,
    new: &[TextLine<'a>],
    new_off: usize,
    edit_budget: usize,
    vf: &mut [isize],
    vb: &mut [isize],
    ops: &mut Vec<EditOp>,
) -> Option<usize> {
    let mut prefix = 0usize;
    let min_len = old.len().min(new.len());
    while prefix < min_len && old[prefix].text == new[prefix].text {
        ops.push(EditOp::Equal(old_off + prefix, new_off + prefix));
        prefix += 1;
    }

    let mut suffix = 0usize;
    let rem_old = old.len() - prefix;
    let rem_new = new.len() - prefix;
    let rem_min = rem_old.min(rem_new);
    while suffix < rem_min && old[old.len() - 1 - suffix].text == new[new.len() - 1 - suffix].text {
        suffix += 1;
    }

    let mid_old = &old[prefix..old.len() - suffix];
    let mid_new = &new[prefix..new.len() - suffix];
    let mid_old_off = old_off + prefix;
    let mid_new_off = new_off + prefix;

    let cost = if mid_old.is_empty() && mid_new.is_empty() {
        0
    } else if mid_old.is_empty() {
        if mid_new.len() > edit_budget {
            return None;
        }
        for j in 0..mid_new.len() {
            ops.push(EditOp::Insert(mid_new_off + j));
        }
        mid_new.len()
    } else if mid_new.is_empty() {
        if mid_old.len() > edit_budget {
            return None;
        }
        for i in 0..mid_old.len() {
            ops.push(EditOp::Delete(mid_old_off + i));
        }
        mid_old.len()
    } else {
        let (xs, ys, xe, ye, _) = find_middle_snake(mid_old, mid_new, edit_budget, vf, vb)?;
        let left_cost = myers_linear(
            &mid_old[..xs],
            mid_old_off,
            &mid_new[..ys],
            mid_new_off,
            edit_budget,
            vf,
            vb,
            ops,
        )?;
        for idx in 0..(xe - xs) {
            ops.push(EditOp::Equal(
                mid_old_off + xs + idx,
                mid_new_off + ys + idx,
            ));
        }
        let right_cost = myers_linear(
            &mid_old[xe..],
            mid_old_off + xe,
            &mid_new[ye..],
            mid_new_off + ye,
            edit_budget.saturating_sub(left_cost),
            vf,
            vb,
            ops,
        )?;
        left_cost + right_cost
    };

    let suf_old_start = old.len() - suffix;
    let suf_new_start = new.len() - suffix;
    for k in 0..suffix {
        ops.push(EditOp::Equal(
            old_off + suf_old_start + k,
            new_off + suf_new_start + k,
        ));
    }
    Some(cost)
}

fn find_middle_snake<'a>(
    old: &[TextLine<'a>],
    new: &[TextLine<'a>],
    max_edit_budget: usize,
    vf: &mut [isize],
    vb: &mut [isize],
) -> Option<(usize, usize, usize, usize, usize)> {
    let n = old.len();
    let m = new.len();
    let delta = n as isize - m as isize;
    let odd = (delta & 1) != 0;
    let max_d = (n + m).div_ceil(2).min(max_edit_budget / 2 + 1);
    let offset = max_d as isize + 1;
    let used_width = max_d * 2 + 3;
    vf[..used_width].fill(0);
    vb[..used_width].fill(0);

    for d in 0..=max_d {
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let mut x = if k == -d_i
                || (k != d_i && vf[(k - 1 + offset) as usize] < vf[(k + 1 + offset) as usize])
            {
                vf[(k + 1 + offset) as usize]
            } else {
                vf[(k - 1 + offset) as usize] + 1
            };
            let mut y = x - k;
            let x_start = x;
            let y_start = y;
            while x >= 0
                && y >= 0
                && (x as usize) < n
                && (y as usize) < m
                && old[x as usize].text == new[y as usize].text
            {
                x += 1;
                y += 1;
            }
            vf[(k + offset) as usize] = x;

            if odd {
                let c = delta - k;
                if c >= -(d_i - 1) && c <= (d_i - 1) {
                    let x_back = n as isize - vb[(c + offset) as usize];
                    if x_start >= 0
                        && y_start >= 0
                        && (x as usize) <= n
                        && (y as usize) <= m
                        && x >= x_back
                    {
                        let cost = 2 * d - 1;
                        if cost > max_edit_budget {
                            return None;
                        }
                        return Some((
                            x_start as usize,
                            y_start as usize,
                            x as usize,
                            y as usize,
                            cost,
                        ));
                    }
                }
            }
            k += 2;
        }

        let mut c = -d_i;
        while c <= d_i {
            let mut xr = if c == -d_i
                || (c != d_i && vb[(c - 1 + offset) as usize] < vb[(c + 1 + offset) as usize])
            {
                vb[(c + 1 + offset) as usize]
            } else {
                vb[(c - 1 + offset) as usize] + 1
            };
            let mut yr = xr - c;
            let xr_start = xr;
            let yr_start = yr;
            while xr >= 0
                && yr >= 0
                && (xr as usize) < n
                && (yr as usize) < m
                && old[n - 1 - xr as usize].text == new[m - 1 - yr as usize].text
            {
                xr += 1;
                yr += 1;
            }
            vb[(c + offset) as usize] = xr;

            if !odd {
                let k = delta - c;
                if k >= -d_i && k <= d_i {
                    let x_fwd = vf[(k + offset) as usize];
                    let x_back_start = n as isize - xr;
                    let y_back_start = m as isize - yr;
                    if x_back_start >= 0
                        && y_back_start >= 0
                        && xr_start >= 0
                        && yr_start >= 0
                        && (xr_start as usize) <= n
                        && (yr_start as usize) <= m
                        && x_fwd >= x_back_start
                    {
                        let cost = 2 * d;
                        if cost > max_edit_budget {
                            return None;
                        }
                        return Some((
                            x_back_start as usize,
                            y_back_start as usize,
                            (n as isize - xr_start) as usize,
                            (m as isize - yr_start) as usize,
                            cost,
                        ));
                    }
                }
            }
            c += 2;
        }
    }
    None
}

pub struct ComputedDiff {
    pub hunks: Vec<DiffHunk>,
    pub stats: DiffLineStats,
    pub truncated: bool,
}

/// Computes unified diff hunks and line stats between `old_text` and `new_text`.
pub fn compute_unified_diff(old_text: &str, new_text: &str, max_diff_lines: usize) -> ComputedDiff {
    compute_unified_diff_bounded(old_text, new_text, max_diff_lines, usize::MAX)
}

/// Computes unified diff hunks bounded by both line count and emitted hunk byte budget.
pub fn compute_unified_diff_bounded(
    old_text: &str,
    new_text: &str,
    max_diff_lines: usize,
    max_diff_bytes: usize,
) -> ComputedDiff {
    if max_diff_lines == 0 || max_diff_bytes == 0 {
        let old_count = count_text_lines(old_text);
        let new_count = count_text_lines(new_text);
        if old_text == new_text {
            return ComputedDiff {
                hunks: Vec::new(),
                stats: DiffLineStats::default(),
                truncated: false,
            };
        }
        return ComputedDiff {
            hunks: Vec::new(),
            stats: DiffLineStats {
                added_lines: new_count,
                removed_lines: old_count,
            },
            truncated: true,
        };
    }

    let old_lines = split_text_lines(old_text);
    let new_lines = split_text_lines(new_text);

    if old_lines.len() + new_lines.len() > max_diff_lines {
        return ComputedDiff {
            hunks: Vec::new(),
            stats: DiffLineStats {
                added_lines: new_lines.len(),
                removed_lines: old_lines.len(),
            },
            truncated: true,
        };
    }

    let Some(ops) = myers_diff(&old_lines, &new_lines) else {
        return ComputedDiff {
            hunks: Vec::new(),
            stats: DiffLineStats {
                added_lines: new_lines.len(),
                removed_lines: old_lines.len(),
            },
            truncated: true,
        };
    };

    // Track whether a trailing-newline-only change happened on an equal final line.
    let trailing_eol_differs = old_lines
        .last()
        .zip(new_lines.last())
        .is_some_and(|(o, n)| o.text == n.text && o.missing_eof_newline != n.missing_eof_newline);

    let mut diff_items: Vec<DiffLine> = Vec::with_capacity(ops.len());
    let mut is_change: Vec<bool> = Vec::with_capacity(ops.len());
    let mut stats = DiffLineStats::default();

    for (pos, op) in ops.iter().enumerate() {
        let is_last = pos + 1 == ops.len();
        match *op {
            EditOp::Equal(oi, ni) => {
                if is_last && trailing_eol_differs {
                    stats.removed_lines += 1;
                    stats.added_lines += 1;
                    diff_items.push(DiffLine {
                        kind: DiffLineKind::Removed,
                        old_line: Some(oi + 1),
                        new_line: None,
                        text: old_lines[oi].text.to_owned(),
                        no_trailing_newline: old_lines[oi].missing_eof_newline,
                    });
                    is_change.push(true);
                    diff_items.push(DiffLine {
                        kind: DiffLineKind::Added,
                        old_line: None,
                        new_line: Some(ni + 1),
                        text: new_lines[ni].text.to_owned(),
                        no_trailing_newline: new_lines[ni].missing_eof_newline,
                    });
                    is_change.push(true);
                } else {
                    diff_items.push(DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(oi + 1),
                        new_line: Some(ni + 1),
                        text: new_lines[ni].text.to_owned(),
                        no_trailing_newline: new_lines[ni].missing_eof_newline,
                    });
                    is_change.push(false);
                }
            }
            EditOp::Delete(oi) => {
                stats.removed_lines += 1;
                diff_items.push(DiffLine {
                    kind: DiffLineKind::Removed,
                    old_line: Some(oi + 1),
                    new_line: None,
                    text: old_lines[oi].text.to_owned(),
                    no_trailing_newline: old_lines[oi].missing_eof_newline,
                });
                is_change.push(true);
            }
            EditOp::Insert(ni) => {
                stats.added_lines += 1;
                diff_items.push(DiffLine {
                    kind: DiffLineKind::Added,
                    old_line: None,
                    new_line: Some(ni + 1),
                    text: new_lines[ni].text.to_owned(),
                    no_trailing_newline: new_lines[ni].missing_eof_newline,
                });
                is_change.push(true);
            }
        }
    }

    let change_indices: Vec<usize> = is_change
        .iter()
        .enumerate()
        .filter_map(|(i, changed)| changed.then_some(i))
        .collect();
    if change_indices.is_empty() {
        return ComputedDiff {
            hunks: Vec::new(),
            stats,
            truncated: false,
        };
    }

    let mut windows: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(DEFAULT_CONTEXT_LINES);
        let end = (idx + DEFAULT_CONTEXT_LINES + 1).min(diff_items.len());
        if let Some((_, prev_end)) = windows.last_mut()
            && start <= *prev_end
        {
            *prev_end = (*prev_end).max(end);
        } else {
            windows.push((start, end));
        }
    }

    let mut hunks = Vec::with_capacity(windows.len());
    let mut emitted_bytes = 0usize;
    let mut emitted_lines = 0usize;
    for (start, end) in windows {
        let slice = &diff_items[start..end];
        let old_count = slice.iter().filter(|l| l.old_line.is_some()).count();
        let new_count = slice.iter().filter(|l| l.new_line.is_some()).count();
        let old_start = slice
            .iter()
            .find_map(|l| l.old_line)
            .unwrap_or_else(|| next_line_anchor(&diff_items, start, true));
        let new_start = slice
            .iter()
            .find_map(|l| l.new_line)
            .unwrap_or_else(|| next_line_anchor(&diff_items, start, false));
        let header = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@");
        let hunk_bytes = header.len() + slice.iter().map(|l| l.text.len() + 1).sum::<usize>();
        if emitted_bytes.saturating_add(hunk_bytes) > max_diff_bytes
            || emitted_lines.saturating_add(slice.len()) > max_diff_lines
        {
            return ComputedDiff {
                hunks,
                stats,
                truncated: true,
            };
        }
        emitted_bytes += hunk_bytes;
        emitted_lines += slice.len();
        hunks.push(DiffHunk {
            old_start,
            old_count,
            new_start,
            new_count,
            header,
            lines: slice.to_vec(),
        });
    }

    ComputedDiff {
        hunks,
        stats,
        truncated: false,
    }
}

fn next_line_anchor(items: &[DiffLine], start: usize, old_side: bool) -> usize {
    for item in items[..start].iter().rev() {
        let num = if old_side {
            item.old_line
        } else {
            item.new_line
        };
        if let Some(n) = num {
            return n;
        }
    }
    0
}

/// Classifies generated artifacts and lockfiles for Phase 2 default-collapsed presentation.
pub fn collapse_hint_for_path(path: &str, is_binary: bool, is_oversized: bool) -> CollapseHint {
    if is_binary {
        return CollapseHint::Binary;
    }
    if is_oversized {
        return CollapseHint::Oversized;
    }
    if is_generated_or_lockfile(path) {
        return CollapseHint::GeneratedOrLockfile;
    }
    CollapseHint::None
}

pub fn is_generated_or_lockfile(path: &str) -> bool {
    let file_name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    matches!(
        file_name,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "Pipfile.lock"
            | "Gemfile.lock"
            | "composer.lock"
            | "go.sum"
            | "flake.lock"
            | "Podfile.lock"
    ) || file_name.ends_with(".min.js")
        || file_name.ends_with(".min.css")
        || file_name.ends_with(".pb.go")
        || file_name.contains(".generated.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_generates_accurate_hunks_and_context() {
        let old = "one\ntwo\nthree\nfour\nfive\nsix\n";
        let new = "one\ntwo\nTHREE\nfour\nfive\nsix\nseven\n";
        let diff = compute_unified_diff(old, new, 1000);
        assert!(!diff.truncated);
        assert_eq!(diff.stats.added_lines, 2);
        assert_eq!(diff.stats.removed_lines, 1);
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(diff.hunks[0].header, "@@ -1,6 +1,7 @@");
    }

    #[test]
    fn unified_diff_splits_distant_changes_into_separate_hunks() {
        let old = (1..=20)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = (1..=20)
            .map(|i| match i {
                2 => "LINE-2".to_owned(),
                19 => "LINE-19".to_owned(),
                _ => format!("line-{i}"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        let diff = compute_unified_diff(&old, &new, 1000);
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(diff.stats.added_lines, 2);
        assert_eq!(diff.stats.removed_lines, 2);
    }

    #[test]
    fn linear_myers_matches_lcs_distance_and_bounds_edit_budget() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u8 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % 5) as u8
        };
        let tokens = ["a", "b", "c", "d", "e"];
        for case in 0..120 {
            let n = (case % 15) + 1;
            let m = ((case * 3) % 15) + 1;
            let old_s: Vec<&str> = (0..n).map(|_| tokens[next_u8() as usize]).collect();
            let new_s: Vec<&str> = (0..m).map(|_| tokens[next_u8() as usize]).collect();
            let old_text = old_s.join("\n");
            let new_text = new_s.join("\n");
            let old_lines = split_text_lines(&old_text);
            let new_lines = split_text_lines(&new_text);

            let ops = myers_diff(&old_lines, &new_lines).expect("small input fits budget");
            let mut rec_old = Vec::new();
            let mut rec_new = Vec::new();
            let mut edits = 0usize;
            for op in &ops {
                match *op {
                    EditOp::Equal(oi, ni) => {
                        assert_eq!(old_lines[oi].text, new_lines[ni].text);
                        rec_old.push(old_lines[oi].text);
                        rec_new.push(new_lines[ni].text);
                    }
                    EditOp::Delete(oi) => {
                        rec_old.push(old_lines[oi].text);
                        edits += 1;
                    }
                    EditOp::Insert(ni) => {
                        rec_new.push(new_lines[ni].text);
                        edits += 1;
                    }
                }
            }
            assert_eq!(rec_old, old_s);
            assert_eq!(rec_new, new_s);

            // Reference O(NM) edit distance
            let mut dp = vec![vec![0usize; m + 1]; n + 1];
            for (i, row) in dp.iter_mut().enumerate() {
                row[0] = i;
            }
            for (j, cell) in dp[0].iter_mut().enumerate() {
                *cell = j;
            }
            for i in 1..=n {
                for j in 1..=m {
                    dp[i][j] = if old_s[i - 1] == new_s[j - 1] {
                        dp[i - 1][j - 1]
                    } else {
                        1 + dp[i - 1][j].min(dp[i][j - 1])
                    };
                }
            }
            assert_eq!(edits, dp[n][m], "case {case} non-minimal edit script");
        }

        // Edit script > MAX_MYERS_EDIT_SCRIPT truncates cleanly instead of OOMing.
        let big_old = (0..2500)
            .map(|i| format!("o-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let big_new = (0..2500)
            .map(|i| format!("n-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let big = compute_unified_diff(&big_old, &big_new, 10_000);
        assert!(big.truncated);
        assert!(big.hunks.is_empty());
    }
}
