//! Shared Thread code review model, per-Thread session state, and dedicated tmux pane loop (Phase 2).
//!
//! Used identically by both:
//! - the dedicated tmux review pane (`penguins __review`, `ReviewPane` + `run_review_pane_loop`)
//! - the `--no-tmux` standalone fullscreen overlay inside [`crate::tui::thread_pane::ThreadPane`]

mod diff_view;
mod input;
mod overlays;
mod pane;
mod render;

use crate::protocol::{BranchInfo, HubClient, HubRequest, HubResponse};
use crate::review::{
    CollapseHint, CommentAnchor, FileVersionDigest, ReviewComment, ReviewFileChange,
    ReviewLayoutPrefs, ReviewScope, ReviewSnapshot, ReviewSnapshotRequest,
    load_review_layout_prefs, load_review_layout_prefs_at, save_review_layout_prefs,
    save_review_layout_prefs_at,
};
use crate::theme::Theme;
use diff_view::{DiffDisplayRow, build_diff_rows};
use overlays::{BaselineSelectorState, ReviewCommentEditor};
use ratatui::layout::Rect;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use diff_view::{
    DiffRowKind, change_badge, collapse_reason_label, file_display_name, format_anchor_tag,
};
pub use pane::{ReviewPane, run_review_pane_loop};

const TOAST_TTL: Duration = Duration::from_secs(3);
static NEXT_COMMENT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewFocus {
    Navigator,
    Diff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewRenderMode {
    StandaloneFullscreen,
    TmuxPane { zoomed: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewAction {
    None,
    Return { close_pane: bool },
    ToggleFullscreen,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewTarget {
    pub env_id: String,
    pub thread_id: String,
}

pub struct ThreadReviewSession {
    pub snapshot: ReviewSnapshot,
    pub scope: ReviewScope,
    pub remembered_base: Option<String>,
    pub fallback_turn_id: Option<String>,
    pub selected_file_idx: usize,
    pub collapsed_files: BTreeSet<String>,
    pub known_paths: BTreeSet<String>,
    pub viewed_files: BTreeMap<String, Option<FileVersionDigest>>,
    pub comments: Vec<ReviewComment>,
    pub focus: ReviewFocus,
    pub nav_scroll: usize,
    pub diff_scroll: usize,
    pub diff_cursor: usize,
    pub visual_anchor: Option<usize>,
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
        Self {
            snapshot,
            scope,
            remembered_base,
            fallback_turn_id,
            selected_file_idx: 0,
            collapsed_files,
            known_paths,
            viewed_files: BTreeMap::new(),
            comments,
            focus: ReviewFocus::Diff,
            nav_scroll: 0,
            diff_scroll: 0,
            diff_cursor: 0,
            visual_anchor: None,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_match_idx: 0,
            rows,
        }
    }

    pub fn apply_refreshed_snapshot(&mut self, snapshot: ReviewSnapshot) {
        let prev_path = self
            .snapshot
            .files
            .get(self.selected_file_idx)
            .map(|f| f.path.clone());
        let mut new_known = BTreeSet::new();
        let mut active_versions: BTreeMap<String, Option<FileVersionDigest>> = BTreeMap::new();
        for file in &snapshot.files {
            new_known.insert(file.path.clone());
            if !self.known_paths.contains(&file.path) && file.collapse_hint != CollapseHint::None {
                self.collapsed_files.insert(file.path.clone());
            }
            active_versions.insert(file.path.clone(), file_version_key(file));
        }
        self.collapsed_files.retain(|p| new_known.contains(p));
        self.viewed_files
            .retain(|path, saved_ver| active_versions.get(path) == Some(saved_ver));
        self.known_paths = new_known;
        self.snapshot = snapshot;
        self.selected_file_idx = prev_path
            .and_then(|p| self.snapshot.files.iter().position(|f| f.path == p))
            .unwrap_or_else(|| {
                self.selected_file_idx
                    .min(self.snapshot.files.len().saturating_sub(1))
            });
        self.visual_anchor = None;
        self.rebuild_rows();
        self.clamp_cursors();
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

#[derive(Clone, Debug)]
pub struct PendingReviewRequest {
    pub scope: ReviewScope,
    pub remembered_base: Option<String>,
    pub fallback_turn_id: Option<String>,
}

/// Shared Thread code review workspace controller & renderer.
pub struct ReviewWorkspace {
    pub open: bool,
    pub pinned: bool,
    pub origin: Option<ReviewTarget>,
    pub follow_target: Option<ReviewTarget>,
    pub sessions: HashMap<(String, String), ThreadReviewSession>,
    pub errors: HashMap<(String, String), String>,
    pub pending_requests: HashMap<(String, String), PendingReviewRequest>,
    pub branches_cache: HashMap<(String, String), Vec<BranchInfo>>,
    pub layout_prefs: ReviewLayoutPrefs,
    pub prefs_path: Option<PathBuf>,
    pub persist_layout: bool,
    pub mode: ReviewRenderMode,
    pub theme: Theme,
    pub mouse_enabled: bool,

    pub search_active: bool,
    pub help_open: bool,
    pub baseline_menu: Option<BaselineSelectorState>,
    pub comment_editor: Option<ReviewCommentEditor>,
    pub pending_g: bool,

    status_toast: Option<(String, Instant)>,
    last_area: Rect,
    nav_area: Rect,
    diff_area: Rect,
    diff_viewport_height: usize,
    nav_viewport_height: usize,
}

impl ReviewWorkspace {
    pub fn new(mode: ReviewRenderMode, mouse_enabled: bool, persist_layout: bool) -> Self {
        let layout_prefs = if persist_layout {
            load_review_layout_prefs()
        } else {
            ReviewLayoutPrefs::default()
        };
        Self {
            open: matches!(mode, ReviewRenderMode::TmuxPane { .. }),
            pinned: false,
            origin: None,
            follow_target: None,
            sessions: HashMap::new(),
            errors: HashMap::new(),
            pending_requests: HashMap::new(),
            branches_cache: HashMap::new(),
            layout_prefs,
            prefs_path: None,
            persist_layout,
            mode,
            theme: Theme::detect(),
            mouse_enabled,
            search_active: false,
            help_open: false,
            baseline_menu: None,
            comment_editor: None,
            pending_g: false,
            status_toast: None,
            last_area: Rect::default(),
            nav_area: Rect::default(),
            diff_area: Rect::default(),
            diff_viewport_height: 16,
            nav_viewport_height: 16,
        }
    }

    pub fn with_prefs_path(mut self, path: Option<PathBuf>) -> Self {
        if let Some(ref p) = path {
            self.layout_prefs = load_review_layout_prefs_at(p).unwrap_or_default();
            self.persist_layout = true;
        } else {
            self.persist_layout = false;
        }
        self.prefs_path = path;
        self
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn toast(&self) -> Option<&str> {
        self.status_toast
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(msg, _)| msg.as_str())
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now() + TOAST_TTL));
    }

    pub fn active_session(&self) -> Option<&ThreadReviewSession> {
        let origin = self.origin.as_ref()?;
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        if self.errors.contains_key(&key) {
            return None;
        }
        self.sessions.get(&key)
    }

    pub fn active_session_mut(&mut self) -> Option<&mut ThreadReviewSession> {
        let origin = self.origin.clone()?;
        let key = (origin.env_id, origin.thread_id);
        if self.errors.contains_key(&key) {
            return None;
        }
        self.sessions.get_mut(&key)
    }

    fn clear_transient_overlays(&mut self) {
        self.search_active = false;
        self.help_open = false;
        self.baseline_menu = None;
        self.comment_editor = None;
        self.pending_g = false;
    }

    fn reopen_pinned_origin(&mut self, origin: &ReviewTarget, client: &mut dyn HubClient) {
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        self.open = true;
        self.clear_transient_overlays();
        if !self.sessions.contains_key(&key) && !self.errors.contains_key(&key) {
            let saved_follow = self.follow_target.clone();
            let _ = self.open_for(&origin.env_id, &origin.thread_id, None, None, client);
            self.follow_target = saved_follow;
        }
    }

    /// Reopens the pinned origin if one is active (used when no current thread is selected).
    pub fn reopen_pinned_if_active(&mut self, client: &mut dyn HubClient) -> bool {
        if self.pinned
            && let Some(origin) = self.origin.clone()
        {
            self.reopen_pinned_origin(&origin, client);
            if self.follow_target.as_ref() != Some(&origin) {
                self.set_toast("Review is pinned (press P to unpin and switch)");
            }
            return true;
        }
        false
    }

    /// Opens or switches review unless pinned to a different originating Thread, in which case the
    /// pinned origin stays active/reopened and `follow_target` tracks the latest requested Thread.
    pub fn open_respecting_pin(
        &mut self,
        env_id: &str,
        thread_id: &str,
        scope_override: Option<ReviewScope>,
        fallback_turn_id: Option<String>,
        client: &mut dyn HubClient,
    ) -> Result<bool, String> {
        if self.pinned
            && let Some(origin) = self.origin.clone()
            && (origin.env_id != env_id || origin.thread_id != thread_id)
        {
            self.follow_target = Some(ReviewTarget {
                env_id: env_id.to_owned(),
                thread_id: thread_id.to_owned(),
            });
            self.reopen_pinned_origin(&origin, client);
            self.set_toast("Review is pinned (press P to unpin and switch)");
            return Ok(true);
        }
        self.open_for(env_id, thread_id, scope_override, fallback_turn_id, client)
    }

    fn record_open_error(
        &mut self,
        target: ReviewTarget,
        requested: PendingReviewRequest,
        err: String,
    ) {
        let key = (target.env_id.clone(), target.thread_id.clone());
        self.errors.insert(key.clone(), err.clone());
        if !self.sessions.contains_key(&key) {
            self.pending_requests.insert(key, requested);
        }
        if matches!(self.mode, ReviewRenderMode::TmuxPane { .. }) {
            self.open = true;
        }
        if self.open {
            self.origin = Some(target);
            self.clear_transient_overlays();
        }
        self.set_toast(err);
    }

    pub fn active_error(&self) -> Option<&str> {
        let origin = self.origin.as_ref()?;
        self.errors
            .get(&(origin.env_id.clone(), origin.thread_id.clone()))
            .map(String::as_str)
    }

    /// Opens or switches review to `(env_id, thread_id)`, returning `Ok(true)` if a snapshot was
    /// loaded/restored or `Ok(false)` if the Hub refused (e.g. remote Thread refusal).
    pub fn open_for(
        &mut self,
        env_id: &str,
        thread_id: &str,
        scope_override: Option<ReviewScope>,
        fallback_turn_id: Option<String>,
        client: &mut dyn HubClient,
    ) -> Result<bool, String> {
        let target = ReviewTarget {
            env_id: env_id.to_owned(),
            thread_id: thread_id.to_owned(),
        };
        self.follow_target = Some(target.clone());
        let key = (env_id.to_owned(), thread_id.to_owned());

        // Restore existing per-Thread session when no explicit scope override was requested
        // and the session is not currently in an errored state.
        if scope_override.is_none()
            && !self.errors.contains_key(&key)
            && self.sessions.contains_key(&key)
        {
            self.origin = Some(target);
            self.open = true;
            self.clear_transient_overlays();
            if let Some(turn_id) = fallback_turn_id {
                if let Some(sess) = self.sessions.get_mut(&key) {
                    sess.fallback_turn_id = Some(turn_id.clone());
                }
                self.set_toast(format!(
                    "Turn {turn_id} scope unavailable (attribution unavailable); showing Thread scope."
                ));
            }
            return Ok(true);
        }

        let has_scope_override = scope_override.is_some();
        let requested_scope = scope_override.unwrap_or_else(|| {
            self.sessions
                .get(&key)
                .map(|s| s.scope.clone())
                .unwrap_or_default()
        });
        let remembered_base = match &requested_scope {
            ReviewScope::Branch {
                base_ref: Some(base),
            } => Some(base.clone()),
            _ => self
                .sessions
                .get(&key)
                .and_then(|s| s.remembered_base.clone()),
        };

        let request = ReviewSnapshotRequest {
            scope: requested_scope.clone(),
            remembered_base: remembered_base.clone(),
            previous_reviewed: None,
            ..ReviewSnapshotRequest::default()
        };

        match client.request(HubRequest::CaptureReviewSnapshot {
            env_id: env_id.to_owned(),
            thread_id: thread_id.to_owned(),
            request,
        }) {
            Ok(HubResponse::ReviewSnapshot(snapshot)) => {
                self.errors.remove(&key);
                self.pending_requests.remove(&key);
                if !has_scope_override && let Some(sess) = self.sessions.get_mut(&key) {
                    sess.apply_refreshed_snapshot(*snapshot);
                    if let Some(turn_id) = fallback_turn_id.clone() {
                        sess.fallback_turn_id = Some(turn_id);
                    }
                } else {
                    let mut sess = ThreadReviewSession::from_snapshot(
                        *snapshot,
                        requested_scope,
                        remembered_base,
                        fallback_turn_id.clone(),
                    );
                    if self.layout_prefs.navigator_open && sess.snapshot.files.is_empty() {
                        sess.focus = ReviewFocus::Diff;
                    }
                    self.sessions.insert(key, sess);
                }
                self.origin = Some(target);
                self.open = true;
                self.clear_transient_overlays();
                if let Some(turn_id) = fallback_turn_id {
                    self.set_toast(format!(
                        "Turn {turn_id} scope unavailable (attribution unavailable); showing Thread scope."
                    ));
                }
                Ok(true)
            }
            Ok(HubResponse::Error(err)) => {
                self.record_open_error(
                    target,
                    PendingReviewRequest {
                        scope: requested_scope,
                        remembered_base,
                        fallback_turn_id,
                    },
                    err.clone(),
                );
                Err(err)
            }
            Ok(_) => {
                let err = "Unexpected Hub response while capturing review snapshot.".to_owned();
                self.record_open_error(
                    target,
                    PendingReviewRequest {
                        scope: requested_scope,
                        remembered_base,
                        fallback_turn_id,
                    },
                    err.clone(),
                );
                Err(err)
            }
            Err(err) => {
                self.record_open_error(
                    target,
                    PendingReviewRequest {
                        scope: requested_scope,
                        remembered_base,
                        fallback_turn_id,
                    },
                    err.clone(),
                );
                Err(err)
            }
        }
    }

    /// Follows a newly selected Thread when unpinned; ignores when pinned (until unpinned).
    pub fn follow_thread(&mut self, env_id: &str, thread_id: &str, client: &mut dyn HubClient) {
        let next = ReviewTarget {
            env_id: env_id.to_owned(),
            thread_id: thread_id.to_owned(),
        };
        self.follow_target = Some(next.clone());
        if !self.open {
            return;
        }
        if self.pinned {
            return;
        }
        let key = (next.env_id.clone(), next.thread_id.clone());
        if self.origin.as_ref() == Some(&next) && !self.errors.contains_key(&key) {
            return;
        }
        let _ = self.open_for(env_id, thread_id, None, None, client);
    }

    pub fn toggle_pin(&mut self, client: &mut dyn HubClient) {
        self.pinned = !self.pinned;
        if self.pinned {
            if let Some(sess) = self.active_session() {
                self.set_toast(format!(
                    "Pinned review to {} ({})",
                    crate::one_line(&sess.snapshot.checkout.thread_title),
                    sess.snapshot.checkout.thread_id
                ));
            } else {
                self.set_toast("Pinned review to originating Thread");
            }
        } else {
            self.set_toast("Unpinned review — following Thread selection");
            if let Some(follow) = self.follow_target.clone()
                && self.origin.as_ref() != Some(&follow)
            {
                let _ = self.open_for(&follow.env_id, &follow.thread_id, None, None, client);
            }
        }
    }

    pub fn refresh_active(&mut self, client: &mut dyn HubClient) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        let (scope, remembered_base) = self
            .sessions
            .get(&key)
            .map(|s| (s.scope.clone(), s.remembered_base.clone()))
            .or_else(|| {
                self.pending_requests
                    .get(&key)
                    .map(|p| (p.scope.clone(), p.remembered_base.clone()))
            })
            .unwrap_or_default();
        let request = ReviewSnapshotRequest {
            scope,
            remembered_base,
            previous_reviewed: None,
            ..ReviewSnapshotRequest::default()
        };
        match client.request(HubRequest::CaptureReviewSnapshot {
            env_id: origin.env_id,
            thread_id: origin.thread_id,
            request,
        }) {
            Ok(HubResponse::ReviewSnapshot(snapshot)) => {
                self.errors.remove(&key);
                let pending = self.pending_requests.remove(&key);
                if let Some(sess) = self.sessions.get_mut(&key) {
                    sess.apply_refreshed_snapshot(*snapshot);
                } else {
                    let pending = pending.unwrap_or(PendingReviewRequest {
                        scope: ReviewScope::Auto,
                        remembered_base: None,
                        fallback_turn_id: None,
                    });
                    let mut sess = ThreadReviewSession::from_snapshot(
                        *snapshot,
                        pending.scope,
                        pending.remembered_base,
                        pending.fallback_turn_id.clone(),
                    );
                    if self.layout_prefs.navigator_open && sess.snapshot.files.is_empty() {
                        sess.focus = ReviewFocus::Diff;
                    }
                    self.sessions.insert(key, sess);
                    if let Some(turn_id) = pending.fallback_turn_id {
                        self.set_toast(format!(
                            "Turn {turn_id} scope unavailable (attribution unavailable); showing Thread scope."
                        ));
                        return;
                    }
                }
                self.set_toast("Refreshed review snapshot");
            }
            Ok(HubResponse::Error(err)) => {
                self.errors.insert(key, err.clone());
                self.set_toast(err);
            }
            Ok(_) => {
                let err = "Unexpected Hub response during review refresh.".to_owned();
                if !self.sessions.contains_key(&key) || self.errors.contains_key(&key) {
                    self.errors.insert(key, err.clone());
                }
                self.set_toast(err);
            }
            Err(err) => {
                let msg = format!("Refresh failed: {err}");
                if !self.sessions.contains_key(&key) || self.errors.contains_key(&key) {
                    self.errors.insert(key, msg.clone());
                }
                self.set_toast(msg);
            }
        }
    }

    pub fn switch_scope(&mut self, scope: ReviewScope, client: &mut dyn HubClient) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        let remembered_base = match &scope {
            ReviewScope::Branch {
                base_ref: Some(base),
            } => Some(base.clone()),
            _ => self
                .sessions
                .get(&key)
                .and_then(|s| s.remembered_base.clone()),
        };
        let request = ReviewSnapshotRequest {
            scope: scope.clone(),
            remembered_base: remembered_base.clone(),
            previous_reviewed: None,
            ..ReviewSnapshotRequest::default()
        };
        match client.request(HubRequest::CaptureReviewSnapshot {
            env_id: origin.env_id,
            thread_id: origin.thread_id,
            request,
        }) {
            Ok(HubResponse::ReviewSnapshot(snapshot)) => {
                self.errors.remove(&key);
                if let Some(sess) = self.sessions.get_mut(&key) {
                    sess.scope = scope;
                    sess.remembered_base = remembered_base;
                    sess.apply_refreshed_snapshot(*snapshot);
                } else {
                    self.sessions.insert(
                        key,
                        ThreadReviewSession::from_snapshot(*snapshot, scope, remembered_base, None),
                    );
                }
                self.baseline_menu = None;
                self.set_toast("Updated comparison baseline");
            }
            Ok(HubResponse::Error(err)) => self.set_toast(err),
            Ok(_) => self.set_toast("Unexpected Hub response switching baseline."),
            Err(err) => self.set_toast(format!("Baseline switch failed: {err}")),
        }
    }

    pub fn toggle_navigator(&mut self) {
        self.layout_prefs.navigator_open = !self.layout_prefs.navigator_open;
        if !self.layout_prefs.navigator_open
            && let Some(sess) = self.active_session_mut()
            && sess.focus == ReviewFocus::Navigator
        {
            sess.focus = ReviewFocus::Diff;
        }
        self.save_layout();
    }

    pub fn save_layout(&mut self) {
        if !self.persist_layout {
            return;
        }
        let res = if let Some(ref path) = self.prefs_path {
            save_review_layout_prefs_at(path, &self.layout_prefs)
        } else {
            save_review_layout_prefs(&self.layout_prefs)
        };
        if let Err(err) = res {
            self.set_toast(format!("Could not save review layout: {err}"));
        }
    }

    pub fn open_baseline_selector(&mut self, client: &mut dyn HubClient) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        let Some((comparison, remembered, project_id, available_turns)) =
            self.sessions.get(&key).map(|s| {
                (
                    s.snapshot.comparison.clone(),
                    s.remembered_base.clone(),
                    s.snapshot.checkout.project_id.clone(),
                    s.snapshot.available_turns.clone(),
                )
            })
        else {
            return;
        };
        let branches = match client.request(HubRequest::ListBranches {
            env_id: origin.env_id.clone(),
            project_id,
        }) {
            Ok(HubResponse::Branches(b)) => {
                self.branches_cache.insert(key, b.clone());
                b
            }
            _ => self.branches_cache.get(&key).cloned().unwrap_or_default(),
        };
        self.baseline_menu = Some(BaselineSelectorState::new(
            comparison,
            branches,
            remembered.as_deref(),
            available_turns,
        ));
    }

    pub fn toggle_viewed_current(&mut self) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.focus == ReviewFocus::Diff {
            sess.sync_selected_file_from_cursor();
        }
        let Some(file) = sess.snapshot.files.get(sess.selected_file_idx).cloned() else {
            return;
        };
        if sess.viewed_files.remove(&file.path).is_some() {
            self.set_toast(format!("Unmarked viewed: {}", crate::one_line(&file.path)));
        } else {
            sess.viewed_files
                .insert(file.path.clone(), file_version_key(&file));
            self.set_toast(format!("Marked viewed: {}", crate::one_line(&file.path)));
        }
    }

    pub fn mark_viewed_and_advance(&mut self) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.focus == ReviewFocus::Diff {
            sess.sync_selected_file_from_cursor();
        }
        let len = sess.snapshot.files.len();
        if len == 0 {
            return;
        }
        let cur = sess.selected_file_idx.min(len - 1);
        let file = sess.snapshot.files[cur].clone();
        sess.viewed_files
            .insert(file.path.clone(), file_version_key(&file));

        let next_unviewed = ((cur + 1)..len).chain(0..cur).find(|&idx| {
            !sess
                .viewed_files
                .contains_key(&sess.snapshot.files[idx].path)
        });

        if let Some(next_idx) = next_unviewed {
            sess.selected_file_idx = next_idx;
            if let Some(row_idx) = sess.file_header_row(next_idx) {
                sess.diff_cursor = row_idx;
                sess.diff_scroll = row_idx;
            }
            let next_path = crate::one_line(&sess.snapshot.files[next_idx].path);
            self.set_toast(format!("Viewed -> next unviewed: {next_path}"));
        } else {
            self.set_toast(format!("All {len} files marked viewed"));
        }
    }

    pub fn save_or_update_comment(
        &mut self,
        existing_id: Option<String>,
        path: String,
        anchor: CommentAnchor,
        target_digest: Option<FileVersionDigest>,
        excerpt: String,
        body: String,
    ) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if let Some(id) = existing_id
            && let Some(comment) = sess.comments.iter_mut().find(|c| c.id == id)
        {
            comment.body = body;
            comment.excerpt = excerpt;
            comment.anchor = anchor;
            comment.target_digest = target_digest;
        } else {
            let seq = NEXT_COMMENT_SEQ.fetch_add(1, Ordering::Relaxed);
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            sess.comments.push(ReviewComment {
                id: format!("rc-{now_ms}-{seq}"),
                path,
                anchor,
                target_digest,
                excerpt,
                body,
                stale: false,
                stale_reason: None,
                created_at_ms: now_ms,
            });
        }
        sess.visual_anchor = None;
        sess.rebuild_rows();
        self.set_toast("Saved local review comment");
    }

    pub fn delete_comment(&mut self, comment_id: &str) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        sess.comments.retain(|c| c.id != comment_id);
        sess.rebuild_rows();
        self.set_toast("Removed local review comment");
    }
}

pub fn file_version_key(file: &ReviewFileChange) -> Option<FileVersionDigest> {
    file.new_version
        .clone()
        .or_else(|| file.old_version.clone())
}
