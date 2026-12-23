//! Docked Sidebar local workflow action handling (mirrors narrow overlay `/workflows` parity).

use super::{Sidebar, WorkflowInspectorAction};
use crate::env::local_cli::desktop::sanitize_bounded_line;
use crate::env::local_cli::workflows::{
    WorkflowCancelRequest, WorkflowOperation, WorkflowResumeRequest, WorkflowShowQuery,
};
use crate::env::local_cli::{
    LocalCliError, LocalCliJobStatus, LocalCliJobUpdate, LocalCliOperation, LocalCliResult,
};
use crate::protocol::{HubClient, HubRequest, HubResponse};
use crate::tui::modals::{Modal, WorkflowModal, WorkflowModalAction};
use crate::tui::thread_pane::actions::local_cli_jobs::{
    PollOutcome, TrackedJob, TrackedJobKind, safe_workflow_refresh_op,
};
use std::time::Instant;

impl Sidebar {
    /// Queries Hub capability cache for `local` (submitting at most one async probe when unknown)
    /// and enables workflow inspector actions when local workflow commands are available.
    pub fn refresh_workflow_capabilities(&mut self, client: &mut dyn HubClient) {
        let caps = self
            .local_cli_jobs
            .resolve_capabilities("local", client, Instant::now());
        self.apply_local_workflow_caps(&caps);
    }

    pub(crate) fn apply_local_workflow_caps(
        &mut self,
        caps: &crate::env::capabilities::EnvironmentCapabilities,
    ) {
        let enabled = caps.workflows.show.is_available()
            || caps.workflows.cancel.is_available()
            || caps.workflows.resume.is_available();
        self.set_local_workflow_actions_enabled(enabled);
    }

    /// Consumes a [`WorkflowInspectorAction`] inside the docked Sidebar using [`WorkflowModal`].
    pub fn open_workflow_action(
        &mut self,
        action: WorkflowInspectorAction,
        client: &mut dyn HubClient,
    ) {
        let env_id = match &action {
            WorkflowInspectorAction::Show { env_id, .. }
            | WorkflowInspectorAction::Cancel { env_id, .. }
            | WorkflowInspectorAction::Resume { env_id, .. } => env_id.clone(),
        };
        let caps = self
            .local_cli_jobs
            .resolve_capabilities(&env_id, client, Instant::now());
        if env_id != "local" {
            self.modal = Some(Modal::Workflow(WorkflowModal::error(
                env_id.clone(),
                caps,
                format!(
                    "Workflow CLI actions are local-only and disabled for Environment `{env_id}` (zero remote fallback)."
                ),
            )));
            return;
        }
        match action {
            WorkflowInspectorAction::Show { env_id, run_id } => {
                let op = WorkflowOperation::Show(WorkflowShowQuery::new(run_id));
                let label = format!("Running {}...", op.label());
                self.modal = Some(Modal::Workflow(WorkflowModal::loading(
                    env_id.clone(),
                    caps,
                    label.clone(),
                )));
                self.submit_workflow_job(
                    &env_id,
                    LocalCliOperation::Workflow(Box::new(op)),
                    false,
                    &label,
                    client,
                );
            }
            WorkflowInspectorAction::Cancel { env_id, run_id } => {
                let op = WorkflowOperation::Cancel(WorkflowCancelRequest {
                    run_id: run_id.clone(),
                    reason: None,
                });
                let stale = self.workflow_stale_warning(&env_id, &run_id);
                self.modal = Some(Modal::Workflow(WorkflowModal::confirm(
                    env_id,
                    caps,
                    op,
                    vec![format!("Run ID:    {run_id}")],
                    "Cancels this workflow run and stops active waits.",
                    stale,
                )));
            }
            WorkflowInspectorAction::Resume { env_id, run_id } => {
                let op = WorkflowOperation::Resume(WorkflowResumeRequest {
                    run_id: run_id.clone(),
                });
                let stale = self.workflow_stale_warning(&env_id, &run_id);
                self.modal = Some(Modal::Workflow(WorkflowModal::confirm(
                    env_id,
                    caps,
                    op,
                    vec![format!("Run ID:    {run_id}")],
                    "Resumes this paused workflow run.",
                    stale,
                )));
            }
        }
    }

    pub(super) fn detach_or_clear_workflow_job(&mut self) {
        if let Some(job) = self.local_cli_jobs.detach_active_if_mutating() {
            self.set_toast(format!(
                "{} still running in background (will report outcome)",
                sanitize_bounded_line(&job.label, 64, None)
            ));
        }
    }

    pub(super) fn apply_workflow_modal_action(
        &mut self,
        action: WorkflowModalAction,
        client: &mut dyn HubClient,
    ) {
        match action {
            WorkflowModalAction::CancelPending => {
                self.detach_or_clear_workflow_job();
                self.modal = None;
                self.set_toast("Workflow action cancelled");
            }
            WorkflowModalAction::Refresh(op) => {
                let wrapped = LocalCliOperation::Workflow(Box::new(op.clone()));
                if safe_workflow_refresh_op(&wrapped).is_none() {
                    return;
                }
                let label = format!("Refreshing {}...", op.label());
                self.submit_workflow_job("local", wrapped, false, &label, client);
            }
            WorkflowModalAction::LoadMore { .. } => {}
            WorkflowModalAction::ConfirmMutation(op) => {
                if let Err(err) = op.validate() {
                    if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                        modal.set_error(err.to_string(), false, None);
                    }
                    return;
                }
                let label = format!("Running {}...", op.label());
                self.submit_workflow_job(
                    "local",
                    LocalCliOperation::Workflow(Box::new(op)),
                    true,
                    &label,
                    client,
                );
            }
        }
    }

    fn submit_workflow_job(
        &mut self,
        env_id: &str,
        op: LocalCliOperation,
        is_mutating: bool,
        loading_label: &str,
        client: &mut dyn HubClient,
    ) {
        self.detach_or_clear_workflow_job();
        if env_id != "local" {
            if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                modal.set_error(
                    format!(
                        "Workflow CLI actions are local-only and disabled for Environment `{env_id}`."
                    ),
                    false,
                    None,
                );
            }
            return;
        }
        match client.request(HubRequest::SubmitLocalCliJob {
            env_id: env_id.to_owned(),
            op: op.clone(),
        }) {
            Ok(HubResponse::LocalCliJobSubmitted { job_id }) => {
                self.local_cli_jobs.track_active(
                    env_id.to_owned(),
                    job_id,
                    &op,
                    is_mutating,
                    Instant::now(),
                );
                if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                    modal.set_loading(Some(job_id), loading_label);
                }
            }
            Ok(HubResponse::Error(err)) => {
                if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                    modal.set_error(err, is_mutating, None);
                }
            }
            Ok(_) => {
                if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                    modal.set_error(
                        "Unexpected Hub response while submitting workflow job.",
                        is_mutating,
                        None,
                    );
                }
            }
            Err(err) => {
                if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                    modal.set_error(
                        format!("Hub disconnected while submitting job: {err}"),
                        is_mutating,
                        None,
                    );
                }
            }
        }
    }

    pub fn poll_local_cli_jobs(&mut self, client: &mut dyn HubClient) {
        self.poll_local_cli_jobs_at(Instant::now(), client);
    }

    pub fn poll_local_cli_jobs_at(&mut self, now: Instant, client: &mut dyn HubClient) {
        let outcomes = self.local_cli_jobs.poll_due(now, client);
        for outcome in outcomes {
            match outcome {
                PollOutcome::Finished { update, tracked } => {
                    self.apply_local_cli_job_update_with_tracked(*update, Some(*tracked));
                }
                PollOutcome::TerminalError {
                    tracked,
                    message,
                    unconfirmed,
                } => {
                    self.apply_workflow_terminal_error(*tracked, message, unconfirmed);
                }
            }
        }
    }

    pub(super) fn apply_local_cli_job_update(&mut self, update: LocalCliJobUpdate) {
        self.apply_local_cli_job_update_with_tracked(update, None);
    }

    fn apply_local_cli_job_update_with_tracked(
        &mut self,
        update: LocalCliJobUpdate,
        polled_tracked: Option<TrackedJob>,
    ) {
        let is_probe = polled_tracked
            .as_ref()
            .is_some_and(|t| t.kind == TrackedJobKind::Probe)
            || (polled_tracked.is_none()
                && self
                    .local_cli_jobs
                    .finish_probe_if_matches(&update.env_id, update.job_id));
        if is_probe {
            if let LocalCliJobStatus::Completed {
                result: LocalCliResult::Capabilities(caps),
            } = update.status
            {
                self.local_cli_jobs.cache_capabilities(caps.clone());
                if update.env_id == "local" {
                    self.apply_local_workflow_caps(&caps);
                }
                if let Some(Modal::Workflow(modal)) = self.modal.as_mut()
                    && modal.env_id == update.env_id
                {
                    modal.set_capabilities(caps);
                }
            }
            return;
        }

        let detached = match polled_tracked.as_ref() {
            Some(t) if t.detached => polled_tracked.clone(),
            Some(_) => None,
            None => self
                .local_cli_jobs
                .finish_detached_if_matches(&update.env_id, update.job_id),
        };
        if let Some(tracked) = detached {
            let label = sanitize_bounded_line(&tracked.label, 64, None);
            match update.status {
                LocalCliJobStatus::Completed {
                    result: LocalCliResult::Admin { lines },
                } => {
                    let summary = lines
                        .first()
                        .map(|l| sanitize_bounded_line(l, 100, None))
                        .filter(|s| !s.is_empty());
                    if let Some(summary) = summary {
                        self.set_toast(format!("{label} finished: {summary}"));
                    } else {
                        self.set_toast(format!("{label} finished"));
                    }
                }
                LocalCliJobStatus::Failed { error } => {
                    let err_msg = sanitize_bounded_line(&error.to_string(), 140, None);
                    self.set_toast(format!(
                        "{label} failed (outcome unconfirmed; do not auto-retry): {err_msg}"
                    ));
                }
                LocalCliJobStatus::Pending
                | LocalCliJobStatus::Running
                | LocalCliJobStatus::Completed { .. } => {}
            }
            return;
        }

        let tracked = polled_tracked.or_else(|| {
            self.local_cli_jobs
                .finish_active_if_matches(&update.env_id, update.job_id)
        });
        let is_mutating = tracked.as_ref().is_some_and(|j| j.is_mutating);
        let safe_refresh = tracked
            .as_ref()
            .filter(|j| !j.is_mutating)
            .and_then(|j| j.workflow_refresh_op.clone());
        let unconfirmed = match &update.status {
            LocalCliJobStatus::Failed { error } => {
                is_mutating || matches!(error, LocalCliError::Unconfirmed { .. })
            }
            _ => false,
        };
        match update.status {
            LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin { lines },
            } => {
                if let Some(Modal::Workflow(modal)) = self.modal.as_mut()
                    && modal.env_id == update.env_id
                    && modal.active_job_id() == Some(update.job_id)
                {
                    modal.set_lines("Result", lines, safe_refresh, false);
                }
            }
            LocalCliJobStatus::Failed { error } => {
                if let Some(job) = tracked {
                    self.apply_workflow_terminal_error(job, error.to_string(), unconfirmed);
                } else if let Some(Modal::Workflow(modal)) = self.modal.as_mut()
                    && modal.env_id == update.env_id
                    && modal.active_job_id() == Some(update.job_id)
                {
                    modal.set_error(error.to_string(), unconfirmed, safe_refresh);
                }
            }
            LocalCliJobStatus::Pending
            | LocalCliJobStatus::Running
            | LocalCliJobStatus::Completed { .. } => {}
        }
    }

    fn apply_workflow_terminal_error(
        &mut self,
        tracked: TrackedJob,
        message: String,
        unconfirmed: bool,
    ) {
        if tracked.detached {
            let label = sanitize_bounded_line(&tracked.label, 64, None);
            let msg = sanitize_bounded_line(&message, 160, None);
            if msg.to_ascii_lowercase().contains("unconfirmed") {
                self.set_toast(msg);
            } else {
                self.set_toast(format!(
                    "{label} error (outcome unconfirmed; do not auto-retry): {msg}"
                ));
            }
            return;
        }
        let safe_refresh = (!tracked.is_mutating)
            .then_some(tracked.workflow_refresh_op)
            .flatten();
        if let Some(Modal::Workflow(modal)) = self.modal.as_mut()
            && modal.env_id == tracked.env_id
            && modal.active_job_id() == Some(tracked.job_id)
        {
            modal.set_error(message, unconfirmed, safe_refresh);
        }
    }

    fn workflow_stale_warning(&self, env_id: &str, run_id: &str) -> Option<String> {
        let env_disconnected = self
            .snapshot
            .environments
            .iter()
            .find(|e| e.id == env_id)
            .is_some_and(|e| !e.connected);
        if env_disconnected {
            return Some("Warning: Environment is currently disconnected (stale state).".into());
        }
        if !self.snapshot.workflows.is_empty()
            && !self
                .snapshot
                .workflows
                .iter()
                .any(|w| w.env_id == env_id && w.id == run_id)
        {
            return Some(
                "Warning: Run was not found in the latest sidebar snapshot (may be stale/completed)."
                    .into(),
            );
        }
        None
    }
}
