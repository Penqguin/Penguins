//! Phase 4 review feedback delivery, persistence-before-send, pending reconciliation, and
//! stale comment reattachment for [`ReviewWorkspace`].

use super::diff_view::resolve_range_anchor;
use super::format::{action_label, short_snapshot_id};
use super::preview::{PreviewOutcome, ReviewPreviewState};
use super::{ReviewAction, ReviewFocus, ReviewTarget, ReviewWorkspace, file_version_key};
use crate::env::{correlate_sent_message, generate_client_message_id};
use crate::protocol::{
    HubClient, HubRequest, HubResponse, SendDispatchResult, ThreadCommand, ThreadSnapshotData,
};
use crate::review::{
    CommentAnchor, PendingReviewDelivery, ReviewActionKind, ReviewComment, ReviewMergeBase,
    ReviewSnapshot, WorktreeIdentity, begin_pending_delivery_versioned_at,
    cancel_pending_delivery_at, confirm_pending_delivery_versioned_at, load_thread_review_at,
    reattach_comments, record_review_action_versioned_at,
};
use ratatui::crossterm::event::KeyEvent;
use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReattachCommentTarget {
    pub env_id: String,
    pub thread_id: String,
    pub snapshot_id: String,
    pub comment_id: String,
    pub original_comment: ReviewComment,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ReconcileOutcome {
    NonePending,
    Confirmed(ReviewAction),
    ConfirmedPersistenceFailed,
    ProvenNotAccepted(String),
    StillPending(String),
}

enum FinalizeOutcome {
    Confirmed(ReviewAction),
    PersistenceFailed,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn draft_key(env_id: &str, thread_id: &str, snapshot_id: &str) -> (String, String, String) {
    (
        env_id.to_owned(),
        thread_id.to_owned(),
        snapshot_id.to_owned(),
    )
}

fn completion_toast(
    action: ReviewActionKind,
    queued: bool,
    baseline_advanced: bool,
    narrow_recorded: bool,
    snapshot_id: &str,
) -> String {
    let short_id = short_snapshot_id(snapshot_id);
    if action == ReviewActionKind::SendFeedback {
        let verb = if queued { "queued" } else { "sent" };
        return format!(
            "Feedback {verb} on originating Thread (snapshot {short_id}; review stays open)."
        );
    }
    let prefix = match action {
        ReviewActionKind::RequestChanges if queued => "Request changes queued".to_owned(),
        ReviewActionKind::RequestChanges => "Request changes accepted".to_owned(),
        _ => "Marked reviewed (no message sent)".to_owned(),
    };
    if baseline_advanced {
        format!("{prefix} — baseline advanced to {short_id}.")
    } else if narrow_recorded {
        format!("{prefix} — narrow completion recorded (baseline unchanged).")
    } else {
        format!("{prefix} — review finished (baseline unchanged).")
    }
}

fn missing_included_comment(
    included_ids: &BTreeSet<String>,
    comments: &[ReviewComment],
) -> Option<String> {
    included_ids.iter().find_map(|id| {
        (!comments.iter().any(|c| &c.id == id)).then(|| {
            format!("Included comment `{id}` is missing from this preview; close and reopen it.")
        })
    })
}

fn did_advance_baseline(snapshot: &ReviewSnapshot) -> bool {
    snapshot.comparison.is_full_review_eligible
        && !snapshot.integrity.is_incomplete()
        && !snapshot.files_truncated
}

fn sync_session_preserving_dirty_ui(
    sess: &mut super::ThreadReviewSession,
    saved: &crate::review::PersistedThreadReview,
) {
    let preserved = (sess.ui_dirty || sess.pending_save_at.is_some()).then(|| {
        (
            sess.collapsed_files.clone(),
            sess.viewed_files.clone(),
            sess.persisted_viewed_files.clone(),
            sess.pending_save_at,
        )
    });
    sess.apply_persisted_sync(saved);
    if let Some((collapsed, viewed, persisted_viewed, save_at)) = preserved {
        let rebuild = sess.collapsed_files != collapsed;
        sess.collapsed_files = collapsed;
        sess.viewed_files = viewed;
        sess.persisted_viewed_files = persisted_viewed;
        if rebuild {
            sess.rebuild_rows();
            sess.clamp_cursors();
            sess.sync_selected_file_from_cursor();
        }
        sess.ui_dirty = true;
        sess.pending_save_at = save_at;
    }
}

fn confirm_matches_draft(
    draft: &super::preview::CachedPreviewDraft,
    pending: &PendingReviewDelivery,
) -> bool {
    draft.action == pending.action
        && draft.text.trim() == pending.payload_text.trim()
        && draft.included_ids == pending.included_comment_ids.iter().cloned().collect()
}

impl ReviewWorkspace {
    /// Opens the editable preview overlay for a batch action (`SendFeedback`, `RequestChanges`,
    /// or local-only `MarkReviewed`), strictly bound to the originating Thread & snapshot.
    pub fn open_action_preview(&mut self, action: ReviewActionKind) {
        self.open_action_preview_inner(action, None);
    }

    /// Opens an immediate single-comment `SendFeedback` preview (bound to origin & snapshot).
    pub fn open_immediate_comment_preview(&mut self, comment_id: String) {
        self.open_action_preview_inner(ReviewActionKind::SendFeedback, Some(comment_id));
    }

    fn open_action_preview_inner(
        &mut self,
        action: ReviewActionKind,
        immediate_comment_id: Option<String>,
    ) {
        if self.review_preview.is_some() {
            self.set_toast("Close the current preview before opening another.");
            return;
        }
        let Some(sess) = self.active_session() else {
            return;
        };
        if let Some(pending) = sess.pending_delivery.as_ref() {
            self.set_toast(format!(
                "Delivery pending ({}, msg:{}) — press Ctrl+R to reconcile before sending again.",
                action_label(pending.action),
                short_snapshot_id(&pending.client_message_id),
            ));
            return;
        }
        let c = &sess.snapshot.checkout;
        let (env_id, project_id, thread_id, worktree) =
            (&c.env_id, &c.project_id, &c.thread_id, &c.worktree);
        if let Some(pending) =
            self.persisted_has_pending_delivery(env_id, project_id, thread_id, worktree)
        {
            self.set_toast(format!(
                "Delivery pending in another pane ({}, msg:{}) — press Ctrl+R to reconcile first.",
                action_label(pending.action),
                short_snapshot_id(&pending.client_message_id),
            ));
            return;
        }
        let unviewed = sess
            .snapshot
            .files
            .len()
            .saturating_sub(sess.viewed_count());
        let has_newer = sess.newer_changes.is_some();
        let key = draft_key(&c.env_id, &c.thread_id, &sess.snapshot.snapshot_id);
        let cached = immediate_comment_id
            .is_none()
            .then(|| self.preview_drafts.get(&key).cloned())
            .flatten();
        self.review_preview = Some(ReviewPreviewState::new(
            sess.snapshot.clone(),
            sess.merge_base.clone(),
            action,
            sess.comments.clone(),
            unviewed,
            has_newer,
            immediate_comment_id,
            cached,
        ));
    }

    pub(super) fn handle_preview_key(
        &mut self,
        key: KeyEvent,
        client: &mut dyn HubClient,
    ) -> ReviewAction {
        let outcome = match self.review_preview.as_mut() {
            Some(preview) => preview.handle_key(key),
            None => return ReviewAction::None,
        };
        match outcome {
            PreviewOutcome::Continue => ReviewAction::None,
            PreviewOutcome::Close => {
                if let Some(preview) = self.review_preview.take()
                    && preview.immediate_comment_id.is_none()
                    && preview.action != ReviewActionKind::MarkReviewed
                {
                    self.preview_drafts.insert(
                        draft_key(&preview.env_id, &preview.thread_id, &preview.snapshot_id),
                        preview.to_cached_draft(),
                    );
                }
                self.set_toast("Preview closed — comments and outgoing draft preserved.");
                ReviewAction::None
            }
            PreviewOutcome::Submit => self.submit_review_preview(client),
        }
    }

    /// Submits the active preview directly (no redundant second confirmation).
    pub fn submit_review_preview(&mut self, client: &mut dyn HubClient) -> ReviewAction {
        let Some(preview) = self.review_preview.as_ref() else {
            return ReviewAction::None;
        };
        let (env_id, project_id, thread_id, worktree, snapshot, snapshot_id, action, included_ids) = (
            preview.env_id.clone(),
            preview.project_id.clone(),
            preview.thread_id.clone(),
            preview.worktree.clone(),
            preview.snapshot.clone(),
            preview.snapshot_id.clone(),
            preview.action,
            preview.included_ids.clone(),
        );
        let payload_text = preview.message_text().trim().to_owned();
        let (preview_comments, preview_merge_base) =
            (preview.comments.clone(), preview.merge_base.clone());
        let origin_key = (env_id.clone(), thread_id.clone());
        let (current_comments, session_merge_base, session_pending) = self
            .sessions
            .get(&origin_key)
            .filter(|s| s.snapshot.snapshot_id == snapshot_id)
            .map(|s| {
                (
                    s.comments.clone(),
                    s.merge_base.clone(),
                    s.pending_delivery.clone(),
                )
            })
            .unwrap_or_else(|| (preview_comments.clone(), preview_merge_base.clone(), None));

        if let Some(ref pending) = session_pending {
            if let Some(p) = self.review_preview.as_mut() {
                p.error = Some(format!(
                    "Pending delivery `{}` ({}) awaits reconciliation; press Esc and Ctrl+R.",
                    short_snapshot_id(&pending.client_message_id),
                    action_label(pending.action),
                ));
            }
            return ReviewAction::None;
        }

        let current_snapshot = self
            .sessions
            .get(&origin_key)
            .map(|session| &session.snapshot)
            .unwrap_or(&snapshot);
        if let Err(message) = preview.validate_for_submit(current_snapshot, &current_comments) {
            if let Some(preview) = self.review_preview.as_mut() {
                preview.error = Some(message);
            }
            return ReviewAction::None;
        }

        // Also ensure every included comment ID exists in the preview snapshot before dispatch.
        if action != ReviewActionKind::MarkReviewed
            && let Some(err) = missing_included_comment(&included_ids, &preview_comments)
        {
            if let Some(p) = self.review_preview.as_mut() {
                p.error = Some(err);
            }
            return ReviewAction::None;
        }

        if action == ReviewActionKind::MarkReviewed {
            let baseline_advanced = did_advance_baseline(&snapshot);
            let narrow_recorded = !snapshot.comparison.is_full_review_eligible;
            if self.is_store_enabled()
                && let Some(ref store_dir) = self.store_dir
                && let Err(err) = record_review_action_versioned_at(
                    store_dir,
                    &snapshot,
                    ReviewActionKind::MarkReviewed,
                    current_comments,
                    now_epoch_ms(),
                    Some(&session_merge_base),
                )
            {
                if let Some(p) = self.review_preview.as_mut() {
                    p.error = Some(err.to_string());
                }
                return ReviewAction::None;
            }
            self.review_preview = None;
            self.preview_drafts
                .remove(&draft_key(&env_id, &thread_id, &snapshot_id));
            self.sessions.remove(&origin_key);
            self.set_toast(completion_toast(
                ReviewActionKind::MarkReviewed,
                false,
                baseline_advanced,
                narrow_recorded,
                &snapshot_id,
            ));
            return if self.origin.as_ref() == Some(&ReviewTarget { env_id, thread_id }) {
                ReviewAction::Return { close_pane: true }
            } else {
                ReviewAction::None
            };
        }

        if payload_text.is_empty() {
            if let Some(p) = self.review_preview.as_mut() {
                p.error = Some("Outgoing message cannot be empty.".into());
            }
            return ReviewAction::None;
        }

        let client_message_id = generate_client_message_id();
        let included_comment_ids: Vec<String> = included_ids.iter().cloned().collect();
        let pending = PendingReviewDelivery {
            action,
            snapshot_id: snapshot_id.clone(),
            client_message_id: client_message_id.clone(),
            payload_text: payload_text.clone(),
            included_comment_ids: included_comment_ids.clone(),
            created_at_ms: now_epoch_ms(),
        };

        // Step 1: Persist BEFORE sending so restarts or lost acks keep the snapshot & comments.
        let mut confirm_comments = current_comments.clone();
        let mut confirm_merge_base = session_merge_base;
        if self.is_store_enabled()
            && let Some(ref store_dir) = self.store_dir
        {
            match begin_pending_delivery_versioned_at(
                store_dir,
                &snapshot,
                pending.clone(),
                current_comments,
                Some(&preview_merge_base),
            ) {
                Ok(saved) => {
                    confirm_comments = saved.comments.clone();
                    confirm_merge_base = crate::review::ReviewMergeBase::from_record(&saved);
                    if let Some(sess) = self.sessions.get_mut(&origin_key)
                        && sess.snapshot.snapshot_id == snapshot_id
                    {
                        sync_session_preserving_dirty_ui(sess, &saved);
                    }
                }
                Err(err) => {
                    if let Some(p) = self.review_preview.as_mut() {
                        p.error = Some(format!("Could not persist before send (not sent): {err}"));
                    }
                    return ReviewAction::None;
                }
            }
        } else if let Some(sess) = self.sessions.get_mut(&origin_key)
            && sess.snapshot.snapshot_id == snapshot_id
        {
            sess.pending_delivery = Some(pending.clone());
        }

        // Step 2: Single send strictly to the originating Thread with stable correlation ID.
        let reply = client.request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: env_id.clone(),
            thread_id: thread_id.clone(),
            text: payload_text.clone(),
            client_message_id: Some(client_message_id.clone()),
        }));

        // Step 3: Classify outcome with strict (thread_id, client_message_id) acknowledgement check.
        match reply {
            Ok(HubResponse::SendOutcome(SendDispatchResult::Accepted {
                thread_id: ack_tid,
                client_message_id: ack_id,
                queued,
                ..
            }))
            | Ok(HubResponse::SendOutcome(SendDispatchResult::Reconciled {
                thread_id: ack_tid,
                client_message_id: ack_id,
                queued,
            })) if ack_tid == thread_id && ack_id == client_message_id => {
                match self.finalize_confirmed_delivery(
                    &snapshot,
                    &pending,
                    &confirm_comments,
                    Some(&confirm_merge_base),
                    queued,
                    true,
                ) {
                    FinalizeOutcome::Confirmed(action) => action,
                    FinalizeOutcome::PersistenceFailed => ReviewAction::None,
                }
            }
            Ok(HubResponse::SendOutcome(
                SendDispatchResult::PreWriteFailed { reason }
                | SendDispatchResult::Rejected { reason },
            )) => {
                let cleared = self.cancel_persisted_pending(
                    &env_id,
                    &project_id,
                    &thread_id,
                    &worktree,
                    &client_message_id,
                );
                if let Some(p) = self.review_preview.as_mut() {
                    p.error = Some(reason.clone());
                }
                if cleared {
                    self.set_toast(format!(
                        "Delivery rejected (review open, comments editable): {reason}"
                    ));
                }
                ReviewAction::None
            }
            Ok(HubResponse::SendOutcome(SendDispatchResult::Unconfirmed { reason, .. })) => {
                self.keep_pending_after_uncertainty(&env_id, &thread_id, &snapshot_id, &reason)
            }
            Ok(HubResponse::Error(reason)) | Err(reason) => {
                self.keep_pending_after_uncertainty(&env_id, &thread_id, &snapshot_id, &reason)
            }
            Ok(_) => self.keep_pending_after_uncertainty(
                &env_id,
                &thread_id,
                &snapshot_id,
                "Unexpected or mismatched acknowledgement from Hub.",
            ),
        }
    }

    /// Finalizes a confirmed delivery, retaining recovery state and warning on persistence error.
    fn finalize_confirmed_delivery(
        &mut self,
        snapshot: &ReviewSnapshot,
        pending: &PendingReviewDelivery,
        current_comments: &[ReviewComment],
        merge_base: Option<&ReviewMergeBase>,
        queued: bool,
        from_active_submit: bool,
    ) -> FinalizeOutcome {
        let c = &snapshot.checkout;
        let (env_id, project_id, thread_id, worktree) = (
            c.env_id.as_str(),
            c.project_id.as_str(),
            c.thread_id.as_str(),
            &c.worktree,
        );
        let included: BTreeSet<&str> = pending
            .included_comment_ids
            .iter()
            .map(String::as_str)
            .collect();
        let remaining: Vec<ReviewComment> = current_comments
            .iter()
            .filter(|c| !included.contains(c.id.as_str()))
            .cloned()
            .collect();
        let baseline_advanced =
            pending.action != ReviewActionKind::SendFeedback && did_advance_baseline(snapshot);
        let narrow_recorded = pending.action != ReviewActionKind::SendFeedback
            && !snapshot.comparison.is_full_review_eligible;
        let key = (env_id.to_owned(), thread_id.to_owned());
        let preview_matches = self.review_preview.as_ref().is_some_and(|p| {
            p.env_id == env_id && p.thread_id == thread_id && p.snapshot_id == pending.snapshot_id
        });
        let persisted = if self.is_store_enabled()
            && let Some(ref store_dir) = self.store_dir
        {
            match confirm_pending_delivery_versioned_at(
                store_dir,
                env_id,
                project_id,
                thread_id,
                worktree,
                &pending.client_message_id,
                remaining.clone(),
                now_epoch_ms(),
                merge_base,
            ) {
                Ok(saved) => Some(saved),
                Err(err) => {
                    let warning = format!(
                        "Accepted by Thread, but failed saving confirmation: {err} — pending state retained for recovery (press Ctrl+R; do not resend)."
                    );
                    if let Some(sess) = self.sessions.get_mut(&key) {
                        sess.pending_delivery.get_or_insert_with(|| pending.clone());
                        sess.persistence_warning = Some(warning.clone());
                        sess.pending_save_at = None;
                    }
                    if from_active_submit
                        && preview_matches
                        && let Some(preview) = self.review_preview.take()
                    {
                        self.preview_drafts.insert(
                            draft_key(env_id, thread_id, &pending.snapshot_id),
                            preview.to_cached_draft(),
                        );
                    }
                    self.set_toast(warning);
                    return FinalizeOutcome::PersistenceFailed;
                }
            }
        } else {
            None
        };

        if preview_matches
            && (from_active_submit || pending.action != ReviewActionKind::SendFeedback)
        {
            self.review_preview = None;
        }
        let dkey = draft_key(env_id, thread_id, &pending.snapshot_id);
        let clear_draft = from_active_submit
            || pending.action != ReviewActionKind::SendFeedback
            || self
                .preview_drafts
                .get(&dkey)
                .is_some_and(|d| confirm_matches_draft(d, pending));
        if clear_draft {
            self.preview_drafts.remove(&dkey);
        }
        self.set_toast(completion_toast(
            pending.action,
            queued,
            baseline_advanced,
            narrow_recorded,
            &pending.snapshot_id,
        ));

        match pending.action {
            ReviewActionKind::SendFeedback => {
                if let Some(sess) = self.sessions.get_mut(&key) {
                    if let Some(ref saved) = persisted {
                        sync_session_preserving_dirty_ui(sess, saved);
                    } else {
                        sess.pending_delivery = None;
                        sess.comments = remaining;
                        reattach_comments(&mut sess.comments, &sess.snapshot);
                        sess.rebuild_rows();
                    }
                }
                FinalizeOutcome::Confirmed(ReviewAction::None)
            }
            ReviewActionKind::RequestChanges | ReviewActionKind::MarkReviewed => {
                let matches_session = self
                    .sessions
                    .get(&key)
                    .is_some_and(|s| s.snapshot.snapshot_id == pending.snapshot_id);
                if matches_session {
                    self.sessions.remove(&key);
                }
                let close = matches_session
                    && self.origin.as_ref()
                        == Some(&ReviewTarget {
                            env_id: env_id.to_owned(),
                            thread_id: thread_id.to_owned(),
                        });
                FinalizeOutcome::Confirmed(if close {
                    ReviewAction::Return { close_pane: true }
                } else {
                    ReviewAction::None
                })
            }
        }
    }

    fn cancel_persisted_pending(
        &mut self,
        env_id: &str,
        project_id: &str,
        thread_id: &str,
        worktree: &WorktreeIdentity,
        client_message_id: &str,
    ) -> bool {
        let key = (env_id.to_owned(), thread_id.to_owned());
        if self.is_store_enabled()
            && let Some(ref store_dir) = self.store_dir
        {
            match cancel_pending_delivery_at(
                store_dir,
                env_id,
                project_id,
                thread_id,
                worktree,
                client_message_id,
            ) {
                Ok(saved) => {
                    if let Some(sess) = self.sessions.get_mut(&key) {
                        sync_session_preserving_dirty_ui(sess, &saved);
                    }
                    true
                }
                Err(err) => {
                    let msg = format!("Could not clear pending delivery lock: {err}");
                    if let Some(sess) = self.sessions.get_mut(&key) {
                        sess.persistence_warning = Some(msg.clone());
                    }
                    self.set_toast(msg);
                    false
                }
            }
        } else {
            if let Some(sess) = self.sessions.get_mut(&key) {
                sess.pending_delivery = None;
            }
            true
        }
    }

    fn keep_pending_after_uncertainty(
        &mut self,
        env_id: &str,
        thread_id: &str,
        snapshot_id: &str,
        reason: &str,
    ) -> ReviewAction {
        let short_snap = short_snapshot_id(snapshot_id);
        // Save the outgoing text in preview cache for manual inspection without risking auto-resend.
        if let Some(preview) = self.review_preview.take() {
            self.preview_drafts.insert(
                draft_key(env_id, thread_id, snapshot_id),
                preview.to_cached_draft(),
            );
        }
        self.set_toast(format!(
            "Delivery uncertain for {thread_id} (snap {short_snap}; no auto-retry). Ctrl+R reconciles, Alt+D dismisses. ({reason})"
        ));
        ReviewAction::None
    }

    /// Performs a read-only `ReconcileSend` check for the active review's pending delivery.
    pub fn reconcile_active_pending(&mut self, client: &mut dyn HubClient) -> ReviewAction {
        let Some(origin) = self.origin.clone() else {
            return ReviewAction::None;
        };
        let outcome = self.reconcile_pending_for(&origin.env_id, &origin.thread_id, client);
        self.apply_reconcile_toast(outcome, false, None)
    }

    fn apply_reconcile_toast(
        &mut self,
        outcome: ReconcileOutcome,
        dismiss: bool,
        cancel_ctx: Option<(&str, &str, &str, &WorktreeIdentity, &str)>,
    ) -> ReviewAction {
        match outcome {
            ReconcileOutcome::NonePending => {
                if !dismiss {
                    self.set_toast("No pending review delivery to reconcile.");
                }
                ReviewAction::None
            }
            ReconcileOutcome::Confirmed(action) => action,
            ReconcileOutcome::ConfirmedPersistenceFailed => ReviewAction::None,
            ReconcileOutcome::ProvenNotAccepted(reason) => {
                if dismiss {
                    if let Some((env_id, project_id, thread_id, worktree, cmid)) = cancel_ctx
                        && self
                            .cancel_persisted_pending(env_id, project_id, thread_id, worktree, cmid)
                    {
                        self.set_toast(
                            "Pending warning dismissed — delivery was not accepted; review open, comments preserved (no resend).",
                        );
                    }
                } else {
                    self.set_toast(format!(
                        "Reconciliation proved delivery was not accepted (press Alt+D to dismiss): {reason}"
                    ));
                }
                ReviewAction::None
            }
            ReconcileOutcome::StillPending(reason) => {
                let prefix = if dismiss {
                    "Cannot dismiss pending delivery — reconciliation uncertain (no auto-retry)"
                } else {
                    "Still awaiting confirmation (no auto-retry)"
                };
                self.set_toast(format!("{prefix}: {reason}"));
                ReviewAction::None
            }
        }
    }

    fn pending_context(
        &self,
        env_id: &str,
        thread_id: &str,
    ) -> Option<(
        PendingReviewDelivery,
        ReviewSnapshot,
        Vec<ReviewComment>,
        Option<ReviewMergeBase>,
    )> {
        let s = self
            .sessions
            .get(&(env_id.to_owned(), thread_id.to_owned()))?;
        let p = s.pending_delivery.clone()?;
        let base = (s.snapshot.snapshot_id == p.snapshot_id).then(|| s.merge_base.clone());
        Some((p, s.snapshot.clone(), s.comments.clone(), base))
    }

    /// Performs a read-only `ReconcileSend` check for `(env_id, thread_id)` using the persisted
    /// `client_message_id` and confirms ONLY on exact correlation. Never resends.
    pub(super) fn reconcile_pending_for(
        &mut self,
        env_id: &str,
        thread_id: &str,
        client: &mut dyn HubClient,
    ) -> ReconcileOutcome {
        let Some((pending, snapshot, comments, merge_base)) =
            self.pending_context(env_id, thread_id)
        else {
            return ReconcileOutcome::NonePending;
        };

        let reply = client.request(HubRequest::ReconcileSend {
            env_id: env_id.to_owned(),
            thread_id: thread_id.to_owned(),
            client_message_id: pending.client_message_id.clone(),
            text: pending.payload_text.clone(),
        });
        match reply {
            Ok(HubResponse::SendOutcome(SendDispatchResult::Reconciled {
                thread_id: ack_tid,
                client_message_id: ack_id,
                queued,
            })) if ack_tid == thread_id && ack_id == pending.client_message_id => {
                match self.finalize_confirmed_delivery(
                    &snapshot,
                    &pending,
                    &comments,
                    merge_base.as_ref(),
                    queued,
                    false,
                ) {
                    FinalizeOutcome::Confirmed(action) => ReconcileOutcome::Confirmed(action),
                    FinalizeOutcome::PersistenceFailed => {
                        ReconcileOutcome::ConfirmedPersistenceFailed
                    }
                }
            }
            Ok(HubResponse::SendOutcome(
                SendDispatchResult::PreWriteFailed { reason }
                | SendDispatchResult::Rejected { reason },
            )) => ReconcileOutcome::ProvenNotAccepted(reason),
            Ok(HubResponse::SendOutcome(SendDispatchResult::Unconfirmed { reason, .. })) => {
                ReconcileOutcome::StillPending(reason)
            }
            Ok(HubResponse::Error(err)) | Err(err) => ReconcileOutcome::StillPending(err),
            Ok(_) => ReconcileOutcome::StillPending(
                "Unexpected response while checking pending delivery.".into(),
            ),
        }
    }

    /// Passively reconciles a pending delivery from a fresh `ThreadUpdated` snapshot without
    /// issuing extra RPCs or any resend.
    pub fn reconcile_pending_from_thread_snapshot(
        &mut self,
        snap: &ThreadSnapshotData,
    ) -> ReviewAction {
        let Some((pending, review_snapshot, comments, merge_base)) =
            self.pending_context(&snap.meta.env_id, &snap.meta.thread_id)
        else {
            return ReviewAction::None;
        };
        if !correlate_sent_message(snap, &pending.client_message_id) {
            return ReviewAction::None;
        }
        let queued = snap
            .queued_messages
            .iter()
            .any(|q| q.id == pending.client_message_id);
        match self.finalize_confirmed_delivery(
            &review_snapshot,
            &pending,
            &comments,
            merge_base.as_ref(),
            queued,
            false,
        ) {
            FinalizeOutcome::Confirmed(action) => action,
            FinalizeOutcome::PersistenceFailed => ReviewAction::None,
        }
    }

    /// Dismisses a pending delivery warning (`Alt+D`) ONLY after a read-only reconcile check
    /// proves the message was not already accepted. Preserves pending on uncertain/outage outcomes.
    pub fn dismiss_active_pending(&mut self, client: &mut dyn HubClient) -> ReviewAction {
        let Some(origin) = self.origin.clone() else {
            return ReviewAction::None;
        };
        let Some((pending, snapshot, _, _)) =
            self.pending_context(&origin.env_id, &origin.thread_id)
        else {
            return ReviewAction::None;
        };
        let c = &snapshot.checkout;
        let cancel_ctx = (
            origin.env_id.as_str(),
            c.project_id.as_str(),
            origin.thread_id.as_str(),
            &c.worktree,
            pending.client_message_id.as_str(),
        );
        let outcome = self.reconcile_pending_for(&origin.env_id, &origin.thread_id, client);
        self.apply_reconcile_toast(outcome, true, Some(cancel_ctx))
    }

    /// Enters reattach mode for a stale comment so the user can point to its new line/range/file.
    pub fn start_reattach_comment(&mut self, comment_id: &str) -> bool {
        let Some(sess) = self.active_session() else {
            return false;
        };
        let Some(comment) = sess.comments.iter().find(|c| c.id == comment_id).cloned() else {
            self.set_toast("Comment no longer exists.");
            return false;
        };
        let c = &sess.snapshot.checkout;
        self.reattach_target = Some(ReattachCommentTarget {
            env_id: c.env_id.clone(),
            thread_id: c.thread_id.clone(),
            snapshot_id: sess.snapshot.snapshot_id.clone(),
            comment_id: comment.id.clone(),
            original_comment: comment,
        });
        self.set_toast(
            "Reattach mode: navigate to target line/range (v) or file, press Enter/c · Esc cancels",
        );
        true
    }

    pub fn cancel_reattach(&mut self) {
        if self.reattach_target.take().is_some() {
            self.set_toast("Reattach cancelled — stale comment preserved.");
        }
    }

    /// Reattaches the armed stale comment to the currently selected line, range, or file.
    pub fn apply_reattach_at_cursor(&mut self) -> bool {
        let Some(target) = self.reattach_target.clone() else {
            return false;
        };
        let Some(sess) = self.active_session_mut() else {
            self.reattach_target = None;
            return false;
        };
        if sess.snapshot.checkout.env_id != target.env_id
            || sess.snapshot.checkout.thread_id != target.thread_id
            || sess.snapshot.snapshot_id != target.snapshot_id
        {
            self.reattach_target = None;
            self.set_toast("Reattach cancelled — snapshot changed.");
            return false;
        }
        let Some(index) = sess.comments.iter().position(|c| c.id == target.comment_id) else {
            self.reattach_target = None;
            self.set_toast("Comment was deleted in another pane.");
            return false;
        };
        if sess.comments[index] != target.original_comment {
            self.reattach_target = None;
            self.set_toast("Comment changed in another pane; reattach cancelled.");
            return false;
        }

        let resolved = if let Some(anchor_idx) = sess.visual_anchor {
            resolve_range_anchor(&sess.rows, anchor_idx, sess.diff_cursor).map(|(p, a, e)| {
                let d = sess
                    .snapshot
                    .files
                    .iter()
                    .find(|f| f.path == p)
                    .and_then(file_version_key);
                (p, a, d, e)
            })
        } else if sess.focus == ReviewFocus::Navigator {
            sess.snapshot.files.get(sess.selected_file_idx).map(|f| {
                (
                    f.path.clone(),
                    CommentAnchor::File,
                    file_version_key(f),
                    f.path.clone(),
                )
            })
        } else {
            sess.rows.get(sess.diff_cursor).map(|r| {
                let a = r.comment_anchor.clone().unwrap_or(CommentAnchor::File);
                let d = sess
                    .snapshot
                    .files
                    .get(r.file_idx)
                    .and_then(file_version_key);
                (r.path.clone(), a, d, r.comment_excerpt.clone())
            })
        };

        let Some((path, anchor, digest, excerpt)) = resolved else {
            self.set_toast("Select a file or diff line to reattach.");
            return false;
        };
        if path.is_empty() {
            self.set_toast("Cannot reattach to an unattached header; select a file or line.");
            return false;
        }
        let previous = sess.comments.clone();
        let was_dirty = sess.ui_dirty;
        let comment = &mut sess.comments[index];
        comment.path = path;
        comment.anchor = anchor;
        comment.target_digest = digest;
        comment.excerpt = excerpt;
        comment.stale = false;
        comment.stale_reason = None;
        sess.visual_anchor = None;
        sess.rebuild_rows();

        if self.persist_active_progress() {
            self.reattach_target = None;
            self.set_toast("Reattached comment to new target.");
            true
        } else {
            if let Some(sess) = self.active_session_mut() {
                sess.comments = previous;
                sess.rebuild_rows();
                sess.ui_dirty = was_dirty;
                sess.pending_save_at = None;
            }
            false
        }
    }

    /// Loads persisted state for `(env_id, thread_id)` from `store_dir` if available and returns
    /// whether a pending delivery is currently recorded on disk.
    pub(super) fn persisted_has_pending_delivery(
        &self,
        env_id: &str,
        project_id: &str,
        thread_id: &str,
        worktree: &WorktreeIdentity,
    ) -> Option<PendingReviewDelivery> {
        let store_dir = self.store_dir.as_deref()?;
        load_thread_review_at(store_dir, env_id, project_id, thread_id, worktree)
            .ok()
            .flatten()
            .and_then(|l| l.record.pending_delivery)
    }
}
