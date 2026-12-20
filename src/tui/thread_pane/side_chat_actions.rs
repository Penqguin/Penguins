//! Side chat interaction, creation, persistence, narrow left overlay, and `/tree` integration.

use super::ThreadPane;
use super::overlays::cycle_reasoning_option;
use crate::commands::Command;
use crate::models::{default_selection, format_model_selection};
use crate::one_line;
use crate::protocol::{
    CreateSideChatSpec, HubClient, HubRequest, HubResponse, RequestDispatchResult,
    SendDispatchResult as SendOut, ThreadCommand,
};
use crate::requests::Response;
use crate::state::WorkspaceState;
use crate::tui::composer::{ComposerAction, NewThreadOptions};
use crate::tui::modals::{
    CommandPaletteModal, Modal, ModelPickerModal, PendingRequestCard, RequestCardOutcome,
    SkillPickerModal,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

impl ThreadPane {
    /// Toggles the right Side chat sidebar for the current saved parent Thread.
    pub fn toggle_side_chat(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if self.thread_id.is_none() {
            self.set_toast("Save or start a parent Thread before opening Side chats.");
            return Ok(());
        }
        let is_overlay = self
            .side_chat
            .is_overlay(self.last_area.width, self.narrow_side_chat_cols);
        if is_overlay && self.side_chat.open && self.side_chat.overlay_dismissed {
            // Re-showing a dismissed narrow overlay keeps preferred open state intact.
            self.side_chat.overlay_dismissed = false;
            self.side_chat.focused = true;
            if !self.side_chat.new_mode
                && let Some(sid) = self.side_chat.selected_id.clone()
            {
                self.subscribe_side_chat(Some(sid), client)?;
                self.sync_side_request_card();
                self.maybe_report_side_focus_at_bottom(client);
            }
            return Ok(());
        }
        self.side_chat.open = !self.side_chat.open;
        self.side_chat.overlay_dismissed = false;
        if self.side_chat.open {
            self.side_chat.focused = true;
            if !self.side_chat.new_mode
                && let Some(sid) = self.side_chat.selected_id.clone()
            {
                self.subscribe_side_chat(Some(sid), client)?;
                self.sync_side_request_card();
                self.maybe_report_side_focus_at_bottom(client);
            }
        } else {
            self.side_chat.focused = false;
            let _ = self.subscribe_side_chat(None, client);
        }
        self.flush_workspace_state_toasted();
        Ok(())
    }

    /// Opens the right Side chat sidebar prepared with a fresh unsent Side chat welcome view.
    pub fn open_new_side_chat(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        let Some(parent_id) = self.thread_id.clone() else {
            self.set_toast("Side chats require a saved parent Thread.");
            return Ok(());
        };
        self.side_chat.persist_current(
            &self.env_id,
            Some(&parent_id),
            &mut self.state,
            self.side_draft_dirty,
        );
        self.side_draft_dirty = false;
        self.flush_workspace_state_toasted();
        if let Err(err) = self.state.reload_preserving_dirty() {
            self.set_toast(format!("Reload state failed: {err}"));
        }
        let fallback_model = self.models.first().map(default_selection);
        self.side_chat.open = true;
        self.side_chat.overlay_dismissed = false;
        self.side_chat.focused = true;
        self.side_chat.enter_new_side_chat(
            &self.env_id,
            &parent_id,
            self.snapshot.as_ref(),
            fallback_model,
            &self.state,
        );
        let new_draft_key = WorkspaceState::draft_new_side_key(&self.env_id, &parent_id);
        let target_key = (self.env_id.clone(), parent_id.clone());
        if self.state.get_draft(&new_draft_key).is_empty() {
            self.side_chat.pending_target_by_parent.remove(&target_key);
            self.state
                .set_pending_side_chat_target(&self.env_id, &parent_id, None);
        } else if let Some(pending) = self
            .state
            .get_pending_side_chat_target(&self.env_id, &parent_id)
        {
            self.side_chat
                .pending_target_by_parent
                .insert(target_key, pending.to_owned());
        }
        self.subscribe_side_chat(None, client)?;
        self.flush_workspace_state_toasted();
        Ok(())
    }

    /// Selects a specific sibling Side chat (or `None` for New Side chat mode).
    pub fn select_side_chat(
        &mut self,
        side_chat_id: Option<String>,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(parent_id) = self.thread_id.clone() else {
            return Ok(());
        };
        self.side_chat.persist_current(
            &self.env_id,
            Some(&parent_id),
            &mut self.state,
            self.side_draft_dirty,
        );
        self.side_draft_dirty = false;
        self.flush_workspace_state_toasted();
        if let Err(err) = self.state.reload_preserving_dirty() {
            self.set_toast(format!("Reload state failed: {err}"));
        }
        let target_key = (self.env_id.clone(), parent_id.clone());
        match side_chat_id {
            Some(sid) => {
                let matches_pending = self
                    .side_chat
                    .pending_target_by_parent
                    .get(&target_key)
                    .map(String::as_str)
                    == Some(sid.as_str())
                    || self
                        .state
                        .get_pending_side_chat_target(&self.env_id, &parent_id)
                        == Some(sid.as_str());
                if matches_pending {
                    self.side_chat.pending_target_by_parent.remove(&target_key);
                    self.state
                        .set_pending_side_chat_target(&self.env_id, &parent_id, None);
                }
                self.side_chat
                    .select_existing(&self.env_id, &parent_id, &sid, &self.state);
                self.subscribe_side_chat(Some(sid), client)?;
                self.sync_side_request_card();
                self.maybe_report_side_focus_at_bottom(client);
            }
            None => {
                let fallback_model = self.models.first().map(default_selection);
                self.side_chat.enter_new_side_chat(
                    &self.env_id,
                    &parent_id,
                    self.snapshot.as_ref(),
                    fallback_model,
                    &self.state,
                );
                let new_draft_key = WorkspaceState::draft_new_side_key(&self.env_id, &parent_id);
                if self.state.get_draft(&new_draft_key).is_empty() {
                    self.side_chat.pending_target_by_parent.remove(&target_key);
                    self.state
                        .set_pending_side_chat_target(&self.env_id, &parent_id, None);
                }
                self.subscribe_side_chat(None, client)?;
            }
        }
        self.flush_workspace_state_toasted();
        Ok(())
    }

    pub(super) fn subscribe_side_chat(
        &mut self,
        side_chat_id: Option<String>,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let resp = client.request(HubRequest::SubscribeSideChat {
            pane_id: self.pane_id.clone(),
            env_id: self.env_id.clone(),
            thread_id: side_chat_id,
        })?;
        match resp {
            HubResponse::Thread(Some(snap)) => {
                self.side_chat.apply_snapshot(snap);
                self.sync_side_request_card();
            }
            HubResponse::Error(err) => self.set_toast(err),
            _ => {}
        }
        Ok(())
    }

    /// Resizes the preferred right Side chat sidebar width and persists it per parent Thread.
    pub fn set_side_chat_width(&mut self, width: u16) {
        self.side_chat.preferred_width = width.clamp(30, 120);
        self.save_workspace_state();
        self.set_toast(format!(
            "Side chat width set to {}",
            self.side_chat.preferred_width
        ));
    }

    /// Opens a saved parent Thread with the selected Side chat visible beside it.
    pub fn open_parent_with_side_chat(
        &mut self,
        env_id: String,
        parent_thread_id: String,
        side_chat_id: String,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        self.switch_thread(env_id.clone(), Some(parent_thread_id.clone()), None, client)?;
        self.side_chat.open = true;
        self.side_chat.overlay_dismissed = false;
        self.side_chat.focused = true;
        let target_key = (env_id.clone(), parent_thread_id.clone());
        let matches_pending = self
            .side_chat
            .pending_target_by_parent
            .get(&target_key)
            .map(String::as_str)
            == Some(side_chat_id.as_str())
            || self
                .state
                .get_pending_side_chat_target(&env_id, &parent_thread_id)
                == Some(side_chat_id.as_str());
        if matches_pending {
            self.side_chat.pending_target_by_parent.remove(&target_key);
            self.state
                .set_pending_side_chat_target(&env_id, &parent_thread_id, None);
        }
        self.side_chat
            .select_existing(&env_id, &parent_thread_id, &side_chat_id, &self.state);
        self.subscribe_side_chat(Some(side_chat_id), client)?;
        self.sync_side_request_card();
        self.maybe_report_side_focus_at_bottom(client);
        self.flush_workspace_state_toasted();
        Ok(())
    }

    pub(super) fn sync_side_request_card(&mut self) {
        if !self.side_chat.open || !self.side_chat.focused {
            return;
        }
        let Some(snap) = &self.side_chat.snapshot else {
            return;
        };
        let pending = self
            .pending_requests
            .entry(self.env_id.clone())
            .or_default();
        for deferred_id in &snap.attention.deferred_request_ids {
            pending.defer(&snap.meta.thread_id, deferred_id);
        }
        if self.side_chat.request_card.is_none()
            && let Some(req) = pending.automatic(&snap.meta.thread_id, &snap.pending_requests)
        {
            let has_saved = self
                .saved_pending_responses
                .get(&(self.env_id.clone(), snap.meta.thread_id.clone()))
                .is_some_and(|(id, _)| id == req.id());
            let card = if has_saved {
                PendingRequestCard::retry(
                    req,
                    "Previous response was unconfirmed. Retry after fresh check?".into(),
                )
            } else {
                PendingRequestCard::from_request(req)
            };
            self.side_chat.request_card = Some(card);
        }
    }

    pub(super) fn reopen_side_pending_request(&mut self) {
        let Some(snap) = &self.side_chat.snapshot else {
            self.set_toast("No pending requests on Side chat");
            return;
        };
        let request = self
            .pending_requests
            .get(&self.env_id)
            .and_then(|pending| pending.current(&snap.meta.thread_id, &snap.pending_requests))
            .or_else(|| snap.pending_requests.first());
        if let Some(req) = request {
            let has_saved = self
                .saved_pending_responses
                .get(&(self.env_id.clone(), snap.meta.thread_id.clone()))
                .is_some_and(|(id, _)| id == req.id());
            let card = if has_saved {
                PendingRequestCard::retry(
                    req,
                    "Previous response was unconfirmed. Retry after fresh check?".into(),
                )
            } else {
                PendingRequestCard::from_request(req)
            };
            self.side_chat.request_card = Some(card);
        } else {
            self.set_toast("No pending requests on Side chat");
        }
    }

    fn dispatch_side_request_response(
        &mut self,
        request_id: &str,
        response: Response,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(sid) = self.side_chat.selected_id.clone() else {
            return Ok(());
        };
        let key = (self.env_id.clone(), sid.clone());
        let resp = match client.request(HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            env_id: self.env_id.clone(),
            thread_id: sid.clone(),
            request_id: request_id.to_owned(),
            response: response.clone().into(),
        })) {
            Ok(resp) => resp,
            Err(err) => {
                self.saved_pending_responses
                    .insert(key, (request_id.to_owned(), response));
                if let Some(req) = self
                    .side_chat
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.pending_requests.iter().find(|r| r.id() == request_id))
                    .cloned()
                {
                    self.side_chat.request_card = Some(PendingRequestCard::retry(&req, err));
                } else {
                    self.set_toast(err);
                }
                return Ok(());
            }
        };
        match resp {
            HubResponse::RequestOutcome(
                RequestDispatchResult::Accepted | RequestDispatchResult::AlreadyResolved,
            ) => {
                self.saved_pending_responses.remove(&key);
                self.side_chat.request_card = None;
                if let Some(snap) = &mut self.side_chat.snapshot {
                    snap.pending_requests.retain(|r| r.id() != request_id);
                }
                self.set_toast("Side chat response sent");
            }
            HubResponse::RequestOutcome(
                RequestDispatchResult::CheckFailed { reason }
                | RequestDispatchResult::Rejected { reason }
                | RequestDispatchResult::Unconfirmed { reason },
            ) => {
                self.saved_pending_responses
                    .insert(key, (request_id.to_owned(), response));
                if let Some(req) = self
                    .side_chat
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.pending_requests.iter().find(|r| r.id() == request_id))
                    .cloned()
                {
                    self.side_chat.request_card = Some(PendingRequestCard::retry(&req, reason));
                } else {
                    self.side_chat.request_card = None;
                    self.set_toast(reason);
                }
            }
            HubResponse::Error(err) => {
                self.side_chat.request_card = None;
                self.set_toast(err);
            }
            _ => {
                self.side_chat.request_card = None;
            }
        }
        Ok(())
    }

    pub(super) fn handle_side_chat_key(
        &mut self,
        key: KeyEvent,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        // Inline pending request card for the focused Side chat.
        if let Some(card) = &mut self.side_chat.request_card {
            match card.handle_key(key) {
                RequestCardOutcome::Continue => return Ok(()),
                RequestCardOutcome::Defer => {
                    let req_id = card.request_id().to_owned();
                    self.side_chat.request_card = None;
                    if let Some(sid) = self.side_chat.selected_id.clone() {
                        self.pending_requests
                            .entry(self.env_id.clone())
                            .or_default()
                            .defer(&sid, &req_id);
                        let _ = client.request(HubRequest::ThreadCommand(
                            ThreadCommand::DeferRequest {
                                env_id: self.env_id.clone(),
                                thread_id: sid,
                                request_id: req_id,
                            },
                        ));
                    }
                    self.set_toast("Deferred Side chat request (draft kept; /requests to reopen)");
                    return Ok(());
                }
                RequestCardOutcome::Submit(response) => {
                    let req_id = card.request_id().to_owned();
                    return self.dispatch_side_request_response(&req_id, response, client);
                }
                RequestCardOutcome::Retry => {
                    let req_id = card.request_id().to_owned();
                    if let Some(sid) = self.side_chat.selected_id.clone()
                        && let Some((_, resp)) = self
                            .saved_pending_responses
                            .get(&(self.env_id.clone(), sid))
                            .cloned()
                    {
                        return self.dispatch_side_request_response(&req_id, resp, client);
                    }
                    self.side_chat.request_card = None;
                    return Ok(());
                }
            }
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let is_overlay = self
            .side_chat
            .is_overlay(self.last_area.width, self.narrow_side_chat_cols);
        match key.code {
            KeyCode::Esc
                if is_overlay
                    && self.side_chat.composer.editing_queued_id.is_none()
                    && !self.side_chat.composer.has_active_popup(
                        true,
                        &mut self.file_index,
                        &mut self.skill_index,
                    )
                    && self
                        .side_chat
                        .snapshot
                        .as_ref()
                        .is_none_or(|s| s.meta.active_run_id.is_none()) =>
            {
                self.side_chat.overlay_dismissed = true;
                self.side_chat.focused = false;
                return Ok(());
            }
            KeyCode::Char('y') if ctrl => {
                if let Some(text) = self.side_chat.snapshot.as_ref().and_then(|s| {
                    s.messages
                        .iter()
                        .rev()
                        .find(|m| m.role == "assistant" && !m.text.trim().is_empty())
                        .map(|m| m.text.clone())
                }) {
                    self.perform_copy(&text, "side chat reply");
                } else {
                    self.set_toast("Nothing to copy");
                }
                return Ok(());
            }
            KeyCode::PageUp => {
                self.side_chat
                    .scroll_up(self.side_chat.viewport_height.saturating_sub(2).max(3));
                self.schedule_scroll_save();
                return Ok(());
            }
            KeyCode::PageDown => {
                self.side_chat
                    .scroll_down(self.side_chat.viewport_height.saturating_sub(2).max(3));
                self.maybe_report_side_focus_at_bottom(client);
                self.schedule_scroll_save();
                return Ok(());
            }
            KeyCode::Char('[') if alt || ctrl => {
                if let Some(next) = self.side_chat.cycle_sibling(-1) {
                    self.select_side_chat(next, client)?;
                }
                return Ok(());
            }
            KeyCode::Char(']') if alt || ctrl => {
                if let Some(next) = self.side_chat.cycle_sibling(1) {
                    self.select_side_chat(next, client)?;
                }
                return Ok(());
            }
            _ => {}
        }

        let running = self
            .side_chat
            .snapshot
            .as_ref()
            .is_some_and(|s| s.meta.active_run_id.is_some());
        let queued = self
            .side_chat
            .snapshot
            .as_ref()
            .map(|s| s.queued_messages.as_slice())
            .unwrap_or(&[]);
        let root = self.project_root.clone();
        let prev_side_target = (
            self.env_id.clone(),
            self.thread_id.clone(),
            self.side_chat.new_mode,
            self.side_chat.selected_id.clone(),
        );
        let prev_draft = self.side_chat.composer.draft_for_target();
        let prev_opts = self.side_chat.composer.new_options.clone();

        let action = self.side_chat.composer.handle_key(
            key,
            true,
            &root,
            running,
            queued,
            &mut self.file_index,
            &mut self.skill_index,
        );
        let is_edit_action = !matches!(
            action,
            ComposerAction::SlashCommand { .. }
                | ComposerAction::SubmitPrompt(_)
                | ComposerAction::CreateThread { .. }
        );
        self.handle_side_composer_action(action, client)?;
        let same_side_target = (
            self.env_id.clone(),
            self.thread_id.clone(),
            self.side_chat.new_mode,
            self.side_chat.selected_id.clone(),
        ) == prev_side_target;
        if is_edit_action
            && same_side_target
            && self.side_chat.composer.draft_for_target() != prev_draft
        {
            self.side_draft_dirty = true;
            self.schedule_draft_save();
        } else if same_side_target && self.side_chat.composer.new_options != prev_opts {
            self.save_workspace_state();
        }
        Ok(())
    }

    pub(super) fn handle_side_composer_action(
        &mut self,
        action: ComposerAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match action {
            ComposerAction::None => Ok(()),
            ComposerAction::Notice(msg) => {
                self.set_toast(msg);
                Ok(())
            }
            ComposerAction::FocusTranscript => {
                self.side_chat
                    .scroll_up(self.side_chat.viewport_height.saturating_sub(2).max(3));
                self.save_workspace_state();
                Ok(())
            }
            ComposerAction::OpenPalette => {
                self.side_palette_active = true;
                self.modal = Some(Modal::CommandPalette(CommandPaletteModal::with_shortcuts(
                    &self.shortcuts.labels,
                )));
                Ok(())
            }
            ComposerAction::OpenActivity => {
                if let Some(sid) = self.side_chat.selected_id.clone() {
                    let resp = client.request(HubRequest::ThreadCommand(
                        ThreadCommand::OpenActivitySplit {
                            env_id: self.env_id.clone(),
                            thread_id: sid,
                        },
                    ))?;
                    if let HubResponse::Error(err) = resp {
                        self.set_toast(err);
                    }
                } else {
                    self.set_toast("Start the Side chat before opening an Activity split.");
                }
                Ok(())
            }
            ComposerAction::OpenModelPicker => self.open_side_model_picker(client),
            ComposerAction::CycleReasoning => self.cycle_side_reasoning(client),
            ComposerAction::CycleRuntimeMode => {
                if self.side_chat.new_mode {
                    self.side_chat.composer.new_options.runtime_mode =
                        self.side_chat.composer.new_options.runtime_mode.next();
                } else if let Some(snap) = &self.side_chat.snapshot {
                    let next = snap.meta.runtime_mode.next();
                    client.request(HubRequest::ThreadCommand(ThreadCommand::SetRuntimeMode {
                        env_id: self.env_id.clone(),
                        thread_id: snap.meta.thread_id.clone(),
                        mode: next,
                    }))?;
                }
                Ok(())
            }
            ComposerAction::ToggleInteractionMode => {
                if self.side_chat.new_mode {
                    self.side_chat.composer.new_options.interaction_mode = self
                        .side_chat
                        .composer
                        .new_options
                        .interaction_mode
                        .toggle();
                } else if let Some(snap) = &self.side_chat.snapshot {
                    let next = snap.meta.interaction_mode.toggle();
                    client.request(HubRequest::ThreadCommand(
                        ThreadCommand::SetInteractionMode {
                            env_id: self.env_id.clone(),
                            thread_id: snap.meta.thread_id.clone(),
                            mode: next,
                        },
                    ))?;
                }
                Ok(())
            }
            ComposerAction::SaveQueuedEdit { message_id, text } => {
                if let Some(sid) = self.side_chat.selected_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::EditQueued {
                        env_id: self.env_id.clone(),
                        thread_id: sid,
                        message_id,
                        text,
                    }))?;
                    self.set_toast("Updated Side chat queued follow-up");
                }
                Ok(())
            }
            ComposerAction::CancelQueued { message_id } => {
                if let Some(sid) = self.side_chat.selected_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::CancelQueued {
                        env_id: self.env_id.clone(),
                        thread_id: sid,
                        message_id,
                    }))?;
                    self.set_toast("Cancelled Side chat queued follow-up");
                }
                Ok(())
            }
            ComposerAction::ResumeQueue => {
                if let Some(sid) = self.side_chat.selected_id.clone() {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::ResumeQueue {
                        env_id: self.env_id.clone(),
                        thread_id: sid,
                    }))?;
                    self.set_toast("Resumed Side chat held follow-up queue");
                }
                Ok(())
            }
            ComposerAction::SubmitPrompt(prompt) => {
                if let Some(snap) = &self.side_chat.snapshot
                    && !snap.pending_requests.is_empty()
                {
                    self.side_chat.composer.restore_last_draft(&prompt);
                    self.reopen_side_pending_request();
                    return Ok(());
                }
                let Some(sid) = self.side_chat.selected_id.clone() else {
                    let options = self.side_chat.composer.new_options.clone();
                    return self.create_side_chat_and_send(prompt, options, client);
                };
                let req = ThreadCommand::SendMessage {
                    env_id: self.env_id.clone(), thread_id: sid.clone(), text: prompt.clone(),
                    client_message_id: Some(crate::env::generate_client_message_id()),
                };
                match client.request(HubRequest::ThreadCommand(req)) {
                    Ok(HubResponse::SendOutcome(SendOut::Unconfirmed { reason, .. })) => {
                        if self.side_chat.composer.text().trim().is_empty() {
                            self.side_chat.composer.restore_last_draft(&prompt);
                        }
                        self.set_toast(format!("Unconfirmed side send (verify first): {reason}"));
                    }
                    Ok(HubResponse::SendOutcome(SendOut::Rejected { reason } | SendOut::PreWriteFailed { reason }))
                    | Ok(HubResponse::Error(reason)) => {
                        self.side_chat.composer.restore_last_draft(&prompt);
                        self.set_toast(format!("Side chat send failed (draft kept): {reason}"));
                    }
                    Err(err) => {
                        self.side_chat.composer.restore_last_draft(&prompt);
                        self.set_toast(format!("Hub disconnected (draft kept): {err}"));
                    }
                    Ok(_) => {
                        if let Some(parent_id) = self.thread_id.clone() {
                            let target_key = (self.env_id.clone(), parent_id.clone());
                            if self
                                .side_chat
                                .pending_target_by_parent
                                .get(&target_key)
                                .map(String::as_str)
                                == Some(sid.as_str())
                                || self
                                    .state
                                    .get_pending_side_chat_target(&self.env_id, &parent_id)
                                    == Some(sid.as_str())
                            {
                                self.side_chat.pending_target_by_parent.remove(&target_key);
                                self.state.set_pending_side_chat_target(
                                    &self.env_id,
                                    &parent_id,
                                    None,
                                );
                            }
                        }
                        self.side_chat
                            .clear_draft(&self.env_id, &sid, &mut self.state);
                        self.side_draft_dirty = false;
                        self.side_chat.scroll_from_bottom = 0;
                        self.flush_workspace_state_toasted();
                    }
                }
                Ok(())
            }
            ComposerAction::CreateThread { prompt, options } => {
                self.create_side_chat_and_send(prompt, options, client)
            }
            ComposerAction::InterruptTurn => {
                if let Some(snap) = &self.side_chat.snapshot
                    && let Some(run_id) = snap.meta.active_run_id.clone()
                {
                    client.request(HubRequest::ThreadCommand(ThreadCommand::InterruptTurn {
                        env_id: self.env_id.clone(),
                        thread_id: snap.meta.thread_id.clone(),
                        run_id,
                        hold_queue: true,
                    }))?;
                    self.set_toast("Interrupting Side chat turn…");
                }
                Ok(())
            }
            ComposerAction::UnknownCommand(cmd) => {
                self.set_toast(format!("Unknown command {cmd} (try /help)"));
                Ok(())
            }
            ComposerAction::SlashCommand { command, argument } => {
                self.clear_staged_side_draft_for_command();
                self.handle_side_slash_command(command, argument, client)
            }
            ComposerAction::OpenThreads => self.open_thread_picker(client),
            ComposerAction::OpenWorktreePicker
            | ComposerAction::OpenBranchPicker
            | ComposerAction::OpenProjectPicker => {
                self.set_toast("Side chats inherit their parent's Project and workspace.");
                Ok(())
            }
            ComposerAction::Quit => {
                self.should_quit = true;
                Ok(())
            }
        }
    }

    pub(super) fn handle_side_slash_command(
        &mut self,
        command: Command,
        argument: String,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match command {
            Command::New => self.open_new_side_chat(client),
            Command::Stop => {
                self.handle_side_composer_action(ComposerAction::InterruptTurn, client)
            }
            Command::Status => {
                if let Some(snap) = &self.side_chat.snapshot {
                    let model = snap
                        .meta
                        .model
                        .as_ref()
                        .map(|m| format_model_selection(m, &self.models))
                        .unwrap_or_else(|| "default".into());
                    self.set_toast(format!(
                        "Side: {} · {} · {}",
                        one_line(&snap.meta.title),
                        snap.attention.state.label(),
                        model
                    ));
                } else if self.side_chat.new_mode {
                    self.set_toast("New Side chat (not yet started)");
                } else {
                    self.set_toast("Side chat transcript unavailable");
                }
                Ok(())
            }
            Command::Clear => {
                self.side_chat.scroll_from_bottom = 0;
                self.side_chat.has_new_messages = false;
                self.maybe_report_side_focus_at_bottom(client);
                self.save_workspace_state();
                Ok(())
            }
            Command::Requests => {
                self.reopen_side_pending_request();
                Ok(())
            }
            Command::Model => self.open_side_model_picker(client),
            Command::Skills => {
                let skills = self.skill_index.all().to_vec();
                self.side_skill_picker_active = true;
                self.modal = Some(Modal::SkillPicker(SkillPickerModal::new(skills)));
                Ok(())
            }
            Command::Activity => {
                self.handle_side_composer_action(ComposerAction::OpenActivity, client)
            }
            Command::Refresh => {
                let _ = self.refresh(client);
                self.set_toast("Refreshed Side chat");
                Ok(())
            }
            other => self.handle_slash_command(other, argument, client),
        }
    }

    fn open_side_model_picker(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if self.models.is_empty()
            && let Ok(HubResponse::Models(models)) = client.request(HubRequest::ListModels {
                env_id: self.env_id.clone(),
            })
        {
            self.models = models;
        }
        let current = if self.side_chat.new_mode {
            self.side_chat.composer.new_options.model.as_ref()
        } else {
            self.side_chat
                .snapshot
                .as_ref()
                .and_then(|s| s.meta.model.as_ref())
        };
        self.side_model_picker_active = true;
        self.modal = Some(Modal::ModelPicker(ModelPickerModal::new(
            self.models.clone(),
            current,
        )));
        Ok(())
    }

    fn cycle_side_reasoning(&mut self, client: &mut dyn HubClient) -> Result<(), String> {
        if self.side_chat.new_mode {
            if let Some(model) = self.side_chat.composer.new_options.model.as_mut() {
                let msg = cycle_reasoning_option(model, &self.models);
                self.set_toast(msg);
            } else {
                self.set_toast("Select a model first to cycle reasoning.");
            }
            return Ok(());
        }
        if let Some(snap) = &self.side_chat.snapshot
            && let Some(mut model) = snap
                .meta
                .model
                .clone()
                .or_else(|| self.models.first().map(default_selection))
        {
            let sid = snap.meta.thread_id.clone();
            let msg = cycle_reasoning_option(&mut model, &self.models);
            client.request(HubRequest::ThreadCommand(ThreadCommand::SetModel {
                env_id: self.env_id.clone(),
                thread_id: sid,
                model,
            }))?;
            self.set_toast(msg);
        } else {
            self.set_toast("Select a model first to cycle reasoning.");
        }
        Ok(())
    }

    fn create_side_chat_and_send(
        &mut self,
        prompt: String,
        options: NewThreadOptions,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(parent_id) = self.thread_id.clone() else {
            self.side_chat.composer.restore_last_draft(&prompt);
            self.set_toast("Side chats require a saved parent Thread.");
            return Ok(());
        };
        let project_id = self
            .project_id
            .clone()
            .or_else(|| self.snapshot.as_ref().map(|s| s.meta.project_id.clone()))
            .unwrap_or_default();
        let target_key = (self.env_id.clone(), parent_id.clone());
        let retry_target = self
            .side_chat
            .pending_target_by_parent
            .get(&target_key)
            .cloned()
            .or_else(|| {
                self.state
                    .get_pending_side_chat_target(&self.env_id, &parent_id)
                    .map(str::to_owned)
            });
        let spec = CreateSideChatSpec {
            env_id: self.env_id.clone(),
            parent_thread_id: parent_id.clone(),
            project_id,
            title: None,
            target_thread_id: retry_target,
            model: options.model,
            runtime_mode: options.runtime_mode,
            interaction_mode: options.interaction_mode,
            prompt: prompt.clone(),
        };
        match client.request(HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(
            spec,
        ))) {
            Ok(HubResponse::CreatedThread { env_id, thread_id }) => {
                self.side_chat.pending_target_by_parent.remove(&target_key);
                self.state
                    .set_pending_side_chat_target(&env_id, &parent_id, None);
                self.side_chat
                    .clear_new_draft(&env_id, &parent_id, &mut self.state);
                self.side_draft_dirty = false;
                self.refresh_sidebar_cache(client);
                self.side_chat
                    .select_existing(&env_id, &parent_id, &thread_id, &self.state);
                self.subscribe_side_chat(Some(thread_id), client)?;
                self.flush_workspace_state_toasted();
            }
            Ok(HubResponse::SideChatDeliveryFailed {
                target_thread_id,
                reason,
                ..
            }) => {
                self.side_chat
                    .pending_target_by_parent
                    .insert(target_key, target_thread_id.clone());
                self.state.set_pending_side_chat_target(
                    &self.env_id,
                    &parent_id,
                    Some(&target_thread_id),
                );
                self.side_chat.new_mode = true;
                self.side_chat.selected_id = None;
                self.side_chat.composer.restore_last_draft(&prompt);
                self.side_draft_dirty = true;
                self.flush_workspace_state_toasted();
                self.set_toast(format!(
                    "Side chat forked; send failed (draft kept, Enter retries): {reason}"
                ));
            }
            Ok(HubResponse::SideChatTargetMissing { reason, .. }) => {
                self.side_chat.pending_target_by_parent.remove(&target_key);
                self.state
                    .set_pending_side_chat_target(&self.env_id, &parent_id, None);
                self.side_chat.new_mode = true;
                self.side_chat.selected_id = None;
                self.side_chat.composer.restore_last_draft(&prompt);
                self.side_draft_dirty = true;
                self.flush_workspace_state_toasted();
                self.set_toast(format!(
                    "Pending Side chat no longer exists; cleared so Enter forks fresh (draft kept): {reason}"
                ));
            }
            Ok(HubResponse::Error(err)) => {
                self.side_chat.composer.restore_last_draft(&prompt);
                self.side_draft_dirty = true;
                self.flush_workspace_state_toasted();
                self.set_toast(format!("Create Side chat failed (draft kept): {err}"));
            }
            Err(err) => {
                self.side_chat.composer.restore_last_draft(&prompt);
                self.side_draft_dirty = true;
                self.flush_workspace_state_toasted();
                self.set_toast(format!("Hub disconnected (draft kept): {err}"));
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn cycle_current_reasoning(&mut self) {
        if let Some(model) = self.composer.new_options.model.as_mut() {
            let msg = cycle_reasoning_option(model, &self.models);
            self.set_toast(msg);
            self.save_project_defaults_from_composer();
        } else if let Some(first) = self.models.first() {
            let mut sel = default_selection(first);
            let msg = cycle_reasoning_option(&mut sel, &self.models);
            self.composer.new_options.model = Some(sel);
            self.set_toast(msg);
            self.save_project_defaults_from_composer();
        } else {
            self.set_toast("No models loaded yet.");
        }
    }
}
