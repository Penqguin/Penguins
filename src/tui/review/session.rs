//! Per-Thread review session state, cursor/scroll preservation, and diff row indexing.

use super::ReviewFocus;
use super::diff_view::{DiffDisplayRow, DiffRowKind, build_diff_rows};
use crate::review::{
    CollapseHint, FileVersionDigest, NewerChangesNotice, PendingReviewDelivery,
    PersistedThreadReview, ReviewComment, ReviewMergeBase, ReviewScope, ReviewSnapshot,
    ReviewWatchTarget, ReviewedBaseline, reattach_comments, sync_viewed_files_with_snapshot,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

pub struct ThreadReviewSession {
    pub snapshot: ReviewSnapshot,
    pub(crate) watch_target: Arc<ReviewWatchTarget>,
    pub(crate) merge_base: ReviewMergeBase,
    pub scope: ReviewScope,
    pub remembered_base: Option<String>,
    pub fallback_turn_id: Option<String>,
    pub selected_file_idx: usize,
    pub collapsed_files: BTreeSet<String>,
    pub known_paths: BTreeSet<String>,
    pub viewed_files: BTreeMap<String, Option<FileVersionDigest>>,
    pub persisted_viewed_files: BTreeMap<String, FileVersionDigest>,
    pub comments: Vec<ReviewComment>,
    pub pending_delivery: Option<PendingReviewDelivery>,
    pub reviewed_baseline: Option<ReviewedBaseline>,
    pub newer_changes: Option<NewerChangesNotice>,
    pub persistence_warning: Option<String>,
    pub ui_dirty: bool,
    pub pending_save_at: Option<Instant>,
    pub focus: ReviewFocus,
    pub nav_scroll: usize,
    pub diff_scroll: usize,
    pub diff_cursor: usize,
    pub visual_anchor: Option<usize>,
    pub navigator_open: Option<bool>,
    pub search_query: String,
    pub search_matches: Vec<usize>,
    pub search_match_idx: usize,
    pub rows: Vec<DiffDisplayRow>,
}

impl ThreadReviewSession {
    pub fn from_snapshot(
        snapshot: ReviewSnapshot,
        scope: ReviewScope,
        remembered_base: Option<String>,
        fallback_turn_id: Option<String>,
    ) -> Self {
        let mut collapsed_files = BTreeSet::new();
        let mut known_paths = BTreeSet::new();
        for file in &snapshot.files {
            known_paths.insert(file.path.clone());
            if file.collapse_hint != CollapseHint::None {
                collapsed_files.insert(file.path.clone());
            }
        }
        let comments = Vec::new();
        let rows = build_diff_rows(&snapshot, &collapsed_files, &comments);
        let watch_target = Arc::new(ReviewWatchTarget::from_snapshot(&snapshot));
        Self {
            snapshot,
            watch_target,
            merge_base: ReviewMergeBase::default(),
            scope,
            remembered_base,
            fallback_turn_id,
            selected_file_idx: 0,
            collapsed_files,
            known_paths,
            viewed_files: BTreeMap::new(),
            persisted_viewed_files: BTreeMap::new(),
            comments,
            pending_delivery: None,
            reviewed_baseline: None,
            newer_changes: None,
            persistence_warning: None,
            ui_dirty: false,
            pending_save_at: None,
            focus: ReviewFocus::Diff,
            nav_scroll: 0,
            diff_scroll: 0,
            diff_cursor: 0,
            visual_anchor: None,
            navigator_open: None,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_match_idx: 0,
            rows,
        }
    }

    pub fn init_from_persisted_record(&mut self, record: PersistedThreadReview) {
        self.merge_base = ReviewMergeBase::from_record(&record);
        self.pending_delivery = record.pending_delivery;
        self.reviewed_baseline = record.reviewed_baseline;
        self.persisted_viewed_files = record.viewed_files;
        self.viewed_files =
            sync_viewed_files_with_snapshot(&mut self.persisted_viewed_files, &self.snapshot);
        self.comments = record.comments;
        reattach_comments(&mut self.comments, &self.snapshot);
        self.rebuild_rows();
    }

    pub fn apply_refreshed_snapshot(&mut self, snapshot: ReviewSnapshot) {
        let prev_path = self
            .snapshot
            .files
            .get(self.selected_file_idx)
            .map(|f| f.path.clone());
        let prev_cursor_row = self.rows.get(self.diff_cursor).cloned();
        let prev_viewport_offset = self.diff_cursor.saturating_sub(self.diff_scroll);
        let prev_offset_in_file = prev_cursor_row.as_ref().and_then(|row| {
            self.snapshot
                .files
                .iter()
                .position(|f| f.path == row.path)
                .and_then(|idx| self.file_header_row(idx))
                .map(|hdr| self.diff_cursor.saturating_sub(hdr))
        });

        let mut new_known = BTreeSet::new();
        for file in &snapshot.files {
            new_known.insert(file.path.clone());
            if !self.known_paths.contains(&file.path) && file.collapse_hint != CollapseHint::None {
                self.collapsed_files.insert(file.path.clone());
            }
        }
        self.collapsed_files.retain(|p| new_known.contains(p));

        // Carry explicit viewed status across scopes/refreshes only for matching file versions;
        // also honor any unhashable in-session toggle if the snapshot_id did not change.
        let mut active_viewed =
            sync_viewed_files_with_snapshot(&mut self.persisted_viewed_files, &snapshot);
        if self.snapshot.snapshot_id == snapshot.snapshot_id {
            for file in &snapshot.files {
                if matches!(self.viewed_files.get(&file.path), Some(None)) {
                    active_viewed.entry(file.path.clone()).or_insert(None);
                }
            }
        }
        self.viewed_files = active_viewed;

        // Reattach comments only to unambiguous targets and preserve original excerpts when stale.
        reattach_comments(&mut self.comments, &snapshot);
        self.newer_changes = None;
        self.known_paths = new_known;
        self.watch_target = Arc::new(ReviewWatchTarget::from_snapshot(&snapshot));
        self.snapshot = snapshot;
        self.selected_file_idx = prev_path
            .as_deref()
            .and_then(|p| self.snapshot.files.iter().position(|f| f.path == p))
            .unwrap_or_else(|| {
                self.selected_file_idx
                    .min(self.snapshot.files.len().saturating_sub(1))
            });
        self.visual_anchor = None;
        self.rebuild_rows();
        self.restore_cursor_row(
            prev_cursor_row.as_ref(),
            prev_viewport_offset,
            prev_offset_in_file,
        );
        self.clamp_cursors();
        self.sync_selected_file_from_cursor();
        self.ui_dirty = true;
    }

    /// Reconciles this session with a committed [`PersistedThreadReview`] returned from the store
    /// (including comments, viewed progress, or collapsed files merged from concurrent panes).
    pub fn apply_persisted_sync(&mut self, saved: &PersistedThreadReview) {
        self.merge_base = ReviewMergeBase::from_record(saved);
        self.pending_delivery = saved.pending_delivery.clone();
        self.reviewed_baseline = saved.reviewed_baseline.clone();

        let comments_changed = self.comments != saved.comments;
        let viewed_changed = self.persisted_viewed_files != saved.viewed_files;
        let next_collapsed = saved.ui_state.as_ref().map(|u| {
            u.collapsed_files
                .iter()
                .filter(|p| self.known_paths.contains(*p))
                .cloned()
                .collect::<BTreeSet<_>>()
        });
        let collapsed_changed = next_collapsed
            .as_ref()
            .is_some_and(|next| *next != self.collapsed_files);

        if comments_changed || viewed_changed || collapsed_changed {
            let prev_cursor_row = self.rows.get(self.diff_cursor).cloned();
            let prev_viewport_offset = self.diff_cursor.saturating_sub(self.diff_scroll);
            if comments_changed {
                self.comments = saved.comments.clone();
                reattach_comments(&mut self.comments, &self.snapshot);
            }
            if viewed_changed {
                self.persisted_viewed_files = saved.viewed_files.clone();
                let mut active_viewed = sync_viewed_files_with_snapshot(
                    &mut self.persisted_viewed_files,
                    &self.snapshot,
                );
                for file in &self.snapshot.files {
                    if matches!(self.viewed_files.get(&file.path), Some(None)) {
                        active_viewed.entry(file.path.clone()).or_insert(None);
                    }
                }
                self.viewed_files = active_viewed;
            }
            if let Some(collapsed) = next_collapsed {
                self.collapsed_files = collapsed;
            }
            self.rebuild_rows();
            self.restore_cursor_row(prev_cursor_row.as_ref(), prev_viewport_offset, None);
            self.clamp_cursors();
            self.sync_selected_file_from_cursor();
        }
        self.persistence_warning = None;
        self.ui_dirty = false;
        self.pending_save_at = None;
    }

    fn restore_cursor_row(
        &mut self,
        prev_cursor_row: Option<&DiffDisplayRow>,
        prev_viewport_offset: usize,
        prev_offset_in_file: Option<usize>,
    ) {
        let Some(prev_row) = prev_cursor_row else {
            return;
        };
        if prev_row.path.is_empty() {
            return;
        }
        let matched_line_row = match prev_row.kind {
            DiffRowKind::DiffLine {
                kind,
                old_line,
                new_line,
                ..
            } => self.rows.iter().position(|r| {
                r.path == prev_row.path
                    && matches!(
                        r.kind,
                        DiffRowKind::DiffLine {
                            kind: rk,
                            old_line: ro,
                            new_line: rn,
                            ..
                        } if rk == kind
                            && ((new_line.is_some() && rn == new_line)
                                || (new_line.is_none() && ro == old_line))
                    )
            }),
            DiffRowKind::FileHeader => self
                .snapshot
                .files
                .iter()
                .position(|f| f.path == prev_row.path)
                .and_then(|idx| self.file_header_row(idx)),
            DiffRowKind::InlineComment { ref comment_id } => self.rows.iter().position(|r| {
                matches!(&r.kind, DiffRowKind::InlineComment { comment_id: id } if id == comment_id)
            }),
            _ => None,
        };

        if let Some(target_row) = matched_line_row {
            self.diff_cursor = target_row;
            self.diff_scroll = target_row.saturating_sub(prev_viewport_offset);
        } else if let Some(new_idx) = self
            .snapshot
            .files
            .iter()
            .position(|f| f.path == prev_row.path)
            && let Some(hdr) = self.file_header_row(new_idx)
        {
            let file_end = self.rows[hdr..]
                .iter()
                .position(|r| r.file_idx != new_idx)
                .map_or(self.rows.len().saturating_sub(1), |rel| {
                    hdr + rel.saturating_sub(1)
                });
            let desired = hdr + prev_offset_in_file.unwrap_or(0);
            self.diff_cursor = desired.min(file_end);
            self.diff_scroll = self.diff_cursor.saturating_sub(prev_viewport_offset);
        }
    }

    pub fn rebuild_rows(&mut self) {
        self.rows = build_diff_rows(&self.snapshot, &self.collapsed_files, &self.comments);
        self.recompute_search_matches();
        self.clamp_cursors();
    }

    pub fn is_file_viewed(&self, path: &str) -> bool {
        self.viewed_files.contains_key(path)
    }

    pub fn viewed_count(&self) -> usize {
        self.snapshot
            .files
            .iter()
            .filter(|f| self.viewed_files.contains_key(&f.path))
            .count()
    }

    pub fn comment_count_for(&self, path: &str) -> usize {
        self.comments.iter().filter(|c| c.path == path).count()
    }

    pub fn stale_comment_count_for(&self, path: &str) -> usize {
        self.comments
            .iter()
            .filter(|c| c.path == path && c.stale)
            .count()
    }

    pub fn file_header_row(&self, file_idx: usize) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| r.file_idx == file_idx && r.is_file_header())
    }

    pub fn sync_selected_file_from_cursor(&mut self) {
        if let Some(row) = self.rows.get(self.diff_cursor)
            && row.file_idx < self.snapshot.files.len()
        {
            self.selected_file_idx = row.file_idx;
        }
    }

    pub fn clamp_cursors(&mut self) {
        if self.snapshot.files.is_empty() {
            self.selected_file_idx = 0;
        } else if self.selected_file_idx >= self.snapshot.files.len() {
            self.selected_file_idx = self.snapshot.files.len() - 1;
        }
        if self.rows.is_empty() {
            self.diff_cursor = 0;
            self.diff_scroll = 0;
            self.visual_anchor = None;
        } else {
            if self.diff_cursor >= self.rows.len() {
                self.diff_cursor = self.rows.len() - 1;
            }
            if self.diff_scroll >= self.rows.len() {
                self.diff_scroll = self.rows.len() - 1;
            }
            if let Some(anchor) = self.visual_anchor
                && anchor >= self.rows.len()
            {
                self.visual_anchor = Some(self.rows.len() - 1);
            }
        }
    }

    pub fn recompute_search_matches(&mut self) {
        let needle = self.search_query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            self.search_matches.clear();
            self.search_match_idx = 0;
            return;
        }
        self.search_matches = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                (!matches!(row.kind, DiffRowKind::Spacer) && row.search_text.contains(&needle))
                    .then_some(idx)
            })
            .collect();
        if self.search_match_idx >= self.search_matches.len() {
            self.search_match_idx = 0;
        }
    }
}
