//! Session-scoped Penguins Hub daemon over a local Unix socket (ADR-0007).
//!
//! # Architecture & Contracts
//! - **Single-instance lock & verified cleanup:** Holds a [`super::SessionLock`] across stale-socket
//!   validation (`is_socket_file`), bind, `0600` protection, serve, and unlink.
//! - **Bounded workers & fair polling:** Caps concurrent client workers (`MAX_WORKERS = 128`),
//!   clones shutdown handles before spawning, polls upstream Environments on a fair periodic
//!   cadence, and joins/cleans up all workers and sockets even on accept errors.
//! - **Nonblocking fanout & clean disconnect:** Every client owns a bounded outbound channel
//!   (`OUTBOUND_QUEUE_CAP`) drained by a dedicated writer thread, bounding incoming requests at
//!   4 MiB and unblocking the reader if the writer fails. Disconnects immediately unregister
//!   subscribers and release unused upstream thread subscriptions.
//! - **Targeted routing (ADR-0008):** `SwitchPaneTarget` routes exclusively to `is_browse`
//!   Thread panes (never clobbering dedicated Thread windows or side-by-side splits).
//!   `ThreadUpdated` routes only to panes bound to that `(env_id, thread_id)`, and `SidebarUpdated`
//!   routes only to Sidebar subscribers.
//! - **Triage overlay & ADR-0003:** Stamps [`TriageEngine::thread_attention`] onto every
//!   `ThreadSnapshotData` returned to panes, rechecks a fresh [`crate::requests::RequestSnapshot`] before
//!   dispatching `RespondRequest`, maps `Unconfirmed` / `Transport` errors consistently to
//!   `RequestDispatchResult::Unconfirmed`, and updates `TriageEngine` immediately on resolution.

mod dispatch;
mod ipc;
mod lifecycle;
mod navigation;
mod reliability;

use super::socket_path;
use crate::env::local_cli::LocalCliAdapter;
use crate::env::{Environment, EnvironmentError};
use crate::protocol::{EnvironmentKind, HubWireMessage};
use crate::tmux::TmuxRunner;
use crate::triage::TriageEngine;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::SyncSender,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SubscriberRole {
    Sidebar,
    ThreadPane {
        pane_id: String,
        is_browse: bool,
        env_id: String,
        thread_id: Option<String>,
        side_env_id: Option<String>,
        side_thread_id: Option<String>,
    },
    ReviewPane {
        pane_id: String,
        window_id: Option<String>,
        tmux_pane_id: Option<String>,
        env_id: String,
        thread_id: Option<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ClientWindowBinding {
    pub(super) window_id: Option<String>,
    pub(super) tmux_pane_id: Option<String>,
}

pub(super) struct Subscriber {
    pub(super) id: u64,
    pub(super) role: SubscriberRole,
    pub(super) tx: SyncSender<HubWireMessage>,
}

pub(super) enum OutboundTarget {
    AllSidebars,
    BrowsePanes,
    SinglePane { pane_id: String },
    Client { client_id: u64 },
    ThreadPanes { env_id: String, thread_id: String },
    ReviewPanesInWindow { window_id: Option<String> },
    AllSubscribers,
}

pub(super) struct Core {
    pub(super) environments: HashMap<String, Box<dyn Environment>>,
    pub(super) triage: TriageEngine,
    pub(super) subscribers: Vec<Subscriber>,
    pub(super) stopping: Arc<AtomicBool>,
    pub(super) tmux: Option<Box<dyn TmuxRunner>>,
    pub(super) tmux_socket: Option<String>,
    pub(super) session: String,
    pub(super) sidebar_width: u16,
    pub(super) sidebar_command_override: Option<String>,
    pub(super) socket_path: PathBuf,
    pub(super) state_path: Option<PathBuf>,
    pub(super) pane_counter: u64,
    pub(super) last_focused_pane_id: Option<String>,
    pub(super) last_focused_pane_by_window: HashMap<String, String>,
    pub(super) review_return_pane_by_window: HashMap<String, String>,
    pub(super) review_command_override: Option<String>,
    pub(super) review_binary_override: Option<PathBuf>,
    pub(super) pending_review_launch_turn: HashMap<String, (String, String, String)>,
    pub(super) client_windows: HashMap<u64, ClientWindowBinding>,
    pub(super) inspected_shell_jobs: HashMap<(u64, String, String), Vec<String>>,
    pub(super) local_cli: Arc<LocalCliAdapter>,
    pub(super) local_cli_clients: dispatch::local_cli_ops::LocalCliJobOwners,
}

/// Background Hub daemon serving Sidebar and Thread pane clients over a Unix socket.
pub struct HubServer {
    pub(super) core: Arc<Mutex<Core>>,
    pub(super) socket_path: PathBuf,
    pub(super) stopping: Arc<AtomicBool>,
    pub(super) next_client_id: AtomicU64,
    pub(super) transport_limits: super::transport::TransportLimits,
}

impl HubServer {
    /// Creates a Hub bound to `path` with the given [`Environment`] instances (no tmux integration).
    pub fn new(path: impl Into<PathBuf>, environments: Vec<Box<dyn Environment>>) -> Self {
        let socket_path = path.into();
        let mut triage = TriageEngine::default();
        let mut map = HashMap::new();
        for mut env in environments {
            let fetched = env.fetch_shell();
            if env.summary().kind == EnvironmentKind::Remote
                && matches!(fetched, Err(EnvironmentError::Auth(_)))
            {
                // ADR-0013: never register or publish an unauthenticated remote Environment.
                continue;
            }
            triage.set_environment(env.summary());
            if let Ok(snapshot) = fetched {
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
                tmux_socket: None,
                session: "penguins".into(),
                sidebar_width: 30,
                sidebar_command_override: None,
                socket_path: socket_path.clone(),
                state_path: crate::state::WorkspaceState::default_path(),
                pane_counter: 0,
                last_focused_pane_id: None,
                last_focused_pane_by_window: HashMap::new(),
                review_return_pane_by_window: HashMap::new(),
                review_command_override: None,
                review_binary_override: None,
                pending_review_launch_turn: HashMap::new(),
                client_windows: HashMap::new(),
                inspected_shell_jobs: HashMap::new(),
                local_cli: Arc::new(LocalCliAdapter::default_from_env()),
                local_cli_clients: dispatch::local_cli_ops::LocalCliJobOwners::default(),
            })),
            socket_path,
            stopping,
            next_client_id: AtomicU64::new(1),
            transport_limits: super::transport::TransportLimits::default(),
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
            core.tmux_socket = tmux_socket.map(str::to_owned);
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

    /// Sets the tmux server socket name used to scope persisted window state keys.
    pub fn with_tmux_socket(self, tmux_socket: Option<String>) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.tmux_socket = tmux_socket;
        }
        self
    }

    /// Overrides the persisted state file path (or disables persistence with `None`).
    pub fn with_state_path(self, state_path: Option<PathBuf>) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.state_path = state_path;
        }
        self
    }

    /// Sets the Sidebar column width applied when promoting dedicated Thread windows.
    pub fn with_sidebar_width(self, width: u16) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.sidebar_width = width.max(12);
        }
        self
    }

    /// Overrides the shell command spawned for recovered/promoted Sidebar panes (for tests).
    pub fn with_sidebar_command(self, cmd: impl Into<String>) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.sidebar_command_override = Some(cmd.into());
        }
        self
    }

    /// Overrides the shell command spawned for dedicated Review panes (for tests).
    pub fn with_review_command(self, cmd: impl Into<String>) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.review_command_override = Some(cmd.into());
        }
        self
    }

    /// Overrides the Penguins executable path used when spawning `__review` panes (for tests).
    pub fn with_review_binary(self, bin: impl Into<PathBuf>) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.review_binary_override = Some(bin.into());
        }
        self
    }

    /// Injects a shared [`LocalCliAdapter`] (for isolated fake-`t3` tests).
    pub fn with_local_cli(self, adapter: Arc<LocalCliAdapter>) -> Self {
        if let Ok(mut core) = self.core.lock() {
            core.local_cli = adapter;
        }
        self
    }

    /// Overrides the bounded chunked wire transport limits enforced by this Hub server.
    pub fn with_transport_limits(mut self, limits: super::transport::TransportLimits) -> Self {
        self.transport_limits = limits;
        self
    }

    /// Returns the Unix domain socket path owned by this Hub.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Signals the nonblocking Hub accept loop to exit cleanly.
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    /// Runs the Hub accept and environment-polling loop until stopped or its tmux session exits.
    ///
    /// # Errors
    /// Returns an error if another Hub holds the session lock, if a non-socket entry occupies
    /// `socket_path`, or if binding / `0600` chmod fails.
    pub fn run(&self) -> Result<(), String> {
        lifecycle::run_server(self)
    }
}
