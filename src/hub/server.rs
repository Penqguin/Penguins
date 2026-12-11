//! Session-scoped Penguins Hub daemon over a local Unix socket (ADR-0007).
//!
//! # Architecture & Contracts
//! - **Single-instance lock & verified cleanup:** Holds a [`super::SessionLock`] across stale-socket
//!   validation (`is_socket_file`), bind, `0600` protection, serve, and unlink.
//! - **Nonblocking fanout & clean disconnect:** Every client owns a bounded outbound channel
//!   (`OUTBOUND_QUEUE_CAP`) drained by a dedicated writer thread, so a slow pane can never block
//!   internal Hub state or freeze the Hub. Disconnects immediately unregister subscribers and release
//!   unused upstream thread subscriptions.
//! - **Targeted routing (ADR-0008):** `SwitchPaneTarget` routes exclusively to `is_browse`
//!   Thread panes (never clobbering dedicated Thread windows or side-by-side splits).
//!   `ThreadUpdated` routes only to panes bound to that `(env_id, thread_id)`, and `SidebarUpdated`
//!   routes only to Sidebar subscribers.
//! - **Triage overlay & ADR-0003:** Stamps [`TriageEngine::thread_attention`] onto every
//!   `ThreadSnapshotData` returned to panes, rechecks a fresh [`crate::requests::RequestSnapshot`] before
//!   dispatching `RespondRequest`, maps `Unconfirmed` / `Transport` errors consistently to
//!   `RequestDispatchResult::Unconfirmed`, and updates `TriageEngine` immediately on resolution.

use super::{acquire_session_lock, is_socket_file, socket_path};
use crate::env::{EnvEvent, Environment, EnvironmentError};
use crate::protocol::*;
use crate::requests::RequestState;
use crate::tmux::TmuxRunner;
use crate::tmux::layout::TmuxLayout;
use crate::tmux::shell::{
    is_clean_worktree, list_active_shell_jobs, posix_quote, remove_clean_local_worktree,
    spawn_companion_in_window,
};
use crate::triage::TriageEngine;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, SyncSender, TrySendError},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const OUTBOUND_QUEUE_CAP: usize = 64;
const SESSION_STARTUP_GRACE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
enum SubscriberRole {
    Sidebar,
    ThreadPane {
        pane_id: String,
        is_browse: bool,
        env_id: String,
        thread_id: Option<String>,
    },
}

struct Subscriber {
    id: u64,
    role: SubscriberRole,
    tx: SyncSender<HubWireMessage>,
}

enum OutboundTarget {
    AllSidebars,
    BrowsePanes,
    ThreadPanes { env_id: String, thread_id: String },
    AllSubscribers,
}

struct Core {
    environments: HashMap<String, Box<dyn Environment>>,
    triage: TriageEngine,
    subscribers: Vec<Subscriber>,
    stopping: Arc<AtomicBool>,
    tmux: Option<Box<dyn TmuxRunner>>,
    session: String,
    sidebar_width: u16,
    socket_path: PathBuf,
    pane_counter: u64,
    inspected_shell_jobs: HashMap<(u64, String), Vec<String>>,
}

/// Background Hub daemon serving Sidebar and Thread pane clients over a Unix socket.
pub struct HubServer {
    core: Arc<Mutex<Core>>,
    socket_path: PathBuf,
    stopping: Arc<AtomicBool>,
    next_client_id: AtomicU64,
}

impl HubServer {
    /// Creates a Hub bound to `path` with the given [`Environment`] instances (no tmux integration).
    pub fn new(path: impl Into<PathBuf>, environments: Vec<Box<dyn Environment>>) -> Self {
        let socket_path = path.into();
        let mut triage = TriageEngine::default();
        let mut map = HashMap::new();
        for mut env in environments {
            triage.set_environment(env.summary());
            if let Ok(snapshot) = env.fetch_shell() {
                triage.update_shell(env.id(), snapshot);
            }
            map.insert(env.id().to_owned(), env);
        }
        let stopping = Arc::new(AtomicBool::new(false));
        Self {
            core: Arc::new(Mutex::new(Core {
                environments: map,
                triage,
                subscribers: Vec::new(),
                stopping: stopping.clone(),
                tmux: None,
                session: "penguins".into(),
                sidebar_width: 30,
                socket_path: socket_path.clone(),
                pane_counter: 0,
                inspected_shell_jobs: HashMap::new(),
            })),
            socket_path,
            stopping,
            next_client_id: AtomicU64::new(1),
        }
    }

    /// Creates a Hub scoped to a tmux server/session and backed by `runner`.
    pub fn for_tmux(
        tmux_socket: Option<&str>,
        session: &str,
        environments: Vec<Box<dyn Environment>>,
        runner: Box<dyn TmuxRunner>,
    ) -> Result<Self, String> {
        let path = socket_path(tmux_socket, session)?;
        let server = Self::new(path, environments);
        if let Ok(mut core) = server.core.lock() {
            core.tmux = Some(runner);
            core.session = session.into();
        }
        Ok(server)
    }

    /// Attaches a custom [`TmuxRunner`], session name, and configured Sidebar width.
    pub fn with_tmux(self, session: impl Into<String>, runner: Box<dyn TmuxRunner>) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.tmux = Some(runner);
            core.session = session.into();
        }
        self
    }

    /// Sets the Sidebar column width applied when promoting dedicated Thread windows.
    pub fn with_sidebar_width(self, width: u16) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.sidebar_width = width.max(20);
        }
        self
    }

    /// Returns the Unix domain socket path owned by this Hub.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Signals the Hub accept loop to exit cleanly and unblocks any pending accept.
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.socket_path);
    }

    /// Runs the Hub accept and environment-polling loop until stopped or its tmux session exits.
    ///
    /// # Errors
    /// Returns an error if another Hub holds the session lock, if a non-socket entry occupies
    /// `socket_path`, or if binding / `0600` chmod fails.
    pub fn run(&self) -> Result<(), String> {
        let _lock = acquire_session_lock(&self.socket_path)?;
        if self.socket_path.exists() {
            if !is_socket_file(&self.socket_path) {
                return Err(format!(
                    "Refusing to remove non-socket path `{}`.",
                    self.socket_path.display()
                ));
            }
            std::fs::remove_file(&self.socket_path)
                .map_err(|e| format!("remove stale Hub socket: {e}"))?;
        }
        let listener =
            UnixListener::bind(&self.socket_path).map_err(|e| format!("bind Hub socket: {e}"))?;
        set_socket_mode(&self.socket_path)?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;

        let started_at = Instant::now();
        let mut session_seen_alive = false;
        let mut session_terminated = false;
        let mut last_session_check = Instant::now();
        let mut workers: Vec<(UnixStream, JoinHandle<()>)> = Vec::new();

        while !self.stopping.load(Ordering::Relaxed) {
            workers.retain(|(_, handle)| !handle.is_finished());
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let shutdown_handle = stream.try_clone().ok();
                    let client_id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
                    let core = self.core.clone();
                    let handle = thread::spawn(move || {
                        let _ = client_loop(client_id, core, stream);
                    });
                    if let Some(conn) = shutdown_handle {
                        workers.push((conn, handle));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    poll_environments(&self.core);
                    if last_session_check.elapsed() >= Duration::from_secs(1) {
                        last_session_check = Instant::now();
                        if should_stop_for_dead_session(
                            &self.core,
                            &mut session_seen_alive,
                            started_at,
                        ) {
                            session_terminated = true;
                            self.stopping.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(format!("accept Hub client: {e}")),
            }
        }

        if let Ok(mut core) = self.core.lock() {
            // Only emit `HubEvent::Shutdown` (which terminates panes) when the owning tmux
            // session itself ended. Orderly Hub shutdown/restart emits a reconnect notice so
            // panes remain alive, preserve drafts/pending responses, and reconnect cleanly.
            let final_event = if session_terminated {
                HubEvent::Shutdown
            } else {
                HubEvent::Notice("Penguins Hub stopped — reconnecting…".into())
            };
            send_to_targets(&mut core, &[(OutboundTarget::AllSubscribers, final_event)]);
            core.subscribers.clear();
        }
        for (conn, handle) in workers {
            // Half-close only the read side so client_loop exits its read loop, drops `tx`,
            // and joins `writer_handle`, flushing the final event before the socket closes.
            let _ = conn.shutdown(Shutdown::Read);
            let _ = handle.join();
            let _ = conn.shutdown(Shutdown::Both);
        }
        if is_socket_file(&self.socket_path) {
            let _ = std::fs::remove_file(&self.socket_path);
        }
        Ok(())
    }
}

fn should_stop_for_dead_session(
    core: &Arc<Mutex<Core>>,
    seen_alive: &mut bool,
    started_at: Instant,
) -> bool {
    let Ok(core) = core.lock() else {
        return false;
    };
    let Some(runner) = core.tmux.as_ref() else {
        return false;
    };
    let layout = TmuxLayout::new(runner, core.session.clone());
    if layout.has_session() {
        *seen_alive = true;
        false
    } else if *seen_alive {
        true
    } else {
        started_at.elapsed() >= SESSION_STARTUP_GRACE && core.subscribers.is_empty()
    }
}

#[cfg(unix)]
fn set_socket_mode(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("protect Hub socket: {e}"))
}

fn client_loop(client_id: u64, core: Arc<Mutex<Core>>, stream: UnixStream) -> Result<(), String> {
    let mut writer_stream = stream.try_clone().map_err(|e| e.to_string())?;
    let _ = writer_stream.set_write_timeout(Some(Duration::from_millis(250)));
    let (tx, rx) = mpsc::sync_channel::<HubWireMessage>(OUTBOUND_QUEUE_CAP);
    let writer_handle = thread::spawn(move || {
        while let Ok(message) = rx.recv() {
            let Ok(mut buf) = serde_json::to_vec(&message) else {
                continue;
            };
            buf.push(b'\n');
            if writer_stream
                .write_all(&buf)
                .and_then(|_| writer_stream.flush())
                .is_err()
            {
                break;
            }
        }
    });

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut result = Ok(());
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let wire: HubWireMessage = match serde_json::from_str(&line) {
                    Ok(wire) => wire,
                    Err(e) => {
                        result = Err(format!("invalid Hub request: {e}"));
                        break;
                    }
                };
                if let HubWireMessage::Request { id, request } = wire {
                    let response = handle_request(client_id, &core, request, &tx);
                    if tx.send(HubWireMessage::Response { id, response }).is_err() {
                        break;
                    }
                }
            }
            Err(e) => {
                result = Err(e.to_string());
                break;
            }
        }
    }

    unregister_subscriber(client_id, &core);
    drop(tx);
    let _ = writer_handle.join();
    result
}

fn release_unwatched_threads(core: &mut Core, candidates: Vec<(String, String)>) {
    for (env_id, tid) in candidates {
        let still_watched = core.subscribers.iter().any(|sub| {
            matches!(
                &sub.role,
                SubscriberRole::ThreadPane { env_id: e, thread_id: Some(t), .. }
                    if e == &env_id && t == &tid
            )
        });
        if !still_watched && let Some(env) = core.environments.get_mut(&env_id) {
            let _ = env.unsubscribe_thread(&tid);
        }
    }
}

fn unregister_subscriber(client_id: u64, core: &Arc<Mutex<Core>>) {
    let Ok(mut core) = core.lock() else {
        return;
    };
    let mut removed_threads = Vec::new();
    core.subscribers.retain(|sub| {
        if sub.id == client_id {
            if let SubscriberRole::ThreadPane {
                env_id,
                thread_id: Some(tid),
                ..
            } = &sub.role
            {
                removed_threads.push((env_id.clone(), tid.clone()));
            }
            false
        } else {
            true
        }
    });
    core.inspected_shell_jobs
        .retain(|(cid, _), _| *cid != client_id);
    release_unwatched_threads(&mut core, removed_threads);
}

fn register_subscriber(
    core: &mut Core,
    client_id: u64,
    role: SubscriberRole,
    tx: &SyncSender<HubWireMessage>,
) {
    let mut displaced = Vec::new();
    if let Some(existing) = core.subscribers.iter_mut().find(|s| s.id == client_id) {
        if let SubscriberRole::ThreadPane {
            env_id: old_env,
            thread_id: Some(old_tid),
            ..
        } = &existing.role
        {
            let still_same = matches!(
                &role,
                SubscriberRole::ThreadPane {
                    env_id: new_env,
                    thread_id: Some(new_tid),
                    ..
                } if new_env == old_env && new_tid == old_tid
            );
            if !still_same {
                displaced.push((old_env.clone(), old_tid.clone()));
            }
        }
        existing.role = role;
    } else {
        core.subscribers.push(Subscriber {
            id: client_id,
            role,
            tx: tx.clone(),
        });
    }
    if !displaced.is_empty() {
        release_unwatched_threads(core, displaced);
    }
}

fn send_to_targets(core: &mut Core, items: &[(OutboundTarget, HubEvent)]) {
    let mut dead_ids = HashSet::new();
    for (target, event) in items {
        let wire = HubWireMessage::Event {
            event: event.clone(),
        };
        for sub in core.subscribers.iter() {
            let matches = match (target, &sub.role) {
                (OutboundTarget::AllSubscribers, _) => true,
                (OutboundTarget::AllSidebars, SubscriberRole::Sidebar) => true,
                (
                    OutboundTarget::BrowsePanes,
                    SubscriberRole::ThreadPane {
                        is_browse: true, ..
                    },
                ) => true,
                (
                    OutboundTarget::ThreadPanes { env_id, thread_id },
                    SubscriberRole::ThreadPane {
                        env_id: sub_env,
                        thread_id: Some(sub_tid),
                        ..
                    },
                ) => sub_env == env_id && sub_tid == thread_id,
                _ => false,
            };
            if matches {
                match sub.tx.try_send(wire.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Disconnected(_)) => {
                        dead_ids.insert(sub.id);
                    }
                    Err(TrySendError::Full(_)) => {
                        // Drop update for a stalled client rather than blocking the Hub.
                    }
                }
            }
        }
    }
    if !dead_ids.is_empty() {
        let mut removed_threads = Vec::new();
        core.subscribers.retain(|s| {
            if dead_ids.contains(&s.id) {
                if let SubscriberRole::ThreadPane {
                    env_id,
                    thread_id: Some(tid),
                    ..
                } = &s.role
                {
                    removed_threads.push((env_id.clone(), tid.clone()));
                }
                false
            } else {
                true
            }
        });
        release_unwatched_threads(core, removed_threads);
    }
}

fn overlay_triage_attention(triage: &TriageEngine, snap: &mut ThreadSnapshotData) {
    if let Some(att) = triage.thread_attention(&snap.meta.env_id, &snap.meta.thread_id) {
        snap.attention = att;
    }
}

fn handle_request(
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
            let is_browse = pane_id == "browse" || pane_id.starts_with("browse-");
            register_subscriber(
                &mut core,
                client_id,
                SubscriberRole::ThreadPane {
                    pane_id,
                    is_browse,
                    env_id: env_id.clone(),
                    thread_id: thread_id.clone(),
                },
                tx,
            );
            let result = if let Some(id) = thread_id {
                core.environments
                    .get_mut(&env_id)
                    .ok_or(EnvironmentError::Unavailable("Unknown environment".into()))
                    .and_then(|e| {
                        let _ = e.subscribe_thread(&id);
                        e.fetch_thread(&id)
                    })
                    .map(|mut snap| {
                        overlay_triage_attention(&core.triage, &mut snap);
                        Some(snap)
                    })
            } else {
                Ok(None)
            };
            match result {
                Ok(thread) => HubResponse::Thread(thread),
                Err(e) => HubResponse::Error(e.to_string()),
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
        HubRequest::CheckShellJobs {
            env_id: _,
            thread_id,
        } => match core.tmux.as_deref() {
            Some(runner) => match list_active_shell_jobs(runner, &core.session, &thread_id) {
                Ok(jobs) => {
                    core.inspected_shell_jobs
                        .insert((client_id, thread_id), jobs.clone());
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
    let inspected_jobs = core
        .inspected_shell_jobs
        .remove(&(client_id, thread_id.to_owned()));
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

fn poll_environments(core: &Arc<Mutex<Core>>) {
    let Ok(mut core) = core.lock() else {
        return;
    };
    let ids: Vec<_> = core.environments.keys().cloned().collect();
    let mut outgoing: Vec<(OutboundTarget, HubEvent)> = Vec::new();
    for env_id in ids {
        let Some(env) = core.environments.get_mut(&env_id) else {
            continue;
        };
        if let Ok(events) = env.poll_events(Duration::ZERO) {
            for event in events {
                match event {
                    EnvEvent::ShellUpdated(snapshot) => {
                        core.triage.update_shell(&env_id, snapshot);
                        outgoing.push((
                            OutboundTarget::AllSidebars,
                            HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                        ));
                    }
                    EnvEvent::ThreadUpdated(mut snapshot) => {
                        let meta = snapshot.meta.clone();
                        core.triage.update_thread(crate::env::ThreadShellRecord {
                            meta,
                            pending_request_ids: snapshot
                                .pending_requests
                                .iter()
                                .map(|request| request.id().to_owned())
                                .collect(),
                            queued_count: snapshot.queued_messages.len(),
                            last_run_failed: snapshot.meta.status == "failed",
                        });
                        overlay_triage_attention(&core.triage, &mut snapshot);
                        let target_env = snapshot.meta.env_id.clone();
                        let target_tid = snapshot.meta.thread_id.clone();
                        outgoing.push((
                            OutboundTarget::ThreadPanes {
                                env_id: target_env,
                                thread_id: target_tid,
                            },
                            HubEvent::ThreadUpdated(snapshot),
                        ));
                        outgoing.push((
                            OutboundTarget::AllSidebars,
                            HubEvent::SidebarUpdated(core.triage.sidebar_snapshot()),
                        ));
                    }
                    EnvEvent::ConnectionChanged {
                        connected: _,
                        message: Some(message),
                    } => outgoing.push((OutboundTarget::AllSubscribers, HubEvent::Notice(message))),
                    EnvEvent::ConnectionChanged { .. } => {}
                }
            }
        }
    }
    send_to_targets(&mut core, &outgoing);
}
