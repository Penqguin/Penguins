//! Standalone `--no-tmux` fallback runner adapting a single [`Environment`] into [`HubClient`].
//!
//! # Contract
//! Allows running Penguins' full alt-screen [`ThreadPane`] (including `Ctrl+F` / `/threads`
//! switching, `NextBlocked`, inline ADR-0003 request rechecks, fail-closed clean worktree
//! removal, fast-path `/new` pills, and OSC 52 copy) without spawning a Hub daemon or requiring
//! `tmux` to be installed. Composes [`TriageEngine`] so standalone attention semantics stay
//! identical to Hub mode.

use crate::config::Config;
use crate::env::{
    EnvEvent, Environment, EnvironmentError, ThreadShellRecord, correlate_sent_message,
};
use crate::protocol::{
    EnvironmentKind, HubClient, HubEvent, HubRequest, HubResponse, RequestDispatchResult,
    SendDispatchResult, SidebarAction, ThreadCommand, ThreadSnapshotData,
};
use crate::requests::RequestState;
use crate::state::WorkspaceState;
use crate::tmux::layout::{LaunchTarget, RegisteredProject, resolve_launch_target};
use crate::tmux::shell::{is_clean_worktree, remove_clean_local_worktree};
use crate::triage::TriageEngine;
use crate::tui::TerminalSession;
use crate::tui::thread_pane::{ThreadPane, run_pane_with_session};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Adapts a single [`Environment`] into a [`HubClient`] backed by [`TriageEngine`] for `--no-tmux`.
pub struct StandaloneHubClient {
    env: Box<dyn Environment>,
    triage: TriageEngine,
    subscribed_thread: Option<String>,
    subscribed_side_thread: Option<String>,
    pending_events: VecDeque<HubEvent>,
}

impl StandaloneHubClient {
    /// Creates a standalone Hub adapter wrapping `env` and priming its [`TriageEngine`].
    pub fn new(mut env: Box<dyn Environment>) -> Self {
        let mut triage = TriageEngine::default();
        triage.set_environment(env.summary());
        if let Ok(shell) = env.fetch_shell() {
            triage.update_shell(env.id(), shell);
        }
        Self {
            env,
            triage,
            subscribed_thread: None,
            subscribed_side_thread: None,
            pending_events: VecDeque::new(),
        }
    }

    fn overlay_attention(&self, snap: &mut ThreadSnapshotData) {
        if let Some(att) = self
            .triage
            .thread_attention(&snap.meta.env_id, &snap.meta.thread_id)
        {
            snap.attention = att;
        }
    }

    fn emit_sidebar_updated(&mut self) {
        self.pending_events
            .push_back(HubEvent::SidebarUpdated(self.triage.sidebar_snapshot()));
    }

    fn refresh_shell(&mut self) -> Result<(), String> {
        let shell = self.env.fetch_shell().map_err(|e| e.to_string())?;
        let env_id = self.env.id().to_owned();
        self.triage.update_shell(&env_id, shell);
        self.emit_sidebar_updated();
        Ok(())
    }

    fn archive_or_delete(
        &mut self,
        thread_id: &str,
        delete: bool,
        remove_clean_worktree: bool,
    ) -> Result<HubResponse, String> {
        let env_kind = self.env.summary().kind;
        let worktree_to_remove = if remove_clean_worktree {
            let thread = self
                .env
                .fetch_thread(thread_id)
                .map_err(|e| e.to_string())?;
            match thread.meta.worktree_path {
                Some(path) if path != thread.project_root => {
                    if env_kind == EnvironmentKind::Local {
                        if !is_clean_worktree(Path::new(&path))? {
                            return Ok(HubResponse::Error(format!(
                                "Refusing to remove dirty worktree `{path}`. Commit or discard changes first."
                            )));
                        }
                        Some(PathBuf::from(path))
                    } else {
                        return Ok(HubResponse::Error(
                            "Clean worktree removal is only supported for local Environments."
                                .into(),
                        ));
                    }
                }
                _ => None,
            }
        } else {
            None
        };

        let result = if delete {
            self.env.delete_thread(thread_id, false)
        } else {
            self.env.archive_thread(thread_id)
        };
        match result {
            Ok(()) => {
                if let Some(path) = worktree_to_remove
                    && let Err(err) = remove_clean_local_worktree(&path)
                {
                    let _ = self.refresh_shell();
                    return Ok(HubResponse::Error(format!(
                        "Thread updated, but could not remove clean worktree `{}`: {err}",
                        path.display()
                    )));
                }
                let _ = self.refresh_shell();
                Ok(HubResponse::Ok)
            }
            Err(e) => Ok(HubResponse::Error(e.to_string())),
        }
    }

    fn handle_thread_command(&mut self, cmd: ThreadCommand) -> Result<HubResponse, String> {
        match cmd {
            ThreadCommand::CreateThread(spec) => match self.env.create_thread(&spec) {
                Ok(thread_id) => {
                    let _ = self.refresh_shell();
                    Ok(HubResponse::CreatedThread {
                        env_id: self.env.id().to_owned(),
                        thread_id,
                    })
                }
                Err(
                    EnvironmentError::Unconfirmed(reason) | EnvironmentError::Transport(reason),
                ) => {
                    let _ = self.refresh_shell();
                    Ok(HubResponse::CreateUnconfirmed {
                        env_id: self.env.id().to_owned(),
                        target_thread_id: None,
                        reason,
                    })
                }
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::CreateSideChat(spec) => match self.env.create_side_chat(&spec) {
                Ok(thread_id) => {
                    let _ = self.refresh_shell();
                    Ok(HubResponse::CreatedThread {
                        env_id: self.env.id().to_owned(),
                        thread_id,
                    })
                }
                Err(EnvironmentError::SideChatPending {
                    target_thread_id,
                    reason,
                }) => {
                    let _ = self.refresh_shell();
                    Ok(HubResponse::SideChatDeliveryFailed {
                        env_id: self.env.id().to_owned(),
                        target_thread_id,
                        reason,
                    })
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
                        && let Ok(snap) = self.env.fetch_thread(&target_thread_id)
                        && correlate_sent_message(&snap, cid)
                    {
                        let _ = self.refresh_shell();
                        return Ok(HubResponse::CreatedThread {
                            env_id: self.env.id().to_owned(),
                            thread_id: target_thread_id,
                        });
                    }
                    let _ = self.refresh_shell();
                    Ok(HubResponse::CreateUnconfirmed {
                        env_id: self.env.id().to_owned(),
                        target_thread_id: Some(target_thread_id),
                        reason,
                    })
                }
                Err(
                    EnvironmentError::Unconfirmed(reason) | EnvironmentError::Transport(reason),
                ) => {
                    let _ = self.refresh_shell();
                    Ok(HubResponse::CreateUnconfirmed {
                        env_id: self.env.id().to_owned(),
                        target_thread_id: spec.target_thread_id,
                        reason,
                    })
                }
                Err(EnvironmentError::SideChatTargetMissing {
                    target_thread_id,
                    reason,
                }) => {
                    let _ = self.refresh_shell();
                    Ok(HubResponse::SideChatTargetMissing {
                        env_id: self.env.id().to_owned(),
                        target_thread_id,
                        reason,
                    })
                }
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::SendMessage {
                env_id,
                thread_id,
                text,
                client_message_id,
            } => {
                let message_id = client_message_id
                    .filter(|id| !id.trim().is_empty())
                    .unwrap_or_else(crate::env::generate_client_message_id);
                match self
                    .env
                    .send_message_with_id(&thread_id, &text, &message_id)
                {
                    Ok(res) => {
                        if let Ok(mut snap) = self.env.fetch_thread(&thread_id) {
                            self.overlay_attention(&mut snap);
                            self.pending_events.push_back(HubEvent::ThreadUpdated(snap));
                        }
                        Ok(HubResponse::SendOutcome(SendDispatchResult::Accepted {
                            thread_id: res.thread_id,
                            run_id: res.run_id,
                            client_message_id: message_id,
                            queued: res.queued,
                        }))
                    }
                    Err(EnvironmentError::Unavailable(reason) | EnvironmentError::Auth(reason)) => {
                        Ok(HubResponse::SendOutcome(
                            SendDispatchResult::PreWriteFailed { reason },
                        ))
                    }
                    Err(
                        EnvironmentError::Rejected(reason) | EnvironmentError::Unsupported(reason),
                    ) => Ok(HubResponse::SendOutcome(SendDispatchResult::Rejected {
                        reason,
                    })),
                    Err(err) => Ok(HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
                        env_id,
                        thread_id,
                        client_message_id: message_id,
                        text,
                        reason: err.to_string(),
                    })),
                }
            }
            ThreadCommand::InterruptTurn {
                thread_id,
                run_id,
                hold_queue,
                ..
            } => match self.env.interrupt_turn(&thread_id, &run_id, hold_queue) {
                Ok(()) => Ok(HubResponse::Ok),
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::RespondRequest {
                env_id,
                thread_id,
                request_id,
                response,
            } => {
                // ADR-0003: always recheck a fresh snapshot before dispatching.
                let snapshot = match self.env.pending_requests_snapshot(&thread_id) {
                    Ok(s) => s,
                    Err(err) => {
                        return Ok(HubResponse::RequestOutcome(
                            RequestDispatchResult::CheckFailed {
                                reason: err.to_string(),
                            },
                        ));
                    }
                };
                match snapshot.state(&request_id) {
                    RequestState::Resolved => {
                        self.triage
                            .mark_request_resolved(&env_id, &thread_id, &request_id);
                        return Ok(HubResponse::RequestOutcome(
                            RequestDispatchResult::AlreadyResolved,
                        ));
                    }
                    RequestState::Unavailable => {
                        return Ok(HubResponse::RequestOutcome(
                            RequestDispatchResult::CheckFailed {
                                reason: "The request is pending but T3 Code cannot currently accept a response.".into(),
                            },
                        ));
                    }
                    RequestState::Ready => {}
                }
                match self.env.respond_request(&thread_id, &request_id, response) {
                    Ok(()) => {
                        self.triage
                            .mark_request_resolved(&env_id, &thread_id, &request_id);
                        if let Ok(mut snap) = self.env.fetch_thread(&thread_id) {
                            self.overlay_attention(&mut snap);
                            self.pending_events.push_back(HubEvent::ThreadUpdated(snap));
                        }
                        Ok(HubResponse::RequestOutcome(RequestDispatchResult::Accepted))
                    }
                    Err(
                        EnvironmentError::Unconfirmed(reason) | EnvironmentError::Transport(reason),
                    ) => Ok(HubResponse::RequestOutcome(
                        RequestDispatchResult::Unconfirmed { reason },
                    )),
                    Err(err) => Ok(HubResponse::RequestOutcome(
                        RequestDispatchResult::Rejected {
                            reason: err.to_string(),
                        },
                    )),
                }
            }
            ThreadCommand::SetModel {
                thread_id, model, ..
            } => match self.env.set_model(&thread_id, &model) {
                Ok(()) => Ok(HubResponse::Ok),
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::SetRuntimeMode {
                thread_id, mode, ..
            } => match self.env.set_runtime_mode(&thread_id, mode) {
                Ok(()) => Ok(HubResponse::Ok),
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::SetInteractionMode {
                thread_id, mode, ..
            } => match self.env.set_interaction_mode(&thread_id, mode) {
                Ok(()) => Ok(HubResponse::Ok),
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::EditQueued {
                thread_id,
                message_id,
                text,
                ..
            } => match self.env.edit_queued_message(&thread_id, &message_id, &text) {
                Ok(()) => Ok(HubResponse::Ok),
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::CancelQueued {
                thread_id,
                message_id,
                ..
            } => match self.env.cancel_queued_message(&thread_id, &message_id) {
                Ok(()) => Ok(HubResponse::Ok),
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::ResumeQueue { thread_id, .. } => {
                match self.env.resume_held_queue(&thread_id) {
                    Ok(()) => Ok(HubResponse::Ok),
                    Err(err) => Ok(HubResponse::Error(err.to_string())),
                }
            }
            ThreadCommand::DeferRequest {
                env_id,
                thread_id,
                request_id,
            } => {
                self.triage.defer_request(&env_id, &thread_id, &request_id);
                self.emit_sidebar_updated();
                Ok(HubResponse::Ok)
            }
            ThreadCommand::ReportFocusAtBottom { env_id, thread_id } => {
                self.triage.report_focus_at_bottom(&env_id, &thread_id);
                self.emit_sidebar_updated();
                Ok(HubResponse::Ok)
            }
            ThreadCommand::OpenCompanionShell { .. } | ThreadCommand::OpenActivitySplit { .. } => {
                Ok(HubResponse::Error(
                    "Tmux splits are unavailable in --no-tmux standalone mode.".into(),
                ))
            }
            ThreadCommand::RenameThread {
                thread_id, title, ..
            } => match self.env.rename_thread(&thread_id, &title) {
                Ok(()) => {
                    let _ = self.refresh_shell();
                    Ok(HubResponse::Ok)
                }
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            ThreadCommand::ArchiveThread {
                thread_id,
                remove_clean_worktree,
                ..
            } => self.archive_or_delete(&thread_id, false, remove_clean_worktree),
            ThreadCommand::DeleteThread {
                thread_id,
                remove_clean_worktree,
                ..
            } => self.archive_or_delete(&thread_id, true, remove_clean_worktree),
            ThreadCommand::AddProject { path, .. } => match self.env.add_project(&path) {
                Ok(_) => {
                    let _ = self.refresh_shell();
                    Ok(HubResponse::Ok)
                }
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
        }
    }
}

impl HubClient for StandaloneHubClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        match req {
            HubRequest::Ping => Ok(HubResponse::Pong),
            HubRequest::SubscribeSidebar => {
                let _ = self.refresh_shell();
                Ok(HubResponse::Sidebar(self.triage.sidebar_snapshot()))
            }
            HubRequest::SubscribeThread { thread_id, .. } => {
                if self.subscribed_thread != thread_id {
                    if let Some(prev_side) = self.subscribed_side_thread.take()
                        && thread_id.as_deref() != Some(prev_side.as_str())
                        && self.subscribed_thread.as_deref() != Some(prev_side.as_str())
                    {
                        let _ = self.env.unsubscribe_thread(&prev_side);
                    }
                    if let Some(prev) = self.subscribed_thread.take()
                        && thread_id.as_deref() != Some(prev.as_str())
                    {
                        let _ = self.env.unsubscribe_thread(&prev);
                    }
                }
                if let Some(tid) = thread_id {
                    if let Err(err) = self.env.subscribe_thread(&tid) {
                        return Ok(HubResponse::Error(err.to_string()));
                    }
                    self.triage.set_focused_thread(Some(tid.clone()));
                    self.subscribed_thread = Some(tid.clone());
                    match self.env.fetch_thread(&tid) {
                        Ok(mut snap) => {
                            self.overlay_attention(&mut snap);
                            Ok(HubResponse::Thread(Some(snap)))
                        }
                        Err(err) => Ok(HubResponse::Error(err.to_string())),
                    }
                } else {
                    Ok(HubResponse::Thread(None))
                }
            }
            HubRequest::SubscribeSideChat { thread_id, .. } => {
                if self.subscribed_side_thread != thread_id
                    && let Some(prev) = self.subscribed_side_thread.take()
                    && self.subscribed_thread.as_deref() != Some(prev.as_str())
                {
                    let _ = self.env.unsubscribe_thread(&prev);
                }
                if let Some(tid) = thread_id {
                    if let Err(err) = self.env.subscribe_thread(&tid) {
                        return Ok(HubResponse::Error(err.to_string()));
                    }
                    self.subscribed_side_thread = Some(tid.clone());
                    match self.env.fetch_thread(&tid) {
                        Ok(mut snap) => {
                            self.overlay_attention(&mut snap);
                            Ok(HubResponse::Thread(Some(snap)))
                        }
                        Err(err) => Ok(HubResponse::Error(err.to_string())),
                    }
                } else {
                    Ok(HubResponse::Thread(None))
                }
            }
            HubRequest::NotifyPaneFocus { .. } | HubRequest::BindClientWindow { .. } => {
                Ok(HubResponse::Ok)
            }
            HubRequest::ToggleSidebar { .. } => Ok(HubResponse::Error(
                "Left Sidebar pane toggle requires tmux mode (use /threads or /tree in --no-tmux)."
                    .into(),
            )),
            HubRequest::WindowSidebarState { .. } => Ok(HubResponse::WindowSidebarState {
                has_sidebar: false,
                window_width: 0,
            }),
            HubRequest::GetSidebarSnapshot => Ok(HubResponse::Sidebar(self.triage.sidebar_snapshot())),
            HubRequest::ListModels { .. } => match self.env.list_models() {
                Ok(models) => Ok(HubResponse::Models(models)),
                Err(err) => Ok(HubResponse::Error(err.to_string())),
            },
            HubRequest::ListBranches { project_id, .. } => {
                match self.env.list_branches(&project_id) {
                    Ok(branches) => Ok(HubResponse::Branches(branches)),
                    Err(err) => Ok(HubResponse::Error(err.to_string())),
                }
            }
            HubRequest::ListProjects { .. } => match self.refresh_shell() {
                Ok(()) => Ok(HubResponse::Projects(
                    self.triage.sidebar_snapshot().projects,
                )),
                Err(err) => Ok(HubResponse::Error(err)),
            },
            HubRequest::CheckShellJobs { .. } => Ok(HubResponse::ShellJobs(Vec::new())),
            HubRequest::FocusProject { env_id, project_id } => {
                let thread_id = self.triage.primary_thread_for_project(&env_id, &project_id);
                self.pending_events.push_back(HubEvent::SwitchPaneTarget {
                    env_id,
                    thread_id,
                    project_id: Some(project_id),
                    side_chat_id: None,
                    open_new_side_chat: false,
                    show_startup_art: false,
                });
                Ok(HubResponse::Ok)
            }
            HubRequest::SidebarAction(action) => match action {
                SidebarAction::NextBlocked { current_thread_id } => {
                    match self.triage.next_blocked(current_thread_id.as_deref()) {
                        Some(next) => {
                            self.pending_events.push_back(HubEvent::SwitchPaneTarget {
                                env_id: next.env_id.clone(),
                                thread_id: Some(next.thread_id.clone()),
                                project_id: None,
                                side_chat_id: None,
                                open_new_side_chat: false,
                                show_startup_art: false,
                            });
                            Ok(HubResponse::NextBlockedResult {
                                env_id: next.env_id,
                                thread_id: next.thread_id,
                                expand_ancestors: next.expand_ancestors,
                            })
                        }
                        None => Ok(HubResponse::NoBlockedThreads),
                    }
                }
                SidebarAction::Open { env_id, thread_id }
                | SidebarAction::Peek { env_id, thread_id } => {
                    self.pending_events.push_back(HubEvent::SwitchPaneTarget {
                        env_id,
                        thread_id: Some(thread_id),
                        project_id: None,
                        side_chat_id: None,
                        open_new_side_chat: false,
                        show_startup_art: false,
                    });
                    Ok(HubResponse::Ok)
                }
                SidebarAction::OpenWithSideChat {
                    env_id,
                    parent_thread_id,
                    side_chat_id,
                } => {
                    self.pending_events.push_back(HubEvent::SwitchPaneTarget {
                        env_id,
                        thread_id: Some(parent_thread_id),
                        project_id: None,
                        side_chat_id: Some(side_chat_id),
                        open_new_side_chat: false,
                        show_startup_art: false,
                    });
                    Ok(HubResponse::Ok)
                }
                SidebarAction::NewThread {
                    env_id,
                    project_id,
                    show_startup_art,
                } => {
                    self.pending_events.push_back(HubEvent::SwitchPaneTarget {
                        env_id,
                        thread_id: None,
                        project_id: Some(project_id),
                        side_chat_id: None,
                        open_new_side_chat: false,
                        show_startup_art,
                    });
                    Ok(HubResponse::Ok)
                }
                SidebarAction::OpenTree => {
                    self.pending_events.push_back(HubEvent::OpenTreeOverlay);
                    Ok(HubResponse::Ok)
                }
                SidebarAction::OpenThreads => {
                    self.pending_events.push_back(HubEvent::OpenThreadsOverlay);
                    Ok(HubResponse::Ok)
                }
                SidebarAction::ToggleSideChat => {
                    self.pending_events.push_back(HubEvent::ToggleSideChat);
                    Ok(HubResponse::Ok)
                }
                SidebarAction::NewSideChat => {
                    self.pending_events.push_back(HubEvent::NewSideChat);
                    Ok(HubResponse::Ok)
                }
                SidebarAction::FocusLastChatPane { .. } | SidebarAction::FocusSidebar { .. } => {
                    Ok(HubResponse::Ok)
                }
                SidebarAction::ToggleSidebar { .. } => Ok(HubResponse::Error(
                    "Left Sidebar pane toggle requires tmux mode (use /threads or /tree in --no-tmux)."
                        .into(),
                )),
                SidebarAction::RenameThread {
                    env_id,
                    thread_id,
                    title,
                } => self.handle_thread_command(ThreadCommand::RenameThread {
                    env_id,
                    thread_id,
                    title,
                }),
                SidebarAction::ArchiveThread {
                    env_id,
                    thread_id,
                    remove_clean_worktree,
                } => self.handle_thread_command(ThreadCommand::ArchiveThread {
                    env_id,
                    thread_id,
                    remove_clean_worktree,
                }),
                SidebarAction::DeleteThread {
                    env_id,
                    thread_id,
                    remove_clean_worktree,
                } => self.handle_thread_command(ThreadCommand::DeleteThread {
                    env_id,
                    thread_id,
                    remove_clean_worktree,
                }),
                _ => Ok(HubResponse::Error(
                    "Tmux window operations are unavailable in --no-tmux standalone mode.".into(),
                )),
            },
            HubRequest::ThreadCommand(cmd) => self.handle_thread_command(cmd),
            HubRequest::ReconcileSend {
                env_id,
                thread_id,
                client_message_id,
                text,
            } => match self.env.fetch_thread(&thread_id) {
                Ok(snapshot)
                    if crate::env::correlate_sent_message(&snapshot, &client_message_id) =>
                {
                    let queued = snapshot
                        .queued_messages
                        .iter()
                        .any(|q| q.id == client_message_id);
                    Ok(HubResponse::SendOutcome(SendDispatchResult::Reconciled {
                        thread_id,
                        client_message_id,
                        queued,
                    }))
                }
                Ok(_) => Ok(HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
                    env_id,
                    thread_id,
                    client_message_id,
                    text,
                    reason: "Message ID was not confirmed in the refreshed Thread snapshot.".into(),
                })),
                Err(err) => Ok(HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
                    env_id,
                    thread_id,
                    client_message_id,
                    text,
                    reason: format!("Could not refresh Thread to reconcile send: {err}"),
                })),
            },
            HubRequest::Shutdown => {
                self.pending_events.push_back(HubEvent::Shutdown);
                Ok(HubResponse::Ok)
            }
        }
    }

    fn poll_event(&mut self, timeout: Duration) -> Result<Option<HubEvent>, String> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Ok(Some(ev));
        }
        let events = match self.env.poll_events(timeout) {
            Ok(evs) => evs,
            Err(err) => {
                return Ok(Some(HubEvent::Error(err.to_string())));
            }
        };
        let env_id = self.env.id().to_owned();
        for ev in events {
            match ev {
                EnvEvent::ShellUpdated(shell) => {
                    self.triage.update_shell(&env_id, shell);
                    self.pending_events
                        .push_back(HubEvent::SidebarUpdated(self.triage.sidebar_snapshot()));
                }
                EnvEvent::ThreadUpdated(mut snap) => {
                    let meta = snap.meta.clone();
                    self.triage.update_thread(ThreadShellRecord {
                        meta,
                        pending_request_ids: snap
                            .pending_requests
                            .iter()
                            .map(|r| r.id().to_owned())
                            .collect(),
                        queued_count: snap.queued_messages.len(),
                        last_run_failed: snap.meta.status == "failed",
                    });
                    self.overlay_attention(&mut snap);
                    self.pending_events.push_back(HubEvent::ThreadUpdated(snap));
                    self.pending_events
                        .push_back(HubEvent::SidebarUpdated(self.triage.sidebar_snapshot()));
                }
                EnvEvent::ConnectionChanged {
                    connected,
                    message: Some(msg),
                } => {
                    if connected {
                        self.pending_events.push_back(HubEvent::Notice(msg));
                    } else {
                        self.pending_events.push_back(HubEvent::Error(msg));
                    }
                }
                EnvEvent::ConnectionChanged { .. } => {}
            }
        }
        Ok(self.pending_events.pop_front())
    }
}

/// Runs a single alt-screen [`ThreadPane`] directly against `env` without Hub or tmux (`--no-tmux`).
///
/// Plain launch always opens a fresh New chat; only explicit `resume == true` restores the
/// previous workspace view (`docs/plan/chat-navigation.md`).
pub fn run_standalone(
    env: Box<dyn Environment>,
    config: Config,
    project_root: Option<String>,
    resume: bool,
) -> Result<(), String> {
    let env_id = env.id().to_owned();
    let mut client = StandaloneHubClient::new(env);
    let projects = match client.request(HubRequest::ListProjects {
        env_id: env_id.clone(),
    }) {
        Ok(HubResponse::Projects(p)) => p,
        _ => Vec::new(),
    };

    let registered: Vec<RegisteredProject> = projects
        .iter()
        .map(|p| RegisteredProject {
            id: p.id.clone(),
            root: PathBuf::from(&p.workspace_root),
        })
        .collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let target = resolve_launch_target(&cwd, project_root.as_deref(), resume, &registered);
    let saved_state = WorkspaceState::load_default();
    let scope = WorkspaceState::standalone_scope_key();
    let saved_view = resume
        .then(|| saved_state.last_workspace_for_scope(scope))
        .flatten()
        .filter(|last| last.env_id.is_empty() || last.env_id == env_id);
    let chosen_project = if let Some(last) = saved_view
        && let Some(pid) = &last.project_id
    {
        projects
            .iter()
            .find(|p| p.id == *pid)
            .or_else(|| projects.first())
    } else {
        match target {
            LaunchTarget::Project(pid) => projects.iter().find(|p| p.id == pid),
            LaunchTarget::Resume => projects.first(),
        }
    };

    let project_id = chosen_project.map(|p| p.id.clone());
    // Validate saved thread_id against live threads so stale/deleted targets fall back cleanly.
    let thread_id = if let Some(last) = saved_view {
        last.thread_id
            .as_deref()
            .filter(|tid| {
                projects.iter().any(|p| {
                    p.threads
                        .iter()
                        .any(|t| t.meta.thread_id == *tid && t.meta.is_top_level())
                })
            })
            .map(str::to_owned)
    } else {
        None
    };

    let mut pane = ThreadPane::new("standalone".into(), env_id, thread_id, project_id, &config);
    pane.standalone_mode = true;
    pane.workspace_scope = Some(scope.to_owned());
    if let Some(proj) = chosen_project {
        pane.project_root = proj.workspace_root.clone();
    } else if let Some(root) = project_root {
        pane.project_root = root;
    }

    if let Err(err) = pane.sync_initial(&mut client) {
        pane.set_toast(err);
    }

    let mut session =
        TerminalSession::enter(config.mouse).map_err(|e| format!("terminal init failed: {e}"))?;
    run_pane_with_session(&mut session, &mut pane, &mut client)
}
