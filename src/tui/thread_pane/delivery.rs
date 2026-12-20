//! Keep uncertain sends outside editable drafts until a correlated read or user acknowledgement.
use super::ThreadPane;
use crate::protocol::{HubClient, HubRequest, HubResponse, SendDispatchResult, ThreadCommand};

impl ThreadPane {
    fn delivery_key(&self, thread: &str) -> String {
        format!("delivery:{}:{}:{thread}", self.env_id.len(), self.env_id)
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
        self.set_toast("Delivery uncertain. Retry may duplicate work. Alt+R restores to an empty draft, Alt+D dismisses.");
        false
    }

    pub(super) fn review_delivery(&mut self, restore: bool, client: &mut dyn HubClient) -> bool {
        let side = self.side_chat.focused;
        let Some(thread) = (if side {
            self.side_chat.selected_id.clone()
        } else {
            self.thread_id.clone()
        }) else {
            return false;
        };
        let key = self.delivery_key(&thread);
        if self.state.get_draft(&key).is_empty() {
            return false;
        }
        if self.reconcile_delivery(&thread, client) {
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
                self.set_toast(
                    "Save or clear the current draft before restoring the uncertain send.",
                );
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
