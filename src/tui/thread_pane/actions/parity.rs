//! Parity slash-command handlers (`/projects`, `/workflows`) and unified async
//! `LocalCliJob` event/poll routing (L3/L4/L5, ADR-0016).

use super::super::ThreadPane;
use super::local_cli_jobs::{PollOutcome, TrackedJob, TrackedJobKind};
use super::parity_parse::{ParsedWorkflowCommand, find_question_asked_at, parse_workflow_command};
use crate::env::ProjectRecord;
use crate::env::local_cli::desktop::sanitize_bounded_line;
use crate::env::local_cli::projects::{
    ProjectCliCommand, ProjectIdentity, ProjectOperation, ProjectRenameRequest,
    parse_project_command, resolve_project_selector,
};
use crate::env::local_cli::workflows::{
    WorkflowOperation, WorkflowQuestionsQuery, WorkflowSignalRequest, deterministic_signal_id,
};
use crate::env::local_cli::{
    LocalCliError, LocalCliJobStatus, LocalCliJobUpdate, LocalCliOperation, LocalCliResult,
};
use crate::protocol::{HubClient, HubRequest, HubResponse};
use crate::tui::modals::{
    DesktopToolKind, Modal, ProjectOpsAction, ProjectOpsModal, WorkflowModal, WorkflowModalAction,
};
use crate::tui::sidebar::WorkflowInspectorAction;
use std::time::Instant;

#[derive(Clone, Debug)]
pub(in crate::tui::thread_pane) struct PendingSignalLookup {
    pub env_id: String,
    pub run_id: String,
    pub wait: String,
    pub choice: String,
}

impl ThreadPane {
    pub(in crate::tui::thread_pane) fn handle_projects_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let env_id = self.env_id.clone();
        let caps = self
            .local_cli_jobs
            .resolve_capabilities(&env_id, client, Instant::now());
        let cmd = match parse_project_command(argument) {
            Ok(cmd) => cmd,
            Err(err) => {
                self.modal = Some(Modal::ProjectOps(ProjectOpsModal::error(
                    env_id,
                    caps,
                    err.to_string(),
                )));
                return Ok(());
            }
        };

        match cmd {
            ProjectCliCommand::List => {
                let projects = self.fetch_project_records(&env_id, client);
                let ids = projects
                    .iter()
                    .map(|p| ProjectIdentity::from_record(env_id.clone(), p))
                    .collect();
                self.modal = Some(Modal::ProjectOps(ProjectOpsModal::list(env_id, caps, ids)));
            }
            ProjectCliCommand::Rename {
                selector,
                new_title,
            } => {
                if env_id != "local" {
                    self.modal = Some(Modal::ProjectOps(ProjectOpsModal::error(
                        env_id.clone(),
                        caps,
                        format!(
                            "Project rename is local-only and disabled for Environment `{env_id}` (zero remote fallback)."
                        ),
                    )));
                    return Ok(());
                }
                let projects = self.fetch_project_records(&env_id, client);
                let target = match resolve_project_selector(&env_id, &selector, &projects) {
                    Ok(t) => t,
                    Err(err) => {
                        self.modal = Some(Modal::ProjectOps(ProjectOpsModal::error(
                            env_id,
                            caps,
                            err.to_string(),
                        )));
                        return Ok(());
                    }
                };
                let op = ProjectOperation::Rename(ProjectRenameRequest::new(target, new_title));
                self.modal = Some(Modal::ProjectOps(ProjectOpsModal::confirm_rename(
                    env_id, caps, op,
                )));
            }
            ProjectCliCommand::Remove { selector, force } => {
                if env_id != "local" {
                    self.modal = Some(Modal::ProjectOps(ProjectOpsModal::error(
                        env_id.clone(),
                        caps,
                        format!(
                            "Project remove is local-only and disabled for Environment `{env_id}` (zero remote fallback)."
                        ),
                    )));
                    return Ok(());
                }
                let projects = self.fetch_project_records(&env_id, client);
                let target = match resolve_project_selector(&env_id, &selector, &projects) {
                    Ok(t) => t,
                    Err(err) => {
                        self.modal = Some(Modal::ProjectOps(ProjectOpsModal::error(
                            env_id,
                            caps,
                            err.to_string(),
                        )));
                        return Ok(());
                    }
                };
                // `--force` always starts unchecked by default in ProjectOpsModal::confirm_remove.
                self.modal = Some(Modal::ProjectOps(ProjectOpsModal::confirm_remove(
                    env_id, caps, target, force,
                )));
            }
        }
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn apply_project_ops_action(
        &mut self,
        action: ProjectOpsAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let env_id = self.env_id.clone();
        match action {
            ProjectOpsAction::OpenProject { env_id, project_id } => {
                self.modal = None;
                self.switch_thread(env_id, None, Some(project_id), client)?;
            }
            ProjectOpsAction::RefreshList => {
                let projects = self.fetch_project_records(&env_id, client);
                let ids = projects
                    .iter()
                    .map(|p| ProjectIdentity::from_record(env_id.clone(), p))
                    .collect();
                if let Some(Modal::ProjectOps(modal)) = self.modal.as_mut() {
                    modal.set_list(ids);
                }
            }
            ProjectOpsAction::CancelPending => {
                self.detach_or_clear_active_job();
                self.modal = None;
                self.set_toast("Project action cancelled");
            }
            ProjectOpsAction::ConfirmMutation(op) => {
                if env_id != "local" {
                    if let Some(Modal::ProjectOps(modal)) = self.modal.as_mut() {
                        modal.set_error(
                            format!(
                                "Project mutation disabled for Environment `{env_id}` (local-only; zero remote fallback)."
                            ),
                            false,
                        );
                    }
                    return Ok(());
                }
                if let Err(err) = op.validate() {
                    if let Some(Modal::ProjectOps(modal)) = self.modal.as_mut() {
                        modal.set_error(err.to_string(), false);
                    }
                    return Ok(());
                }
                let label = op.label();
                self.submit_tracked_local_cli_job(
                    &env_id,
                    LocalCliOperation::Project(Box::new(op)),
                    true,
                    &label,
                    client,
                );
            }
        }
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn handle_workflows_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        self.handle_workflows_for_env(self.env_id.clone(), argument, client)
    }

    fn handle_workflows_for_env(
        &mut self,
        env_id: String,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        self.pending_signal_lookup = None;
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
            return Ok(());
        }
        match parse_workflow_command(&env_id, argument) {
            Ok(ParsedWorkflowCommand::Read(op)) => {
                if let WorkflowOperation::List(q) = &op {
                    self.last_workflow_list_query = Some(q.clone());
                }
                let label = format!("Running {}...", op.label());
                self.modal = Some(Modal::Workflow(WorkflowModal::loading(
                    env_id.clone(),
                    caps,
                    label.clone(),
                )));
                self.submit_tracked_local_cli_job(
                    &env_id,
                    LocalCliOperation::Workflow(Box::new(op)),
                    false,
                    &label,
                    client,
                );
            }
            Ok(ParsedWorkflowCommand::Confirm {
                op,
                summary_lines,
                warning,
                run_id_hint,
            }) => {
                let stale = run_id_hint
                    .as_deref()
                    .and_then(|rid| self.workflow_stale_warning(&env_id, rid));
                self.modal = Some(Modal::Workflow(WorkflowModal::confirm(
                    env_id,
                    caps,
                    op,
                    summary_lines,
                    warning,
                    stale,
                )));
            }
            Ok(ParsedWorkflowCommand::SignalLookup(lookup)) => {
                self.pending_signal_lookup = Some(lookup);
                let op = WorkflowOperation::Questions(WorkflowQuestionsQuery::default());
                let label = "Loading open questions to confirm target...";
                self.modal = Some(Modal::Workflow(WorkflowModal::loading(
                    env_id.clone(),
                    caps,
                    label,
                )));
                self.submit_tracked_local_cli_job(
                    &env_id,
                    LocalCliOperation::Workflow(Box::new(op)),
                    false,
                    label,
                    client,
                );
            }
            Err(err) => {
                self.modal = Some(Modal::Workflow(WorkflowModal::error(env_id, caps, err)));
            }
        }
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn apply_workflow_modal_action(
        &mut self,
        action: WorkflowModalAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let env_id = match self.modal.as_ref() {
            Some(Modal::Workflow(modal)) => modal.env_id.clone(),
            _ => self.env_id.clone(),
        };
        match action {
            WorkflowModalAction::CancelPending => {
                self.pending_signal_lookup = None;
                self.detach_or_clear_active_job();
                self.modal = None;
                self.set_toast("Workflow action cancelled");
            }
            WorkflowModalAction::Refresh(op) => {
                self.pending_signal_lookup = None;
                let label = format!("Refreshing {}...", op.label());
                self.submit_tracked_local_cli_job(
                    &env_id,
                    LocalCliOperation::Workflow(Box::new(op)),
                    false,
                    &label,
                    client,
                );
            }
            WorkflowModalAction::LoadMore { before } => {
                let mut query = self.last_workflow_list_query.clone().unwrap_or_default();
                query.before = Some(before);
                let op = WorkflowOperation::List(query);
                let label = "Loading older workflow runs...";
                self.submit_tracked_local_cli_job(
                    &env_id,
                    LocalCliOperation::Workflow(Box::new(op)),
                    false,
                    label,
                    client,
                );
            }
            WorkflowModalAction::ConfirmMutation(op) => {
                if env_id != "local" {
                    if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                        modal.set_error(
                            format!(
                                "Workflow mutation disabled for Environment `{env_id}` (local-only; zero remote fallback)."
                            ),
                            false,
                            None,
                        );
                    }
                    return Ok(());
                }
                if let Err(err) = op.validate() {
                    if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                        modal.set_error(err.to_string(), false, None);
                    }
                    return Ok(());
                }
                let label = format!("Running {}...", op.label());
                self.submit_tracked_local_cli_job(
                    &env_id,
                    LocalCliOperation::Workflow(Box::new(op)),
                    true,
                    &label,
                    client,
                );
            }
        }
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn handle_workflow_inspector_action(
        &mut self,
        action: WorkflowInspectorAction,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let (env_id, arg) = match action {
            WorkflowInspectorAction::Show { env_id, run_id } => (env_id, format!("show {run_id}")),
            WorkflowInspectorAction::Cancel { env_id, run_id } => {
                (env_id, format!("cancel {run_id}"))
            }
            WorkflowInspectorAction::Resume { env_id, run_id } => {
                (env_id, format!("resume {run_id}"))
            }
        };
        self.handle_workflows_for_env(env_id, &arg, client)
    }

    pub(in crate::tui::thread_pane) fn detach_or_clear_active_job(&mut self) {
        if let Some(job) = self.local_cli_jobs.detach_active_if_mutating() {
            self.set_toast(format!(
                "{} still running in background (will report outcome)",
                sanitize_bounded_line(&job.label, 64, None)
            ));
        }
    }

    pub(in crate::tui::thread_pane) fn submit_tracked_local_cli_job(
        &mut self,
        env_id: &str,
        op: LocalCliOperation,
        is_mutating: bool,
        loading_label: &str,
        client: &mut dyn HubClient,
    ) {
        self.detach_or_clear_active_job();
        if env_id != "local" {
            self.set_active_parity_error(
                format!(
                    "Local CLI adapter is disabled for Environment `{env_id}` (local-only; zero remote fallback)."
                ),
                false,
            );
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
                self.set_active_parity_loading(Some(job_id), loading_label);
            }
            Ok(HubResponse::Error(err)) => {
                self.set_active_parity_error(err, is_mutating);
            }
            Ok(_) => {
                self.set_active_parity_error(
                    "Unexpected Hub response while submitting local CLI job.".to_string(),
                    is_mutating,
                );
            }
            Err(err) => {
                self.set_active_parity_error(
                    format!("Hub disconnected while submitting job: {err}"),
                    is_mutating,
                );
            }
        }
    }

    /// Bounded poll recovery for lost `HubEvent::LocalCliJobUpdated` events.
    pub fn poll_local_cli_jobs(&mut self, client: &mut dyn HubClient) {
        self.poll_local_cli_jobs_at(Instant::now(), client);
    }

    /// Deterministic clock entry point for bounded poll recovery tests.
    pub fn poll_local_cli_jobs_at(&mut self, now: Instant, client: &mut dyn HubClient) {
        let outcomes = self.local_cli_jobs.poll_due(now, client);
        for outcome in outcomes {
            match outcome {
                PollOutcome::Finished { update, tracked } => {
                    self.apply_local_cli_job_update_with_tracked(*update, Some(*tracked), client);
                }
                PollOutcome::TerminalError {
                    tracked,
                    message,
                    unconfirmed,
                } => {
                    self.apply_parity_terminal_error_with_tracked(*tracked, message, unconfirmed);
                }
            }
        }
    }

    pub(in crate::tui::thread_pane) fn apply_detached_job_update(
        &mut self,
        update: LocalCliJobUpdate,
        tracked: TrackedJob,
        client: &mut dyn HubClient,
    ) {
        let label = sanitize_bounded_line(&tracked.label, 64, None);
        match update.status {
            LocalCliJobStatus::Completed {
                result: LocalCliResult::Admin { lines },
            } => {
                if tracked.kind == TrackedJobKind::Project {
                    self.refresh_sidebar_cache(client);
                }
                let summary = lines
                    .first()
                    .map(|l| sanitize_bounded_line(l, 120, None))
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
    }

    pub(in crate::tui::thread_pane) fn apply_parity_admin_result(
        &mut self,
        update: LocalCliJobUpdate,
        tracked: Option<TrackedJob>,
        client: &mut dyn HubClient,
    ) {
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
                let matches_workflow = matches!(
                    self.modal.as_ref(),
                    Some(Modal::Workflow(m))
                        if m.env_id == update.env_id && m.active_job_id() == Some(update.job_id)
                );
                if matches_workflow && let Some(lookup) = self.pending_signal_lookup.take() {
                    let stale = self.workflow_stale_warning(&lookup.env_id, &lookup.run_id);
                    if let Some(Modal::Workflow(modal)) = self.modal.as_mut() {
                        present_signal_confirmation(lookup, &lines, stale, modal);
                    }
                    return;
                }
                match self.modal.as_mut() {
                    Some(Modal::ProjectOps(modal))
                        if modal.env_id == update.env_id
                            && modal.active_job_id() == Some(update.job_id) =>
                    {
                        modal.set_result("Result", lines, false);
                        if is_mutating {
                            self.refresh_sidebar_cache(client);
                        }
                    }
                    Some(Modal::Workflow(modal))
                        if modal.env_id == update.env_id
                            && modal.active_job_id() == Some(update.job_id) =>
                    {
                        modal.set_lines("Result", lines, safe_refresh, false);
                    }
                    Some(Modal::DesktopTools(modal))
                        if modal.env_id == update.env_id
                            && modal.active_job_id() == Some(update.job_id) =>
                    {
                        let can_refresh = matches!(
                            modal.kind(),
                            DesktopToolKind::Git(_)
                                | DesktopToolKind::Settings
                                | DesktopToolKind::Theme
                        );
                        modal.set_lines(lines, false, can_refresh);
                    }
                    _ => {}
                }
            }
            LocalCliJobStatus::Failed { error } => {
                let env_id = update.env_id;
                let job_id = update.job_id;
                if let Some(job) = tracked {
                    self.apply_parity_terminal_error_with_tracked(
                        job,
                        error.to_string(),
                        unconfirmed,
                    );
                } else {
                    self.apply_parity_terminal_error(
                        &env_id,
                        job_id,
                        error.to_string(),
                        unconfirmed,
                        safe_refresh,
                    );
                }
            }
            LocalCliJobStatus::Pending
            | LocalCliJobStatus::Running
            | LocalCliJobStatus::Completed { .. } => {}
        }
    }

    pub(in crate::tui::thread_pane) fn apply_parity_terminal_error_with_tracked(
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
        self.apply_parity_terminal_error(
            &tracked.env_id,
            tracked.job_id,
            message,
            unconfirmed,
            safe_refresh,
        );
    }

    fn apply_parity_terminal_error(
        &mut self,
        env_id: &str,
        job_id: u64,
        message: String,
        unconfirmed: bool,
        safe_workflow_refresh: Option<WorkflowOperation>,
    ) {
        if let Some(detached) = self
            .local_cli_jobs
            .finish_detached_if_matches(env_id, job_id)
        {
            self.apply_parity_terminal_error_with_tracked(detached, message, true);
            return;
        }
        self.local_cli_jobs.finish_active_if_matches(env_id, job_id);
        match self.modal.as_mut() {
            Some(Modal::Usage(modal))
                if modal.env_id == env_id && modal.active_job_id() == Some(job_id) =>
            {
                modal.set_error(message);
            }
            Some(Modal::ProjectOps(modal))
                if modal.env_id == env_id && modal.active_job_id() == Some(job_id) =>
            {
                modal.set_error(message, unconfirmed);
            }
            Some(Modal::Workflow(modal))
                if modal.env_id == env_id && modal.active_job_id() == Some(job_id) =>
            {
                self.pending_signal_lookup = None;
                modal.set_error(message, unconfirmed, safe_workflow_refresh);
            }
            Some(Modal::DesktopTools(modal))
                if modal.env_id == env_id && modal.active_job_id() == Some(job_id) =>
            {
                let can_refresh = matches!(
                    modal.kind(),
                    DesktopToolKind::Git(_) | DesktopToolKind::Settings | DesktopToolKind::Theme
                );
                modal.set_error(message, unconfirmed, can_refresh);
            }
            _ => {}
        }
    }

    fn set_active_parity_loading(&mut self, job_id: Option<u64>, label: &str) {
        match self.modal.as_mut() {
            Some(Modal::Usage(m)) => m.set_loading(job_id),
            Some(Modal::ProjectOps(m)) => m.set_loading(job_id, label),
            Some(Modal::Workflow(m)) => m.set_loading(job_id, label),
            Some(Modal::DesktopTools(m)) => m.set_loading(job_id, label),
            _ => {}
        }
    }

    fn set_active_parity_error(&mut self, message: String, unconfirmed: bool) {
        match self.modal.as_mut() {
            Some(Modal::Usage(m)) => m.set_error(message),
            Some(Modal::ProjectOps(m)) => m.set_error(message, unconfirmed),
            Some(Modal::Workflow(m)) => m.set_error(message, unconfirmed, None),
            Some(Modal::DesktopTools(m)) => m.set_error(message, unconfirmed, false),
            _ => {}
        }
    }

    fn fetch_project_records(
        &mut self,
        env_id: &str,
        client: &mut dyn HubClient,
    ) -> Vec<ProjectRecord> {
        match client.request(HubRequest::ListProjects {
            env_id: env_id.to_owned(),
        }) {
            Ok(HubResponse::Projects(projects)) => projects
                .into_iter()
                .map(|p| ProjectRecord {
                    id: p.id,
                    title: p.title,
                    workspace_root: p.workspace_root,
                    archived: false,
                })
                .collect(),
            _ => self
                .projects
                .iter()
                .filter(|p| p.env_id == env_id)
                .map(|p| ProjectRecord {
                    id: p.id.clone(),
                    title: p.title.clone(),
                    workspace_root: p.workspace_root.clone(),
                    archived: false,
                })
                .collect(),
        }
    }

    fn workflow_stale_warning(&self, env_id: &str, run_id: &str) -> Option<String> {
        let env_disconnected = self
            .sidebar_snapshot
            .environments
            .iter()
            .find(|e| e.id == env_id)
            .is_some_and(|e| !e.connected);
        if env_disconnected {
            return Some("Warning: Environment is currently disconnected (stale state).".into());
        }
        if !self.sidebar_snapshot.workflows.is_empty()
            && !self
                .sidebar_snapshot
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

fn present_signal_confirmation(
    lookup: PendingSignalLookup,
    lines: &[String],
    stale: Option<String>,
    modal: &mut WorkflowModal,
) {
    let Some((asked_at, choices)) = find_question_asked_at(lines, &lookup.run_id, &lookup.wait)
    else {
        modal.set_error(
            format!(
                "Open question `{}` for run `{}` was not found (may be stale or resolved).",
                sanitize_bounded_line(&lookup.wait, 128, None),
                sanitize_bounded_line(&lookup.run_id, 128, None),
            ),
            false,
            Some(WorkflowOperation::Questions(
                WorkflowQuestionsQuery::default(),
            )),
        );
        return;
    };
    if !choices.is_empty() && !choices.iter().any(|c| c == &lookup.choice) {
        modal.set_error(
            format!(
                "Choice `{}` is not listed in open choices ({}).",
                sanitize_bounded_line(&lookup.choice, 128, None),
                choices.join(" | ")
            ),
            false,
            Some(WorkflowOperation::Questions(
                WorkflowQuestionsQuery::default(),
            )),
        );
        return;
    }
    let signal_id = deterministic_signal_id(
        &lookup.env_id,
        &lookup.run_id,
        &lookup.wait,
        &asked_at,
        &lookup.choice,
    );
    let req = WorkflowSignalRequest {
        run_id: lookup.run_id.clone(),
        wait: lookup.wait.clone(),
        asked_at: asked_at.clone(),
        choice: lookup.choice.clone(),
        signal_id: signal_id.clone(),
    };
    if let Err(err) = req.validate() {
        modal.set_error(err.to_string(), false, None);
        return;
    }
    modal.set_confirm(
        WorkflowOperation::Signal(req),
        vec![
            format!("Run ID:    {}", lookup.run_id),
            format!("Wait:      {}", lookup.wait),
            format!("Asked at:  {asked_at}"),
            format!("Choice:    {}", lookup.choice),
            format!("Signal ID: {signal_id}"),
        ],
        "Sends this signal choice once to the waiting workflow question.",
        stale,
    );
}
