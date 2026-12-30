//! ADR-0010 send dispatch classification and ID-based reconciliation helpers.

use super::dispatch::refresh_shell_snapshot;
use super::{Core, OutboundTarget};
use crate::env::{EnvironmentError, correlate_sent_message, generate_client_message_id};
use crate::protocol::{
    CreateSideChatSpec, CreateThreadSpec, EnvironmentKind, HubEvent, HubResponse,
    SendDispatchResult,
};

pub(super) fn remote_read_only_guard(core: &Core, env_id: &str, operation: &str) -> Option<String> {
    core.environments
        .get(env_id)
        .is_some_and(|env| env.summary().kind == EnvironmentKind::Remote)
        .then(|| {
            format!(
                "Remote Environment `{env_id}` is read-only ({operation} is disabled until remote Phase 3 passes)."
            )
        })
}

pub(super) fn dispatch_add_project(
    core: &mut Core,
    env_id: &str,
    raw_path: &str,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    if let Some(reason) = remote_read_only_guard(core, env_id, "add_project") {
        return HubResponse::Error(reason);
    }
    if !core.environments.contains_key(env_id) {
        return HubResponse::Error("Unknown environment".into());
    }
    let path = match crate::files::resolve_project_directory(raw_path, None) {
        Ok(resolved) => resolved,
        Err(reason) => return HubResponse::Error(reason),
    };
    let project = match core
        .environments
        .get_mut(env_id)
        .expect("checked environment exists")
        .add_project(&path)
    {
        Ok(project) => project,
        Err(err) => {
            super::dispatch::sync_env_summary(core, env_id, outgoing);
            return HubResponse::Error(err.to_string());
        }
    };
    let shell = match core
        .environments
        .get_mut(env_id)
        .expect("checked environment exists")
        .fetch_shell()
    {
        Ok(shell) => shell,
        Err(err) => {
            super::dispatch::sync_env_summary(core, env_id, outgoing);
            return HubResponse::Error(format!(
                "Registered project `{}` ({}) in T3, but failed to refresh project list: {err}",
                project.title, project.workspace_root
            ));
        }
    };
    core.triage.update_shell(env_id, shell);
    let snapshot = core.triage.sidebar_snapshot();
    let present = snapshot.projects.iter().any(|p| {
        p.env_id == env_id
            && (p.id == project.id
                || crate::files::paths_refer_to_same_dir(
                    &p.workspace_root,
                    &project.workspace_root,
                ))
    });
    outgoing.push((
        OutboundTarget::AllSidebars,
        HubEvent::SidebarUpdated(snapshot),
    ));
    if !present {
        return HubResponse::Error(format!(
            "Project `{}` ({}) was not found in the refreshed project list.",
            project.title, project.workspace_root
        ));
    }
    HubResponse::Ok
}

pub(super) fn dispatch_create_thread(
    core: &mut Core,
    spec: CreateThreadSpec,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    let env_id = spec.env_id.clone();
    if let Some(reason) = remote_read_only_guard(core, &env_id, "create_thread") {
        return HubResponse::Error(reason);
    }
    let res = core
        .environments
        .get_mut(&env_id)
        .ok_or_else(|| EnvironmentError::Unavailable("Unknown environment".into()))
        .and_then(|e| e.create_thread(&spec));
    match res {
        Ok(id) => {
            refresh_shell_snapshot(core, &env_id, outgoing);
            HubResponse::CreatedThread {
                env_id,
                thread_id: id,
            }
        }
        Err(EnvironmentError::Unconfirmed(reason) | EnvironmentError::Transport(reason)) => {
            refresh_shell_snapshot(core, &env_id, outgoing);
            HubResponse::CreateUnconfirmed {
                env_id,
                target_thread_id: None,
                reason,
            }
        }
        Err(e) => HubResponse::Error(e.to_string()),
    }
}

pub(super) fn dispatch_create_side_chat(
    core: &mut Core,
    spec: CreateSideChatSpec,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    let env_id = spec.env_id.clone();
    if let Some(reason) = remote_read_only_guard(core, &env_id, "create_side_chat") {
        return HubResponse::Error(reason);
    }
    let fallback_target = spec.target_thread_id.clone();
    let res = core
        .environments
        .get_mut(&env_id)
        .ok_or_else(|| EnvironmentError::Unavailable("Unknown environment".into()))
        .and_then(|e| e.create_side_chat(&spec));
    match res {
        Ok(id) => {
            refresh_shell_snapshot(core, &env_id, outgoing);
            HubResponse::CreatedThread {
                env_id,
                thread_id: id,
            }
        }
        Err(EnvironmentError::SideChatPending {
            target_thread_id,
            reason,
        }) => {
            refresh_shell_snapshot(core, &env_id, outgoing);
            HubResponse::SideChatDeliveryFailed {
                env_id,
                target_thread_id,
                reason,
            }
        }
        Err(EnvironmentError::SideChatUnconfirmed {
            target_thread_id,
            reason,
        }) => {
            if let Some(cid) = spec
                .client_message_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some(env) = core.environments.get_mut(&env_id)
                && let Ok(snap) = env.fetch_thread(&target_thread_id)
                && correlate_sent_message(&snap, cid)
            {
                refresh_shell_snapshot(core, &env_id, outgoing);
                return HubResponse::CreatedThread {
                    env_id,
                    thread_id: target_thread_id,
                };
            }
            refresh_shell_snapshot(core, &env_id, outgoing);
            HubResponse::CreateUnconfirmed {
                env_id,
                target_thread_id: Some(target_thread_id),
                reason,
            }
        }
        Err(EnvironmentError::Unconfirmed(reason) | EnvironmentError::Transport(reason)) => {
            refresh_shell_snapshot(core, &env_id, outgoing);
            HubResponse::CreateUnconfirmed {
                env_id,
                target_thread_id: fallback_target,
                reason,
            }
        }
        Err(EnvironmentError::SideChatTargetMissing {
            target_thread_id,
            reason,
        }) => {
            refresh_shell_snapshot(core, &env_id, outgoing);
            HubResponse::SideChatTargetMissing {
                env_id,
                target_thread_id,
                reason,
            }
        }
        Err(e) => HubResponse::Error(e.to_string()),
    }
}

/// Dispatches a message (or queued follow-up) tagged with a stable `client_message_id`.
///
/// Classifies failures strictly per ADR-0010:
/// - `Unavailable` / `Auth` -> `PreWriteFailed` (no bytes reached T3; text remains editable)
/// - `Rejected` / `Unsupported` -> `Rejected` (authoritative refusal; no fallback)
/// - `Unconfirmed` / `Transport` -> `Unconfirmed` (write may have reached T3; ZERO automatic
///   retry, original text preserved separately for explicit user review)
pub(super) fn dispatch_send_message(
    core: &mut Core,
    env_id: String,
    thread_id: String,
    text: String,
    client_message_id: Option<String>,
) -> HubResponse {
    let message_id = client_message_id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(generate_client_message_id);
    if let Some(reason) = remote_read_only_guard(core, &env_id, "send_message") {
        return HubResponse::SendOutcome(SendDispatchResult::Rejected { reason });
    }
    let Some(env) = core.environments.get_mut(&env_id) else {
        return HubResponse::SendOutcome(SendDispatchResult::PreWriteFailed {
            reason: "Unknown environment".into(),
        });
    };
    match env.send_message_with_id(&thread_id, &text, &message_id) {
        Ok(res) => HubResponse::SendOutcome(SendDispatchResult::Accepted {
            thread_id: res.thread_id,
            run_id: res.run_id,
            client_message_id: message_id,
            queued: res.queued,
        }),
        Err(EnvironmentError::Unavailable(reason) | EnvironmentError::Auth(reason)) => {
            HubResponse::SendOutcome(SendDispatchResult::PreWriteFailed { reason })
        }
        Err(EnvironmentError::Rejected(reason) | EnvironmentError::Unsupported(reason)) => {
            HubResponse::SendOutcome(SendDispatchResult::Rejected { reason })
        }
        Err(err) => HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
            env_id,
            thread_id,
            client_message_id: message_id,
            text,
            reason: err.to_string(),
        }),
    }
}

/// Refreshes authoritative Thread state and checks ONLY stable `client_message_id` correlation.
///
/// Never infers receipt from matching prompt text alone (ADR-0010).
pub(super) fn reconcile_send(
    core: &mut Core,
    env_id: String,
    thread_id: String,
    client_message_id: String,
    text: String,
) -> HubResponse {
    if let Some(reason) = remote_read_only_guard(core, &env_id, "reconcile_send") {
        return HubResponse::SendOutcome(SendDispatchResult::Rejected { reason });
    }
    let Some(env) = core.environments.get_mut(&env_id) else {
        return HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
            env_id,
            thread_id,
            client_message_id,
            text,
            reason: "Unknown environment".into(),
        });
    };
    match env.fetch_thread(&thread_id) {
        Ok(snapshot) => {
            if correlate_sent_message(&snapshot, &client_message_id) {
                let queued = snapshot
                    .queued_messages
                    .iter()
                    .any(|q| q.id == client_message_id);
                HubResponse::SendOutcome(SendDispatchResult::Reconciled {
                    thread_id,
                    client_message_id,
                    queued,
                })
            } else {
                HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
                    env_id,
                    thread_id,
                    client_message_id,
                    text,
                    reason: "Message ID was not confirmed in the refreshed Thread snapshot. Retry manually if it did not arrive.".into(),
                })
            }
        }
        Err(err) => HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
            env_id,
            thread_id,
            client_message_id,
            text,
            reason: format!("Could not refresh Thread to reconcile send: {err}"),
        }),
    }
}
