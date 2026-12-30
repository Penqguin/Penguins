//! Standalone `--no-tmux` fallback runner adapting a single [`Environment`] into [`HubClient`].
//!
//! # Contract
//! Allows running Penguins' full alt-screen [`ThreadPane`] (including `Ctrl+F` / `/threads`
//! switching, `NextBlocked`, inline ADR-0003 request rechecks, fail-closed clean worktree
//! removal, fast-path `/new` pills, and OSC 52 copy) without spawning a Hub daemon or requiring
//! `tmux` to be installed. Composes [`TriageEngine`] so standalone attention semantics stay
//! identical to Hub mode.

use crate::config::Config;
use crate::env::local_cli::LocalCliAdapter;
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
use std::sync::Arc;
use std::time::Duration;

/// Adapts a single [`Environment`] into a [`HubClient`] backed by [`TriageEngine`] for `--no-tmux`.
pub struct StandaloneHubClient {
    env: Box<dyn Environment>,
    triage: TriageEngine,
    subscribed_thread: Option<String>,
    subscribed_side_thread: Option<String>,
    pending_events: VecDeque<HubEvent>,
    local_cli: Arc<LocalCliAdapter>,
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
            local_cli: Arc::new(LocalCliAdapter::default_from_env()),
        }
    }

    /// Injects a shared [`LocalCliAdapter`] (for isolated tests and Hub parity).
    pub fn with_local_cli(mut self, adapter: Arc<LocalCliAdapter>) -> Self {
        self.local_cli = adapter;
        self
    }

    fn resolve_trusted_local_project(
        &mut self,
        env_id: &str,
        kind: EnvironmentKind,
        pid: &str,
    ) -> Result<crate::env::local_cli::desktop::TrustedProjectRoot, String> {
        let shell = self
            .env
            .fetch_shell()
            .map_err(|e| format!("Could not resolve registered local project `{pid}`: {e}"))?;
        crate::env::local_cli::integration::resolve_trusted_local_project_root(
            env_id,
            kind,
            pid,
            &shell.projects,
        )
        .map_err(|e| e.to_string())
    }

    fn fetch_local_review_inputs(
        &mut self,
        env_id: &str,
        thread_id: &str,
    ) -> Result<
        (
            EnvironmentKind,
            ThreadSnapshotData,
            crate::env::ShellSnapshot,
        ),
        String,
    > {
        let kind = self.env.summary().kind;
        if env_id != self.env.id() {
            return Err(format!("Unknown environment `{env_id}`."));
        }
        if kind != EnvironmentKind::Local || env_id != "local" {
            return Err(format!(
                "Local review is unavailable for Environment `{env_id}` (remote review is deferred; zero local fallback)."
            ));
        }
        let thread = self
            .env
            .fetch_thread(thread_id)
            .map_err(|e| e.to_string())?;
        let shell = self.env.fetch_shell().map_err(|e| e.to_string())?;
        Ok((kind, thread, shell))
    }

    fn reconcile_standalone_project_job(
        &mut self,
        pending: crate::env::local_cli::PendingProjectReconcile,
    ) {
        let kind = self.env.summary().kind;
        let (fresh, status) = crate::env::local_cli::integration::reconcile_project_to_status(
            &pending.env_id,
            kind,
            &pending.op,
            || self.env.fetch_shell_for_reconcile(),
        );
        if let Some(shell) = fresh {
            self.triage.update_shell(&pending.env_id, shell);
            self.pending_events
                .push_back(HubEvent::SidebarUpdated(self.triage.sidebar_snapshot()));
        }
        self.local_cli
            .finish_reconciled_job(pending.job_id, pending.env_id, status);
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
            ThreadCommand::AddProject { path, .. } => {
                let path = if self.env.summary().kind == EnvironmentKind::Local {
                    match crate::files::resolve_project_directory(&path, None) {
                        Ok(resolved) => resolved,
                        Err(err) => return Ok(HubResponse::Error(err)),
                    }
                } else {
                    path
                };
                match self.env.add_project(&path) {
                    Ok(project) => {
                        if let Err(err) = self.refresh_shell() {
                            return Ok(HubResponse::Error(format!(
                                "Registered project `{}` ({}) in T3, but failed to refresh project list: {err}",
                                project.title, project.workspace_root
                            )));
                        }
                        let env_id = self.env.id();
                        let present = self.triage.sidebar_snapshot().projects.iter().any(|p| {
                            p.env_id == env_id
                                && (p.id == project.id
                                    || crate::files::paths_refer_to_same_dir(
                                        &p.workspace_root,
                                        &project.workspace_root,
                                    ))
                        });
                        if !present {
                            return Ok(HubResponse::Error(format!(
                                "Project `{}` ({}) was not found in the refreshed project list.",
                                project.title, project.workspace_root
                            )));
                        }
                        Ok(HubResponse::Ok)
                    }
                    Err(err) => Ok(HubResponse::Error(err.to_string())),
                }
            }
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
            HubRequest::SubmitLocalCliJob { env_id, op } => {
                let kind = self.env.summary().kind;
                if env_id != self.env.id() {
                    return Ok(HubResponse::Error(format!("Unknown environment `{env_id}`.")));
                }
                if let Err(err) = LocalCliAdapter::ensure_local_allowed(&env_id, kind) {
                    return Ok(HubResponse::Error(err.to_string()));
                }
                if let Err(err) = op.validate() {
                    return Ok(HubResponse::Error(err.to_string()));
                }
                let res = match op {
                    crate::env::local_cli::LocalCliOperation::Project(project_op) => {
                        let reservation = match self.local_cli.reserve_project_dispatch(
                            &env_id, kind, &project_op.target().project_id,
                        ) {
                            Ok(reservation) => reservation,
                            Err(err) => return Ok(HubResponse::Error(err.to_string())),
                        };
                        let preflight = match self.env.fetch_shell() {
                            Ok(shell) => shell,
                            Err(err) => {
                                return Ok(HubResponse::Error(format!(
                                    "Could not refresh project list before mutation: {err}"
                                )));
                            }
                        };
                        self.triage.update_shell(&env_id, preflight.clone());
                        self.pending_events
                            .push_back(HubEvent::SidebarUpdated(self.triage.sidebar_snapshot()));
                        if let Err(err) =
                            project_op.validate_against_snapshot(&env_id, kind, &preflight)
                        {
                            return Ok(HubResponse::Error(err.to_string()));
                        }
                        reservation.dispatch(*project_op)
                    }
                    crate::env::local_cli::LocalCliOperation::Desktop {
                        project_id: Some(pid),
                        operation,
                    } => {
                        let root = match self.resolve_trusted_local_project(&env_id, kind, &pid) {
                            Ok(root) => root,
                            Err(err) => return Ok(HubResponse::Error(err)),
                        };
                        self.local_cli.submit_with_cwd(
                            &env_id,
                            kind,
                            crate::env::local_cli::LocalCliOperation::Desktop {
                                project_id: Some(pid),
                                operation,
                            },
                            Some(root.path().to_path_buf()),
                        )
                    }
                    crate::env::local_cli::LocalCliOperation::Git(query) => {
                        let root = match self.resolve_trusted_local_project(
                            &env_id,
                            kind,
                            query.project_id(),
                        ) {
                            Ok(root) => root,
                            Err(err) => return Ok(HubResponse::Error(err)),
                        };
                        self.local_cli
                            .submit_git_with_root(&env_id, kind, *query, root)
                    }
                    other => self.local_cli.submit(&env_id, kind, other),
                };
                match res {
                    Ok(job_id) => Ok(HubResponse::LocalCliJobSubmitted { job_id }),
                    Err(err) => Ok(HubResponse::Error(err.to_string())),
                }
            }
            HubRequest::PollLocalCliJob { env_id, job_id } => {
                let kind = self.env.summary().kind;
                if env_id != self.env.id() {
                    return Ok(HubResponse::Error(format!("Unknown environment `{env_id}`.")));
                }
                if let Some(pending) = self.local_cli.take_pending_project_reconcile(job_id) {
                    self.reconcile_standalone_project_job(pending);
                }
                match self.local_cli.poll(&env_id, kind, job_id) {
                    Ok(status) => Ok(HubResponse::LocalCliJob(status)),
                    Err(err) => Ok(HubResponse::Error(err.to_string())),
                }
            }
            HubRequest::GetCapabilities { env_id, refresh } => {
                let kind = self.env.summary().kind;
                if env_id != self.env.id() {
                    return Ok(HubResponse::Error(format!("Unknown environment `{env_id}`.")));
                }
                if refresh && kind == EnvironmentKind::Local && env_id == "local" {
                    self.local_cli.invalidate_capabilities(&env_id);
                }
                Ok(HubResponse::Capabilities(
                    self.local_cli.cached_capabilities(&env_id, kind),
                ))
            }
            HubRequest::ResolveThreadCheckout { env_id, thread_id } => {
                match self.fetch_local_review_inputs(&env_id, &thread_id) {
                    Ok((kind, thread, shell)) => {
                        match crate::review::resolve_thread_checkout(
                            &env_id,
                            kind,
                            &thread,
                            &shell,
                            &crate::review::SnapshotLimits::default(),
                        ) {
                            Ok((resolved, _)) => Ok(HubResponse::ThreadCheckout(resolved)),
                            Err(err) => Ok(HubResponse::Error(err.to_string())),
                        }
                    }
                    Err(err) => Ok(HubResponse::Error(err)),
                }
            }
            HubRequest::CaptureReviewSnapshot {
                env_id,
                thread_id,
                request,
            } => match self.fetch_local_review_inputs(&env_id, &thread_id) {
                Ok((kind, thread, shell)) => {
                    match crate::review::capture_review_snapshot(
                        &env_id, kind, &thread, &shell, &request,
                    ) {
                        Ok(snapshot) => Ok(HubResponse::ReviewSnapshot(Box::new(snapshot))),
                        Err(err) => Ok(HubResponse::Error(err.to_string())),
                    }
                }
                Err(err) => Ok(HubResponse::Error(err)),
            },
            HubRequest::Shutdown => {
                self.pending_events.push_back(HubEvent::Shutdown);
                Ok(HubResponse::Ok)
            }
        }
    }

    fn poll_event(&mut self, timeout: Duration) -> Result<Option<HubEvent>, String> {
        for pending in self.local_cli.take_all_pending_project_reconciles() {
            self.reconcile_standalone_project_job(pending);
        }
        for update in self.local_cli.drain_completed() {
            if update.env_id == self.env.id() {
                self.pending_events
                    .push_back(HubEvent::LocalCliJobUpdated(update));
            }
        }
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
                EnvEvent::ConnectionChanged { connected, message } => {
                    if env_id == "local" {
                        self.local_cli.invalidate_capabilities(&env_id);
                    }
                    if let Some(msg) = message {
                        self.pending_events.push_back(if connected {
                            HubEvent::Notice(msg)
                        } else {
                            HubEvent::Error(msg)
                        });
                    }
                }
            }
        }
        Ok(self.pending_events.pop_front())
    }
}

mod launch;
pub use launch::run_standalone;
