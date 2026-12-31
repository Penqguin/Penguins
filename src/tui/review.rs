//! Shared Thread code review model, per-Thread session state, and dedicated tmux pane loop (Phase 2).
//!
//! Used identically by both:
//! - the dedicated tmux review pane (`penguins __review`, `ReviewPane` + `run_review_pane_loop`)
//! - the `--no-tmux` standalone fullscreen overlay inside [`crate::tui::thread_pane::ThreadPane`]

mod actions;
mod delivery;
mod diff_view;
mod format;
mod input;
mod overlays;
mod pane;
mod persistence;
mod preview;
mod refresh;
mod render;
mod session;

use crate::protocol::{BranchInfo, HubClient, HubRequest, HubResponse};
use crate::review::{
    FileVersionDigest, NewerChangesNotice, PersistedThreadReview, ResolvedThreadCheckout,
    ReviewComment, ReviewFileChange, ReviewLayoutPrefs, ReviewScope, ReviewSnapshot,
    ReviewSnapshotRequest, load_review_layout_prefs, load_review_layout_prefs_at,
    load_thread_review_at, save_review_layout_prefs, save_review_layout_prefs_at,
    viewed_version_digest,
};
use crate::theme::Theme;
use overlays::{BaselineSelectorState, ReviewCommentDraft, ReviewCommentEditor};
use ratatui::layout::Rect;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use delivery::ReattachCommentTarget;
pub use diff_view::{
    DiffRowKind, change_badge, collapse_reason_label, file_display_name, format_anchor_tag,
};
pub use pane::{ReviewPane, run_review_pane_loop};
pub use preview::{PreviewFocus, ReviewPreviewState};
pub use session::ThreadReviewSession;

const TOAST_TTL: Duration = Duration::from_secs(3);
static NEXT_COMMENT_SEQ: AtomicU64 = AtomicU64::new(1);
type ChangeProbeResult = ((String, String), String, Option<NewerChangesNotice>);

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

fn checkout_matches_snapshot(checkout: &ResolvedThreadCheckout, snapshot: &ReviewSnapshot) -> bool {
    checkout.env_id == snapshot.checkout.env_id
        && checkout.project_id == snapshot.checkout.project_id
        && checkout.thread_id == snapshot.checkout.thread_id
        && checkout.worktree == snapshot.checkout.worktree
}

fn resolve_review_checkout(
    client: &mut dyn HubClient,
    env_id: &str,
    thread_id: &str,
) -> Result<ResolvedThreadCheckout, String> {
    match client.request(HubRequest::ResolveThreadCheckout {
        env_id: env_id.to_owned(),
        thread_id: thread_id.to_owned(),
    }) {
        Ok(HubResponse::ThreadCheckout(checkout)) => Ok(checkout),
        Ok(HubResponse::Error(err)) => Err(err),
        Ok(_) => Err("Unexpected Hub response resolving Thread checkout.".into()),
        Err(err) => Err(err),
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
    pub store_dir: Option<PathBuf>,
    pub persist_layout: bool,
    pub change_watch_enabled: bool,
    pub mode: ReviewRenderMode,
    pub theme: Theme,
    pub mouse_enabled: bool,

    pub search_active: bool,
    pub help_open: bool,
    pub baseline_menu: Option<BaselineSelectorState>,
    pub comment_editor: Option<ReviewCommentEditor>,
    pub review_preview: Option<ReviewPreviewState>,
    pub reattach_target: Option<ReattachCommentTarget>,
    preview_drafts: HashMap<(String, String, String), preview::CachedPreviewDraft>,
    pub pending_g: bool,

    status_toast: Option<(String, Instant)>,
    last_area: Rect,
    nav_area: Rect,
    diff_area: Rect,
    diff_viewport_height: usize,
    nav_viewport_height: usize,
    change_probe_rx: Option<Receiver<ChangeProbeResult>>,
    change_probe_tx: Option<Sender<ChangeProbeResult>>,
    change_probe_in_flight: bool,
    last_change_probe_at: Option<Instant>,
    change_probe_stop: Arc<AtomicBool>,
}

impl Drop for ReviewWorkspace {
    fn drop(&mut self) {
        self.change_probe_stop.store(true, Ordering::Relaxed);
    }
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
            store_dir: None,
            persist_layout,
            change_watch_enabled: false,
            mode,
            theme: Theme::detect(),
            mouse_enabled,
            search_active: false,
            help_open: false,
            baseline_menu: None,
            comment_editor: None,
            review_preview: None,
            reattach_target: None,
            preview_drafts: HashMap::new(),
            pending_g: false,
            status_toast: None,
            last_area: Rect::default(),
            nav_area: Rect::default(),
            diff_area: Rect::default(),
            diff_viewport_height: 16,
            nav_viewport_height: 16,
            change_probe_rx: None,
            change_probe_tx: None,
            change_probe_in_flight: false,
            last_change_probe_at: None,
            change_probe_stop: Arc::new(AtomicBool::new(false)),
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
        self.reattach_target = None;
        self.pending_g = false;
    }

    fn note_preview_focus_change(&mut self, env_id: &str, thread_id: &str) {
        if let Some(ref mut preview) = self.review_preview {
            if preview.env_id != env_id || preview.thread_id != thread_id {
                preview.focus_changed_notice = Some(format!(
                    "Focus moved to {thread_id} — preview stays bound to originating Thread {}.",
                    preview.thread_id
                ));
            } else {
                preview.focus_changed_notice = None;
            }
        }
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

    pub(crate) fn record_open_error(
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
        let key = (env_id.to_owned(), thread_id.to_owned());
        let resolved_checkout = if self.sessions.contains_key(&key) {
            Some(resolve_review_checkout(client, env_id, thread_id)?)
        } else {
            None
        };
        let identity_changed = resolved_checkout.as_ref().is_some_and(|checkout| {
            self.sessions.get(&key).is_some_and(|sess| {
                sess.snapshot.checkout.env_id != checkout.env_id
                    || sess.snapshot.checkout.project_id != checkout.project_id
                    || sess.snapshot.checkout.thread_id != checkout.thread_id
                    || sess.snapshot.checkout.worktree != checkout.worktree
            })
        });
        if (self.origin.as_ref() != Some(&target) || identity_changed)
            && let Err(err) = self.flush_persistence()
        {
            self.set_toast(format!("Review switch stopped: {err}"));
            return Err(err);
        }
        self.follow_target = Some(target.clone());
        self.note_preview_focus_change(env_id, thread_id);

        // Restore existing per-Thread session when no explicit scope override was requested
        // and the session is not currently in an errored state. If the in-memory session is
        // clean (`!ui_dirty`), catch up with any newer store revision; if dirty (including conflict),
        // retain local edits and warn without losing data.
        if scope_override.is_none()
            && !self.errors.contains_key(&key)
            && !identity_changed
            && self.sessions.contains_key(&key)
        {
            let mut drop_clean_session = false;
            let mut replace_with_persisted: Option<(
                PersistedThreadReview,
                ReviewSnapshot,
                Option<String>,
            )> = None;
            if self.is_store_enabled()
                && let Some(ref store_dir) = self.store_dir
                && let Some(sess) = self.sessions.get_mut(&key)
                && !sess.ui_dirty
            {
                let c = &sess.snapshot.checkout;
                if let Ok(Some(mut loaded)) = load_thread_review_at(
                    store_dir,
                    &c.env_id,
                    &c.project_id,
                    &c.thread_id,
                    &c.worktree,
                ) && loaded.record.revision != sess.merge_base.revision
                {
                    if loaded.record.active_snapshot_id.as_deref()
                        == Some(sess.snapshot.snapshot_id.as_str())
                    {
                        sess.apply_persisted_sync(&loaded.record);
                    } else if let Some(saved_snap) = loaded.unfinished_snapshot.take() {
                        replace_with_persisted =
                            Some((loaded.record, saved_snap, loaded.snapshot_recovery_warning));
                    } else {
                        drop_clean_session = true;
                    }
                }
            }
            if let Some((record, saved_snap, warn)) = replace_with_persisted {
                let mut nav_open = self.layout_prefs.navigator_open;
                let mut sess =
                    ThreadReviewSession::from_persisted(saved_snap, record, warn, &mut nav_open);
                self.layout_prefs.navigator_open = nav_open;
                if let Some(turn_id) = fallback_turn_id.clone() {
                    sess.fallback_turn_id = Some(turn_id);
                }
                self.sessions.insert(key.clone(), sess);
            } else if drop_clean_session {
                self.sessions.remove(&key);
            }
            if self.sessions.contains_key(&key) {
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
                } else if let Some(warn) = self
                    .active_session()
                    .and_then(|s| s.persistence_warning.clone())
                {
                    self.set_toast(warn);
                }
                if self.change_watch_enabled {
                    self.trigger_change_check();
                }
                if self
                    .active_session()
                    .is_some_and(|s| s.pending_delivery.is_some())
                {
                    let _ = self.reconcile_active_pending(client);
                }
                return Ok(true);
            }
        }

        let mut loaded_persisted =
            if self.is_store_enabled() && (!self.sessions.contains_key(&key) || identity_changed) {
                match self.load_persisted_for_target(env_id, thread_id, client) {
                    Ok(res) => res,
                    Err(err) => {
                        let requested_scope = scope_override.unwrap_or_default();
                        self.record_open_error(
                            target,
                            PendingReviewRequest {
                                scope: requested_scope,
                                remembered_base: None,
                                fallback_turn_id,
                            },
                            err.clone(),
                        );
                        return Err(err);
                    }
                }
            } else {
                None
            };

        let mut persistence_warn = loaded_persisted.as_ref().and_then(|(_, warn)| warn.clone());

        if scope_override.is_none()
            && let Some((ref mut loaded, _)) = loaded_persisted
            && let Some(saved_snap) = loaded.unfinished_snapshot.take()
        {
            let record = std::mem::take(&mut loaded.record);
            self.errors.remove(&key);
            self.pending_requests.remove(&key);
            let mut nav_open = self.layout_prefs.navigator_open;
            let mut sess = ThreadReviewSession::from_persisted(
                saved_snap,
                record,
                persistence_warn.take(),
                &mut nav_open,
            );
            self.layout_prefs.navigator_open = nav_open;
            if let Some(turn_id) = fallback_turn_id.clone() {
                sess.fallback_turn_id = Some(turn_id);
            }
            self.sessions.insert(key, sess);
            self.origin = Some(target);
            self.open = true;
            self.clear_transient_overlays();
            if let Some(turn_id) = fallback_turn_id {
                self.set_toast(format!(
                    "Turn {turn_id} scope unavailable (attribution unavailable); showing Thread scope."
                ));
            } else if let Some(warn) = self
                .active_session()
                .and_then(|s| s.persistence_warning.clone())
            {
                self.set_toast(warn);
            }
            if self.change_watch_enabled {
                self.trigger_change_check();
            }
            if self
                .active_session()
                .is_some_and(|s| s.pending_delivery.is_some())
            {
                let _ = self.reconcile_active_pending(client);
            }
            return Ok(true);
        }

        let persisted_record = loaded_persisted.map(|(l, _)| l.record);
        let requested_scope = scope_override.unwrap_or_else(|| {
            self.sessions
                .get(&key)
                .filter(|_| !identity_changed)
                .map(|s| s.scope.clone())
                .or_else(|| {
                    persisted_record
                        .as_ref()
                        .and_then(|r| r.worktree_prefs.as_ref())
                        .and_then(|p| p.preferred_scope.clone())
                })
                .unwrap_or_default()
        });
        let remembered_base = match &requested_scope {
            ReviewScope::Branch {
                base_ref: Some(base),
            } => Some(base.clone()),
            _ => self
                .sessions
                .get(&key)
                .filter(|_| !identity_changed)
                .and_then(|s| s.remembered_base.clone())
                .or_else(|| {
                    persisted_record
                        .as_ref()
                        .and_then(|r| r.worktree_prefs.as_ref())
                        .and_then(|p| p.remembered_base.clone())
                }),
        };
        let previous_reviewed = self
            .sessions
            .get(&key)
            .filter(|_| !identity_changed)
            .and_then(|s| self.load_latest_baseline_for_session(s))
            .or_else(|| {
                persisted_record
                    .as_ref()
                    .and_then(|r| r.reviewed_baseline.clone())
            });

        let request = ReviewSnapshotRequest {
            scope: requested_scope.clone(),
            remembered_base: remembered_base.clone(),
            previous_reviewed,
            ..ReviewSnapshotRequest::default()
        };

        match client.request(HubRequest::CaptureReviewSnapshot {
            env_id: env_id.to_owned(),
            thread_id: thread_id.to_owned(),
            request,
        }) {
            Ok(HubResponse::ReviewSnapshot(snapshot)) => {
                if let Some(checkout) = resolved_checkout.as_ref()
                    && !checkout_matches_snapshot(checkout, &snapshot)
                {
                    return Err(
                        "Thread checkout changed during review capture; retry the review open."
                            .into(),
                    );
                }
                self.errors.remove(&key);
                self.pending_requests.remove(&key);
                if identity_changed {
                    let replacement = if let Some(record) = persisted_record {
                        let mut navigator_open = self.layout_prefs.navigator_open;
                        let mut sess = ThreadReviewSession::from_persisted(
                            *snapshot,
                            record,
                            persistence_warn.clone(),
                            &mut navigator_open,
                        );
                        sess.scope = requested_scope.clone();
                        sess.remembered_base = remembered_base.clone();
                        sess.fallback_turn_id = fallback_turn_id.clone();
                        self.layout_prefs.navigator_open = navigator_open;
                        sess
                    } else {
                        ThreadReviewSession::from_snapshot(
                            *snapshot,
                            requested_scope.clone(),
                            remembered_base.clone(),
                            fallback_turn_id.clone(),
                        )
                    };
                    self.sessions.insert(key.clone(), replacement);
                } else if let Some(sess) = self.sessions.get_mut(&key) {
                    sess.scope = requested_scope;
                    sess.remembered_base = remembered_base;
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
                    if let Some(record) = persisted_record {
                        sess.init_from_persisted_record(record);
                    }
                    if self.layout_prefs.navigator_open && sess.snapshot.files.is_empty() {
                        sess.focus = ReviewFocus::Diff;
                    }
                    self.sessions.insert(key.clone(), sess);
                }
                self.origin = Some(target);
                self.open = true;
                self.clear_transient_overlays();
                self.persist_active_snapshot();
                if let Some(warn) = persistence_warn
                    && let Some(sess) = self.sessions.get_mut(&key)
                    && sess.persistence_warning.is_none()
                {
                    sess.persistence_warning = Some(warn);
                }
                if self.change_watch_enabled {
                    self.trigger_change_check();
                }
                if let Some(turn_id) = fallback_turn_id {
                    self.set_toast(format!(
                        "Turn {turn_id} scope unavailable (attribution unavailable); showing Thread scope."
                    ));
                } else if let Some(warn) = self
                    .active_session()
                    .and_then(|s| s.persistence_warning.clone())
                {
                    self.set_toast(warn);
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
        self.note_preview_focus_change(env_id, thread_id);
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

    pub fn switch_scope(&mut self, scope: ReviewScope, client: &mut dyn HubClient) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        if self
            .sessions
            .get(&key)
            .is_some_and(|s| s.pending_delivery.is_some())
        {
            self.set_toast(
                "Scope locked while delivery is pending — press Ctrl+R to reconcile first.",
            );
            return;
        }
        let resolved_checkout =
            match resolve_review_checkout(client, &origin.env_id, &origin.thread_id) {
                Ok(checkout) => checkout,
                Err(err) => {
                    self.set_toast(format!("Baseline switch failed: {err}"));
                    return;
                }
            };
        let destination_record = if self.is_store_enabled()
            && let Some(store_dir) = self.store_dir.as_deref()
        {
            load_thread_review_at(
                store_dir,
                &resolved_checkout.env_id,
                &resolved_checkout.project_id,
                &resolved_checkout.thread_id,
                &resolved_checkout.worktree,
            )
            .ok()
            .flatten()
            .map(|loaded| loaded.record)
        } else {
            None
        };
        let identity_changed = self.sessions.get(&key).is_some_and(|sess| {
            sess.snapshot.checkout.env_id != resolved_checkout.env_id
                || sess.snapshot.checkout.project_id != resolved_checkout.project_id
                || sess.snapshot.checkout.thread_id != resolved_checkout.thread_id
                || sess.snapshot.checkout.worktree != resolved_checkout.worktree
        });
        if identity_changed && let Err(err) = self.flush_persistence() {
            self.set_toast(format!("Baseline switch stopped: {err}"));
            return;
        }
        let remembered_base = match &scope {
            ReviewScope::Branch {
                base_ref: Some(base),
            } => Some(base.clone()),
            _ if identity_changed => destination_record
                .as_ref()
                .and_then(|record| record.worktree_prefs.as_ref())
                .and_then(|prefs| prefs.remembered_base.clone()),
            _ => self
                .sessions
                .get(&key)
                .and_then(|s| s.remembered_base.clone()),
        };
        let previous_reviewed = if identity_changed {
            destination_record
                .as_ref()
                .and_then(|record| record.reviewed_baseline.clone())
        } else {
            self.sessions
                .get(&key)
                .and_then(|s| self.load_latest_baseline_for_session(s))
        };
        let request = ReviewSnapshotRequest {
            scope: scope.clone(),
            remembered_base: remembered_base.clone(),
            previous_reviewed,
            ..ReviewSnapshotRequest::default()
        };
        match client.request(HubRequest::CaptureReviewSnapshot {
            env_id: origin.env_id,
            thread_id: origin.thread_id,
            request,
        }) {
            Ok(HubResponse::ReviewSnapshot(snapshot)) => {
                if !checkout_matches_snapshot(&resolved_checkout, &snapshot) {
                    self.set_toast(
                        "Baseline switch stopped because the Thread checkout changed during capture.",
                    );
                    return;
                }
                self.errors.remove(&key);
                if identity_changed {
                    let mut navigator_open = self.layout_prefs.navigator_open;
                    let mut sess = if let Some(record) = destination_record {
                        ThreadReviewSession::from_persisted(
                            *snapshot,
                            record,
                            None,
                            &mut navigator_open,
                        )
                    } else {
                        ThreadReviewSession::from_snapshot(
                            *snapshot,
                            scope.clone(),
                            remembered_base.clone(),
                            None,
                        )
                    };
                    sess.scope = scope.clone();
                    sess.remembered_base = remembered_base.clone();
                    self.layout_prefs.navigator_open = navigator_open;
                    self.sessions.insert(key.clone(), sess);
                } else if let Some(sess) = self.sessions.get_mut(&key) {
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
                if self.persist_active_snapshot() {
                    self.set_toast("Updated comparison baseline");
                }
            }
            Ok(HubResponse::Error(err)) => self.set_toast(err),
            Ok(_) => self.set_toast("Unexpected Hub response switching baseline."),
            Err(err) => self.set_toast(format!("Baseline switch failed: {err}")),
        }
    }
}

pub fn file_version_key(file: &ReviewFileChange) -> Option<FileVersionDigest> {
    viewed_version_digest(file).or_else(|| file.old_version.clone())
}
