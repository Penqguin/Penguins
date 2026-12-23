//! Thin Hub dispatch helpers for the Hub-owned local CLI adapter (ADR-0016).
//!
//! All subprocess work runs strictly off the Hub `Core` mutex inside [`crate::env::local_cli::LocalCliAdapter`].

use super::super::{Core, OutboundTarget};
use crate::env::local_cli::integration::{
    format_project_reconciliation, resolve_trusted_local_project_root,
};
use crate::env::local_cli::projects::reconcile_project_snapshot;
use crate::env::local_cli::{
    LocalCliAdapter, LocalCliError, LocalCliJobStatus, LocalCliOperation, LocalCliResult,
    PendingProjectReconcile,
};
use crate::protocol::{EnvironmentKind, HubEvent, HubResponse};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const MAX_RETAINED_DELIVERED_OWNERS: usize = 64;

struct JobOwner {
    client_id: u64,
    delivered: bool,
}

/// Tracks submitting client ownership of local CLI jobs across delivery with bounded eviction.
#[derive(Default)]
pub(in crate::hub) struct LocalCliJobOwners {
    owners: HashMap<u64, JobOwner>,
    delivered_order: VecDeque<u64>,
}

impl LocalCliJobOwners {
    fn insert(&mut self, job_id: u64, client_id: u64, adapter: &LocalCliAdapter) {
        self.owners.insert(
            job_id,
            JobOwner {
                client_id,
                delivered: false,
            },
        );
        self.prune(adapter);
    }

    fn is_owned_by(&self, job_id: u64, client_id: u64) -> bool {
        self.owners
            .get(&job_id)
            .is_some_and(|owner| owner.client_id == client_id)
    }

    fn mark_delivered(&mut self, job_id: u64, adapter: &LocalCliAdapter) -> Option<u64> {
        let client_id = {
            let owner = self.owners.get_mut(&job_id)?;
            if owner.delivered {
                return None;
            }
            owner.delivered = true;
            owner.client_id
        };
        self.delivered_order.push_back(job_id);
        self.prune(adapter);
        Some(client_id)
    }

    fn remove_client(&mut self, client_id: u64) {
        self.owners.retain(|_, owner| owner.client_id != client_id);
        self.delivered_order
            .retain(|job_id| self.owners.contains_key(job_id));
    }

    fn prune(&mut self, adapter: &LocalCliAdapter) {
        let mut kept = VecDeque::with_capacity(self.delivered_order.len());
        while let Some(job_id) = self.delivered_order.pop_front() {
            if adapter.is_job_retained(job_id) && self.owners.contains_key(&job_id) {
                kept.push_back(job_id);
            } else {
                self.owners.remove(&job_id);
            }
        }
        while kept.len() > MAX_RETAINED_DELIVERED_OWNERS {
            if let Some(old_id) = kept.pop_front() {
                self.owners.remove(&old_id);
            }
        }
        self.delivered_order = kept;
    }
}

pub(in crate::hub::server) fn remove_client(core: &mut Core, client_id: u64) {
    core.local_cli_clients.remove_client(client_id);
}

pub(super) fn submit_local_cli_job(
    client_id: u64,
    core: &mut Core,
    env_id: String,
    op: LocalCliOperation,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    let Some(env_kind) = resolve_env_kind(core, &env_id) else {
        return HubResponse::Error(format!("Unknown environment `{env_id}`."));
    };
    if let Err(err) = LocalCliAdapter::ensure_local_allowed(&env_id, env_kind) {
        return HubResponse::Error(err.to_string());
    }
    if let Err(err) = op.validate() {
        return HubResponse::Error(err.to_string());
    }

    let adapter = core.local_cli.clone();
    let submit_res = match op {
        LocalCliOperation::Project(project_op) => {
            let reservation = match adapter.reserve_project_dispatch(
                &env_id,
                env_kind,
                &project_op.target().project_id,
            ) {
                Ok(reservation) => reservation,
                Err(err) => return HubResponse::Error(err.to_string()),
            };
            let preflight = match core
                .environments
                .get_mut(&env_id)
                .expect("checked env exists")
                .fetch_shell()
            {
                Ok(shell) => shell,
                Err(err) => {
                    return HubResponse::Error(format!(
                        "Could not refresh project list before mutation: {err}"
                    ));
                }
            };
            core.triage.update_shell(&env_id, preflight.clone());
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            if let Err(err) = project_op.validate_against_snapshot(&env_id, env_kind, &preflight) {
                return HubResponse::Error(err.to_string());
            }
            reservation.dispatch(*project_op)
        }
        LocalCliOperation::Desktop {
            project_id: Some(pid),
            operation,
        } => {
            let shell = match core
                .environments
                .get_mut(&env_id)
                .expect("checked env exists")
                .fetch_shell()
            {
                Ok(shell) => shell,
                Err(err) => {
                    return HubResponse::Error(format!(
                        "Could not resolve registered local project `{pid}`: {err}"
                    ));
                }
            };
            let trusted_root = match resolve_trusted_local_project_root(
                &env_id,
                env_kind,
                &pid,
                &shell.projects,
            ) {
                Ok(root) => root,
                Err(err) => return HubResponse::Error(err.to_string()),
            };
            let cwd = trusted_root.path().to_path_buf();
            adapter.submit_with_cwd(
                &env_id,
                env_kind,
                LocalCliOperation::Desktop {
                    project_id: Some(pid),
                    operation,
                },
                Some(cwd),
            )
        }
        LocalCliOperation::Git(query) => {
            let pid = query.project_id().to_owned();
            let shell = match core
                .environments
                .get_mut(&env_id)
                .expect("checked env exists")
                .fetch_shell()
            {
                Ok(shell) => shell,
                Err(err) => {
                    return HubResponse::Error(format!(
                        "Could not resolve registered local project `{pid}`: {err}"
                    ));
                }
            };
            let trusted_root = match resolve_trusted_local_project_root(
                &env_id,
                env_kind,
                &pid,
                &shell.projects,
            ) {
                Ok(root) => root,
                Err(err) => return HubResponse::Error(err.to_string()),
            };
            adapter.submit_git_with_root(&env_id, env_kind, *query, trusted_root)
        }
        other => adapter.submit(&env_id, env_kind, other),
    };

    match submit_res {
        Ok(job_id) => {
            core.local_cli_clients.insert(job_id, client_id, &adapter);
            HubResponse::LocalCliJobSubmitted { job_id }
        }
        Err(err) => HubResponse::Error(err.to_string()),
    }
}

pub(super) fn poll_local_cli_job(
    client_id: u64,
    core: &mut Core,
    env_id: &str,
    job_id: u64,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    let Some(env_kind) = resolve_env_kind(core, env_id) else {
        return HubResponse::Error(format!("Unknown environment `{env_id}`."));
    };
    if let Err(err) = LocalCliAdapter::ensure_local_allowed(env_id, env_kind) {
        return HubResponse::Error(err.to_string());
    }
    if !core.local_cli_clients.is_owned_by(job_id, client_id) {
        return HubResponse::Error(format!(
            "Unknown local CLI job `{job_id}` for Environment `{env_id}`."
        ));
    }
    if let Some(pending) = core.local_cli.take_pending_project_reconcile(job_id) {
        reconcile_pending_project_job(core, pending, outgoing);
    }
    match core.local_cli.poll(env_id, env_kind, job_id) {
        Ok(status) => HubResponse::LocalCliJob(status),
        Err(err) => HubResponse::Error(err.to_string()),
    }
}

pub(super) fn get_capabilities(core: &Core, env_id: &str, refresh: bool) -> HubResponse {
    let Some(env_kind) = resolve_env_kind(core, env_id) else {
        return HubResponse::Error(format!("Unknown environment `{env_id}`."));
    };
    if env_kind == EnvironmentKind::Remote || env_id != "local" {
        return HubResponse::Capabilities(core.local_cli.cached_capabilities(env_id, env_kind));
    }
    if refresh {
        core.local_cli.invalidate_capabilities(env_id);
    }
    let caps = core.local_cli.cached_capabilities(env_id, env_kind);
    HubResponse::Capabilities(caps)
}

/// Reconciles accepted project mutations and routes finished job updates to their owning client.
pub(in crate::hub::server) fn flush_completed_local_cli_jobs(core: &Arc<Mutex<Core>>) {
    let Ok(mut core) = core.lock() else {
        return;
    };
    let mut outgoing = Vec::new();
    let pendings = core.local_cli.take_all_pending_project_reconciles();
    for pending in pendings {
        reconcile_pending_project_job(&mut core, pending, &mut outgoing);
    }
    let adapter = core.local_cli.clone();
    let updates = adapter.drain_completed();
    for update in updates {
        if let Some(client_id) = core
            .local_cli_clients
            .mark_delivered(update.job_id, &adapter)
        {
            outgoing.push((
                OutboundTarget::Client { client_id },
                HubEvent::LocalCliJobUpdated(update),
            ));
        }
    }
    if !outgoing.is_empty() {
        super::super::ipc::send_to_targets(&mut core, &outgoing);
    }
}

fn reconcile_pending_project_job(
    core: &mut Core,
    pending: PendingProjectReconcile,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) {
    let env_kind = resolve_env_kind(core, &pending.env_id).unwrap_or(EnvironmentKind::Remote);
    let status = match core
        .environments
        .get_mut(&pending.env_id)
        .ok_or_else(|| {
            crate::env::EnvironmentError::Unavailable(format!(
                "Unknown environment `{}`.",
                pending.env_id
            ))
        })
        .and_then(|env| env.fetch_shell_for_reconcile())
    {
        Ok(fresh) => {
            core.triage
                .update_shell(&pending.env_id, fresh.shell.clone());
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            match reconcile_project_snapshot(&pending.op, &pending.env_id, env_kind, &fresh) {
                Ok(rec) => LocalCliJobStatus::Completed {
                    result: LocalCliResult::Admin {
                        lines: format_project_reconciliation(&rec),
                    },
                },
                Err(error) => LocalCliJobStatus::Failed { error },
            }
        }
        Err(err) => LocalCliJobStatus::Failed {
            error: LocalCliError::Unconfirmed {
                reason: format!(
                    "Project mutation accepted, but fresh shell reconciliation failed (do not auto-retry): {err}"
                ),
            },
        },
    };
    core.local_cli
        .finish_reconciled_job(pending.job_id, pending.env_id, status);
}

fn resolve_env_kind(core: &Core, env_id: &str) -> Option<EnvironmentKind> {
    core.environments.get(env_id).map(|env| env.summary().kind)
}
