//! Local T3 Code WebSocket [`Environment`] adapter (ADR-0001, ADR-0006).
//!
//! # Contracts & Lifecycle
//! - **Validated destination before auth issuance:** [`LocalEnvironment::discover`] reads
//!   `$T3CODE_HOME/userdata/server-runtime.json`, validates the loopback origin *before*
//!   issuing a scoped bearer session via [`ReadSession`], and holds that RAII guard so even
//!   a failed initial handshake revokes the issued session.
//! - **No silent plaintext downgrade or remote token overwrite:** Caller-provided bearer tokens
//!   (`connect_to` / `connect_remote`) are never replaced with local `t3 auth session` tokens,
//!   and non-loopback `http://` origins are rejected (remote credentials require `https://`/`wss://`).
//! - **Non-hanging snapshots & durable streaming (ADR-0001):** Subscription snapshots return as
//!   soon as the initial `kind == "snapshot"` chunk arrives (with a bounded deadline), keep
//!   durable shell/thread subscription intent across reconnects and token rotation, and apply
//!   live incremental deltas (`project.*`, `thread.*`, `message.updated`, `run.updated`,
//!   `runtime-request.updated`, `turn-item.updated`) directly to cached snapshots.
//! - **Zero-duration polling:** [`Environment::poll_events`] with `Duration::ZERO` uses
//!   `set_nonblocking(true)` rather than passing a zero timeout to `TcpStream::set_read_timeout`.
//! - **Pinned v0.1.14 RPC schemas & ADR-0003 error taxonomy:** Uses `orchestration.launchThread`,
//!   `message.dispatch` (with `attachments` & `deliveryIntent`), `thread.metadata.update`,
//!   `queued-run.*`, and classifies Effect `Interrupt`/timeouts/disconnects as
//!   [`EnvironmentError::Unconfirmed`] while reserving [`EnvironmentError::Rejected`] for
//!   definitive server `Fail` responses.

use super::rpc::{RpcFrame, RpcTracker, RpcUpdate};
use super::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use crate::models::{ContextUsage, catalog_entries, default_selection};
use crate::protocol::*;
use crate::requests::{RequestSnapshot, Requests};
use crate::skills::{Skill, merge_skills, scan_local_skills};
use crate::t3::ReadSession;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tungstenite::client::{IntoClientRequest, client};
use tungstenite::http::header::AUTHORIZATION;
use tungstenite::{Message, WebSocket};

type Socket = WebSocket<TcpStream>;

const RPC_DEADLINE: Duration = Duration::from_secs(10);
const SHELL_SUB_KEY: &str = "shell";
const SCOPES: [&str; 6] = [
    "orchestration:read",
    "orchestration:operate",
    "source-control:write",
    "providers:manage",
    "settings:write",
    "filesystem:read",
];

#[derive(Deserialize)]
struct RuntimeFile {
    origin: String,
}

enum AuthKind {
    /// Locally issued session revoked automatically on Drop and rotated before TTL expiry.
    ManagedLocal(ReadSession),
    /// Caller-supplied static bearer token (tests or paired remote Environment).
    Provided(String),
}

impl AuthKind {
    fn token(&self) -> &str {
        match self {
            Self::ManagedLocal(session) => &session.token,
            Self::Provided(token) => token,
        }
    }

    fn is_managed_local(&self) -> bool {
        matches!(self, Self::ManagedLocal(_))
    }
}

/// Persistent multiplexed WebSocket [`Environment`] adapter for T3 Code v0.1.14+.
pub struct LocalEnvironment {
    id: String,
    label: String,
    origin: String,
    kind: EnvironmentKind,
    ssh_host: Option<String>,
    socket: Socket,
    auth: AuthKind,
    auth_created: Instant,
    tracker: RpcTracker,
    shell_subscribed: bool,
    tracked_threads: BTreeSet<String>,
    pending_events: Vec<EnvEvent>,
    shell: Option<ShellSnapshot>,
    thread_cache: HashMap<String, ThreadSnapshotData>,
    request_trackers: HashMap<String, Requests>,
    connected: bool,
}

impl LocalEnvironment {
    /// Discovers the local T3 Code server, validates loopback connectivity, mints scoped
    /// bearer credentials, and opens a persistent multiplexed WebSocket.
    pub fn discover() -> Result<Self, EnvironmentError> {
        let base = std::env::var_os("T3CODE_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|p| p.join(".t3")))
            .ok_or_else(|| {
                EnvironmentError::Unavailable("Could not locate T3 Code's data directory.".into())
            })?;
        let runtime: RuntimeFile = serde_json::from_slice(
            &std::fs::read(base.join("userdata/server-runtime.json")).map_err(unavailable)?,
        )
        .map_err(|e| {
            EnvironmentError::Unavailable(format!("Could not read T3 runtime metadata: {e}"))
        })?;
        // Validate loopback destination BEFORE minting a bearer session.
        let _ = validate_destination(&runtime.origin, true)?;
        let session = ReadSession::issue_scopes(&SCOPES, "1h")
            .map_err(|e| EnvironmentError::Auth(e.to_string()))?;
        Self::connect_with_auth(
            "local",
            "Local T3",
            runtime.origin,
            EnvironmentKind::Local,
            None,
            AuthKind::ManagedLocal(session),
        )
    }

    /// Connects to a local or test T3 WebSocket origin using caller-supplied bearer auth.
    pub fn connect_to(
        id: impl Into<String>,
        label: impl Into<String>,
        origin: impl Into<String>,
        bearer_token: impl Into<String>,
    ) -> Result<Self, EnvironmentError> {
        let id = id.into();
        let kind = if id == "local" {
            EnvironmentKind::Local
        } else {
            EnvironmentKind::Remote
        };
        Self::connect_with_auth(
            id,
            label,
            origin.into(),
            kind,
            None,
            AuthKind::Provided(bearer_token.into()),
        )
    }

    /// Connects to a remote T3 Code server with caller-supplied bearer auth and optional `ssh_host`.
    ///
    /// Non-loopback origins must use `https://` or `wss://` (plaintext `http://` is rejected).
    pub fn connect_remote(
        id: impl Into<String>,
        label: impl Into<String>,
        origin: impl Into<String>,
        bearer_token: impl Into<String>,
        ssh_host: Option<String>,
    ) -> Result<Self, EnvironmentError> {
        Self::connect_with_auth(
            id,
            label,
            origin.into(),
            EnvironmentKind::Remote,
            ssh_host,
            AuthKind::Provided(bearer_token.into()),
        )
    }

    fn connect_with_auth(
        id: impl Into<String>,
        label: impl Into<String>,
        origin: String,
        kind: EnvironmentKind,
        ssh_host: Option<String>,
        auth: AuthKind,
    ) -> Result<Self, EnvironmentError> {
        let require_loopback = auth.is_managed_local();
        let socket = connect(&origin, auth.token(), require_loopback)?;
        Ok(Self {
            id: id.into(),
            label: label.into(),
            origin,
            kind,
            ssh_host,
            socket,
            auth,
            auth_created: Instant::now(),
            tracker: RpcTracker::default(),
            shell_subscribed: false,
            tracked_threads: BTreeSet::new(),
            pending_events: Vec::new(),
            shell: None,
            thread_cache: HashMap::new(),
            request_trackers: HashMap::new(),
            connected: true,
        })
    }

    fn ensure_authenticated(&mut self) -> Result<(), EnvironmentError> {
        if !self.connected {
            return self.reconnect();
        }
        if !self.auth.is_managed_local()
            || self.auth_created.elapsed() < Duration::from_secs(55 * 60)
        {
            return Ok(());
        }
        // Rotate managed local session cleanly: mint new session, connect, then swap so old
        // session revokes on Drop, and replay all durable subscriptions.
        let new_session = ReadSession::issue_scopes(&SCOPES, "1h")
            .map_err(|e| EnvironmentError::Auth(e.to_string()))?;
        let new_socket = connect(&self.origin, &new_session.token, true)?;
        self.socket = new_socket;
        self.auth = AuthKind::ManagedLocal(new_session);
        self.auth_created = Instant::now();
        self.tracker = RpcTracker::default();
        self.resubscribe_all()?;
        Ok(())
    }

    fn resubscribe_all(&mut self) -> Result<(), EnvironmentError> {
        if self.shell_subscribed {
            let (_, frame) =
                self.tracker
                    .subscribe(SHELL_SUB_KEY, "orchestration.subscribeShell", json!({}));
            write_frame(&mut self.socket, frame)?;
        }
        let threads: Vec<String> = self.tracked_threads.iter().cloned().collect();
        for tid in threads {
            let key = thread_sub_key(&tid);
            let (_, frame) = self.tracker.subscribe(
                key,
                "orchestration.subscribeThread",
                json!({"threadId": tid, "acceptBoundedSnapshot": true}),
            );
            write_frame(&mut self.socket, frame)?;
        }
        Ok(())
    }

    /// Sends a unary RPC and waits up to [`RPC_DEADLINE`] for its `Exit` frame.
    fn rpc(&mut self, tag: &str, payload: Value) -> Result<Vec<Value>, EnvironmentError> {
        self.ensure_authenticated()?;
        let (id, frame) = self.tracker.begin(tag, payload);
        write_frame(&mut self.socket, frame)?;
        let deadline = Instant::now() + RPC_DEADLINE;
        let mut values = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let cancel = self.tracker.cancel(&id);
                let _ = write_frame(&mut self.socket, cancel);
                return Err(EnvironmentError::Unconfirmed(format!(
                    "Timed out waiting for T3 RPC `{tag}` confirmation."
                )));
            }
            let _ = self.socket.get_ref().set_nonblocking(false);
            let _ = self
                .socket
                .get_ref()
                .set_read_timeout(Some(remaining.min(Duration::from_millis(250))));
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(error)) if is_timeout(&error) => continue,
                Err(error) => {
                    self.connected = false;
                    return Err(EnvironmentError::Unconfirmed(format!(
                        "The T3 connection ended before `{tag}` was confirmed: {error}"
                    )));
                }
            };
            let Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&text).map_err(transport)?;
            for (frame_id, update) in self.tracker.accept(&value) {
                match update {
                    RpcUpdate::Chunk(items) if frame_id == id => {
                        write_frame(&mut self.socket, RpcFrame::Ack { id: id.clone() }.encode())?;
                        values.extend(items);
                    }
                    RpcUpdate::Exit(exit) if frame_id == id => {
                        classify_rpc_exit(&exit)?;
                        values.push(exit);
                        return Ok(values);
                    }
                    RpcUpdate::Chunk(items) => {
                        write_frame(
                            &mut self.socket,
                            RpcFrame::Ack {
                                id: frame_id.clone(),
                            }
                            .encode(),
                        )?;
                        let key = self.tracker.key_for_id(&frame_id).map(str::to_owned);
                        for item in items {
                            self.ingest_stream_item(key.as_deref(), &item);
                        }
                    }
                    RpcUpdate::Event(event) => self.ingest_stream_item(None, &event),
                    RpcUpdate::Exit(_) => {}
                }
            }
        }
    }

    /// Opens a streaming subscription (or temporary stream), waits up to [`RPC_DEADLINE`] for the
    /// initial `kind == "snapshot"` item, and returns immediately without waiting for `Exit`.
    ///
    /// When `durable_key` is `None`, sends an Effect `Interrupt` frame to cancel the temporary
    /// stream as soon as the snapshot arrives so the server does not keep an orphan stream open.
    fn subscribe_and_read_snapshot(
        &mut self,
        durable_key: Option<&str>,
        tag: &str,
        payload: Value,
    ) -> Result<Value, EnvironmentError> {
        self.ensure_authenticated()?;
        if let Some(key) = durable_key
            && let Some(old_id) = self.tracker.unsubscribe(key)
        {
            let _ = write_frame(
                &mut self.socket,
                RpcFrame::Interrupt { id: old_id }.encode(),
            );
        }
        let (id, frame) = match durable_key {
            Some(key) => self.tracker.subscribe(key, tag, payload),
            None => self.tracker.begin(tag, payload),
        };
        write_frame(&mut self.socket, frame)?;
        let deadline = Instant::now() + RPC_DEADLINE;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let cancel = self.tracker.cancel(&id);
                let _ = write_frame(&mut self.socket, cancel);
                return Err(EnvironmentError::Unconfirmed(format!(
                    "Timed out waiting for snapshot from `{tag}`."
                )));
            }
            let _ = self.socket.get_ref().set_nonblocking(false);
            let _ = self
                .socket
                .get_ref()
                .set_read_timeout(Some(remaining.min(Duration::from_millis(250))));
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(error)) if is_timeout(&error) => continue,
                Err(error) => {
                    self.connected = false;
                    return Err(EnvironmentError::Unconfirmed(format!(
                        "The T3 connection ended before `{tag}` returned a snapshot: {error}"
                    )));
                }
            };
            let Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&text).map_err(transport)?;
            for (frame_id, update) in self.tracker.accept(&value) {
                match update {
                    RpcUpdate::Chunk(items) if frame_id == id => {
                        write_frame(&mut self.socket, RpcFrame::Ack { id: id.clone() }.encode())?;
                        let mut found = None;
                        for item in items {
                            if item["kind"] == "snapshot" && found.is_none() {
                                found = Some(item);
                            } else {
                                self.ingest_stream_item(durable_key, &item);
                            }
                        }
                        if let Some(snapshot) = found {
                            if durable_key.is_none() {
                                let cancel = self.tracker.cancel(&id);
                                let _ = write_frame(&mut self.socket, cancel);
                            }
                            return Ok(snapshot);
                        }
                    }
                    RpcUpdate::Exit(exit) if frame_id == id => {
                        classify_rpc_exit(&exit)?;
                        return Err(EnvironmentError::Unconfirmed(format!(
                            "`{tag}` ended before emitting a snapshot."
                        )));
                    }
                    RpcUpdate::Chunk(items) => {
                        write_frame(
                            &mut self.socket,
                            RpcFrame::Ack {
                                id: frame_id.clone(),
                            }
                            .encode(),
                        )?;
                        let key = self.tracker.key_for_id(&frame_id).map(str::to_owned);
                        for item in items {
                            self.ingest_stream_item(key.as_deref(), &item);
                        }
                    }
                    RpcUpdate::Event(event) => self.ingest_stream_item(None, &event),
                    RpcUpdate::Exit(_) => {}
                }
            }
        }
    }

    fn command(&mut self, command: Value) -> Result<Value, EnvironmentError> {
        let values = self.rpc("orchestration.dispatchCommand", command)?;
        let exit = values.last().cloned().unwrap_or(Value::Null);
        classify_rpc_exit(&exit)?;
        Ok(rpc_value(&exit))
    }

    fn snapshot_thread(
        &mut self,
        thread_id: &str,
        accept_bounded_snapshot: bool,
        keep_subscribed: bool,
    ) -> Result<Value, EnvironmentError> {
        let key = keep_subscribed.then(|| thread_sub_key(thread_id));
        if keep_subscribed {
            self.tracked_threads.insert(thread_id.to_owned());
        }
        self.subscribe_and_read_snapshot(
            key.as_deref(),
            "orchestration.subscribeThread",
            json!({
                "threadId": thread_id,
                "acceptBoundedSnapshot": accept_bounded_snapshot
            }),
        )
    }

    fn ingest_stream_item(&mut self, sub_key: Option<&str>, item: &Value) {
        let kind = item["kind"].as_str().unwrap_or_default();
        match kind {
            "snapshot" => {
                if item["projection"]["thread"].is_object() {
                    if let Ok(parsed) = parse_thread(&self.id, item, self.shell.as_ref()) {
                        let tid = parsed.meta.thread_id.clone();
                        let mut tracker = Requests::default();
                        let _ = tracker.update(item);
                        self.request_trackers.insert(tid.clone(), tracker);
                        self.thread_cache.insert(tid, parsed.clone());
                        self.pending_events.push(EnvEvent::ThreadUpdated(parsed));
                    }
                } else if let Ok(shell) = parse_shell(&self.id, item) {
                    self.shell = Some(shell.clone());
                    self.pending_events.push(EnvEvent::ShellUpdated(shell));
                }
            }
            "project.updated" => {
                if let Some(project) = value_to_project(&item["project"]) {
                    let shell = self.shell.get_or_insert_with(ShellSnapshot::default);
                    if let Some(slot) = shell.projects.iter_mut().find(|p| p.id == project.id) {
                        *slot = project;
                    } else {
                        shell.projects.push(project);
                    }
                    self.pending_events
                        .push(EnvEvent::ShellUpdated(shell.clone()));
                }
            }
            "project.removed" => {
                if let Some(pid) = item["projectId"].as_str()
                    && let Some(shell) = self.shell.as_mut()
                {
                    shell.projects.retain(|p| p.id != pid);
                    shell.threads.retain(|t| t.meta.project_id != pid);
                    self.pending_events
                        .push(EnvEvent::ShellUpdated(shell.clone()));
                }
            }
            "thread.updated" if item["thread"].is_object() => {
                let record = parse_shell_thread(&self.id, &item["thread"]);
                let archived = item["location"].as_str() == Some("archive");
                let shell = self.shell.get_or_insert_with(ShellSnapshot::default);
                if archived {
                    shell
                        .threads
                        .retain(|t| t.meta.thread_id != record.meta.thread_id);
                } else if let Some(slot) = shell
                    .threads
                    .iter_mut()
                    .find(|t| t.meta.thread_id == record.meta.thread_id)
                {
                    *slot = record;
                } else {
                    shell.threads.push(record);
                }
                self.pending_events
                    .push(EnvEvent::ShellUpdated(shell.clone()));
            }
            "thread.removed" => {
                if let Some(tid) = item["threadId"].as_str()
                    && let Some(shell) = self.shell.as_mut()
                {
                    shell.threads.retain(|t| t.meta.thread_id != tid);
                    self.pending_events
                        .push(EnvEvent::ShellUpdated(shell.clone()));
                }
            }
            "event" | "" if item.get("event").is_some() => {
                self.apply_incremental_thread_event(sub_key, item);
            }
            _ => {}
        }
    }

    fn apply_incremental_thread_event(&mut self, sub_key: Option<&str>, item: &Value) {
        let ev = &item["event"];
        let ev_type = ev["type"].as_str().unwrap_or_default();
        let payload = &ev["payload"];
        let thread_id = payload["threadId"]
            .as_str()
            .or_else(|| sub_key.and_then(|k| k.strip_prefix("thread:")))
            .unwrap_or_default();
        if thread_id.is_empty() {
            return;
        }
        let Some(cached) = self.thread_cache.get_mut(thread_id) else {
            return;
        };
        let mut changed = false;
        match ev_type {
            "message.updated" => {
                if let Some(id) = payload["id"].as_str()
                    && let Some(role) = payload["role"].as_str()
                {
                    let msg = TranscriptMessage {
                        id: id.to_owned(),
                        role: role.to_owned(),
                        text: payload["text"].as_str().unwrap_or_default().to_owned(),
                        run_id: payload["runId"].as_str().map(str::to_owned),
                        streaming: payload["streaming"] == true,
                    };
                    if msg.role == "user"
                        && let Some(rid) = msg.run_id.as_deref()
                        && let Some(queued) =
                            cached.queued_messages.iter_mut().find(|q| q.id == rid)
                        && queued.text != msg.text
                    {
                        queued.text = msg.text.clone();
                        changed = true;
                    }
                    if let Some(slot) = cached.messages.iter_mut().find(|m| m.id == msg.id) {
                        if *slot != msg {
                            *slot = msg;
                            changed = true;
                        }
                    } else {
                        cached.messages.push(msg);
                        changed = true;
                    }
                }
            }
            "run.created" | "run.updated" => {
                let status = payload["status"].as_str().unwrap_or_default();
                let run_id = payload["id"].as_str().map(str::to_owned);
                if matches!(status, "preparing" | "starting" | "running" | "waiting") {
                    if let Some(rid) = &run_id {
                        cached.queued_messages.retain(|q| q.id != *rid);
                    }
                    cached.meta.active_run_id = run_id.or(cached.meta.active_run_id.clone());
                    cached.meta.status = status.to_owned();
                    changed = true;
                } else if matches!(status, "queued" | "held") {
                    // Never clobber the active running turn with a queued follow-up run.
                    if let Some(rid) = run_id {
                        let resolved_text = payload["userMessageId"]
                            .as_str()
                            .and_then(|mid| cached.messages.iter().find(|m| m.id == mid))
                            .or_else(|| {
                                cached
                                    .messages
                                    .iter()
                                    .find(|m| m.run_id.as_deref() == Some(&rid) && m.role == "user")
                            })
                            .map(|m| m.text.clone())
                            .or_else(|| payload["text"].as_str().map(str::to_owned));
                        let held = payload["queueHeld"] == true || status == "held";
                        if let Some(slot) = cached.queued_messages.iter_mut().find(|q| q.id == rid)
                        {
                            if let Some(text) = resolved_text {
                                slot.text = text;
                            }
                            slot.held = held;
                        } else {
                            cached.queued_messages.push(QueuedMessage {
                                id: rid,
                                text: resolved_text.unwrap_or_default(),
                                held,
                            });
                        }
                        changed = true;
                    }
                } else if !status.is_empty() {
                    if let Some(rid) = &run_id {
                        cached.queued_messages.retain(|q| q.id != *rid);
                        if cached.meta.active_run_id.as_deref() == Some(rid.as_str()) {
                            cached.meta.active_run_id = None;
                            cached.meta.status = status.to_owned();
                        } else if cached.meta.active_run_id.is_none() {
                            cached.meta.status = status.to_owned();
                        }
                    } else if cached.meta.active_run_id.is_none() {
                        cached.meta.status = status.to_owned();
                    }
                    changed = true;
                }
            }
            "runtime-request.updated" | "turn-item.updated" => {
                let tracker = self
                    .request_trackers
                    .entry(thread_id.to_owned())
                    .or_default();
                if let Some(reqs) = tracker.update(item) {
                    cached.pending_requests = reqs;
                    changed = true;
                }
                if ev_type == "turn-item.updated"
                    && let Ok(entry) = serde_json::from_value::<ActivityEntry>(payload.clone())
                {
                    if let Some(slot) = cached.activity.iter_mut().find(|a| a.id == entry.id) {
                        *slot = entry;
                    } else {
                        cached.activity.push(entry);
                    }
                    changed = true;
                }
            }
            "thread.metadata.updated" | "thread.updated" => {
                if let Some(title) = payload["title"].as_str() {
                    cached.meta.title = title.to_owned();
                    changed = true;
                }
                if let Some(mode) = payload["runtimeMode"].as_str() {
                    cached.meta.runtime_mode = RuntimeMode::from_t3_str(mode);
                    changed = true;
                }
                if let Some(mode) = payload["interactionMode"].as_str() {
                    cached.meta.interaction_mode = InteractionMode::from_t3_str(mode);
                    changed = true;
                }
            }
            _ => {}
        }
        if changed {
            cached.attention.queued_count = cached.queued_messages.len();
            cached.attention.state = if !cached.pending_requests.is_empty() {
                AttentionState::Blocked
            } else if cached.meta.status == "failed" {
                AttentionState::Failed
            } else if cached.meta.active_run_id.is_some() {
                AttentionState::Working
            } else {
                AttentionState::Idle
            };
            self.pending_events
                .push(EnvEvent::ThreadUpdated(cached.clone()));
        }
    }

    fn reconnect(&mut self) -> Result<(), EnvironmentError> {
        let require_loopback = self.auth.is_managed_local();
        if self.auth.is_managed_local()
            && self.auth_created.elapsed() >= Duration::from_secs(55 * 60)
        {
            let new_session = ReadSession::issue_scopes(&SCOPES, "1h")
                .map_err(|e| EnvironmentError::Auth(e.to_string()))?;
            self.auth = AuthKind::ManagedLocal(new_session);
            self.auth_created = Instant::now();
        }
        let mut last = None;
        for attempt in 0..5 {
            match connect(&self.origin, self.auth.token(), require_loopback) {
                Ok(socket) => {
                    self.socket = socket;
                    self.tracker = RpcTracker::default();
                    self.connected = true;
                    self.resubscribe_all()?;
                    self.pending_events.push(EnvEvent::ConnectionChanged {
                        connected: true,
                        message: None,
                    });
                    return Ok(());
                }
                Err(error) => {
                    last = Some(error);
                    std::thread::sleep(Duration::from_millis(100 * (1 << attempt)));
                }
            }
        }
        self.connected = false;
        Err(last
            .unwrap_or_else(|| EnvironmentError::Unavailable("Could not reconnect to T3.".into())))
    }
}

impl Environment for LocalEnvironment {
    fn id(&self) -> &str {
        &self.id
    }

    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.id.clone(),
            label: self.label.clone(),
            kind: self.kind,
            connected: self.connected,
            ssh_host: self.ssh_host.clone(),
        }
    }

    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        self.shell_subscribed = true;
        let frame = self.subscribe_and_read_snapshot(
            Some(SHELL_SUB_KEY),
            "orchestration.subscribeShell",
            json!({}),
        )?;
        let snapshot = parse_shell(&self.id, &frame)?;
        self.shell = Some(snapshot.clone());
        Ok(snapshot)
    }

    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        let keep = self.tracked_threads.contains(thread_id);
        let frame = self.snapshot_thread(thread_id, true, keep)?;
        let result = parse_thread(&self.id, &frame, self.shell.as_ref())?;
        let mut tracker = Requests::default();
        let _ = tracker.update(&frame);
        self.request_trackers.insert(thread_id.to_owned(), tracker);
        self.thread_cache.insert(thread_id.into(), result.clone());
        Ok(result)
    }

    fn pending_requests_snapshot(
        &mut self,
        thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        // ADR-0003: always fetch a fresh unbounded snapshot (never reusing local cache).
        let frame = self.snapshot_thread(thread_id, false, false)?;
        Requests::snapshot(&frame).map_err(|e| EnvironmentError::Unconfirmed(e.to_string()))
    }

    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        let values = self.rpc("server.getConfig", json!({}))?;
        let config = rpc_value(values.last().unwrap_or(&Value::Null));
        Ok(catalog_entries(&config))
    }

    fn list_skills(
        &mut self,
        project_root: &str,
        provider: Option<&str>,
    ) -> Result<Vec<Skill>, EnvironmentError> {
        let values = self.rpc("server.getConfig", json!({}))?;
        let config = rpc_value(values.last().unwrap_or(&Value::Null));
        let mut server = Vec::new();
        for p in config["providers"].as_array().into_iter().flatten() {
            let matches_provider = provider.is_none_or(|id| {
                p["provider"].as_str() == Some(id) || p["instanceId"].as_str() == Some(id)
            });
            if !matches_provider {
                continue;
            }
            for s in p["skills"].as_array().into_iter().flatten() {
                if let Some(skill) = parse_skill_with_scope(s, "user") {
                    server.push(skill);
                }
            }
            for ws in p["workspaceSnapshots"].as_array().into_iter().flatten() {
                if ws["cwd"].as_str() == Some(project_root) {
                    for s in ws["skills"].as_array().into_iter().flatten() {
                        if let Some(skill) = parse_skill_with_scope(s, "repo") {
                            server.push(skill);
                        }
                    }
                }
            }
        }
        Ok(merge_skills(
            server.into_iter().chain(scan_local_skills(project_root)),
        ))
    }

    fn list_branches(&mut self, project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        let cwd = self
            .shell
            .as_ref()
            .and_then(|s| s.projects.iter().find(|p| p.id == project_id))
            .map(|p| p.workspace_root.clone())
            .unwrap_or_else(|| project_id.into());
        let values = self.rpc("git.listBranches", json!({"cwd": cwd}))?;
        let data = rpc_value(values.last().unwrap_or(&Value::Null));
        let mut branches = Vec::new();
        for b in data["branches"].as_array().into_iter().flatten() {
            if let Some(name) = b["name"].as_str() {
                branches.push(BranchInfo {
                    name: name.into(),
                    is_default: b["isDefault"] == true || b["current"] == true,
                    is_remote: b["isRemote"] == true,
                });
            }
        }
        Ok(branches)
    }

    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        let title = std::path::Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(path)
            .to_owned();
        let value = self.command(json!({
            "type": "project.create",
            "commandId": command_id(),
            "projectId": command_id(),
            "title": title,
            "workspaceRoot": path,
            "createdAt": timestamp(),
        }))?;
        value_to_project(&value)
            .or_else(|| {
                self.fetch_shell()
                    .ok()?
                    .projects
                    .into_iter()
                    .find(|p| p.workspace_root == path)
            })
            .ok_or_else(|| {
                EnvironmentError::Unconfirmed("Project creation was not confirmed.".into())
            })
    }

    fn create_thread(&mut self, spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        let workspace_strategy = match &spec.workspace {
            WorkspaceTarget::CurrentCheckout => json!({"type": "root"}),
            WorkspaceTarget::NewWorktree {
                base_ref,
                branch_name,
            } => {
                let mut obj = json!({"type": "worktree", "baseRef": base_ref});
                if let Some(branch) = branch_name {
                    obj["branch"] = json!(branch);
                }
                obj
            }
        };
        let title = spec
            .prompt
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("New thread");
        let resolved_model = match &spec.model {
            Some(m) => m.clone(),
            None => {
                let catalog = self.list_models()?;
                catalog.first().map(default_selection).ok_or_else(|| {
                    EnvironmentError::Unavailable(
                        "No model available from T3 server config to launch thread.".into(),
                    )
                })?
            }
        };
        let mut model_selection = json!({
            "instanceId": resolved_model.instance_id,
            "model": resolved_model.model,
        });
        if !resolved_model.options.is_empty() {
            model_selection["options"] = json!(resolved_model.options);
        }
        let mut payload = json!({
            "commandId": command_id(),
            "projectId": spec.project_id,
            "title": title,
            "generateTitle": true,
            "modelSelection": model_selection,
            "runtimeMode": spec.runtime_mode.as_t3_str(),
            "interactionMode": spec.interaction_mode.as_t3_str(),
            "workspaceStrategy": workspace_strategy,
        });
        if !spec.prompt.trim().is_empty() {
            payload["initialMessage"] = json!({
                "messageId": command_id(),
                "text": spec.prompt,
                "attachments": [],
            });
        }
        let values = self.rpc("orchestration.launchThread", payload)?;
        let exit = values.last().cloned().unwrap_or(Value::Null);
        classify_rpc_exit(&exit)?;
        let value = rpc_value(&exit);
        value["threadId"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| {
                EnvironmentError::Unconfirmed(
                    "T3 did not return a threadId from launchThread.".into(),
                )
            })
    }

    fn send_message(
        &mut self,
        thread_id: &str,
        text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        let busy = self
            .thread_cache
            .get(thread_id)
            .is_some_and(|t| t.meta.active_run_id.is_some());
        let dispatch_mode = if busy {
            json!({"type": "queue_after_active"})
        } else {
            json!({"type": "start_immediately"})
        };
        let value = self.command(json!({
            "type": "message.dispatch",
            "commandId": command_id(),
            "threadId": thread_id,
            "messageId": command_id(),
            "text": text,
            "attachments": [],
            "deliveryIntent": "auto",
            "dispatchMode": dispatch_mode,
        }))?;
        Ok(SendResult {
            thread_id: thread_id.into(),
            run_id: value["runId"].as_str().map(str::to_owned),
            queued: busy || value["queued"] == true,
        })
    }

    fn interrupt_turn(
        &mut self,
        thread_id: &str,
        run_id: &str,
        hold_queue: bool,
    ) -> Result<(), EnvironmentError> {
        self.command(json!({
            "type": "run.interrupt",
            "commandId": command_id(),
            "threadId": thread_id,
            "runId": run_id,
            "holdQueue": hold_queue,
        }))?;
        Ok(())
    }

    fn respond_request(
        &mut self,
        thread_id: &str,
        request_id: &str,
        response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        let mut command = json!({
            "type": "runtime-request.respond",
            "commandId": command_id(),
            "threadId": thread_id,
            "requestId": request_id,
        });
        match response {
            RequestResponse::Decision { decision } => command["decision"] = json!(decision),
            RequestResponse::Answers { answers } => command["answers"] = Value::Object(answers),
        }
        self.command(command)?;
        Ok(())
    }

    fn set_model(
        &mut self,
        thread_id: &str,
        model: &ModelSelection,
    ) -> Result<(), EnvironmentError> {
        let mut selection = json!({"instanceId": model.instance_id, "model": model.model});
        if !model.options.is_empty() {
            selection["options"] = json!(model.options);
        }
        self.command(json!({
            "type": "thread.model-selection.set",
            "commandId": command_id(),
            "threadId": thread_id,
            "modelSelection": selection,
        }))?;
        Ok(())
    }

    fn set_runtime_mode(
        &mut self,
        thread_id: &str,
        mode: RuntimeMode,
    ) -> Result<(), EnvironmentError> {
        self.command(json!({
            "type": "thread.runtime-mode.set",
            "commandId": command_id(),
            "threadId": thread_id,
            "runtimeMode": mode.as_t3_str(),
        }))?;
        Ok(())
    }

    fn set_interaction_mode(
        &mut self,
        thread_id: &str,
        mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        self.command(json!({
            "type": "thread.interaction-mode.set",
            "commandId": command_id(),
            "threadId": thread_id,
            "interactionMode": mode.as_t3_str(),
        }))?;
        Ok(())
    }

    fn rename_thread(&mut self, thread_id: &str, title: &str) -> Result<(), EnvironmentError> {
        self.command(json!({
            "type": "thread.metadata.update",
            "commandId": command_id(),
            "threadId": thread_id,
            "title": title,
        }))?;
        Ok(())
    }

    fn archive_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.command(json!({
            "type": "thread.archive",
            "commandId": command_id(),
            "threadId": thread_id,
        }))?;
        Ok(())
    }

    fn delete_thread(
        &mut self,
        thread_id: &str,
        _remove_clean_worktree: bool,
    ) -> Result<(), EnvironmentError> {
        // Pinned T3 v0.1.14 `thread.delete` schema takes only commandId + threadId (optional onlyIfUnused).
        // Clean local worktree removal is verified and executed separately by the caller.
        self.command(json!({
            "type": "thread.delete",
            "commandId": command_id(),
            "threadId": thread_id,
        }))?;
        Ok(())
    }

    fn edit_queued_message(
        &mut self,
        thread_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<(), EnvironmentError> {
        self.command(json!({
            "type": "queued-run.edit",
            "commandId": command_id(),
            "threadId": thread_id,
            "runId": message_id,
            "text": text,
        }))?;
        Ok(())
    }

    fn cancel_queued_message(
        &mut self,
        thread_id: &str,
        message_id: &str,
    ) -> Result<(), EnvironmentError> {
        self.command(json!({
            "type": "queued-run.cancel",
            "commandId": command_id(),
            "threadId": thread_id,
            "runId": message_id,
        }))?;
        Ok(())
    }

    fn resume_held_queue(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.command(json!({
            "type": "queue.resume",
            "commandId": command_id(),
            "threadId": thread_id,
        }))?;
        Ok(())
    }

    fn subscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.ensure_authenticated()?;
        self.tracked_threads.insert(thread_id.to_owned());
        let key = thread_sub_key(thread_id);
        if self.tracker.subscription_id(&key).is_some() {
            return Ok(());
        }
        let (_, frame) = self.tracker.subscribe(
            key,
            "orchestration.subscribeThread",
            json!({"threadId": thread_id, "acceptBoundedSnapshot": true}),
        );
        write_frame(&mut self.socket, frame)
    }

    fn unsubscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.tracked_threads.remove(thread_id);
        let key = thread_sub_key(thread_id);
        if let Some(id) = self.tracker.unsubscribe(&key) {
            let _ = write_frame(&mut self.socket, RpcFrame::Interrupt { id }.encode());
        }
        Ok(())
    }

    fn poll_events(&mut self, timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        if !self.pending_events.is_empty() {
            return Ok(std::mem::take(&mut self.pending_events));
        }
        let read_result = if timeout.is_zero() {
            self.socket
                .get_ref()
                .set_nonblocking(true)
                .map_err(transport)?;
            let res = self.socket.read();
            let _ = self.socket.get_ref().set_nonblocking(false);
            res
        } else {
            self.socket
                .get_ref()
                .set_nonblocking(false)
                .map_err(transport)?;
            self.socket
                .get_ref()
                .set_read_timeout(Some(timeout))
                .map_err(transport)?;
            self.socket.read()
        };

        let msg = match read_result {
            Ok(m) => m,
            Err(tungstenite::Error::Io(e)) if is_timeout(&e) => {
                return Ok(Vec::new());
            }
            Err(e) => {
                self.connected = false;
                if matches!(
                    e,
                    tungstenite::Error::ConnectionClosed
                        | tungstenite::Error::AlreadyClosed
                        | tungstenite::Error::Io(_)
                ) {
                    self.reconnect()?;
                    return Ok(std::mem::take(&mut self.pending_events));
                }
                return Err(transport(e));
            }
        };

        if let Message::Text(text) = msg {
            let value: Value = serde_json::from_str(&text).map_err(transport)?;
            for (id, update) in self.tracker.accept(&value) {
                match update {
                    RpcUpdate::Chunk(items) => {
                        write_frame(&mut self.socket, RpcFrame::Ack { id: id.clone() }.encode())?;
                        let key = self.tracker.key_for_id(&id).map(str::to_owned);
                        for item in items {
                            self.ingest_stream_item(key.as_deref(), &item);
                        }
                    }
                    RpcUpdate::Event(event) => self.ingest_stream_item(None, &event),
                    RpcUpdate::Exit(_) => {}
                }
            }
            Ok(std::mem::take(&mut self.pending_events))
        } else {
            Ok(Vec::new())
        }
    }
}

fn thread_sub_key(thread_id: &str) -> String {
    format!("thread:{thread_id}")
}

fn validate_destination(
    origin: &str,
    require_loopback: bool,
) -> Result<SocketAddr, EnvironmentError> {
    let parsed: tungstenite::http::Uri = origin.parse().map_err(transport)?;
    let scheme = parsed.scheme_str().unwrap_or_default();
    let host = parsed
        .host()
        .ok_or_else(|| EnvironmentError::Unavailable("T3 origin has no host.".into()))?;
    let host_unbracketed = host.trim_matches(['[', ']']);
    let ip_opt: Option<IpAddr> = if host_unbracketed == "localhost" {
        Some("127.0.0.1".parse().unwrap())
    } else {
        host_unbracketed.parse().ok()
    };
    let is_loopback = ip_opt.is_some_and(|ip| ip.is_loopback());

    if require_loopback && !is_loopback {
        return Err(EnvironmentError::Auth(
            "Local T3 credentials may only be sent to a loopback origin.".into(),
        ));
    }
    if !is_loopback && matches!(scheme, "http" | "ws") {
        return Err(EnvironmentError::Auth(
            "Refusing to send remote bearer credentials over plaintext http/ws; use https:// or wss://.".into(),
        ));
    }
    if !matches!(scheme, "http" | "ws") {
        return Err(EnvironmentError::Unsupported(format!(
            "TLS transport (`{scheme}://`) is scheduled for Phase 3 remote Environments."
        )));
    }
    let ip = ip_opt.ok_or_else(|| {
        EnvironmentError::Unavailable(
            "Local WebSocket origin must resolve to a loopback IP.".into(),
        )
    })?;
    Ok(SocketAddr::new(ip, parsed.port_u16().unwrap_or(80)))
}

fn connect(origin: &str, token: &str, require_loopback: bool) -> Result<Socket, EnvironmentError> {
    let address = validate_destination(origin, require_loopback)?;
    let tcp = TcpStream::connect_timeout(&address, Duration::from_secs(5)).map_err(unavailable)?;
    tcp.set_read_timeout(Some(Duration::from_millis(250)))
        .map_err(transport)?;
    tcp.set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(transport)?;
    let mut request = format!("ws://{address}/ws?orchestrationProtocol=2")
        .into_client_request()
        .map_err(transport)?;
    request.headers_mut().insert(
        AUTHORIZATION,
        format!("Bearer {token}").parse().map_err(transport)?,
    );
    let (socket, _) = client(request, tcp).map_err(transport)?;
    Ok(socket)
}

fn write_frame(socket: &mut Socket, value: Value) -> Result<(), EnvironmentError> {
    socket
        .send(Message::Text(value.to_string().into()))
        .map_err(transport)
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn command_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let value =
        time ^ ((std::process::id() as u128) << 64) ^ NEXT.fetch_add(1, Ordering::Relaxed) as u128;
    let mut hex = format!("{value:032x}").into_bytes();
    hex[12] = b'4';
    hex[16] = b'8';
    let s = String::from_utf8(hex).unwrap_or_default();
    format!(
        "{}-{}-{}-{}-{}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

fn timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let days = (now.as_secs() / 86_400) as i64;
    let seconds = (now.as_secs() % 86_400) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60,
        now.subsec_millis()
    )
}

fn rpc_value(value: &Value) -> Value {
    value.get("value").cloned().unwrap_or_else(|| value.clone())
}

fn unavailable(e: impl std::fmt::Display) -> EnvironmentError {
    EnvironmentError::Unavailable(e.to_string())
}

fn transport(e: impl std::fmt::Display) -> EnvironmentError {
    EnvironmentError::Transport(e.to_string())
}

/// Classifies an Effect RPC `Exit` payload per ADR-0003:
/// - `Success` / `Done` -> `Ok(())`
/// - `Failure` with `Interrupt` cause -> `EnvironmentError::Unconfirmed`
/// - `Failure` with `Fail` / `Rejected` / `Error` -> `EnvironmentError::Rejected`
/// - Anything ambiguous -> `EnvironmentError::Unconfirmed`
fn classify_rpc_exit(exit: &Value) -> Result<(), EnvironmentError> {
    match exit["_tag"].as_str() {
        Some("Success" | "Done") => Ok(()),
        Some("Failure") => {
            if let Some(causes) = exit["cause"].as_array() {
                if causes.iter().any(|c| c["_tag"] == "Interrupt") {
                    return Err(EnvironmentError::Unconfirmed(
                        "T3 interrupted the request before confirmation.".into(),
                    ));
                }
                if let Some(reason) = causes.iter().find_map(|c| {
                    c["error"]["message"]
                        .as_str()
                        .or_else(|| c["defect"]["message"].as_str())
                        .or_else(|| c["message"].as_str())
                }) {
                    return Err(EnvironmentError::Rejected(reason.to_owned()));
                }
            }
            if let Some(reason) = exit["message"].as_str() {
                return Err(EnvironmentError::Rejected(reason.to_owned()));
            }
            Err(EnvironmentError::Unconfirmed(
                "T3 did not confirm the command. Check the thread before retrying.".into(),
            ))
        }
        Some("Rejected" | "Error") => Err(EnvironmentError::Rejected(
            exit["message"]
                .as_str()
                .unwrap_or("T3 rejected the command.")
                .into(),
        )),
        _ if exit["success"] == true || exit["status"] == "success" => Ok(()),
        _ if exit["success"] == false => Err(EnvironmentError::Rejected(
            exit["message"]
                .as_str()
                .unwrap_or("T3 rejected the command.")
                .into(),
        )),
        _ => Err(EnvironmentError::Unconfirmed(
            "T3 did not confirm the command. Check the thread before retrying.".into(),
        )),
    }
}

fn value_to_project(v: &Value) -> Option<ProjectRecord> {
    Some(ProjectRecord {
        id: v["id"].as_str()?.into(),
        title: v["title"].as_str().unwrap_or("Project").into(),
        workspace_root: v["workspaceRoot"].as_str()?.into(),
        archived: v["archivedAt"].is_string(),
    })
}

fn parse_shell_thread(env_id: &str, v: &Value) -> ThreadShellRecord {
    let meta = parse_meta(env_id, v);
    let mut pending_request_ids: Vec<String> = v["pendingRequestIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    // Pinned T3 v0.1.14 `OrchestrationV2ThreadShell` reports the active pending request via
    // `pendingRuntimeRequest: { id, ... }`.
    if let Some(id) = v["pendingRuntimeRequest"]["id"].as_str()
        && !pending_request_ids.iter().any(|existing| existing == id)
    {
        pending_request_ids.push(id.to_owned());
    }
    ThreadShellRecord {
        meta,
        pending_request_ids,
        queued_count: v["queuedCount"].as_u64().unwrap_or(0) as usize,
        last_run_failed: v["lastRunFailed"] == true || v["lastRunStatus"] == "failed",
    }
}

fn parse_shell(env_id: &str, frame: &Value) -> Result<ShellSnapshot, EnvironmentError> {
    // T3 v0.1.14 `OrchestrationV2ShellStreamItem` uses `snapshot`; accept `projection` for compatibility.
    let p = if frame["snapshot"].is_object() {
        &frame["snapshot"]
    } else {
        &frame["projection"]
    };
    let projects = p["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(value_to_project)
        .collect::<Vec<_>>();
    let threads = p["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| parse_shell_thread(env_id, v))
        .collect();
    let workflows = p["workflows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    Ok(ShellSnapshot {
        projects,
        threads,
        workflows,
    })
}

fn parse_meta(env_id: &str, v: &Value) -> ThreadMeta {
    let model = &v["modelSelection"];
    let options = model["options"]
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, val)| {
                    val.as_str()
                        .map(|s| (k.clone(), s.to_owned()))
                        .or_else(|| val.as_bool().map(|b| (k.clone(), b.to_string())))
                        .or_else(|| val.as_i64().map(|n| (k.clone(), n.to_string())))
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: v["id"]
            .as_str()
            .or_else(|| v["threadId"].as_str())
            .unwrap_or_default()
            .into(),
        project_id: v["projectId"].as_str().unwrap_or_default().into(),
        title: v["title"].as_str().unwrap_or("Untitled").into(),
        status: v["status"].as_str().unwrap_or("idle").into(),
        active_run_id: v["activeRunId"].as_str().map(str::to_owned),
        parent_thread_id: v["parentThreadId"].as_str().map(str::to_owned),
        worktree_path: v["workspacePath"]
            .as_str()
            .or_else(|| v["worktreePath"].as_str())
            .map(str::to_owned),
        branch: v["branch"].as_str().map(str::to_owned),
        model: model
            .get("model")
            .and_then(Value::as_str)
            .map(|m| ModelSelection {
                instance_id: model["instanceId"].as_str().unwrap_or_default().into(),
                model: m.into(),
                options,
            }),
        runtime_mode: RuntimeMode::from_t3_str(v["runtimeMode"].as_str().unwrap_or("full-access")),
        interaction_mode: InteractionMode::from_t3_str(
            v["interactionMode"].as_str().unwrap_or("default"),
        ),
        updated_at: v["updatedAt"].as_str().map(str::to_owned),
    }
}

fn parse_thread(
    env_id: &str,
    frame: &Value,
    shell: Option<&ShellSnapshot>,
) -> Result<ThreadSnapshotData, EnvironmentError> {
    let p = &frame["projection"];
    let thread = &p["thread"];
    let mut meta = parse_meta(env_id, thread);
    let messages: Vec<TranscriptMessage> = p["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some(TranscriptMessage {
                id: v["id"].as_str()?.into(),
                role: v["role"].as_str()?.into(),
                text: v["text"].as_str().unwrap_or_default().into(),
                run_id: v["runId"].as_str().map(str::to_owned),
                streaming: v["streaming"] == true,
            })
        })
        .collect();
    let activity = p["turnItems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    let pending_requests = Requests::snapshot(frame)
        .map(|s| s.requests)
        .unwrap_or_default();

    // Pinned T3 v0.1.14 `OrchestrationV2ThreadProjection` exposes queued/held follow-ups via
    // `projection.runs` (`status == "queued"` + `userMessageId` / `queueHeld`) rather than a
    // pre-materialized `queuedMessages` list; support both formats.
    let mut queued_messages: Vec<QueuedMessage> = p["queuedMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    if let Some(runs) = p["runs"].as_array() {
        if meta.active_run_id.is_none()
            && let Some(active) = runs.iter().rev().find(|r| {
                matches!(
                    r["status"].as_str(),
                    Some("preparing" | "starting" | "running" | "waiting")
                )
            })
        {
            meta.active_run_id = active["id"].as_str().map(str::to_owned);
            if meta.status == "idle"
                && let Some(st) = active["status"].as_str()
            {
                meta.status = st.to_owned();
            }
        }
        if queued_messages.is_empty() {
            let mut queued_runs: Vec<(u64, u64, QueuedMessage)> = Vec::new();
            for run in runs {
                let status = run["status"].as_str().unwrap_or_default();
                if !matches!(status, "queued" | "held") {
                    continue;
                }
                let Some(run_id) = run["id"].as_str() else {
                    continue;
                };
                let text = run["userMessageId"]
                    .as_str()
                    .and_then(|mid| messages.iter().find(|m| m.id == mid))
                    .or_else(|| {
                        messages
                            .iter()
                            .find(|m| m.run_id.as_deref() == Some(run_id) && m.role == "user")
                    })
                    .map(|m| m.text.clone())
                    .or_else(|| run["text"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                let held = run["queueHeld"] == true || status == "held";
                let queue_pos = run["queuePosition"].as_u64().unwrap_or(u64::MAX);
                let ordinal = run["ordinal"].as_u64().unwrap_or(u64::MAX);
                queued_runs.push((
                    queue_pos,
                    ordinal,
                    QueuedMessage {
                        id: run_id.to_owned(),
                        text,
                        held,
                    },
                ));
            }
            queued_runs.sort_by_key(|(pos, ord, _)| (*pos, *ord));
            queued_messages = queued_runs.into_iter().map(|(_, _, q)| q).collect();
        }
    }

    let project_root = p["project"]["workspaceRoot"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            shell.and_then(|s| {
                s.projects
                    .iter()
                    .find(|proj| proj.id == meta.project_id)
                    .map(|proj| proj.workspace_root.clone())
            })
        })
        .unwrap_or_default();

    let context_usage = p["thread"]["contextUsage"]
        .as_object()
        .and_then(|v| serde_json::from_value::<ContextUsage>(Value::Object(v.clone())).ok());
    let attention = ThreadAttention {
        state: if !pending_requests.is_empty() {
            AttentionState::Blocked
        } else if meta.status == "failed" {
            AttentionState::Failed
        } else if meta.active_run_id.is_some() {
            AttentionState::Working
        } else {
            AttentionState::Idle
        },
        has_deferred: false,
        deferred_request_ids: Vec::new(),
        queued_count: queued_messages.len(),
        bubbled_blocked: false,
    };
    Ok(ThreadSnapshotData {
        meta,
        project_root,
        messages,
        activity,
        pending_requests,
        queued_messages,
        context_usage,
        attention,
    })
}

fn parse_skill_with_scope(value: &Value, default_scope: &str) -> Option<Skill> {
    if value["enabled"] == false || value["userInvocable"] == false {
        return None;
    }
    Some(Skill {
        name: value["name"].as_str()?.into(),
        description: value["shortDescription"]
            .as_str()
            .or_else(|| value["description"].as_str())
            .unwrap_or_default()
            .into(),
        scope: value["scope"].as_str().unwrap_or(default_scope).into(),
        path: value["path"].as_str().unwrap_or_default().into(),
    })
}
