//! Persistent review state integration, non-blocking change detection, and Phase 4 completion
//! hooks for [`ReviewWorkspace`].

use super::{ReviewFocus, ReviewWorkspace, ThreadReviewSession};
use crate::protocol::{HubClient, HubRequest, HubResponse};
use crate::review::{
    LoadedThreadReview, NewerChangesNotice, PersistedReviewFocus, PersistedReviewUiState,
    PersistedThreadReview, ReviewActionKind, ReviewCleanupOptions, ReviewComment, ReviewError,
    ReviewMergeBase, ReviewSnapshot, ReviewWatchTarget, baseline::prefs::default_prefs_path,
    cleanup_thread_review_at, default_review_store_dir, detect_newer_changes_for_target,
    load_review_layout_prefs, load_review_layout_prefs_at, load_thread_review_at,
    reattach_comments, record_review_action_versioned_at, save_review_progress_versioned_at,
    save_unfinished_snapshot_versioned_at, sync_viewed_files_with_snapshot,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(super) const REVIEW_SAVE_DEBOUNCE: Duration = Duration::from_millis(250);
const CHANGE_PROBE_INTERVAL: Duration = Duration::from_millis(1500);
const PROGRESS_CONFLICT_WARNING: &str =
    "Review state changed in another session; unsaved local changes retained (press r to refresh).";

impl ThreadReviewSession {
    pub fn from_persisted(
        snapshot: ReviewSnapshot,
        mut record: PersistedThreadReview,
        persistence_warning: Option<String>,
        navigator_open: &mut bool,
    ) -> Self {
        let merge_base = ReviewMergeBase::from_record(&record);
        let ui = record.ui_state.take().unwrap_or_default();
        let session_navigator_open = ui.navigator_open;
        if let Some(open) = ui.navigator_open {
            *navigator_open = open;
        }
        let mut known_paths = ui.known_paths;
        let mut collapsed_files = ui.collapsed_files;
        if known_paths.is_empty() && collapsed_files.is_empty() {
            for file in &snapshot.files {
                known_paths.insert(file.path.clone());
                if file.collapse_hint != crate::review::CollapseHint::None {
                    collapsed_files.insert(file.path.clone());
                }
            }
        } else {
            let new_paths: std::collections::BTreeSet<String> =
                snapshot.files.iter().map(|f| f.path.clone()).collect();
            for file in &snapshot.files {
                if !known_paths.contains(&file.path)
                    && file.collapse_hint != crate::review::CollapseHint::None
                {
                    collapsed_files.insert(file.path.clone());
                }
            }
            collapsed_files.retain(|p| new_paths.contains(p));
            known_paths = new_paths;
        }

        let mut persisted_viewed_files = record.viewed_files;
        let viewed_files = sync_viewed_files_with_snapshot(&mut persisted_viewed_files, &snapshot);
        let mut comments = record.comments;
        reattach_comments(&mut comments, &snapshot);

        let selected_file_idx = ui
            .selected_path
            .as_deref()
            .and_then(|p| snapshot.files.iter().position(|f| f.path == p))
            .unwrap_or_else(|| {
                ui.selected_file_idx
                    .min(snapshot.files.len().saturating_sub(1))
            });

        let focus = match ui.focus {
            PersistedReviewFocus::Navigator => ReviewFocus::Navigator,
            PersistedReviewFocus::Diff => ReviewFocus::Diff,
        };

        let watch_target = Arc::new(ReviewWatchTarget::from_snapshot(&snapshot));
        let mut sess = Self {
            snapshot,
            watch_target,
            merge_base,
            scope: ui.scope,
            remembered_base: ui.remembered_base,
            fallback_turn_id: ui.fallback_turn_id,
            selected_file_idx,
            collapsed_files,
            known_paths,
            viewed_files,
            persisted_viewed_files,
            comments,
            pending_delivery: record.pending_delivery,
            reviewed_baseline: record.reviewed_baseline,
            newer_changes: None,
            persistence_warning,
            ui_dirty: false,
            pending_save_at: None,
            focus,
            nav_scroll: ui.nav_scroll,
            diff_scroll: ui.diff_scroll,
            diff_cursor: ui.diff_cursor,
            visual_anchor: None,
            navigator_open: session_navigator_open,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_match_idx: 0,
            rows: Vec::new(),
        };
        sess.rebuild_rows();
        sess.clamp_cursors();
        sess
    }

    pub fn to_persisted_ui_state(&self, navigator_open: bool) -> PersistedReviewUiState {
        PersistedReviewUiState {
            scope: self.scope.clone(),
            remembered_base: self.remembered_base.clone(),
            fallback_turn_id: self.fallback_turn_id.clone(),
            selected_path: self
                .snapshot
                .files
                .get(self.selected_file_idx)
                .map(|f| f.path.clone()),
            selected_file_idx: self.selected_file_idx,
            collapsed_files: self.collapsed_files.clone(),
            known_paths: self.known_paths.clone(),
            focus: match self.focus {
                ReviewFocus::Navigator => PersistedReviewFocus::Navigator,
                ReviewFocus::Diff => PersistedReviewFocus::Diff,
            },
            nav_scroll: self.nav_scroll,
            diff_scroll: self.diff_scroll,
            diff_cursor: self.diff_cursor,
            navigator_open: Some(navigator_open),
        }
    }
}

impl ReviewWorkspace {
    /// Attaches an isolated review persistence directory (and enables persistence).
    pub fn with_store_dir(mut self, dir: Option<PathBuf>) -> Self {
        if dir.is_some() {
            self.persist_layout = true;
        }
        self.store_dir = dir;
        self
    }

    /// Configures production persistence paths from environment/default directories.
    pub fn with_default_persistence(mut self) -> Self {
        let prefs = default_prefs_path();
        let store = default_review_store_dir();
        if let Some(ref p) = prefs {
            self.layout_prefs = load_review_layout_prefs_at(p).unwrap_or_default();
        } else {
            self.layout_prefs = load_review_layout_prefs();
        }
        self.prefs_path = prefs;
        self.store_dir = store;
        self.persist_layout = self.prefs_path.is_some() || self.store_dir.is_some();
        self
    }

    /// Enables or disables periodic background change detection for frozen snapshots.
    pub fn with_change_watch(mut self, enabled: bool) -> Self {
        self.change_watch_enabled = enabled;
        self
    }

    pub fn is_store_enabled(&self) -> bool {
        self.persist_layout && self.store_dir.is_some()
    }

    pub(super) fn load_persisted_for_target(
        &self,
        env_id: &str,
        thread_id: &str,
        client: &mut dyn HubClient,
    ) -> Result<Option<(LoadedThreadReview, Option<String>)>, String> {
        let Some(ref store_dir) = self.store_dir else {
            return Ok(None);
        };
        if !self.persist_layout {
            return Ok(None);
        }
        let checkout = match client.request(HubRequest::ResolveThreadCheckout {
            env_id: env_id.to_owned(),
            thread_id: thread_id.to_owned(),
        }) {
            Ok(HubResponse::ThreadCheckout(c)) => c,
            Ok(HubResponse::Error(err)) => return Err(err),
            Ok(_) => return Err("Unexpected Hub response resolving Thread checkout.".into()),
            Err(err) => return Err(err),
        };

        match load_thread_review_at(
            store_dir,
            env_id,
            &checkout.project_id,
            thread_id,
            &checkout.worktree,
        ) {
            Ok(Some(loaded)) => {
                let warn = loaded.snapshot_recovery_warning.clone();
                Ok(Some((loaded, warn)))
            }
            Ok(None) => Ok(None),
            Err(err) => Ok(Some((
                LoadedThreadReview {
                    record: PersistedThreadReview::default(),
                    unfinished_snapshot: None,
                    snapshot_recovery_warning: Some(format!(
                        "Could not load saved review state ({err}); starting fresh snapshot."
                    )),
                },
                Some(format!(
                    "Could not load saved review state ({err}); starting fresh snapshot."
                )),
            ))),
        }
    }

    pub(super) fn load_latest_baseline_for_session(
        &self,
        sess: &ThreadReviewSession,
    ) -> Option<crate::review::ReviewedBaseline> {
        if !self.is_store_enabled() {
            return sess.reviewed_baseline.clone();
        }
        let store_dir = self.store_dir.as_deref()?;
        let c = &sess.snapshot.checkout;
        if let Ok(Some(loaded)) = load_thread_review_at(
            store_dir,
            &c.env_id,
            &c.project_id,
            &c.thread_id,
            &c.worktree,
        ) && loaded.record.reviewed_baseline.is_some()
        {
            return loaded.record.reviewed_baseline;
        }
        sess.reviewed_baseline.clone()
    }

    pub(super) fn persist_active_snapshot(&mut self) -> bool {
        if !self.is_store_enabled() {
            return true;
        }
        let Some(store_dir) = self.store_dir.clone() else {
            return true;
        };
        let navigator_open = self.layout_prefs.navigator_open;
        let Some(sess) = self.active_session_mut() else {
            return false;
        };
        let ui_state = sess.to_persisted_ui_state(navigator_open);
        match save_unfinished_snapshot_versioned_at(
            &store_dir,
            &sess.snapshot,
            ui_state,
            sess.persisted_viewed_files.clone(),
            sess.comments.clone(),
            Some(&sess.merge_base),
        ) {
            Ok(saved) => {
                sess.apply_persisted_sync(&saved);
                true
            }
            Err(err) => {
                let msg = format!("Could not persist review snapshot: {err}");
                sess.ui_dirty = true;
                sess.pending_save_at = None;
                sess.persistence_warning = Some(msg.clone());
                self.set_toast(msg);
                false
            }
        }
    }

    pub(super) fn persist_active_progress(&mut self) -> bool {
        if !self.is_store_enabled() {
            return true;
        }
        let Some(store_dir) = self.store_dir.clone() else {
            return true;
        };
        let navigator_open = self.layout_prefs.navigator_open;
        let Some(sess) = self.active_session_mut() else {
            return false;
        };
        let ui_state = sess.to_persisted_ui_state(navigator_open);
        let c = &sess.snapshot.checkout;
        match save_review_progress_versioned_at(
            &store_dir,
            &c.env_id,
            &c.project_id,
            &c.thread_id,
            &c.worktree,
            Some(&sess.snapshot.snapshot_id),
            ui_state,
            sess.persisted_viewed_files.clone(),
            sess.comments.clone(),
            Some(&sess.merge_base),
        ) {
            Ok(Some(saved)) => {
                sess.apply_persisted_sync(&saved);
                true
            }
            Ok(None) => {
                let msg = PROGRESS_CONFLICT_WARNING.to_owned();
                sess.ui_dirty = true;
                sess.pending_save_at = None;
                sess.persistence_warning = Some(msg.clone());
                self.set_toast(msg);
                false
            }
            Err(err) => {
                let msg = format!("Could not persist review progress: {err}");
                sess.ui_dirty = true;
                sess.pending_save_at = None;
                sess.persistence_warning = Some(msg.clone());
                self.set_toast(msg);
                false
            }
        }
    }

    pub(super) fn mark_active_ui_dirty(&mut self) {
        if !self.is_store_enabled() {
            return;
        }
        let navigator_open = self.layout_prefs.navigator_open;
        if let Some(sess) = self.active_session_mut() {
            sess.navigator_open = Some(navigator_open);
            sess.ui_dirty = true;
            sess.pending_save_at = Some(Instant::now() + REVIEW_SAVE_DEBOUNCE);
        }
    }

    /// Flushes any staged UI position/scroll/navigator state across all open sessions.
    pub fn flush_persistence(&mut self) -> Result<(), String> {
        self.save_layout();
        if !self.is_store_enabled() {
            return Ok(());
        }
        let Some(store_dir) = self.store_dir.clone() else {
            return Ok(());
        };
        let active_key = self
            .origin
            .as_ref()
            .map(|origin| (origin.env_id.clone(), origin.thread_id.clone()));
        let mut first_err: Option<String> = None;
        for (key, sess) in &mut self.sessions {
            if !sess.ui_dirty && sess.pending_save_at.is_none() {
                continue;
            }
            if active_key.as_ref() == Some(key) {
                sess.navigator_open = Some(self.layout_prefs.navigator_open);
            }
            let navigator_open = sess
                .navigator_open
                .unwrap_or(self.layout_prefs.navigator_open);
            let ui_state = sess.to_persisted_ui_state(navigator_open);
            let c = &sess.snapshot.checkout;
            match save_review_progress_versioned_at(
                &store_dir,
                &c.env_id,
                &c.project_id,
                &c.thread_id,
                &c.worktree,
                Some(&sess.snapshot.snapshot_id),
                ui_state,
                sess.persisted_viewed_files.clone(),
                sess.comments.clone(),
                Some(&sess.merge_base),
            ) {
                Ok(Some(saved)) => {
                    sess.apply_persisted_sync(&saved);
                }
                Ok(None) => {
                    let msg = PROGRESS_CONFLICT_WARNING.to_owned();
                    sess.ui_dirty = true;
                    sess.pending_save_at = None;
                    sess.persistence_warning = Some(msg.clone());
                    if first_err.is_none() {
                        first_err = Some(msg);
                    }
                }
                Err(err) => {
                    let msg = format!("Could not persist review progress: {err}");
                    sess.ui_dirty = true;
                    sess.pending_save_at = None;
                    sess.persistence_warning = Some(msg.clone());
                    if first_err.is_none() {
                        first_err = Some(msg);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            self.set_toast(err.clone());
            return Err(err);
        }
        Ok(())
    }

    /// Polls non-blocking background change detection and flushes due debounced UI state.
    pub fn tick_background(&mut self) {
        self.poll_change_probe();
        if self.is_store_enabled() {
            let now = Instant::now();
            let any_due = self
                .sessions
                .values()
                .any(|s| s.pending_save_at.is_some_and(|at| now >= at));
            if any_due {
                let _ = self.flush_persistence();
            }
        }
        if self.change_watch_enabled
            && self.open
            && !self.change_probe_in_flight
            && self
                .last_change_probe_at
                .is_none_or(|at| at.elapsed() >= CHANGE_PROBE_INTERVAL)
        {
            self.trigger_change_check();
        }
    }

    /// Spawns a non-blocking background read-only check for newer edits on disk using a shared
    /// lightweight probe target (avoiding deep-cloning the full snapshot on the UI thread).
    pub fn trigger_change_check(&mut self) {
        if self.change_probe_in_flight || !self.open {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        if self.errors.contains_key(&key) {
            return;
        }
        let Some(sess) = self.sessions.get(&key) else {
            return;
        };
        let watch_target = Arc::clone(&sess.watch_target);
        let snap_id = watch_target.snapshot_id.clone();

        if self.change_probe_rx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.change_probe_rx = Some(rx);
            self.change_probe_tx = Some(tx);
        }
        let Some(tx) = self.change_probe_tx.clone() else {
            return;
        };
        let stop = self.change_probe_stop.clone();
        self.change_probe_in_flight = true;
        self.last_change_probe_at = Some(Instant::now());
        std::thread::spawn(move || {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let notice = detect_newer_changes_for_target(&watch_target);
            let _ = tx.send((key, snap_id, notice));
        });
    }

    /// Synchronously polls any completed background change check without blocking.
    pub fn poll_change_probe(&mut self) {
        let Some(rx) = self.change_probe_rx.as_ref() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok((key, snap_id, notice)) => {
                    self.change_probe_in_flight = false;
                    if let Some(sess) = self.sessions.get_mut(&key)
                        && sess.snapshot.snapshot_id == snap_id
                    {
                        sess.newer_changes = notice;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.change_probe_in_flight = false;
                    self.change_probe_rx = None;
                    self.change_probe_tx = None;
                    break;
                }
            }
        }
    }

    /// Deterministic synchronous change check for tests and explicit triggers.
    pub fn check_newer_changes_sync(&mut self) -> Option<NewerChangesNotice> {
        let origin = self.origin.clone()?;
        let key = (origin.env_id, origin.thread_id);
        let sess = self.sessions.get_mut(&key)?;
        let notice = detect_newer_changes_for_target(&sess.watch_target);
        sess.newer_changes = notice.clone();
        notice
    }

    /// Explicitly cleans up bounded history and orphan snapshots for the active Thread while
    /// preserving unfinished snapshots, unresolved comments, and the latest Reviewed baseline.
    pub fn cleanup_active_history(&mut self) {
        if !self.is_store_enabled() {
            self.set_toast("Review persistence is disabled; nothing to clean up");
            return;
        }
        let Some(store_dir) = self.store_dir.clone() else {
            return;
        };
        let Some(sess) = self.active_session() else {
            self.set_toast("No active Thread review to clean up");
            return;
        };
        let c = &sess.snapshot.checkout;
        match cleanup_thread_review_at(
            &store_dir,
            &c.env_id,
            &c.project_id,
            &c.thread_id,
            &c.worktree,
            ReviewCleanupOptions::default(),
        ) {
            Ok(report) => {
                self.set_toast(format!(
                    "Cleaned {} history, {} narrow, {} orphan snapshots (preserved {} unfinished, {} comments, {} baseline)",
                    report.removed_history_entries,
                    report.removed_narrow_completions,
                    report.removed_orphan_snapshots,
                    report.preserved_unfinished_snapshots,
                    report.preserved_unresolved_comments,
                    report.preserved_reviewed_baselines,
                ));
            }
            Err(err) => {
                self.set_toast(format!("History cleanup failed: {err}"));
            }
        }
    }

    /// Phase 4 integration helper: applies a completed/sent review action to persisted and
    /// in-memory state without sending messages over the network.
    pub fn apply_review_action_completion(
        &mut self,
        env_id: &str,
        thread_id: &str,
        snapshot_id: &str,
        action: ReviewActionKind,
        remaining_comments: Vec<ReviewComment>,
        finished_at_ms: u64,
    ) -> Result<Option<PersistedThreadReview>, ReviewError> {
        let key = (env_id.to_owned(), thread_id.to_owned());
        let Some((snapshot, merge_base)) = self
            .sessions
            .get(&key)
            .map(|s| (s.snapshot.clone(), s.merge_base.clone()))
        else {
            return Err(ReviewError::Conflict(
                "The originating review session is no longer open.".into(),
            ));
        };
        if snapshot.snapshot_id != snapshot_id
            || snapshot.checkout.env_id != env_id
            || snapshot.checkout.thread_id != thread_id
        {
            return Err(ReviewError::Conflict(
                "The review changed before its delivery acknowledgement arrived.".into(),
            ));
        }

        let persisted = if self.is_store_enabled()
            && let Some(ref store_dir) = self.store_dir
        {
            Some(record_review_action_versioned_at(
                store_dir,
                &snapshot,
                action,
                remaining_comments.clone(),
                finished_at_ms,
                Some(&merge_base),
            )?)
        } else {
            None
        };

        match action {
            ReviewActionKind::SendFeedback => {
                if let Some(sess) = self.sessions.get_mut(&key) {
                    if let Some(ref saved) = persisted {
                        sess.apply_persisted_sync(saved);
                    } else {
                        sess.comments = remaining_comments;
                        reattach_comments(&mut sess.comments, &sess.snapshot);
                        sess.rebuild_rows();
                    }
                }
            }
            ReviewActionKind::RequestChanges | ReviewActionKind::MarkReviewed => {
                self.sessions.remove(&key);
            }
        }
        Ok(persisted)
    }
}
