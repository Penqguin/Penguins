//! Keep uncertain sends outside editable drafts until a correlated read or user acknowledgement.
use super::ThreadPane;
use crate::protocol::{HubClient, HubRequest, HubResponse, SendDispatchResult, ThreadCommand};
use crate::state::{DeliveryCas, SideTargetCas, WorkspaceState};
use serde::{Deserialize, Serialize};

const UNCONFIRMED_SEND_TOAST: &str = "Delivery uncertain. Retry may duplicate work. Alt+R restores to an empty draft, Alt+D dismisses.";
const UNCONFIRMED_LAUNCH_TOAST: &str = "Launch uncertain. Retry may duplicate work. Alt+R restores to an empty draft, Alt+D dismisses.";
const RESTORE_REQUIRES_EMPTY_DRAFT_TOAST: &str =
    "Save or clear the current draft before restoring the uncertain send.";

pub(super) const STALE_RETRY_RESOLVED_TOAST: &str = "Pending launch was already resolved in another pane. Edit the draft, or press Alt+D to send it as new.";
pub(super) const PENDING_LAUNCH_CHANGED_TOAST: &str =
    "Pending launch changed in another pane; refreshed state.";

/// Persisted operation record for uncertain first-send (`CreateThread` / `CreateSideChat`) calls.
///
/// While `awaiting_review` is `true`, `prompt` is kept outside the editable composer draft and
/// immediate `Enter` submissions are blocked until the user acknowledges duplicate risk (`Alt+R`)
/// or dismisses (`Alt+D`). After `Alt+R`, `command_id`, `client_message_id`, and any known
/// `target_thread_id` stay persisted until the retry succeeds, definitively fails, or is dismissed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingCreateDelivery {
    pub(super) command_id: String,
    pub(super) client_message_id: String,
    #[serde(default)]
    pub(super) attempt_id: String,
    #[serde(default)]
    pub(super) target_thread_id: Option<String>,
    pub(super) prompt: String,
    pub(super) awaiting_review: bool,
    #[serde(default)]
    pub(super) reason: Option<String>,
}

impl ThreadPane {
    fn delivery_key(&self, thread: &str) -> String {
        format!("delivery:{}:{}:{thread}", self.env_id.len(), self.env_id)
    }

    pub(super) fn new_chat_delivery_key(&self, project_id: &str) -> String {
        format!(
            "delivery-new:{}:{}:{project_id}",
            self.env_id.len(),
            self.env_id
        )
    }

    pub(super) fn new_side_delivery_key(&self, parent_id: &str) -> String {
        format!(
            "delivery-side-new:{}:{}:{parent_id}",
            self.env_id.len(),
            self.env_id
        )
    }

    pub(super) fn current_new_chat_project_id(&self) -> Option<String> {
        self.project_id.clone().or_else(|| {
            self.projects
                .iter()
                .find(|p| p.env_id == self.env_id)
                .map(|p| p.id.clone())
        })
    }

    pub(super) fn pending_create_delivery(&self, key: &str) -> Option<PendingCreateDelivery> {
        let raw = self.state.get_draft(key);
        if raw.is_empty() {
            return None;
        }
        serde_json::from_str(raw).ok()
    }

    pub(super) fn has_pending_new_side_delivery(&self, parent_id: &str) -> bool {
        let key = self.new_side_delivery_key(parent_id);
        self.pending_create_delivery(&key).is_some()
    }

    pub(super) fn has_blocked_new_side_delivery(&self, parent_id: &str) -> bool {
        let key = self.new_side_delivery_key(parent_id);
        self.pending_create_delivery(&key)
            .is_some_and(|r| r.awaiting_review)
    }

    pub(super) fn clear_matching_create_delivery_targets(
        &mut self,
        env_id: &str,
        target_thread_id: &str,
    ) -> bool {
        let prefix = format!("delivery-side-new:{}:{env_id}:", env_id.len());
        let matching: Vec<(String, String, PendingCreateDelivery)> = self
            .state
            .drafts
            .iter()
            .filter(|(k, v)| k.starts_with(&prefix) && !v.is_empty())
            .filter_map(|(k, v)| {
                let rec: PendingCreateDelivery = serde_json::from_str(v).ok()?;
                (rec.target_thread_id.as_deref() == Some(target_thread_id))
                    .then(|| (k.clone(), v.clone(), rec))
            })
            .collect();
        let mut changed = false;
        for (key, observed_raw, mut rec) in matching {
            rec.target_thread_id = None;
            if matches!(
                self.cas_create_delivery(&key, Some(&observed_raw), Some(&rec), None, None, None),
                Ok(true)
            ) {
                changed = true;
            }
        }
        changed
    }

    /// Resolves `(command_id, client_message_id)` for a first-send attempt, reusing the saved
    /// operation identity when retrying the same prompt after an uncertain outcome.
    pub(super) fn resolve_create_operation_ids(&self, key: &str, prompt: &str) -> (String, String) {
        if let Some(existing) = self.pending_create_delivery(key)
            && existing.prompt == prompt
        {
            return (existing.command_id, existing.client_message_id);
        }
        (
            crate::env::generate_client_message_id(),
            crate::env::generate_client_message_id(),
        )
    }

    pub(super) fn notify_unconfirmed_launch(&mut self) {
        self.set_toast(UNCONFIRMED_LAUNCH_TOAST);
    }

    /// Runs `cas_delivery_key` and, on success, clears the debounce timer and advances the
    /// `persisted_draft_baseline` for any other composer draft flushed by `apply_delta`.
    pub(super) fn run_delivery_cas(&mut self, op: DeliveryCas<'_>) -> Result<bool, String> {
        let dirty = self.snapshot_dirty_composer_drafts();
        let excluded = |k: &str| {
            op.key == k
                || op.clear_draft_if_matches.is_some_and(|(dk, _, _)| dk == k)
                || op.restore_draft_if_empty.is_some_and(|(dk, _)| dk == k)
        };
        let written = super::persistence::DirtyComposerDrafts {
            parent: dirty.parent.filter(|(k, _)| !excluded(k)),
            side: dirty.side.filter(|(k, _)| !excluded(k)),
        };
        let swapped = self.state.cas_delivery_key(op)?;
        if swapped {
            self.pending_save_flush_at = None;
            self.advance_written_composer_baselines(written);
        }
        Ok(swapped)
    }

    /// Clears the current composer's persisted draft ONLY if the locked on-disk value still
    /// matches this editor's `persisted_draft_baseline`, preventing a stale clear-to-empty
    /// (`Ctrl+C` / `Backspace`) from erasing a peer draft saved at the same key.
    pub(super) fn clear_composer_draft_guarded(&mut self, side: bool) {
        let (draft_key, baseline) = if side {
            let Some(key) = self.current_side_draft_key() else {
                return;
            };
            (
                key,
                self.side_chat
                    .composer
                    .persisted_draft_baseline()
                    .to_owned(),
            )
        } else {
            (
                self.current_parent_draft_key(),
                self.composer.persisted_draft_baseline().to_owned(),
            )
        };
        let expected = (!baseline.is_empty()).then_some(baseline.as_str());
        match self.run_delivery_cas(DeliveryCas {
            key: &draft_key,
            expected,
            next: None,
            clear_draft_if_matches: None,
            expected_draft: None,
            restore_draft_if_empty: None,
            side_target: None,
        }) {
            Ok(true) => {
                if side {
                    self.side_draft_dirty = false;
                    self.side_chat.composer.set_persisted_draft_baseline("");
                } else {
                    self.parent_draft_dirty = false;
                    self.composer.set_persisted_draft_baseline("");
                }
            }
            Ok(false) => {
                if side {
                    self.side_draft_dirty = false;
                } else {
                    self.parent_draft_dirty = false;
                }
            }
            Err(err) => self.set_toast(format!("Save failed: {err}")),
        }
    }

    pub(super) fn notify_if_new_chat_blocked(&mut self) {
        if let Some(pid) = self.current_new_chat_project_id() {
            let key = self.new_chat_delivery_key(&pid);
            if self
                .pending_create_delivery(&key)
                .is_some_and(|r| r.awaiting_review)
            {
                self.notify_unconfirmed_launch();
            }
        }
    }

    pub(super) fn sync_side_pending_target_from_state(&mut self, parent_id: &str) {
        let target_key = (self.env_id.clone(), parent_id.to_owned());
        match self
            .state
            .get_pending_side_chat_target(&self.env_id, parent_id)
            .map(str::to_owned)
        {
            Some(tid) => {
                self.side_chat
                    .pending_target_by_parent
                    .insert(target_key, tid);
            }
            None => {
                self.side_chat.pending_target_by_parent.remove(&target_key);
            }
        }
    }

    pub(super) fn cas_create_delivery(
        &mut self,
        key: &str,
        expected_raw: Option<&str>,
        next: Option<&PendingCreateDelivery>,
        expected_draft: Option<(&str, &str)>,
        restore_draft_if_empty: Option<(&str, &str)>,
        side_target: Option<SideTargetCas<'_>>,
    ) -> Result<bool, String> {
        let encoded = match next {
            Some(rec) => Some(
                serde_json::to_string(rec).map_err(|e| format!("encode pending launch: {e}"))?,
            ),
            None => None,
        };
        self.run_delivery_cas(DeliveryCas {
            key,
            expected: expected_raw,
            next: encoded.as_deref(),
            clear_draft_if_matches: None,
            expected_draft,
            restore_draft_if_empty,
            side_target,
        })
    }

    pub(super) fn record_unconfirmed_create(
        &mut self,
        key: String,
        expected_raw: &str,
        mut record: PendingCreateDelivery,
        side: bool,
        expected_side_target: Option<&str>,
    ) {
        record.awaiting_review = true;
        let parent_id = side.then(|| self.thread_id.clone()).flatten();
        let next_side_target = record.target_thread_id.clone();
        let env_id = self.env_id.clone();
        let side_cas = parent_id.as_deref().map(|pid| SideTargetCas {
            env_id: &env_id,
            parent_thread_id: pid,
            expected: expected_side_target,
            next: next_side_target.as_deref().or(expected_side_target),
        });
        match self.cas_create_delivery(
            &key,
            Some(expected_raw),
            Some(&record),
            None,
            None,
            side_cas,
        ) {
            Ok(true) => {
                if let Some(ref pid) = parent_id {
                    self.sync_side_pending_target_from_state(pid);
                }
                if side {
                    self.side_draft_dirty = false;
                } else {
                    self.parent_draft_dirty = false;
                }
                self.notify_unconfirmed_launch();
            }
            Ok(false) => {
                if let Some(ref pid) = parent_id {
                    self.sync_side_pending_target_from_state(pid);
                }
                self.set_toast(PENDING_LAUNCH_CHANGED_TOAST);
            }
            Err(err) => self.set_toast(format!("Save failed: {err}")),
        }
    }

    pub(super) fn reconcile_delivery(&mut self, thread: &str, client: &mut dyn HubClient) -> bool {
        let key = self.delivery_key(thread);
        let Some((id, text)) = self.state.get_draft(&key).split_once('\n') else {
            return true;
        };
        let reply = client.request(HubRequest::ReconcileSend {
            env_id: self.env_id.clone(),
            thread_id: thread.into(),
            client_message_id: id.into(),
            text: text.into(),
        });
        if matches!(reply, Ok(HubResponse::SendOutcome(SendDispatchResult::Reconciled {thread_id, client_message_id, ..})) if thread_id == thread && client_message_id == id)
        {
            self.state.clear_draft(key);
            self.flush_workspace_state_toasted();
            return true;
        }
        self.set_toast(UNCONFIRMED_SEND_TOAST);
        false
    }

    pub(super) fn review_delivery(&mut self, restore: bool, client: &mut dyn HubClient) -> bool {
        let side =
            self.side_chat.open && !self.side_chat.overlay_dismissed && self.side_chat.focused;
        if side {
            if let Some(thread) = self.side_chat.selected_id.clone() {
                return self.review_thread_delivery(&thread, true, restore, client);
            }
            let Some(parent_id) = self.thread_id.clone() else {
                return false;
            };
            let key = self.new_side_delivery_key(&parent_id);
            return self.review_create_delivery(key, true, Some(parent_id), restore, client);
        }
        if let Some(thread) = self.thread_id.clone() {
            return self.review_thread_delivery(&thread, false, restore, client);
        }
        let Some(project_id) = self.current_new_chat_project_id() else {
            return false;
        };
        let key = self.new_chat_delivery_key(&project_id);
        self.review_create_delivery(key, false, None, restore, client)
    }

    fn review_thread_delivery(
        &mut self,
        thread: &str,
        side: bool,
        restore: bool,
        client: &mut dyn HubClient,
    ) -> bool {
        let key = self.delivery_key(thread);
        if self.state.get_draft(&key).is_empty() {
            return false;
        }
        if self.reconcile_delivery(thread, client) {
            self.set_toast("Delivery confirmed. No retry needed.");
            return true;
        }
        if restore {
            let composer = if side {
                &mut self.side_chat.composer
            } else {
                &mut self.composer
            };
            if !composer.text().is_empty() {
                self.set_toast(RESTORE_REQUIRES_EMPTY_DRAFT_TOAST);
                return true;
            }
            let Some((_, text)) = self.state.get_draft(&key).split_once('\n') else {
                return true;
            };
            composer.restore_last_draft(text);
            if side {
                self.side_draft_dirty = true;
            } else {
                self.parent_draft_dirty = true;
            }
        }
        self.state.clear_draft(key);
        self.flush_workspace_state_toasted();
        self.set_toast(if restore {
            "Sending again may duplicate work. Enter to retry."
        } else {
            "Warning dismissed. No message sent."
        });
        true
    }

    fn review_create_delivery(
        &mut self,
        key: String,
        side: bool,
        parent_id: Option<String>,
        restore: bool,
        client: &mut dyn HubClient,
    ) -> bool {
        if !restore && self.stale_retry_blocked.remove(&key).is_some() {
            self.set_toast("Warning dismissed. Enter will send as a new launch.");
            return true;
        }
        let observed_raw = {
            let raw = self.state.get_draft(&key);
            if raw.is_empty() {
                return false;
            }
            raw.to_owned()
        };
        let Ok(mut record) = serde_json::from_str::<PendingCreateDelivery>(&observed_raw) else {
            return false;
        };
        if restore && !record.awaiting_review {
            return false;
        }
        let observed_side_target = side
            .then(|| {
                parent_id.as_deref().and_then(|pid| {
                    self.state
                        .get_pending_side_chat_target(&self.env_id, pid)
                        .map(str::to_owned)
                })
            })
            .flatten();
        // When a Side chat target ID is known, verify by client_message_id before offering replay.
        if side
            && let Some(ref pid) = parent_id
            && let Some(ref target_id) = record.target_thread_id
        {
            let reply = client.request(HubRequest::ReconcileSend {
                env_id: self.env_id.clone(),
                thread_id: target_id.clone(),
                client_message_id: record.client_message_id.clone(),
                text: record.prompt.clone(),
            });
            if matches!(
                reply,
                Ok(HubResponse::SendOutcome(SendDispatchResult::Reconciled {
                    ref thread_id,
                    ref client_message_id,
                    ..
                })) if thread_id == target_id && client_message_id == &record.client_message_id
            ) {
                let next_target = if observed_side_target.as_deref() == Some(target_id.as_str()) {
                    None
                } else {
                    observed_side_target.as_deref()
                };
                let env_id = self.env_id.clone();
                let side_cas = Some(SideTargetCas {
                    env_id: &env_id,
                    parent_thread_id: pid,
                    expected: observed_side_target.as_deref(),
                    next: next_target,
                });
                match self.cas_create_delivery(
                    &key,
                    Some(&observed_raw),
                    None,
                    None,
                    None,
                    side_cas,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.sync_side_pending_target_from_state(pid);
                        self.set_toast(PENDING_LAUNCH_CHANGED_TOAST);
                        return true;
                    }
                    Err(err) => {
                        self.set_toast(format!("Save failed: {err}"));
                        return true;
                    }
                }
                self.sync_side_pending_target_from_state(pid);
                let has_new_draft = !self.side_chat.composer.text().is_empty();
                self.refresh_sidebar_cache(client);
                if has_new_draft {
                    self.set_toast("Delivery confirmed. No retry needed (current draft kept).");
                } else {
                    self.side_chat
                        .select_existing(&self.env_id, pid, target_id, &self.state);
                    let _ = self.subscribe_side_chat(Some(target_id.clone()), client);
                    self.flush_workspace_state_toasted();
                    self.set_toast("Delivery confirmed. No retry needed.");
                }
                return true;
            }
        }
        if restore {
            let is_empty = if side {
                self.side_chat.composer.text().is_empty()
            } else {
                self.composer.text().is_empty()
            };
            if !is_empty {
                self.set_toast(RESTORE_REQUIRES_EMPTY_DRAFT_TOAST);
                return true;
            }
            let editable_draft_key = if side {
                parent_id
                    .as_deref()
                    .map(|pid| WorkspaceState::draft_new_side_key(&self.env_id, pid))
            } else {
                Some(WorkspaceState::draft_new_key(
                    &self.env_id,
                    self.project_id.as_deref(),
                ))
            };
            let raw_draft = if side {
                self.side_chat
                    .composer
                    .restorable_draft_text(&record.prompt)
            } else {
                self.composer.restorable_draft_text(&record.prompt)
            };
            record.awaiting_review = false;
            let env_id = self.env_id.clone();
            let side_cas =
                side.then_some(parent_id.as_deref())
                    .flatten()
                    .map(|pid| SideTargetCas {
                        env_id: &env_id,
                        parent_thread_id: pid,
                        expected: observed_side_target.as_deref(),
                        next: record
                            .target_thread_id
                            .as_deref()
                            .or(observed_side_target.as_deref()),
                    });
            match self.cas_create_delivery(
                &key,
                Some(&observed_raw),
                Some(&record),
                editable_draft_key.as_deref().map(|dk| (dk, "")),
                editable_draft_key
                    .as_deref()
                    .map(|dk| (dk, raw_draft.as_str())),
                side_cas,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    if side && let Some(ref pid) = parent_id {
                        self.sync_side_pending_target_from_state(pid);
                    }
                    let peer_draft = editable_draft_key
                        .as_deref()
                        .map(|dk| self.state.get_draft(dk).to_owned())
                        .filter(|d| !d.is_empty());
                    if let Some(newer) = peer_draft {
                        if side {
                            self.side_chat.composer.load_persisted_draft(&newer);
                            self.side_draft_dirty = false;
                        } else {
                            self.composer.load_persisted_draft(&newer);
                            self.parent_draft_dirty = false;
                        }
                        self.set_toast(RESTORE_REQUIRES_EMPTY_DRAFT_TOAST);
                    } else {
                        self.set_toast(PENDING_LAUNCH_CHANGED_TOAST);
                    }
                    return true;
                }
                Err(err) => {
                    self.set_toast(format!("Save failed: {err}"));
                    return true;
                }
            }
            if side {
                if let Some(ref pid) = parent_id {
                    self.sync_side_pending_target_from_state(pid);
                }
                self.side_chat.composer.restore_last_draft(&record.prompt);
                self.side_chat
                    .composer
                    .set_persisted_draft_baseline(&raw_draft);
                self.side_draft_dirty = false;
            } else {
                self.composer.restore_last_draft(&record.prompt);
                self.composer.set_persisted_draft_baseline(&raw_draft);
                self.parent_draft_dirty = false;
            }
            self.set_toast("Sending again may duplicate work. Enter to retry.");
            return true;
        }
        let env_id = self.env_id.clone();
        let side_cas = side.then_some(parent_id.as_deref()).flatten().map(|pid| {
            let clear_target = record.target_thread_id.is_some()
                && observed_side_target.as_deref() == record.target_thread_id.as_deref();
            SideTargetCas {
                env_id: &env_id,
                parent_thread_id: pid,
                expected: observed_side_target.as_deref(),
                next: if clear_target {
                    None
                } else {
                    observed_side_target.as_deref()
                },
            }
        });
        match self.cas_create_delivery(&key, Some(&observed_raw), None, None, None, side_cas) {
            Ok(true) => {}
            Ok(false) => {
                if side && let Some(ref pid) = parent_id {
                    self.sync_side_pending_target_from_state(pid);
                }
                self.set_toast(PENDING_LAUNCH_CHANGED_TOAST);
                return true;
            }
            Err(err) => {
                self.set_toast(format!("Save failed: {err}"));
                return true;
            }
        }
        if side && let Some(ref pid) = parent_id {
            self.sync_side_pending_target_from_state(pid);
        }
        self.set_toast("Warning dismissed. No message sent.");
        true
    }

    pub(super) fn dispatch_prompt(
        &mut self,
        thread: &str,
        prompt: &str,
        client: &mut dyn HubClient,
    ) -> Result<HubResponse, String> {
        if !self.reconcile_delivery(thread, client) {
            return Err(
                "Unconfirmed send. Alt+R restores it for retry (duplicate risk), Alt+D dismisses."
                    .into(),
            );
        }
        let id = crate::env::generate_client_message_id();
        let reply = client.request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: self.env_id.clone(),
            thread_id: thread.into(),
            text: prompt.into(),
            client_message_id: Some(id.clone()),
        }));
        if reply.is_err()
            || matches!(
                reply,
                Ok(HubResponse::SendOutcome(
                    SendDispatchResult::Unconfirmed { .. }
                ))
            )
        {
            self.state
                .set_draft(self.delivery_key(thread), &format!("{id}\n{prompt}"));
            self.flush_workspace_state_toasted();
            if !self.reconcile_delivery(thread, client) {
                return Ok(HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
                    env_id: self.env_id.clone(),
                    thread_id: thread.into(),
                    client_message_id: id,
                    text: prompt.into(),
                    reason: "Delivery uncertain".into(),
                }));
            }
            return Ok(HubResponse::Ok);
        }
        reply
    }
}
