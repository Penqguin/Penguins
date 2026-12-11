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

use super::socket_path;
use crate::env::Environment;
use crate::protocol::HubWireMessage;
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
    },
}

pub(super) struct Subscriber {
    pub(super) id: u64,
    pub(super) role: SubscriberRole,
    pub(super) tx: SyncSender<HubWireMessage>,
}

pub(super) enum OutboundTarget {
    AllSidebars,
    BrowsePanes,
    ThreadPanes { env_id: String, thread_id: String },
    AllSubscribers,
}

pub(super) struct Core {
    pub(super) environments: HashMap<String, Box<dyn Environment>>,
    pub(super) triage: TriageEngine,
    pub(super) subscribers: Vec<Subscriber>,
    pub(super) stopping: Arc<AtomicBool>,
    pub(super) tmux: Option<Box<dyn TmuxRunner>>,
    pub(super) session: String,
    pub(super) sidebar_width: u16,
    pub(super) socket_path: PathBuf,
    pub(super) pane_counter: u64,
    pub(super) inspected_shell_jobs: HashMap<(u64, String, String), Vec<String>>,
}

/// Background Hub daemon serving Sidebar and Thread pane clients over a Unix socket.
pub struct HubServer {
    pub(super) core: Arc<Mutex<Core>>,
    pub(super) socket_path: PathBuf,
    pub(super) stopping: Arc<AtomicBool>,
    pub(super) next_client_id: AtomicU64,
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
