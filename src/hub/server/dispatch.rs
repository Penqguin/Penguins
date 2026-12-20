use super::ipc::{
    overlay_triage_attention, register_subscriber, release_unwatched_threads, send_to_targets,
};
use super::navigation::{
    bind_client_window, focus_last_chat, focus_left_sidebar, prepare_thread_window,
    record_pane_focus, resolve_client_window, route_switch_target, split_thread_in_tmux,
    target_chat_pane, toggle_window_sidebar, window_sidebar_state,
};
use super::reliability::{
    dispatch_create_side_chat, dispatch_create_thread, dispatch_send_message, reconcile_send,
    remote_read_only_guard,
};
use super::{Core, OutboundTarget, SubscriberRole};
use crate::env::{Environment, EnvironmentError};
use crate::protocol::*;
use crate::requests::RequestState;
use crate::tmux::layout::TmuxLayout;
use crate::tmux::shell::{
    is_clean_worktree, list_active_shell_jobs, remove_clean_local_worktree,
    spawn_companion_in_window,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, atomic::Ordering, mpsc::SyncSender};

pub(super) fn handle_request(
    client_id: u64,
    core: &Arc<Mutex<Core>>,
    request: HubRequest,
    tx: &SyncSender<HubWireMessage>,
) -> HubResponse {
    let Ok(mut core) = core.lock() else {
        return HubResponse::Error("Hub state is unavailable".into());
    };
    let mut outgoing: Vec<(OutboundTarget, HubEvent)> = Vec::new();
    let response = match request {
        HubRequest::Ping => HubResponse::Pong,
        HubRequest::SubscribeSidebar => {
            register_subscriber(&mut core, client_id, SubscriberRole::Sidebar, tx);
            HubResponse::Sidebar(core.triage.sidebar_snapshot())
        }
        HubRequest::SubscribeThread {
            pane_id,
            env_id,
            thread_id,
            project_id: _,
        } => {
            let is_browse = crate::hub::is_browse_pane(&pane_id);
            let mut subscribed_upstream = false;
            let result = if let Some(ref id) = thread_id {
                match core.environments.get_mut(&env_id) {
                    None => Err(EnvironmentError::Unavailable("Unknown environment".into())),
                    Some(env) => env.subscribe_thread(id).and_then(|()| {
                        subscribed_upstream = true;
                        env.fetch_thread(id)
                    }),
                }
                .map(|mut snap| {
                    overlay_triage_attention(&core.triage, &mut snap);
                    Some(snap)
                })
            } else {
                Ok(None)
            };
            match result {
                Ok(thread) => {
                    register_subscriber(
                        &mut core,
                        client_id,
                        SubscriberRole::ThreadPane {
                            pane_id,
                            is_browse,
                            env_id,
                            thread_id,
                            side_env_id: None,
                            side_thread_id: None,
                        },
                        tx,
                    );
                    HubResponse::Thread(thread)
                }
                Err(e) => {
                    sync_env_summary(&mut core, &env_id, &mut outgoing);
                    if is_browse && !core.subscribers.iter().any(|s| s.id == client_id) {
                        register_subscriber(
                            &mut core,
                            client_id,
                            SubscriberRole::ThreadPane {
                                pane_id,
                                is_browse: true,
                                env_id: env_id.clone(),
                                thread_id: None,
                                side_env_id: None,
                                side_thread_id: None,
                            },
                            tx,
                        );
                    }
                    if subscribed_upstream && let Some(id) = thread_id {
                        release_unwatched_threads(&mut core, vec![(env_id, id)]);
                    }
                    HubResponse::Error(e.to_string())
                }
            }
        }
        HubRequest::SubscribeSideChat {
            pane_id,
            env_id,
            thread_id,
        } => {
            let mut old_side: Option<(String, String)> = None;
            let mut subscribed_upstream = false;
            let result = if let Some(ref id) = thread_id {
                match core.environments.get_mut(&env_id) {
                    None => Err(EnvironmentError::Unavailable("Unknown environment".into())),
                    Some(env) => env.subscribe_thread(id).and_then(|()| {
                        subscribed_upstream = true;
                        env.fetch_thread(id)
                    }),
                }
                .map(|mut snap| {
                    overlay_triage_attention(&core.triage, &mut snap);
                    Some(snap)
                })
            } else {
                Ok(None)
            };
            match result {
                Ok(thread) => {
                    if let Some(sub) = core.subscribers.iter_mut().find(|s| s.id == client_id)
                        && let SubscriberRole::ThreadPane {
                            env_id: sub_env,
                            side_env_id,
                            side_thread_id,
                            ..
                        } = &mut sub.role
                    {
                        let prev_env = std::mem::replace(
                            side_env_id,
                            thread_id.as_ref().map(|_| env_id.clone()),
                        );
                        let prev = std::mem::replace(side_thread_id, thread_id.clone());
                        if let Some(prev_id) = prev
                            && !prev_id.is_empty()
                            && (thread_id.as_deref() != Some(prev_id.as_str())
                                || prev_env.as_deref().unwrap_or(sub_env.as_str()) != env_id)
                        {
                            old_side = Some((prev_env.unwrap_or_else(|| sub_env.clone()), prev_id));
                        }
                    } else if let Some(ref id) = thread_id {
                        register_subscriber(
                            &mut core,
                            client_id,
                            SubscriberRole::ThreadPane {
                                pane_id,
                                is_browse: false,
                                env_id: env_id.clone(),
                                thread_id: None,
                                side_env_id: Some(env_id),
                                side_thread_id: Some(id.clone()),
                            },
                            tx,
                        );
                    }
                    if let Some(pair) = old_side {
                        release_unwatched_threads(&mut core, vec![pair]);
                    }
                    HubResponse::Thread(thread)
                }
                Err(e) => {
                    sync_env_summary(&mut core, &env_id, &mut outgoing);
                    if subscribed_upstream && let Some(id) = thread_id {
                        release_unwatched_threads(&mut core, vec![(env_id, id)]);
                    }
                    HubResponse::Error(e.to_string())
                }
            }
        }
        HubRequest::NotifyPaneFocus { pane_id, window_id } => {
            record_pane_focus(&mut core, client_id, &pane_id, window_id.as_deref());
            HubResponse::Ok
        }
        HubRequest::BindClientWindow {
            window_id,
            tmux_pane_id,
        } => {
            bind_client_window(&mut core, client_id, window_id, tmux_pane_id);
            HubResponse::Ok
        }
        HubRequest::ToggleSidebar { window_id, mode } => {
            toggle_window_sidebar(&mut core, client_id, window_id.as_deref(), mode)
        }
        HubRequest::WindowSidebarState { window_id } => {
            window_sidebar_state(&core, client_id, window_id.as_deref())
        }
        HubRequest::GetSidebarSnapshot => HubResponse::Sidebar(core.triage.sidebar_snapshot()),
        HubRequest::ListModels { env_id } => with_env(&mut core, &env_id, |e| e.list_models())
            .map(HubResponse::Models)
            .unwrap_or_else(|err| {
                sync_env_summary(&mut core, &env_id, &mut outgoing);
                HubResponse::Error(err)
            }),
        HubRequest::ListBranches { env_id, project_id } => {
            with_env(&mut core, &env_id, |e| e.list_branches(&project_id))
                .map(HubResponse::Branches)
                .unwrap_or_else(|err| {
                    sync_env_summary(&mut core, &env_id, &mut outgoing);
                    HubResponse::Error(err)
                })
        }
        HubRequest::ListProjects { env_id } => {
            let result = with_env(&mut core, &env_id, |e| e.fetch_shell());
            result
                .map(|s| {
                    core.triage.update_shell(&env_id, s);
                    HubResponse::Projects(
                        core.triage
                            .sidebar_snapshot()
                            .projects
                            .into_iter()
                            .filter(|p| p.env_id == env_id)
                            .collect(),
                    )
                })
                .unwrap_or_else(|err| {
                    sync_env_summary(&mut core, &env_id, &mut outgoing);
                    HubResponse::Error(err)
                })
        }
        HubRequest::CheckShellJobs { env_id, thread_id } => {
            match core.environments.get(&env_id).map(|e| e.summary().kind) {
                Some(EnvironmentKind::Remote) => HubResponse::Error(format!(
                    "Remote Environment `{env_id}` is read-only (check_shell_jobs is disabled until remote Phase 3 passes)."
                )),
                None if env_id != "local" => {
                    HubResponse::Error(format!("Unknown environment `{env_id}`."))
                }
                Some(EnvironmentKind::Local) | None => match core.tmux.as_deref() {
                    Some(runner) => match list_active_shell_jobs(runner, &core.session, &thread_id)
                    {
                        Ok(jobs) => {
                            core.inspected_shell_jobs
                                .insert((client_id, env_id, thread_id), jobs.clone());
                            HubResponse::ShellJobs(jobs)
                        }
                        Err(err) => HubResponse::Error(err),
                    },
                    None => HubResponse::ShellJobs(Vec::new()),
                },
            }
        }
        HubRequest::FocusProject { env_id, project_id } => {
            // Ordinary focus updates only the targeted chat pane in the active window (ADR-0009).
            let win = resolve_client_window(&core, client_id, None);
            let target_thread = core.triage.primary_thread_for_project(&env_id, &project_id);
            if let Some(ref tid) = target_thread {
                core.triage.set_focused_thread(Some(tid.clone()));
            }
            route_switch_target(
                &core,
                win.as_deref(),
                env_id,
                target_thread,
                Some(project_id),
                None,
                false,
                &mut outgoing,
            );
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            HubResponse::Ok
        }
        HubRequest::ReconcileSend {
            env_id,
            thread_id,
            client_message_id,
            text,
        } => reconcile_send(&mut core, env_id, thread_id, client_message_id, text),
        HubRequest::Shutdown => {
            core.stopping.store(true, Ordering::Relaxed);
            HubResponse::Ok
        }
        HubRequest::ThreadCommand(command) => {
            handle_command(client_id, &mut core, command, &mut outgoing)
        }
        HubRequest::SidebarAction(action) => {
            handle_action(client_id, &mut core, action, &mut outgoing)
        }
    };
    send_to_targets(&mut core, &outgoing);
    response
}

pub(super) fn sync_env_summary(
    core: &mut Core,
    env_id: &str,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) {
    let Some(summary) = core.environments.get(env_id).map(|e| e.summary()) else {
        return;
    };
    let changed = core
        .triage
        .sidebar_snapshot()
        .environments
        .into_iter()
        .find(|existing| existing.id == summary.id)
        .is_none_or(|existing| existing != summary);
    if changed {
        core.triage.set_environment(summary);
        outgoing.push((
            OutboundTarget::AllSidebars,
            HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
        ));
    }
}

fn with_env<T>(
    core: &mut Core,
    id: &str,
    op: impl FnOnce(&mut dyn Environment) -> Result<T, EnvironmentError>,
) -> Result<T, String> {
    core.environments
        .get_mut(id)
        .ok_or_else(|| "Unknown environment".to_owned())
        .and_then(|env| op(env.as_mut()).map_err(|e| e.to_string()))
}

pub(super) fn refresh_shell_snapshot(
    core: &mut Core,
    env_id: &str,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) {
    if let Ok(shell) = with_env(core, env_id, |e| e.fetch_shell()) {
        core.triage.update_shell(env_id, shell);
        outgoing.push((
            OutboundTarget::AllSidebars,
            HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
        ));
    }
}

fn handle_action(
    client_id: u64,
    core: &mut Core,
    action: SidebarAction,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    match action {
        SidebarAction::NextBlocked { current_thread_id } => {
            let win = resolve_client_window(core, client_id, None);
            match core.triage.next_blocked(current_thread_id.as_deref()) {
                Some(next) => {
                    core.triage.set_focused_thread(Some(next.thread_id.clone()));
                    route_switch_target(
                        core,
                        win.as_deref(),
                        next.env_id.clone(),
                        Some(next.thread_id.clone()),
                        None,
                        None,
                        false,
                        outgoing,
                    );
                    outgoing.push((
                        OutboundTarget::AllSidebars,
                        HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                    ));
                    HubResponse::NextBlockedResult {
                        env_id: next.env_id,
                        thread_id: next.thread_id,
                        expand_ancestors: next.expand_ancestors,
                    }
                }
                None => HubResponse::NoBlockedThreads,
            }
        }
        SidebarAction::Open { env_id, thread_id } => {
            // ADR-0009: keep navigation local to the focused/last-focused chat pane.
            let win = resolve_client_window(core, client_id, None);
            if core.tmux.is_some() && target_chat_pane(core, win.as_deref()).is_none() {
                let Some(window) = win.as_deref() else {
                    return HubResponse::Error("Cannot resolve chat window".into());
                };
                if let Err(err) = super::navigation::recover_chat(core, window, &env_id, &thread_id)
                {
                    sync_env_summary(core, &env_id, outgoing);
                    return HubResponse::Error(err);
                }
                return HubResponse::Ok;
            }
            core.triage.set_focused_thread(Some(thread_id.clone()));
            let _ = focus_last_chat(core, win.as_deref());
            route_switch_target(
                core,
                win.as_deref(),
                env_id,
                Some(thread_id),
                None,
                None,
                false,
                outgoing,
            );
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            HubResponse::Ok
        }
        SidebarAction::OpenWithSideChat {
            env_id,
            parent_thread_id,
            side_chat_id,
        } => {
            let win = resolve_client_window(core, client_id, None);
            core.triage
                .set_focused_thread(Some(parent_thread_id.clone()));
            let _ = focus_last_chat(core, win.as_deref());
            route_switch_target(
                core,
                win.as_deref(),
                env_id,
                Some(parent_thread_id),
                None,
                Some(side_chat_id),
                false,
                outgoing,
            );
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            HubResponse::Ok
        }
        SidebarAction::Peek { env_id, thread_id } => {
            let win = resolve_client_window(core, client_id, None);
            route_switch_target(
                core,
                win.as_deref(),
                env_id,
                Some(thread_id),
                None,
                None,
                false,
                outgoing,
            );
            HubResponse::Ok
        }
        SidebarAction::ToggleSidebar { window_id, mode } => {
            toggle_window_sidebar(core, client_id, window_id.as_deref(), mode)
        }
        SidebarAction::FocusLastChatPane { window_id } => {
            let win = resolve_client_window(core, client_id, window_id.as_deref());
            focus_last_chat(core, win.as_deref())
        }
        SidebarAction::FocusSidebar { window_id } => {
            let win = resolve_client_window(core, client_id, window_id.as_deref());
            focus_left_sidebar(core, win.as_deref())
        }
        SidebarAction::OpenTree
        | SidebarAction::OpenThreads
        | SidebarAction::ToggleSideChat
        | SidebarAction::NewSideChat => {
            let win = resolve_client_window(core, client_id, None);
            let _ = focus_last_chat(core, win.as_deref());
            let event = match action {
                SidebarAction::OpenTree => HubEvent::OpenTreeOverlay,
                SidebarAction::OpenThreads => HubEvent::OpenThreadsOverlay,
                SidebarAction::ToggleSideChat => HubEvent::ToggleSideChat,
                _ => HubEvent::NewSideChat,
            };
            if let Some(target) = target_chat_pane(core, win.as_deref()) {
                outgoing.push((target, event));
            }
            HubResponse::Ok
        }
        SidebarAction::Split {
            env_id,
            thread_id,
            vertical,
        } => match split_thread_in_tmux(core, &env_id, &thread_id, vertical) {
            Ok(()) => {
                core.triage.set_focused_thread(Some(thread_id));
                outgoing.push((
                    OutboundTarget::AllSidebars,
                    HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                ));
                HubResponse::Ok
            }
            Err(error) => {
                sync_env_summary(core, &env_id, outgoing);
                HubResponse::Error(error)
            }
        },
        SidebarAction::OpenWindow { env_id, thread_id } => {
            match prepare_thread_window(core, &env_id, &thread_id) {
                Ok(()) => {
                    core.triage.set_focused_thread(Some(thread_id));
                    outgoing.push((
                        OutboundTarget::AllSidebars,
                        HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                    ));
                    HubResponse::Ok
                }
                Err(error) => {
                    sync_env_summary(core, &env_id, outgoing);
                    HubResponse::Error(error)
                }
            }
        }
        SidebarAction::OpenShell { env_id, thread_id } => {
            open_companion_shell(core, &env_id, &thread_id, outgoing)
        }
        SidebarAction::NewThread { env_id, project_id } => {
            let win = resolve_client_window(core, client_id, None);
            let _ = focus_last_chat(core, win.as_deref());
            route_switch_target(
                core,
                win.as_deref(),
                env_id,
                None,
                Some(project_id),
                None,
                false,
                outgoing,
            );
            HubResponse::Ok
        }
        SidebarAction::RenameThread {
            env_id,
            thread_id,
            title,
        } => {
            let response = mutate(core, &env_id, "rename_thread", |e| {
                e.rename_thread(&thread_id, &title)
            });
            if matches!(response, HubResponse::Ok) {
                refresh_shell_snapshot(core, &env_id, outgoing);
            }
            response
        }
        SidebarAction::ArchiveThread {
            env_id,
            thread_id,
            remove_clean_worktree,
        } => archive_or_delete_thread(
            client_id,
            core,
            &env_id,
            &thread_id,
            false,
            remove_clean_worktree,
            outgoing,
        ),
        SidebarAction::DeleteThread {
            env_id,
            thread_id,
            remove_clean_worktree,
        } => archive_or_delete_thread(
            client_id,
            core,
            &env_id,
            &thread_id,
            true,
            remove_clean_worktree,
            outgoing,
        ),
    }
}

fn open_companion_shell(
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

fn archive_or_delete_thread(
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

fn handle_command(
    client_id: u64,
    core: &mut Core,
    command: ThreadCommand,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    match command {
        ThreadCommand::CreateThread(spec) => dispatch_create_thread(core, spec, outgoing),
        ThreadCommand::CreateSideChat(spec) => dispatch_create_side_chat(core, spec, outgoing),
        ThreadCommand::SendMessage {
            env_id,
            thread_id,
            text,
            client_message_id,
        } => dispatch_send_message(core, env_id, thread_id, text, client_message_id),
        ThreadCommand::InterruptTurn {
            env_id,
            thread_id,
            run_id,
            hold_queue,
        } => mutate(core, &env_id, "interrupt_turn", |e| {
            e.interrupt_turn(&thread_id, &run_id, hold_queue)
        }),
        ThreadCommand::RespondRequest {
            env_id,
            thread_id,
            request_id,
            response,
        } => {
            if let Some(reason) = remote_read_only_guard(core, &env_id, "respond_request") {
                return HubResponse::RequestOutcome(RequestDispatchResult::Rejected { reason });
            }
            let check = with_env(core, &env_id, |e| e.pending_requests_snapshot(&thread_id));
            match check {
                Err(e) => {
                    HubResponse::RequestOutcome(RequestDispatchResult::CheckFailed { reason: e })
                }
                Ok(snapshot) => match snapshot.state(&request_id) {
                    RequestState::Resolved => {
                        core.triage
                            .mark_request_resolved(&env_id, &thread_id, &request_id);
                        outgoing.push((
                            OutboundTarget::AllSidebars,
                            HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                        ));
                        HubResponse::RequestOutcome(RequestDispatchResult::AlreadyResolved)
                    }
                    RequestState::Unavailable => {
                        HubResponse::RequestOutcome(RequestDispatchResult::CheckFailed {
                            reason: "The request cannot currently accept a response.".into(),
                        })
                    }
                    RequestState::Ready => {
                        let dispatch_res = core
                            .environments
                            .get_mut(&env_id)
                            .ok_or_else(|| {
                                EnvironmentError::Unavailable("Unknown environment".into())
                            })
                            .and_then(|e| e.respond_request(&thread_id, &request_id, response));
                        match dispatch_res {
                            Ok(()) => {
                                core.triage
                                    .mark_request_resolved(&env_id, &thread_id, &request_id);
                                outgoing.push((
                                    OutboundTarget::AllSidebars,
                                    HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                                ));
                                HubResponse::RequestOutcome(RequestDispatchResult::Accepted)
                            }
                            Err(
                                EnvironmentError::Unconfirmed(reason)
                                | EnvironmentError::Transport(reason),
                            ) => HubResponse::RequestOutcome(RequestDispatchResult::Unconfirmed {
                                reason,
                            }),
                            Err(err) => {
                                HubResponse::RequestOutcome(RequestDispatchResult::Rejected {
                                    reason: err.to_string(),
                                })
                            }
                        }
                    }
                },
            }
        }
        ThreadCommand::SetModel {
            env_id,
            thread_id,
            model,
        } => mutate(core, &env_id, "set_model", |e| {
            e.set_model(&thread_id, &model)
        }),
        ThreadCommand::SetRuntimeMode {
            env_id,
            thread_id,
            mode,
        } => mutate(core, &env_id, "set_runtime_mode", |e| {
            e.set_runtime_mode(&thread_id, mode)
        }),
        ThreadCommand::SetInteractionMode {
            env_id,
            thread_id,
            mode,
        } => mutate(core, &env_id, "set_interaction_mode", |e| {
            e.set_interaction_mode(&thread_id, mode)
        }),
        ThreadCommand::EditQueued {
            env_id,
            thread_id,
            message_id,
            text,
        } => mutate(core, &env_id, "edit_queued_message", |e| {
            e.edit_queued_message(&thread_id, &message_id, &text)
        }),
        ThreadCommand::CancelQueued {
            env_id,
            thread_id,
            message_id,
        } => mutate(core, &env_id, "cancel_queued_message", |e| {
            e.cancel_queued_message(&thread_id, &message_id)
        }),
        ThreadCommand::ResumeQueue { env_id, thread_id } => {
            mutate(core, &env_id, "resume_held_queue", |e| {
                e.resume_held_queue(&thread_id)
            })
        }
        ThreadCommand::DeferRequest {
            env_id,
            thread_id,
            request_id,
        } => {
            core.triage.defer_request(&env_id, &thread_id, &request_id);
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            HubResponse::Ok
        }
        ThreadCommand::ReportFocusAtBottom { env_id, thread_id } => {
            core.triage.report_focus_at_bottom(&env_id, &thread_id);
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            HubResponse::Ok
        }
        ThreadCommand::RenameThread {
            env_id,
            thread_id,
            title,
        } => {
            let response = mutate(core, &env_id, "rename_thread", |e| {
                e.rename_thread(&thread_id, &title)
            });
            if matches!(response, HubResponse::Ok) {
                refresh_shell_snapshot(core, &env_id, outgoing);
            }
            response
        }
        ThreadCommand::ArchiveThread {
            env_id,
            thread_id,
            remove_clean_worktree,
        } => archive_or_delete_thread(
            client_id,
            core,
            &env_id,
            &thread_id,
            false,
            remove_clean_worktree,
            outgoing,
        ),
        ThreadCommand::DeleteThread {
            env_id,
            thread_id,
            remove_clean_worktree,
        } => archive_or_delete_thread(
            client_id,
            core,
            &env_id,
            &thread_id,
            true,
            remove_clean_worktree,
            outgoing,
        ),
        ThreadCommand::AddProject { env_id, path } => {
            if let Some(reason) = remote_read_only_guard(core, &env_id, "add_project") {
                return HubResponse::Error(reason);
            }
            match with_env(core, &env_id, |e| e.add_project(&path)) {
                Ok(_) => {
                    refresh_shell_snapshot(core, &env_id, outgoing);
                    HubResponse::Ok
                }
                Err(e) => HubResponse::Error(e),
            }
        }
        ThreadCommand::OpenCompanionShell { env_id, thread_id } => {
            open_companion_shell(core, &env_id, &thread_id, outgoing)
        }
        ThreadCommand::OpenActivitySplit { env_id, thread_id } => {
            match split_thread_in_tmux(core, &env_id, &thread_id, true) {
                Ok(()) => {
                    outgoing.push((
                        OutboundTarget::AllSidebars,
                        HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                    ));
                    HubResponse::Ok
                }
                Err(error) => {
                    sync_env_summary(core, &env_id, outgoing);
                    HubResponse::Error(error)
                }
            }
        }
    }
}

fn mutate(
    core: &mut Core,
    env_id: &str,
    operation_name: &str,
    operation: impl FnOnce(&mut dyn Environment) -> Result<(), EnvironmentError>,
) -> HubResponse {
    if let Some(reason) = remote_read_only_guard(core, env_id, operation_name) {
        return HubResponse::Error(reason);
    }
    with_env(core, env_id, operation)
        .map(|_| HubResponse::Ok)
        .unwrap_or_else(HubResponse::Error)
}
