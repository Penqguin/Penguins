//! First-send (`CreateThread` / `CreateSideChat`) write-ahead CAS reservation and dispatch.
use super::ThreadPane;
use super::delivery::{
    PENDING_LAUNCH_CHANGED_TOAST, PendingCreateDelivery, STALE_RETRY_RESOLVED_TOAST,
};
use crate::protocol::{
    CreateSideChatSpec, CreateThreadSpec, HubClient, HubRequest, HubResponse, ThreadCommand,
};
use crate::state::{DeliveryCas, SideTargetCas, WorkspaceState};
use crate::tui::composer::NewThreadOptions;

impl ThreadPane {
    pub(super) fn create_thread_and_send(
        &mut self,
        prompt: String,
        options: NewThreadOptions,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(project_id) = self.current_new_chat_project_id() else {
            self.composer.restore_last_draft(&prompt);
            self.set_toast("No project selected. Use /project first.");
            return Ok(());
        };
        let delivery_key = self.new_chat_delivery_key(&project_id);
        if self.stale_retry_blocked.get(&delivery_key) == Some(&prompt) {
            self.composer.restore_last_draft(&prompt);
            self.parent_draft_dirty = false;
            self.set_toast(STALE_RETRY_RESOLVED_TOAST);
            return Ok(());
        }
        self.stale_retry_blocked.remove(&delivery_key);
        if self
            .pending_create_delivery(&delivery_key)
            .is_some_and(|r| r.awaiting_review)
        {
            self.composer.restore_last_draft(&prompt);
            self.parent_draft_dirty = true;
            self.flush_workspace_state_toasted();
            self.notify_unconfirmed_launch();
            return Ok(());
        }
        let project_root = self
            .projects
            .iter()
            .find(|p| p.env_id == self.env_id && p.id == project_id)
            .map(|p| p.workspace_root.clone())
            .unwrap_or_else(|| self.project_root.clone());
        let (command_id, client_message_id) =
            self.resolve_create_operation_ids(&delivery_key, &prompt);
        let editable_draft_key =
            WorkspaceState::draft_new_key(&self.env_id, self.project_id.as_deref());
        let prev_raw = {
            let raw = self.state.get_draft(&delivery_key);
            (!raw.is_empty()).then(|| raw.to_owned())
        };
        let prev_record = prev_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<PendingCreateDelivery>(s).ok());
        let attempt_id = crate::env::generate_client_message_id();
        let in_flight = PendingCreateDelivery {
            command_id: command_id.clone(),
            client_message_id: client_message_id.clone(),
            attempt_id: attempt_id.clone(),
            target_thread_id: None,
            prompt: prompt.clone(),
            awaiting_review: true,
            reason: Some("Launch in progress".into()),
        };
        let new_raw =
            serde_json::to_string(&in_flight).map_err(|e| format!("encode pending launch: {e}"))?;
        let submitted_raw = self.composer.restorable_draft_text(&prompt);
        let draft_baseline = self.composer.persisted_draft_baseline().to_owned();
        match self.run_delivery_cas(DeliveryCas {
            key: &delivery_key,
            expected: prev_raw.as_deref(),
            next: Some(&new_raw),
            clear_draft_if_matches: Some((&editable_draft_key, &submitted_raw, &draft_baseline)),
            expected_draft: (!draft_baseline.is_empty())
                .then_some((&editable_draft_key, draft_baseline.as_str())),
            restore_draft_if_empty: None,
            side_target: None,
        }) {
            Ok(true) => {
                self.parent_draft_dirty = false;
                if self.state.get_draft(&editable_draft_key).is_empty() {
                    self.composer.set_persisted_draft_baseline("");
                }
            }
            Ok(false) => {
                self.composer.restore_last_draft(&prompt);
                self.parent_draft_dirty = false;
                if self.pending_create_delivery(&delivery_key).is_some() {
                    self.notify_unconfirmed_launch();
                } else if prev_record.is_some() || !draft_baseline.is_empty() {
                    self.composer.set_persisted_draft_baseline("");
                    self.stale_retry_blocked.insert(delivery_key, prompt);
                    self.set_toast(STALE_RETRY_RESOLVED_TOAST);
                } else {
                    self.notify_unconfirmed_launch();
                }
                return Ok(());
            }
            Err(err) => {
                self.composer.restore_last_draft(&prompt);
                self.parent_draft_dirty = true;
                self.set_toast(format!(
                    "Save failed before launch (not sent, draft preserved): {err}"
                ));
                return Ok(());
            }
        }

        let spec = CreateThreadSpec {
            env_id: self.env_id.clone(),
            project_id: project_id.clone(),
            project_root,
            branch: options.branch.clone(),
            workspace: options.workspace.clone(),
            model: options.model.clone(),
            runtime_mode: options.runtime_mode,
            interaction_mode: options.interaction_mode,
            prompt: prompt.clone(),
            command_id: Some(command_id.clone()),
            client_message_id: Some(client_message_id.clone()),
        };
        match client.request(HubRequest::ThreadCommand(ThreadCommand::CreateThread(spec))) {
            Ok(HubResponse::CreatedThread { env_id, thread_id }) => {
                match self.cas_create_delivery(
                    &delivery_key,
                    Some(&new_raw),
                    None,
                    None,
                    None,
                    None,
                ) {
                    Ok(true) => {
                        self.parent_draft_dirty = false;
                        self.project_id = Some(project_id.clone());
                        self.save_project_defaults_from_composer();
                        self.flush_workspace_state_toasted();
                        self.composer.exit_new_thread_mode();
                        self.switch_thread(env_id, Some(thread_id), Some(project_id), client)?;
                    }
                    Ok(false) => self.set_toast(PENDING_LAUNCH_CHANGED_TOAST),
                    Err(err) => self.set_toast(format!("Save failed: {err}")),
                }
            }
            Ok(HubResponse::CreateUnconfirmed {
                target_thread_id,
                reason,
                ..
            }) => {
                self.record_unconfirmed_create(
                    delivery_key,
                    &new_raw,
                    PendingCreateDelivery {
                        command_id,
                        client_message_id,
                        attempt_id,
                        target_thread_id,
                        prompt,
                        awaiting_review: true,
                        reason: Some(reason),
                    },
                    false,
                    None,
                );
            }
            Ok(HubResponse::Error(err)) => {
                let raw_draft = self.composer.restorable_draft_text(&prompt);
                match self.cas_create_delivery(
                    &delivery_key,
                    Some(&new_raw),
                    prev_record.as_ref(),
                    None,
                    Some((&editable_draft_key, &raw_draft)),
                    None,
                ) {
                    Ok(true) => {
                        if self.state.get_draft(&editable_draft_key) == raw_draft {
                            self.composer.restore_last_draft(&prompt);
                            self.composer.set_persisted_draft_baseline(&raw_draft);
                            self.parent_draft_dirty = false;
                            self.set_toast(format!(
                                "Create thread failed (draft preserved): {err}"
                            ));
                        } else {
                            let newer = self.state.get_draft(&editable_draft_key).to_owned();
                            self.composer.load_persisted_draft(&newer);
                            self.parent_draft_dirty = false;
                            self.set_toast(format!(
                                "Create thread failed (newer draft preserved): {err}"
                            ));
                        }
                    }
                    Ok(false) => self.set_toast(PENDING_LAUNCH_CHANGED_TOAST),
                    Err(save_err) => self.set_toast(format!("Save failed: {save_err}")),
                }
            }
            Err(err) => {
                self.record_unconfirmed_create(
                    delivery_key,
                    &new_raw,
                    PendingCreateDelivery {
                        command_id,
                        client_message_id,
                        attempt_id,
                        target_thread_id: None,
                        prompt,
                        awaiting_review: true,
                        reason: Some(err),
                    },
                    false,
                    None,
                );
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn create_side_chat_and_send(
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
        let delivery_key = self.new_side_delivery_key(&parent_id);
        if self.stale_retry_blocked.get(&delivery_key) == Some(&prompt) {
            self.side_chat.composer.restore_last_draft(&prompt);
            self.side_draft_dirty = false;
            self.set_toast(STALE_RETRY_RESOLVED_TOAST);
            return Ok(());
        }
        self.stale_retry_blocked.remove(&delivery_key);
        if self
            .pending_create_delivery(&delivery_key)
            .is_some_and(|r| r.awaiting_review)
        {
            self.side_chat.composer.restore_last_draft(&prompt);
            self.side_draft_dirty = true;
            self.flush_workspace_state_toasted();
            self.notify_unconfirmed_launch();
            return Ok(());
        }
        let project_id = self
            .project_id
            .clone()
            .or_else(|| self.snapshot.as_ref().map(|s| s.meta.project_id.clone()))
            .unwrap_or_default();
        let saved_create = self.pending_create_delivery(&delivery_key);
        let observed_side_target = self
            .state
            .get_pending_side_chat_target(&self.env_id, &parent_id)
            .map(str::to_owned);
        // Resolve retry target strictly from persisted state or the delivery record (never stale cache).
        let retry_target = observed_side_target
            .clone()
            .or_else(|| saved_create.and_then(|r| r.target_thread_id));
        let (command_id, client_message_id) =
            self.resolve_create_operation_ids(&delivery_key, &prompt);
        let editable_draft_key = WorkspaceState::draft_new_side_key(&self.env_id, &parent_id);
        let prev_raw = {
            let raw = self.state.get_draft(&delivery_key);
            (!raw.is_empty()).then(|| raw.to_owned())
        };
        let prev_record = prev_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<PendingCreateDelivery>(s).ok());
        let attempt_id = crate::env::generate_client_message_id();
        let in_flight = PendingCreateDelivery {
            command_id: command_id.clone(),
            client_message_id: client_message_id.clone(),
            attempt_id: attempt_id.clone(),
            target_thread_id: retry_target.clone(),
            prompt: prompt.clone(),
            awaiting_review: true,
            reason: Some("Launch in progress".into()),
        };
        let new_raw =
            serde_json::to_string(&in_flight).map_err(|e| format!("encode pending launch: {e}"))?;
        let submitted_raw = self.side_chat.composer.restorable_draft_text(&prompt);
        let draft_baseline = self
            .side_chat
            .composer
            .persisted_draft_baseline()
            .to_owned();
        let env_id = self.env_id.clone();
        let reserve_side_cas = Some(SideTargetCas {
            env_id: &env_id,
            parent_thread_id: &parent_id,
            expected: observed_side_target.as_deref(),
            next: retry_target.as_deref(),
        });
        match self.run_delivery_cas(DeliveryCas {
            key: &delivery_key,
            expected: prev_raw.as_deref(),
            next: Some(&new_raw),
            clear_draft_if_matches: Some((&editable_draft_key, &submitted_raw, &draft_baseline)),
            expected_draft: (!draft_baseline.is_empty())
                .then_some((&editable_draft_key, draft_baseline.as_str())),
            restore_draft_if_empty: None,
            side_target: reserve_side_cas,
        }) {
            Ok(true) => {
                self.side_draft_dirty = false;
                if self.state.get_draft(&editable_draft_key).is_empty() {
                    self.side_chat.composer.set_persisted_draft_baseline("");
                }
                self.sync_side_pending_target_from_state(&parent_id);
            }
            Ok(false) => {
                self.sync_side_pending_target_from_state(&parent_id);
                self.side_chat.composer.restore_last_draft(&prompt);
                self.side_draft_dirty = false;
                if self.pending_create_delivery(&delivery_key).is_some() {
                    self.notify_unconfirmed_launch();
                } else if prev_record.is_some()
                    || retry_target.is_some()
                    || !draft_baseline.is_empty()
                {
                    self.side_chat.composer.set_persisted_draft_baseline("");
                    self.stale_retry_blocked.insert(delivery_key, prompt);
                    self.set_toast(STALE_RETRY_RESOLVED_TOAST);
                } else {
                    self.notify_unconfirmed_launch();
                }
                return Ok(());
            }
            Err(err) => {
                self.side_chat.composer.restore_last_draft(&prompt);
                self.side_draft_dirty = true;
                self.set_toast(format!(
                    "Save failed before launch (not sent, draft preserved): {err}"
                ));
                return Ok(());
            }
        }

        let spec = CreateSideChatSpec {
            env_id: self.env_id.clone(),
            parent_thread_id: parent_id.clone(),
            project_id,
            title: None,
            target_thread_id: retry_target.clone(),
            model: options.model,
            runtime_mode: options.runtime_mode,
            interaction_mode: options.interaction_mode,
            prompt: prompt.clone(),
            command_id: Some(command_id.clone()),
            client_message_id: Some(client_message_id.clone()),
        };
        let env_id_for_cas = self.env_id.clone();
        match client.request(HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(
            spec,
        ))) {
            Ok(HubResponse::CreatedThread { env_id, thread_id }) => {
                let side_cas = Some(SideTargetCas {
                    env_id: &env_id_for_cas,
                    parent_thread_id: &parent_id,
                    expected: retry_target.as_deref(),
                    next: None,
                });
                match self.cas_create_delivery(
                    &delivery_key,
                    Some(&new_raw),
                    None,
                    None,
                    None,
                    side_cas,
                ) {
                    Ok(true) => {
                        self.sync_side_pending_target_from_state(&parent_id);
                        self.side_draft_dirty = false;
                        self.refresh_sidebar_cache(client);
                        self.side_chat.select_existing(
                            &env_id,
                            &parent_id,
                            &thread_id,
                            &self.state,
                        );
                        self.subscribe_side_chat(Some(thread_id), client)?;
                        self.flush_workspace_state_toasted();
                    }
                    Ok(false) => {
                        self.sync_side_pending_target_from_state(&parent_id);
                        self.set_toast(PENDING_LAUNCH_CHANGED_TOAST);
                    }
                    Err(err) => self.set_toast(format!("Save failed: {err}")),
                }
            }
            Ok(HubResponse::SideChatDeliveryFailed {
                target_thread_id,
                reason,
                ..
            }) => {
                let raw_draft = self.side_chat.composer.restorable_draft_text(&prompt);
                let next_rec = prev_record.map(|mut rec| {
                    rec.target_thread_id = Some(target_thread_id.clone());
                    rec
                });
                let side_cas = Some(SideTargetCas {
                    env_id: &env_id_for_cas,
                    parent_thread_id: &parent_id,
                    expected: retry_target.as_deref(),
                    next: Some(target_thread_id.as_str()),
                });
                match self.cas_create_delivery(
                    &delivery_key,
                    Some(&new_raw),
                    next_rec.as_ref(),
                    None,
                    Some((&editable_draft_key, &raw_draft)),
                    side_cas,
                ) {
                    Ok(true) => {
                        self.sync_side_pending_target_from_state(&parent_id);
                        self.side_chat.new_mode = true;
                        self.side_chat.selected_id = None;
                        self.side_draft_dirty = false;
                        if self.state.get_draft(&editable_draft_key) == raw_draft {
                            self.side_chat.composer.restore_last_draft(&prompt);
                            self.side_chat
                                .composer
                                .set_persisted_draft_baseline(&raw_draft);
                            self.set_toast(format!(
                                "Side chat forked; send failed (draft kept, Enter retries): {reason}"
                            ));
                        } else {
                            let newer = self.state.get_draft(&editable_draft_key).to_owned();
                            self.side_chat.composer.load_persisted_draft(&newer);
                            self.set_toast(format!(
                                "Side chat forked; send failed (newer draft kept): {reason}"
                            ));
                        }
                    }
                    Ok(false) => {
                        self.sync_side_pending_target_from_state(&parent_id);
                        self.set_toast(PENDING_LAUNCH_CHANGED_TOAST);
                    }
                    Err(err) => self.set_toast(format!("Save failed: {err}")),
                }
            }
            Ok(HubResponse::SideChatTargetMissing { reason, .. }) => {
                let raw_draft = self.side_chat.composer.restorable_draft_text(&prompt);
                let side_cas = Some(SideTargetCas {
                    env_id: &env_id_for_cas,
                    parent_thread_id: &parent_id,
                    expected: retry_target.as_deref(),
                    next: None,
                });
                match self.cas_create_delivery(
                    &delivery_key,
                    Some(&new_raw),
                    None,
                    None,
                    Some((&editable_draft_key, &raw_draft)),
                    side_cas,
                ) {
                    Ok(true) => {
                        self.sync_side_pending_target_from_state(&parent_id);
                        self.side_chat.new_mode = true;
                        self.side_chat.selected_id = None;
                        self.side_draft_dirty = false;
                        if self.state.get_draft(&editable_draft_key) == raw_draft {
                            self.side_chat.composer.restore_last_draft(&prompt);
                            self.side_chat
                                .composer
                                .set_persisted_draft_baseline(&raw_draft);
                            self.set_toast(format!(
                                "Pending Side chat no longer exists; cleared so Enter forks fresh (draft kept): {reason}"
                            ));
                        } else {
                            let newer = self.state.get_draft(&editable_draft_key).to_owned();
                            self.side_chat.composer.load_persisted_draft(&newer);
                            self.set_toast(format!(
                                "Pending Side chat no longer exists (newer draft kept): {reason}"
                            ));
                        }
                    }
                    Ok(false) => {
                        self.sync_side_pending_target_from_state(&parent_id);
                        self.set_toast(PENDING_LAUNCH_CHANGED_TOAST);
                    }
                    Err(err) => self.set_toast(format!("Save failed: {err}")),
                }
            }
            Ok(HubResponse::CreateUnconfirmed {
                target_thread_id,
                reason,
                ..
            }) => {
                self.side_chat.new_mode = true;
                self.side_chat.selected_id = None;
                self.record_unconfirmed_create(
                    delivery_key,
                    &new_raw,
                    PendingCreateDelivery {
                        command_id,
                        client_message_id,
                        attempt_id,
                        target_thread_id: target_thread_id.or_else(|| retry_target.clone()),
                        prompt,
                        awaiting_review: true,
                        reason: Some(reason),
                    },
                    true,
                    retry_target.as_deref(),
                );
            }
            Ok(HubResponse::Error(err)) => {
                let raw_draft = self.side_chat.composer.restorable_draft_text(&prompt);
                let side_cas = Some(SideTargetCas {
                    env_id: &env_id_for_cas,
                    parent_thread_id: &parent_id,
                    expected: retry_target.as_deref(),
                    next: observed_side_target.as_deref(),
                });
                match self.cas_create_delivery(
                    &delivery_key,
                    Some(&new_raw),
                    prev_record.as_ref(),
                    None,
                    Some((&editable_draft_key, &raw_draft)),
                    side_cas,
                ) {
                    Ok(true) => {
                        self.sync_side_pending_target_from_state(&parent_id);
                        self.side_draft_dirty = false;
                        if self.state.get_draft(&editable_draft_key) == raw_draft {
                            self.side_chat.composer.restore_last_draft(&prompt);
                            self.side_chat
                                .composer
                                .set_persisted_draft_baseline(&raw_draft);
                            self.set_toast(format!("Create Side chat failed (draft kept): {err}"));
                        } else {
                            let newer = self.state.get_draft(&editable_draft_key).to_owned();
                            self.side_chat.composer.load_persisted_draft(&newer);
                            self.set_toast(format!(
                                "Create Side chat failed (newer draft kept): {err}"
                            ));
                        }
                    }
                    Ok(false) => {
                        self.sync_side_pending_target_from_state(&parent_id);
                        self.set_toast(PENDING_LAUNCH_CHANGED_TOAST);
                    }
                    Err(save_err) => self.set_toast(format!("Save failed: {save_err}")),
                }
            }
            Err(err) => {
                self.side_chat.new_mode = true;
                self.side_chat.selected_id = None;
                self.record_unconfirmed_create(
                    delivery_key,
                    &new_raw,
                    PendingCreateDelivery {
                        command_id,
                        client_message_id,
                        attempt_id,
                        target_thread_id: retry_target.clone(),
                        prompt,
                        awaiting_review: true,
                        reason: Some(err),
                    },
                    true,
                    retry_target.as_deref(),
                );
            }
            _ => {}
        }
        Ok(())
    }
}
