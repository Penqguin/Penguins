//! Pure Attention & Triage state machine for the Sidebar and Hub.
//!
//! # Contracts & Invariants
//! - **5-state priority order:** `Blocked` > `Failed` > `Working` > `DoneUnread` > `Idle`.
//! - **Per-request-ID deferral:** deferring a request records its exact `request_id`. If a new
//!   `request_id` appears on the same thread, it is immediately treated as fresh `Blocked`.
//!   When all pending requests are deferred, the thread falls through cleanly to its underlying
//!   state (`Failed` > `Working` > `DoneUnread` > `Idle`) while setting `has_deferred = true`.
//! - **Unread clearing:** `DoneUnread` clears to `Idle` only when [`TriageEngine::report_focus_at_bottom`]
//!   is called for that thread.
//! - **Subagent bubbling & jump order:** [`TriageEngine::next_blocked`] visits fresh `Blocked`
//!   threads strictly before `Deferred`-only threads, returning `expand_ancestors` so collapsed
//!   parent threads auto-expand on jump.

use crate::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use crate::protocol::{
    AttentionState, EnvironmentSummary, SidebarProjectNode, SidebarSnapshot, SidebarThreadNode,
    ThreadAttention, ThreadMeta, WorkflowSummary,
};
use std::collections::{BTreeMap, BTreeSet};

/// Pure state machine projecting Environment shells and thread updates into Sidebar triage state.
#[derive(Clone, Debug, Default)]
pub struct TriageEngine {
    environments: BTreeMap<String, EnvironmentSummary>,
    projects: BTreeMap<(String, String), ProjectRecord>,
    threads: BTreeMap<(String, String), TrackedThread>,
    workflows: BTreeMap<(String, String), WorkflowSummary>,
    focused_thread_id: Option<String>,
    open_window_thread_ids: BTreeSet<String>,
}

#[derive(Clone, Debug)]
struct TrackedThread {
    record: ThreadShellRecord,
    attention: AttentionState,
    deferred_request_ids: BTreeSet<String>,
    unread_done: bool,
}

/// Target returned by [`TriageEngine::next_blocked`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NextBlocked {
    pub env_id: String,
    pub thread_id: String,
    pub expand_ancestors: Vec<String>,
    pub deferred_only: bool,
}

fn compute_attention(
    record: &ThreadShellRecord,
    deferred_ids: &BTreeSet<String>,
    unread_done: bool,
) -> AttentionState {
    let has_fresh_blocked = record
        .pending_request_ids
        .iter()
        .any(|id| !deferred_ids.contains(id));
    if has_fresh_blocked {
        AttentionState::Blocked
    } else if record.last_run_failed {
        AttentionState::Failed
    } else if record.meta.active_run_id.is_some() {
        AttentionState::Working
    } else if unread_done {
        AttentionState::DoneUnread
    } else {
        AttentionState::Idle
    }
}

impl TriageEngine {
    /// Sets the currently focused thread ID reported in [`SidebarSnapshot::focused_thread_id`].
    pub fn set_focused_thread(&mut self, thread_id: Option<String>) {
        self.focused_thread_id = thread_id;
    }

    /// Tracks whether `thread_id` currently has a dedicated Thread window open (ADR-0008).
    pub fn set_open_window(&mut self, thread_id: &str, open: bool) {
        if open {
            self.open_window_thread_ids.insert(thread_id.to_owned());
        } else {
            self.open_window_thread_ids.remove(thread_id);
        }
    }

    /// Replaces the entire set of open dedicated Thread window IDs.
    pub fn set_open_windows(&mut self, ids: impl IntoIterator<Item = String>) {
        self.open_window_thread_ids = ids.into_iter().collect();
    }

    /// Registers or refreshes an Environment summary in the Sidebar tree.
    pub fn set_environment(&mut self, summary: EnvironmentSummary) {
        self.environments.insert(summary.id.clone(), summary);
    }

    /// Removes an Environment and all of its tracked projects, threads, and workflows.
    pub fn remove_environment(&mut self, env_id: &str) {
        self.environments.remove(env_id);
        self.projects.retain(|(env, _), _| env != env_id);
        self.threads.retain(|(env, _), _| env != env_id);
        self.workflows.retain(|(env, _), _| env != env_id);
    }

    /// Applies an authoritative [`ShellSnapshot`] for `env_id`, preserving unread and deferred state.
    pub fn update_shell(&mut self, env_id: &str, snapshot: ShellSnapshot) {
        let live_projects: BTreeSet<_> = snapshot.projects.iter().map(|p| p.id.clone()).collect();
        self.projects
            .retain(|(env, id), _| env != env_id || live_projects.contains(id));
        for project in snapshot.projects {
            self.projects
                .insert((env_id.into(), project.id.clone()), project);
        }
        let live: BTreeSet<_> = snapshot
            .threads
            .iter()
            .map(|t| t.meta.thread_id.clone())
            .collect();
        self.threads
            .retain(|(env, id), _| env != env_id || live.contains(id));
        for record in snapshot.threads {
            self.apply_thread_record(env_id, record);
        }
        let live_workflows: BTreeSet<_> = snapshot.workflows.iter().map(|w| w.id.clone()).collect();
        self.workflows
            .retain(|(env, id), _| env != env_id || live_workflows.contains(id));
        for workflow in snapshot.workflows {
            self.workflows
                .insert((env_id.into(), workflow.id.clone()), workflow);
        }
    }

    /// Applies an incremental [`ThreadShellRecord`] update using the same priority rules as
    /// [`Self::update_shell`].
    pub fn update_thread(&mut self, record: ThreadShellRecord) {
        let env_id = record.meta.env_id.clone();
        self.apply_thread_record(&env_id, record);
    }

    fn apply_thread_record(&mut self, env_id: &str, record: ThreadShellRecord) {
        let key = (env_id.to_owned(), record.meta.thread_id.clone());
        let entry = self.threads.entry(key).or_insert_with(|| TrackedThread {
            record: record.clone(),
            attention: AttentionState::Idle,
            deferred_request_ids: BTreeSet::new(),
            unread_done: false,
        });
        let was_working = entry.record.meta.active_run_id.is_some();
        let now_working = record.meta.active_run_id.is_some();
        if was_working && !now_working && !record.last_run_failed {
            entry.unread_done = true;
        } else if now_working {
            entry.unread_done = false;
        }
        entry.record = record;
        entry
            .deferred_request_ids
            .retain(|id| entry.record.pending_request_ids.contains(id));
        entry.attention = compute_attention(
            &entry.record,
            &entry.deferred_request_ids,
            entry.unread_done,
        );
    }

    /// Defers a specific `request_id` on `(env_id, thread_id)` and recomputes attention state
    /// without clobbering `Failed`, `Working`, or `DoneUnread`.
    pub fn defer_request(&mut self, env_id: &str, thread_id: &str, request_id: &str) {
        if let Some(thread) = self.threads.get_mut(&(env_id.into(), thread_id.into())) {
            thread.deferred_request_ids.insert(request_id.into());
            thread.attention = compute_attention(
                &thread.record,
                &thread.deferred_request_ids,
                thread.unread_done,
            );
        }
    }

    /// Removes `request_id` from a thread's pending and deferred sets after acceptance or external
    /// resolution so the Sidebar leaves `Blocked` immediately without waiting for the next shell poll.
    pub fn mark_request_resolved(&mut self, env_id: &str, thread_id: &str, request_id: &str) {
        if let Some(thread) = self.threads.get_mut(&(env_id.into(), thread_id.into())) {
            thread
                .record
                .pending_request_ids
                .retain(|id| id != request_id);
            thread.deferred_request_ids.remove(request_id);
            thread.attention = compute_attention(
                &thread.record,
                &thread.deferred_request_ids,
                thread.unread_done,
            );
        }
    }

    /// Clears `DoneUnread` -> `Idle` when a Thread pane is focused at the bottom of its transcript.
    pub fn report_focus_at_bottom(&mut self, env_id: &str, thread_id: &str) {
        self.focused_thread_id = Some(thread_id.into());
        if let Some(thread) = self.threads.get_mut(&(env_id.into(), thread_id.into())) {
            thread.unread_done = false;
            thread.attention = compute_attention(
                &thread.record,
                &thread.deferred_request_ids,
                thread.unread_done,
            );
        }
    }

    /// Returns the authoritative [`ThreadAttention`] for `(env_id, thread_id)` so Hub and
    /// Standalone can overlay triage state onto [`crate::protocol::ThreadSnapshotData`].
    pub fn thread_attention(&self, env_id: &str, thread_id: &str) -> Option<ThreadAttention> {
        let entry = self.threads.get(&(env_id.into(), thread_id.into()))?;
        Some(self.attention_for_entry(env_id, thread_id, entry))
    }

    /// Returns the most recent thread ID for `(env_id, project_id)`, if any exists.
    pub fn primary_thread_for_project(&self, env_id: &str, project_id: &str) -> Option<String> {
        self.threads
            .values()
            .filter(|t| {
                t.record.meta.env_id == env_id
                    && t.record.meta.project_id == project_id
                    && t.record.meta.parent_thread_id.is_none()
            })
            .max_by(|a, b| a.record.meta.updated_at.cmp(&b.record.meta.updated_at))
            .map(|t| t.record.meta.thread_id.clone())
    }

    /// Selects the next blocked thread after `current_thread_id`, visiting fresh `Blocked`
    /// threads strictly before `Deferred`-only threads.
    pub fn next_blocked(&self, current_thread_id: Option<&str>) -> Option<NextBlocked> {
        let mut fresh = Vec::new();
        let mut deferred = Vec::new();
        for ((env_id, id), thread) in &self.threads {
            let has_pending = !thread.record.pending_request_ids.is_empty();
            if !has_pending {
                continue;
            }
            let is_deferred_only = thread
                .record
                .pending_request_ids
                .iter()
                .all(|request| thread.deferred_request_ids.contains(request));
            let ancestors = self.ancestors(env_id, thread.record.meta.parent_thread_id.as_deref());
            let candidate = NextBlocked {
                env_id: env_id.clone(),
                thread_id: id.clone(),
                expand_ancestors: ancestors,
                deferred_only: is_deferred_only,
            };
            if is_deferred_only {
                deferred.push(candidate);
            } else {
                fresh.push(candidate);
            }
        }
        let candidates = if fresh.is_empty() { &deferred } else { &fresh };
        if candidates.is_empty() {
            return None;
        }
        let start = current_thread_id
            .and_then(|current| candidates.iter().position(|c| c.thread_id == current))
            .map(|i| i + 1)
            .unwrap_or(0);
        Some(candidates[start % candidates.len()].clone())
    }

    /// Builds a complete [`SidebarSnapshot`] including collapsible subagent trees and bubbled badges.
    pub fn sidebar_snapshot(&self) -> SidebarSnapshot {
        let mut projects = Vec::new();
        for ((env_id, project_id), project) in &self.projects {
            let mut roots = Vec::new();
            for ((thread_env, _), thread) in &self.threads {
                if thread_env == env_id
                    && thread.record.meta.project_id == *project_id
                    && thread.record.meta.parent_thread_id.is_none()
                {
                    roots.push(self.thread_node(env_id, &thread.record.meta));
                }
            }
            projects.push(SidebarProjectNode {
                env_id: env_id.clone(),
                id: project_id.clone(),
                title: project.title.clone(),
                workspace_root: project.workspace_root.clone(),
                threads: roots,
            });
        }
        SidebarSnapshot {
            environments: self.environments.values().cloned().collect(),
            projects,
            workflows: self.workflows.values().cloned().collect(),
            focused_thread_id: self.focused_thread_id.clone(),
            open_window_thread_ids: self.open_window_thread_ids.iter().cloned().collect(),
        }
    }

    fn ancestors(&self, env_id: &str, parent: Option<&str>) -> Vec<String> {
        let mut result = Vec::new();
        let mut cursor = parent;
        while let Some(id) = cursor {
            result.push(id.to_owned());
            cursor = self
                .threads
                .get(&(env_id.into(), id.into()))
                .and_then(|t| t.record.meta.parent_thread_id.as_deref());
            if result.len() > self.threads.len() {
                break;
            }
        }
        result.reverse();
        result
    }

    fn has_blocked_descendant(&self, env_id: &str, parent_id: &str) -> bool {
        self.threads.iter().any(|((env, id), t)| {
            env == env_id
                && t.record.meta.parent_thread_id.as_deref() == Some(parent_id)
                && (t.attention == AttentionState::Blocked
                    || self.has_blocked_descendant(env_id, id))
        })
    }

    fn attention_for_entry(
        &self,
        env_id: &str,
        thread_id: &str,
        entry: &TrackedThread,
    ) -> ThreadAttention {
        let bubbled = self.has_blocked_descendant(env_id, thread_id);
        ThreadAttention {
            state: entry.attention,
            has_deferred: !entry.deferred_request_ids.is_empty(),
            deferred_request_ids: entry.deferred_request_ids.iter().cloned().collect(),
            queued_count: entry.record.queued_count,
            bubbled_blocked: bubbled,
        }
    }

    fn thread_node(&self, env_id: &str, meta: &ThreadMeta) -> SidebarThreadNode {
        let entry = self.threads.get(&(env_id.into(), meta.thread_id.clone()));
        let children: Vec<_> = self
            .threads
            .iter()
            .filter(|((env, _), t)| {
                env == env_id
                    && t.record.meta.parent_thread_id.as_deref() == Some(meta.thread_id.as_str())
            })
            .map(|(_, t)| self.thread_node(env_id, &t.record.meta))
            .collect();
        let attention = entry
            .map(|t| self.attention_for_entry(env_id, &meta.thread_id, t))
            .unwrap_or_default();
        SidebarThreadNode {
            meta: meta.clone(),
            attention,
            children,
        }
    }
}
