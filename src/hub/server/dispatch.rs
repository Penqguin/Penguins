use super::ipc::{
    overlay_triage_attention, register_subscriber, release_unwatched_threads,
    remove_subscriber_role, send_to_targets,
};
use super::{Core, OutboundTarget, SubscriberRole};
use crate::env::{Environment, EnvironmentError};
use crate::protocol::*;
use crate::requests::RequestState;
use crate::tmux::layout::TmuxLayout;
use crate::tmux::shell::{
    is_clean_worktree, list_active_shell_jobs, posix_quote, remove_clean_local_worktree,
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
                        },
                        tx,
                    );
                    HubResponse::Thread(thread)
                }
                Err(e) => {
                    if is_browse {
                        register_subscriber(
                            &mut core,
                            client_id,
                            SubscriberRole::ThreadPane {
                                pane_id,
                                is_browse: true,
                                env_id: env_id.clone(),
                                thread_id: None,
                            },
                            tx,
                        );
                    } else {
                        remove_subscriber_role(client_id, &mut core);
                    }
                    if subscribed_upstream && let Some(id) = thread_id {
                        release_unwatched_threads(&mut core, vec![(env_id, id)]);
                    }
                    HubResponse::Error(e.to_string())
                }
            }
        }
        HubRequest::ListModels { env_id } => with_env(&mut core, &env_id, |e| e.list_models())
            .map(HubResponse::Models)
            .unwrap_or_else(HubResponse::Error),
        HubRequest::ListBranches { env_id, project_id } => {
            with_env(&mut core, &env_id, |e| e.list_branches(&project_id))
                .map(HubResponse::Branches)
                .unwrap_or_else(HubResponse::Error)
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
                .unwrap_or_else(HubResponse::Error)
        }
        HubRequest::CheckShellJobs { env_id, thread_id } => match core.tmux.as_deref() {
            Some(runner) => match list_active_shell_jobs(runner, &core.session, &thread_id) {
                Ok(jobs) => {
                    core.inspected_shell_jobs
                        .insert((client_id, env_id, thread_id), jobs.clone());
                    HubResponse::ShellJobs(jobs)
                }
                Err(err) => HubResponse::Error(err),
            },
            None => HubResponse::ShellJobs(Vec::new()),
        },
        HubRequest::FocusProject { env_id, project_id } => {
            let target_thread = core.triage.primary_thread_for_project(&env_id, &project_id);
            if let Some(ref tid) = target_thread {
                core.triage.set_focused_thread(Some(tid.clone()));
            }
            if let Some(runner) = core.tmux.as_ref() {
                let layout = TmuxLayout::new(runner, core.session.clone());
                let _ = layout.select_browse_window();
            }
            outgoing.push((
                OutboundTarget::BrowsePanes,
                HubEvent::SwitchPaneTarget {
                    env_id,
                    thread_id: target_thread,
                    project_id: Some(project_id),
                },
            ));
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            HubResponse::Ok
        }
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

fn refresh_shell_snapshot(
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
            match core.triage.next_blocked(current_thread_id.as_deref()) {
                Some(next) => {
                    core.triage.set_focused_thread(Some(next.thread_id.clone()));
                    let promoted = core.tmux.as_ref().is_some_and(|runner| {
                        TmuxLayout::new(runner, core.session.clone())
                            .has_thread_window(&next.thread_id)
                    });
                    if promoted {
                        if let Some(runner) = core.tmux.as_ref() {
                            let layout = TmuxLayout::new(runner, core.session.clone());
                            let _ = layout.focus_window(&format!("thread-{}", next.thread_id));
                        }
                    } else {
                        if let Some(runner) = core.tmux.as_ref() {
                            let layout = TmuxLayout::new(runner, core.session.clone());
                            let _ = layout.select_browse_window();
                        }
                        outgoing.push((
                            OutboundTarget::BrowsePanes,
                            HubEvent::SwitchPaneTarget {
                                env_id: next.env_id.clone(),
                                thread_id: Some(next.thread_id.clone()),
                                project_id: None,
                            },
                        ));
                    }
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
            core.triage.set_focused_thread(Some(thread_id.clone()));
            let has_dedicated = core.tmux.as_ref().is_some_and(|runner| {
                TmuxLayout::new(runner, core.session.clone()).has_thread_window(&thread_id)
            });
            if has_dedicated {
                if let Some(runner) = core.tmux.as_ref() {
                    let layout = TmuxLayout::new(runner, core.session.clone());
                    let _ = layout.focus_window(&format!("thread-{thread_id}"));
                    let _ = layout.focus_thread_pane();
                }
            } else {
                if let Some(runner) = core.tmux.as_ref() {
                    let layout = TmuxLayout::new(runner, core.session.clone());
                    let _ = layout.select_browse_window();
                    let _ = layout.focus_thread_pane();
                }
                outgoing.push((
                    OutboundTarget::BrowsePanes,
                    HubEvent::SwitchPaneTarget {
                        env_id,
                        thread_id: Some(thread_id),
                        project_id: None,
                    },
                ));
            }
            outgoing.push((
                OutboundTarget::AllSidebars,
                HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
            ));
            HubResponse::Ok
        }
        SidebarAction::Peek { env_id, thread_id } => {
            outgoing.push((
                OutboundTarget::BrowsePanes,
                HubEvent::SwitchPaneTarget {
                    env_id,
                    thread_id: Some(thread_id),
                    project_id: None,
                },
            ));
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
            Err(error) => HubResponse::Error(error),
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
                Err(error) => HubResponse::Error(error),
            }
        }
        SidebarAction::OpenShell { env_id, thread_id } => {
            open_companion_shell(core, &env_id, &thread_id, outgoing)
        }
        SidebarAction::NewThread { env_id, project_id } => {
            if let Some(runner) = core.tmux.as_ref() {
                let layout = TmuxLayout::new(runner, core.session.clone());
                let _ = layout.select_browse_window();
                let _ = layout.focus_thread_pane();
            }
            outgoing.push((
                OutboundTarget::BrowsePanes,
                HubEvent::SwitchPaneTarget {
                    env_id,
                    thread_id: None,
                    project_id: Some(project_id),
                },
            ));
            HubResponse::Ok
        }
        SidebarAction::RenameThread {
            env_id,
            thread_id,
            title,
        } => {
            let response = mutate(core, &env_id, |e| e.rename_thread(&thread_id, &title));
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
    if summary.kind == EnvironmentKind::Remote
        && summary
            .ssh_host
            .as_deref()
            .is_none_or(|h| h.trim().is_empty())
    {
        return HubResponse::Error(
            "Companion shells on a remote Environment require configuring `ssh_host` in config.toml (or SSHing into the remote machine's penguins tmux session).".into(),
        );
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
    let target = format!("={}:=thread-{thread_id}", core.session);
    match core.tmux.as_deref() {
        Some(runner) => {
            match spawn_companion_in_window(runner, &target, summary.ssh_host.as_deref(), &dir) {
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
        mutate(core, env_id, |e| e.delete_thread(thread_id, false))
    } else {
        mutate(core, env_id, |e| e.archive_thread(thread_id))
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
        ThreadCommand::CreateThread(spec) => {
            let env_id = spec.env_id.clone();
            match with_env(core, &env_id, |e| e.create_thread(&spec)) {
                Ok(id) => {
                    refresh_shell_snapshot(core, &env_id, outgoing);
                    HubResponse::CreatedThread {
                        env_id,
                        thread_id: id,
                    }
                }
                Err(e) => HubResponse::Error(e),
            }
        }
        ThreadCommand::SendMessage {
            env_id,
            thread_id,
            text,
        } => mutate(core, &env_id, |e| {
            e.send_message(&thread_id, &text).map(|_| ())
        }),
        ThreadCommand::InterruptTurn {
            env_id,
            thread_id,
            run_id,
            hold_queue,
        } => mutate(core, &env_id, |e| {
            e.interrupt_turn(&thread_id, &run_id, hold_queue)
        }),
        ThreadCommand::RespondRequest {
            env_id,
            thread_id,
            request_id,
            response,
        } => {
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
        } => mutate(core, &env_id, |e| e.set_model(&thread_id, &model)),
        ThreadCommand::SetRuntimeMode {
            env_id,
            thread_id,
            mode,
        } => mutate(core, &env_id, |e| e.set_runtime_mode(&thread_id, mode)),
        ThreadCommand::SetInteractionMode {
            env_id,
            thread_id,
            mode,
        } => mutate(core, &env_id, |e| e.set_interaction_mode(&thread_id, mode)),
        ThreadCommand::EditQueued {
            env_id,
            thread_id,
            message_id,
            text,
        } => mutate(core, &env_id, |e| {
            e.edit_queued_message(&thread_id, &message_id, &text)
        }),
        ThreadCommand::CancelQueued {
            env_id,
            thread_id,
            message_id,
        } => mutate(core, &env_id, |e| {
            e.cancel_queued_message(&thread_id, &message_id)
        }),
        ThreadCommand::ResumeQueue { env_id, thread_id } => {
            mutate(core, &env_id, |e| e.resume_held_queue(&thread_id))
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
            let response = mutate(core, &env_id, |e| e.rename_thread(&thread_id, &title));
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
                Err(error) => HubResponse::Error(error),
            }
        }
    }
}

fn mutate(
    core: &mut Core,
    env_id: &str,
    operation: impl FnOnce(&mut dyn Environment) -> Result<(), EnvironmentError>,
) -> HubResponse {
    with_env(core, env_id, operation)
        .map(|_| HubResponse::Ok)
        .unwrap_or_else(HubResponse::Error)
}

fn binary_path_quoted() -> String {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "penguins".to_owned());
    posix_quote(&exe)
}

fn sidebar_pane_command(socket_path: &Path) -> String {
    format!(
        "{} __sidebar --socket {}",
        binary_path_quoted(),
        posix_quote(&socket_path.to_string_lossy())
    )
}

fn thread_pane_command(socket_path: &Path, pane_id: &str, env_id: &str, thread_id: &str) -> String {
    format!(
        "{} __thread --socket {} --pane-id {} --env {} --thread {}",
        binary_path_quoted(),
        posix_quote(&socket_path.to_string_lossy()),
        posix_quote(pane_id),
        posix_quote(env_id),
        posix_quote(thread_id),
    )
}

fn prepare_thread_window(core: &mut Core, env_id: &str, thread_id: &str) -> Result<(), String> {
    let thread = with_env(core, env_id, |env| env.fetch_thread(thread_id))?;
    let directory = PathBuf::from(
        thread
            .meta
            .worktree_path
            .as_deref()
            .unwrap_or(&thread.project_root),
    );
    core.pane_counter += 1;
    let pane_id = format!("thread-{}", core.pane_counter);
    let sidebar = sidebar_pane_command(&core.socket_path);
    let thread_pane = thread_pane_command(&core.socket_path, &pane_id, env_id, thread_id);
    let sidebar_width = core.sidebar_width;
    let runner = core
        .tmux
        .as_ref()
        .ok_or_else(|| "No tmux runner is configured for this Hub.".to_owned())?;
    let layout = TmuxLayout::new(runner, core.session.clone());
    layout.promote_thread(thread_id, &directory, &sidebar, &thread_pane, sidebar_width)?;
    core.triage.set_open_window(thread_id, true);
    Ok(())
}

fn split_thread_in_tmux(
    core: &mut Core,
    env_id: &str,
    thread_id: &str,
    vertical: bool,
) -> Result<(), String> {
    // ADR-0008: splitting a thread promotes the active thread into a dedicated Thread window
    // (or targets its existing window) and splits the Thread pane area, never the Sidebar.
    let anchor = core
        .triage
        .sidebar_snapshot()
        .focused_thread_id
        .filter(|focused| core.triage.thread_attention(env_id, focused).is_some())
        .unwrap_or_else(|| thread_id.to_owned());
    prepare_thread_window(core, env_id, &anchor)?;
    let thread = with_env(core, env_id, |env| env.fetch_thread(thread_id))?;
    let directory = PathBuf::from(
        thread
            .meta
            .worktree_path
            .as_deref()
            .unwrap_or(&thread.project_root),
    );
    core.pane_counter += 1;
    let pane_id = format!("split-{}", core.pane_counter);
    let thread_pane = thread_pane_command(&core.socket_path, &pane_id, env_id, thread_id);
    let window_name = format!("thread-{anchor}");
    let runner = core
        .tmux
        .as_ref()
        .ok_or_else(|| "No tmux runner is configured for this Hub.".to_owned())?;
    let layout = TmuxLayout::new(runner, core.session.clone());
    layout.split_thread_pane(Some(&window_name), vertical, &directory, &thread_pane)
}
