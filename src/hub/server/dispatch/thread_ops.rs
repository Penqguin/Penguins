use super::super::navigation::prepare_thread_window;
use super::super::reliability::remote_read_only_guard;
use super::super::{Core, OutboundTarget};
use super::{mutate, refresh_shell_snapshot, with_env};
use crate::protocol::*;
use crate::tmux::layout::TmuxLayout;
use crate::tmux::shell::{
    is_clean_worktree, list_active_shell_jobs, remove_clean_local_worktree,
    spawn_companion_in_window,
};
use std::path::{Path, PathBuf};

pub(super) fn open_companion_shell(
    core: &mut Core,
    env_id: &str,
    thread_id: &str,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    let summary = match core.environments.get(env_id) {
        Some(env) => env.summary(),
        None => return HubResponse::Error("Unknown environment".into()),
    };
    if summary.kind == EnvironmentKind::Remote {
        let suffix = if summary
            .ssh_host
            .as_deref()
            .is_none_or(|h| h.trim().is_empty())
        {
            " (companion shell is disabled until remote Phase 3 passes and requires `ssh_host` in config.toml)."
        } else {
            " (companion shell is disabled until remote Phase 3 passes)."
        };
        return HubResponse::Error(format!(
            "Remote Environment `{env_id}` is read-only{suffix}"
        ));
    }
    if let Err(error) = prepare_thread_window(core, env_id, thread_id) {
        return HubResponse::Error(error);
    }
    outgoing.push((
        OutboundTarget::AllSidebars,
        HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
    ));
    let thread = match with_env(core, env_id, |e| e.fetch_thread(thread_id)) {
        Ok(thread) => thread,
        Err(error) => return HubResponse::Error(error),
    };
    let dir = PathBuf::from(
        thread
            .meta
            .worktree_path
            .as_deref()
            .unwrap_or(&thread.project_root),
    );
    match core.tmux.as_deref() {
        Some(runner) => {
            let layout = TmuxLayout::new(runner, core.session.clone());
            let target = layout
                .thread_window_id(thread_id)
                .ok_or_else(|| format!("Could not resolve thread window for `{thread_id}`."));
            match target.and_then(|win| {
                spawn_companion_in_window(runner, &win, summary.ssh_host.as_deref(), &dir)
            }) {
                Ok(()) => HubResponse::Ok,
                Err(error) => HubResponse::Error(error),
            }
        }
        None => HubResponse::Error("No tmux runner is configured for this Hub.".into()),
    }
}

pub(super) fn archive_or_delete_thread(
    client_id: u64,
    core: &mut Core,
    env_id: &str,
    thread_id: &str,
    delete: bool,
    remove_clean_worktree: bool,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    let op = if delete {
        "delete_thread"
    } else {
        "archive_thread"
    };
    if let Some(reason) = remote_read_only_guard(core, env_id, op) {
        return HubResponse::Error(reason);
    }
    let env_kind = core.environments.get(env_id).map(|e| e.summary().kind);
    let inspected_jobs =
        core.inspected_shell_jobs
            .remove(&(client_id, env_id.to_owned(), thread_id.to_owned()));
    let mut pre_rpc_jobs: Option<Vec<String>> = None;
    if let Some(runner) = core.tmux.as_deref() {
        let current_jobs = match list_active_shell_jobs(runner, &core.session, thread_id) {
            Ok(jobs) => jobs,
            Err(err) => {
                return HubResponse::Error(format!(
                    "Could not inspect Companion shell jobs before closing thread window: {err}"
                ));
            }
        };
        if !current_jobs.is_empty() && inspected_jobs.as_ref() != Some(&current_jobs) {
            return HubResponse::Error(format!(
                "Active Companion shell jobs changed ({}); reopen archive/delete to confirm.",
                current_jobs.join(", ")
            ));
        }
        pre_rpc_jobs = Some(current_jobs);
    }
    let worktree_to_remove = if remove_clean_worktree {
        let fetched = with_env(core, env_id, |e| e.fetch_thread(thread_id));
        match fetched {
            Ok(thread) => match thread.meta.worktree_path {
                Some(path) if path != thread.project_root => {
                    if env_kind == Some(EnvironmentKind::Local) {
                        match is_clean_worktree(Path::new(&path)) {
                            Ok(true) => Some(PathBuf::from(path)),
                            Ok(false) => {
                                return HubResponse::Error(format!(
                                    "Refusing to remove dirty worktree `{path}`. Commit or discard changes first."
                                ));
                            }
                            Err(err) => {
                                return HubResponse::Error(format!(
                                    "Could not verify worktree cleanliness for `{path}`: {err}"
                                ));
                            }
                        }
                    } else {
                        return HubResponse::Error(
                            "Clean worktree removal is only supported for local Environments."
                                .into(),
                        );
                    }
                }
                _ => None,
            },
            Err(err) => return HubResponse::Error(err),
        }
    } else {
        None
    };

    let response = if delete {
        mutate(core, env_id, "delete_thread", |e| {
            e.delete_thread(thread_id, false)
        })
    } else {
        mutate(core, env_id, "archive_thread", |e| {
            e.archive_thread(thread_id)
        })
    };

    if matches!(response, HubResponse::Ok) {
        let mut window_kept_error: Option<String> = None;
        if let Some(runner) = core.tmux.as_deref() {
            match list_active_shell_jobs(runner, &core.session, thread_id) {
                Ok(post_jobs)
                    if !post_jobs.is_empty()
                        && (inspected_jobs.as_ref() != Some(&post_jobs)
                            || pre_rpc_jobs.as_ref() != Some(&post_jobs)) =>
                {
                    window_kept_error = Some(format!(
                        "Thread updated, but kept window open and skipped worktree removal because Companion shell jobs changed ({}).",
                        post_jobs.join(", ")
                    ));
                }
                Err(err) => {
                    window_kept_error = Some(format!(
                        "Thread updated, but kept window open and skipped worktree removal because Companion shell inspection failed: {err}"
                    ));
                }
                Ok(_) => {
                    let layout = TmuxLayout::new(runner, core.session.clone());
                    if let Err(err) = layout.close_thread_window(thread_id) {
                        window_kept_error = Some(format!(
                            "Thread updated, but could not close thread window (skipped worktree removal): {err}"
                        ));
                    } else {
                        core.triage.set_open_window(thread_id, false);
                    }
                }
            }
        } else {
            core.triage.set_open_window(thread_id, false);
        }
        if let Some(err) = window_kept_error {
            refresh_shell_snapshot(core, env_id, outgoing);
            return HubResponse::Error(err);
        }
        if let Some(path) = worktree_to_remove
            && let Err(err) = remove_clean_local_worktree(&path)
        {
            refresh_shell_snapshot(core, env_id, outgoing);
            return HubResponse::Error(format!(
                "Thread updated, but could not remove clean worktree `{}`: {err}",
                path.display()
            ));
        }
        refresh_shell_snapshot(core, env_id, outgoing);
    }
    response
}
