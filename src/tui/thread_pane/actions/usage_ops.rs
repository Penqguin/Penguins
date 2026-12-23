//! `/usage` modal lifecycle and unified async local CLI job update routing for [`ThreadPane`].

use super::super::ThreadPane;
use super::local_cli_jobs::{TrackedJob, TrackedJobKind};
use crate::env::local_cli::{
    LocalCliJobStatus, LocalCliJobUpdate, LocalCliOperation, LocalCliResult, UsageKind, UsageQuery,
    UsageReport,
};
use crate::protocol::{HubClient, HubRequest, HubResponse};
use crate::tui::modals::{Modal, UsageModal};
use std::time::Instant;

impl ThreadPane {
    pub(in crate::tui::thread_pane) fn handle_usage_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let query = match UsageQuery::parse_cli_args(argument) {
            Ok(query) => query,
            Err(err) => {
                self.set_toast(err);
                return Ok(());
            }
        };
        let env_id = self.env_id.clone();
        let caps = self
            .local_cli_jobs
            .resolve_capabilities(&env_id, client, Instant::now());

        let mut modal = UsageModal::new(
            env_id.clone(),
            query.kind,
            query.since.clone(),
            query.until.clone(),
            caps,
        );
        if env_id != "local" {
            modal.set_error(format!(
                "Usage reporting is local-only and disabled for Environment `{env_id}`."
            ));
            self.modal = Some(Modal::Usage(modal));
            return Ok(());
        }

        self.modal = Some(Modal::Usage(modal));
        self.submit_usage_request(query.kind, query.since, query.until, client);
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn submit_usage_request(
        &mut self,
        kind: UsageKind,
        since: Option<String>,
        until: Option<String>,
        client: &mut dyn HubClient,
    ) {
        self.detach_or_clear_active_job();
        let env_id = self.env_id.clone();
        if env_id != "local" {
            if let Some(Modal::Usage(modal)) = self.modal.as_mut() {
                modal.set_error(format!(
                    "Usage reporting is local-only and disabled for Environment `{env_id}`."
                ));
            }
            return;
        }
        let query = UsageQuery::new(kind, since, until);
        if let Err(err) = query.validate() {
            if let Some(Modal::Usage(modal)) = self.modal.as_mut() {
                modal.set_error(err.to_string());
            }
            return;
        }
        match client.request(HubRequest::SubmitLocalCliJob {
            env_id: env_id.clone(),
            op: LocalCliOperation::Usage(query),
        }) {
            Ok(HubResponse::LocalCliJobSubmitted { job_id }) => {
                self.local_cli_jobs
                    .track_active_usage(env_id, job_id, Instant::now());
                if let Some(Modal::Usage(modal)) = self.modal.as_mut() {
                    modal.set_loading(Some(job_id));
                }
            }
            Ok(HubResponse::Error(err)) => {
                if let Some(Modal::Usage(modal)) = self.modal.as_mut() {
                    modal.set_error(err);
                }
            }
            Ok(_) => {
                if let Some(Modal::Usage(modal)) = self.modal.as_mut() {
                    modal.set_error("Unexpected Hub response while requesting usage.");
                }
            }
            Err(err) => {
                if let Some(Modal::Usage(modal)) = self.modal.as_mut() {
                    modal.set_error(format!("Hub disconnected while requesting usage: {err}"));
                }
            }
        }
    }

    pub(in crate::tui::thread_pane) fn apply_local_cli_job_update(
        &mut self,
        update: LocalCliJobUpdate,
        client: &mut dyn HubClient,
    ) {
        self.apply_local_cli_job_update_with_tracked(update, None, client);
    }

    pub(in crate::tui::thread_pane) fn apply_local_cli_job_update_with_tracked(
        &mut self,
        update: LocalCliJobUpdate,
        polled_tracked: Option<TrackedJob>,
        client: &mut dyn HubClient,
    ) {
        // Capability probe jobs are tracked independently so they never clobber data jobs.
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
                if update.env_id == "local"
                    && let Some(sidebar) = self.left_sidebar_overlay.as_mut()
                {
                    sidebar.apply_local_workflow_caps(&caps);
                }
                match self.modal.as_mut() {
                    Some(Modal::Usage(m)) if m.env_id == update.env_id => m.set_capabilities(caps),
                    Some(Modal::ProjectOps(m)) if m.env_id == update.env_id => {
                        m.set_capabilities(caps)
                    }
                    Some(Modal::Workflow(m)) if m.env_id == update.env_id => {
                        m.set_capabilities(caps)
                    }
                    Some(Modal::DesktopTools(m)) if m.env_id == update.env_id => {
                        m.set_capabilities(caps)
                    }
                    _ => {}
                }
            }
            return;
        }

        // Detached mutating jobs report outcomes without touching modals or stealing focus.
        let detached = match polled_tracked.as_ref() {
            Some(t) if t.detached => polled_tracked.clone(),
            Some(_) => None,
            None => self
                .local_cli_jobs
                .finish_detached_if_matches(&update.env_id, update.job_id),
        };
        if let Some(tracked) = detached {
            self.apply_detached_job_update(update, tracked, client);
            return;
        }

        // Route admin results/errors cleanly for L3/L4/L5 modals.
        if !matches!(self.modal.as_ref(), Some(Modal::Usage(_))) {
            let tracked = polled_tracked.or_else(|| {
                self.local_cli_jobs
                    .finish_active_if_matches(&update.env_id, update.job_id)
            });
            self.apply_parity_admin_result(update, tracked, client);
            return;
        }

        let Some(Modal::Usage(modal)) = self.modal.as_mut() else {
            return;
        };
        if modal.env_id != update.env_id {
            return;
        }
        // Sol finding fix: require exact `Some(job_id)` match for both results and errors.
        if modal.active_job_id() != Some(update.job_id) {
            return;
        }
        if polled_tracked.is_none() {
            self.local_cli_jobs
                .finish_active_if_matches(&update.env_id, update.job_id);
        }
        match update.status {
            LocalCliJobStatus::Completed {
                result: LocalCliResult::Usage(report),
            } => {
                let kind = match &report {
                    UsageReport::Limits(_) => UsageKind::Limits,
                    UsageReport::Tokens(_) => UsageKind::Tokens,
                    UsageReport::Cost(_) => UsageKind::Cost,
                };
                modal.set_report_for_job(update.job_id, kind, report);
            }
            LocalCliJobStatus::Failed { error } => {
                modal.set_error_for_job(update.job_id, error.to_string());
            }
            LocalCliJobStatus::Pending
            | LocalCliJobStatus::Running
            | LocalCliJobStatus::Completed { .. } => {}
        }
    }
}
