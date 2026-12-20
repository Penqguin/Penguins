//! Workspace state staging, debounced draft/scroll persistence, and flush helpers for [`ThreadPane`].

use super::{DRAFT_SAVE_DEBOUNCE, ThreadPane};
use crate::protocol::{HubClient, HubRequest};
use crate::state::{LastWorkspaceView, ProjectDefaults, WorkspaceState};
use std::time::{Duration, Instant};

impl ThreadPane {
    pub fn notify_tmux_focus(&mut self, client: &mut dyn HubClient, force: bool) {
        if !self.in_tmux {
            return;
        }
        if !force
            && self
                .last_focus_notified_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        let Some(tp) = self.tmux_pane_id.clone() else {
            return;
        };
        self.last_focus_notified_at = Some(Instant::now());
        let _ = client.request(HubRequest::NotifyPaneFocus {
            pane_id: self.pane_id.clone(),
            window_id: Some(tp),
        });
    }
    pub(super) fn save_project_defaults_from_composer(&mut self) {
        if !self.composer.new_thread_mode {
            return;
        }
        let Some(pid) = self.project_id.clone() else {
            return;
        };
        let opts = &self.composer.new_options;
        self.state.set_project_defaults(
            &self.env_id,
            &pid,
            ProjectDefaults {
                model: opts.model.clone(),
                branch: opts.branch.clone(),
                workspace: opts.workspace.clone(),
                runtime_mode: opts.runtime_mode,
                interaction_mode: opts.interaction_mode,
            },
        );
        if let Err(err) = self.state.save_default() {
            self.set_toast(format!("Save defaults failed: {err}"));
        }
    }

    /// Clears any eagerly staged slash-command text for the outgoing parent target before routing,
    /// while preserving any genuine saved draft (e.g. from history or queued edit).
    pub(super) fn clear_staged_parent_draft_for_command(&mut self) {
        let key = match self.thread_id.as_deref() {
            Some(tid) => WorkspaceState::draft_thread_key(&self.env_id, tid),
            None => WorkspaceState::draft_new_key(&self.env_id, self.project_id.as_deref()),
        };
        self.state.set_draft(key, &self.composer.draft_for_target());
        self.parent_draft_dirty = false;
        self.flush_workspace_state_toasted();
    }

    /// Clears any eagerly staged slash-command text for the outgoing Side chat target before routing.
    pub(super) fn clear_staged_side_draft_for_command(&mut self) {
        let Some(parent_id) = self.thread_id.as_deref() else {
            return;
        };
        let key = if self.side_chat.new_mode || self.side_chat.selected_id.is_none() {
            WorkspaceState::draft_new_side_key(&self.env_id, parent_id)
        } else if let Some(sid) = self.side_chat.selected_id.as_deref() {
            WorkspaceState::draft_thread_key(&self.env_id, sid)
        } else {
            return;
        };
        self.state
            .set_draft(key, &self.side_chat.composer.draft_for_target());
        self.side_draft_dirty = false;
        self.flush_workspace_state_toasted();
    }

    /// Stages only explicitly dirty drafts plus non-draft workspace preferences into `self.state`.
    fn stage_workspace_state(&mut self) {
        if let Some(tid) = self.thread_id.clone() {
            if self.parent_draft_dirty {
                let draft_key = WorkspaceState::draft_thread_key(&self.env_id, &tid);
                self.state
                    .set_draft(draft_key, &self.composer.draft_for_target());
                self.parent_draft_dirty = false;
            }
            self.state
                .set_thread_scroll(&self.env_id, &tid, self.scroll_from_bottom);
            self.side_chat.persist_current(
                &self.env_id,
                Some(&tid),
                &mut self.state,
                self.side_draft_dirty,
            );
            self.side_draft_dirty = false;
        } else if self.parent_draft_dirty {
            let draft_key = WorkspaceState::draft_new_key(&self.env_id, self.project_id.as_deref());
            self.state
                .set_draft(draft_key, &self.composer.draft_for_target());
            self.parent_draft_dirty = false;
        }
        let scope = self.workspace_scope.clone().or_else(|| {
            self.standalone_mode
                .then(|| WorkspaceState::standalone_scope_key().to_owned())
        });
        if let Some(scope) = scope {
            self.state.set_last_workspace_for_scope(
                &scope,
                Some(LastWorkspaceView {
                    env_id: self.env_id.clone(),
                    project_id: self.project_id.clone(),
                    thread_id: self.thread_id.clone(),
                    side_open: self.side_chat.open,
                    selected_side_chat_id: if self.side_chat.new_mode {
                        None
                    } else {
                        self.side_chat.selected_id.clone()
                    },
                }),
            );
        }
    }

    pub(super) fn schedule_draft_save(&mut self) {
        self.stage_workspace_state();
        self.pending_save_flush_at = Some(Instant::now() + DRAFT_SAVE_DEBOUNCE);
    }

    pub(super) fn schedule_scroll_save(&mut self) {
        self.stage_workspace_state();
        self.pending_save_flush_at = Some(Instant::now() + DRAFT_SAVE_DEBOUNCE);
    }

    pub(super) fn flush_debounced_save_if_due(&mut self) {
        if let Some(deadline) = self.pending_save_flush_at
            && Instant::now() >= deadline
        {
            self.pending_save_flush_at = None;
            if let Err(err) = self.state.save_default() {
                self.set_toast(format!("Save failed: {err}"));
            }
        }
    }

    pub fn flush_workspace_state(&mut self) -> Result<(), String> {
        self.pending_save_flush_at = None;
        self.stage_workspace_state();
        self.state.save_default()
    }

    pub(super) fn flush_workspace_state_toasted(&mut self) {
        if let Err(err) = self.flush_workspace_state() {
            self.set_toast(format!("Save failed: {err}"));
        }
    }

    pub(super) fn save_workspace_state(&mut self) {
        self.flush_workspace_state_toasted();
    }
}
