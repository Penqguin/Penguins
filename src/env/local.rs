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
//!   durable shell/thread subscription intent across reconnects and token rotation (without
//!   creating phantom new subscriptions on failed subscribes), and apply live incremental deltas
//!   directly to cached snapshots.
//! - **Disconnect & tracker hygiene:** Write, read, and parse failures mark the adapter
//!   disconnected and clean stale tracker entries; reconnect and token rotation resubscribe
//!   before declaring connected.
//! - **Zero-duration polling:** [`Environment::poll_events`] with `Duration::ZERO` uses
//!   `set_nonblocking(true)` rather than passing a zero timeout to `TcpStream::set_read_timeout`.
//! - **Pinned v0.1.14 RPC schemas & ADR-0003 error taxonomy:** Uses `orchestration.launchThread`,
//!   `message.dispatch` (with `attachments` & `deliveryIntent`), `thread.metadata.update`,
//!   `queued-run.*`, and classifies Effect `Interrupt`/timeouts/disconnects/post-send parse
//!   failures as [`EnvironmentError::Unconfirmed`] while reserving [`EnvironmentError::Rejected`]
//!   for definitive server `Fail` responses.

mod decode;
mod events;
mod exchange;
mod transport;

use super::rpc::{RpcFrame, RpcTracker};
use super::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, ReconcileShellSnapshot, SendResult,
    ShellSnapshot,
};
use crate::models::{catalog_entries, default_selection};
use crate::protocol::*;
use crate::requests::{RequestSnapshot, Requests};
use crate::skills::{Skill, merge_skills, scan_local_skills};
use crate::t3::ReadSession;
use decode::{
    classify_rpc_exit, command_id, derive_uuid_variant, parse_skill_with_scope, rpc_value,
    timestamp, value_to_project,
};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use transport::{
    AuthKind, RuntimeFile, SCOPES, SHELL_SUB_KEY, Socket, connect, connect_with_timeout,
    resubscribe_socket, shell_subscription, thread_sub_key, thread_subscription, unavailable,
    validate_destination, write_frame,
};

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
    retried_subscriptions: BTreeSet<String>,
    pending_events: Vec<EnvEvent>,
    shell: Option<ShellSnapshot>,
    thread_cache: HashMap<String, ThreadSnapshotData>,
    request_trackers: HashMap<String, Requests>,
    thread_activity: HashMap<String, ThreadActivity>,
    connected: bool,
    revoked: bool,
    socket_write_failed: bool,
}

struct ThreadActivity {
    project_id: String,
    busy: Option<bool>,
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
            retried_subscriptions: BTreeSet::new(),
            pending_events: Vec::new(),
            shell: None,
            thread_cache: HashMap::new(),
            request_trackers: HashMap::new(),
            thread_activity: HashMap::new(),
            connected: true,
            revoked: false,
            socket_write_failed: false,
        })
    }

    pub(super) fn mark_disconnected(&mut self) {
        self.connected = false;
        self.tracker = RpcTracker::default();
        self.reset_stream_state();
    }

    fn ensure_authenticated(&mut self) -> Result<(), EnvironmentError> {
        if self.revoked {
            return Err(EnvironmentError::Auth(
                "Remote credentials expired or revoked.".into(),
            ));
        }
        if !self.connected {
            return self.reconnect();
        }
        if !self.auth.is_managed_local()
            || self.auth_created.elapsed() < Duration::from_secs(55 * 60)
        {
            return Ok(());
        }
        // Rotate managed local session cleanly: mint new session, connect, and replay
        // durable subscriptions before swapping state so old session revokes on Drop.
        let new_session = ReadSession::issue_scopes(&SCOPES, "1h")
            .map_err(|e| EnvironmentError::Auth(e.to_string()))?;
        let mut new_socket =
            connect(&self.origin, &new_session.token, true).map_err(|err| match err {
                EnvironmentError::Transport(reason) => EnvironmentError::Unavailable(reason),
                other => other,
            })?;
        let mut new_tracker = RpcTracker::default();
        if let Err(err) = resubscribe_socket(
            &mut new_socket,
            &mut new_tracker,
            self.shell_subscribed,
            &self.tracked_threads,
        ) {
            self.mark_disconnected();
            return Err(match err {
                EnvironmentError::Transport(reason) => EnvironmentError::Unavailable(reason),
                other => other,
            });
        }
        self.socket = new_socket;
        self.socket_write_failed = false;
        self.auth = AuthKind::ManagedLocal(new_session);
        self.auth_created = Instant::now();
        self.tracker = new_tracker;
        self.reset_stream_state();
        self.connected = true;
        Ok(())
    }

    fn rpc_checked(&mut self, method: &str, payload: Value) -> Result<Value, EnvironmentError> {
        let values = self.rpc(method, payload)?;
        let exit = values.last().cloned().unwrap_or(Value::Null);
        classify_rpc_exit(&exit)?;
        Ok(rpc_value(&exit))
    }

    fn command(&mut self, command: Value) -> Result<Value, EnvironmentError> {
        self.rpc_checked("orchestration.dispatchCommand", command)
    }

    fn try_connect_once(
        &mut self,
        require_loopback: bool,
        timeout: Duration,
    ) -> Result<(), EnvironmentError> {
        let mut socket =
            connect_with_timeout(&self.origin, self.auth.token(), require_loopback, timeout)?;
        let mut tracker = RpcTracker::default();
        resubscribe_socket(
            &mut socket,
            &mut tracker,
            self.shell_subscribed,
            &self.tracked_threads,
        )?;
        self.socket = socket;
        self.socket_write_failed = false;
        self.tracker = tracker;
        self.reset_stream_state();
        self.connected = true;
        self.pending_events.push(EnvEvent::ConnectionChanged {
            connected: true,
            message: None,
        });
        Ok(())
    }

    fn reconnect(&mut self) -> Result<(), EnvironmentError> {
        if self.revoked {
            return Err(EnvironmentError::Auth(
                "Remote credentials expired or revoked.".into(),
            ));
        }
        let require_loopback = self.auth.is_managed_local();
        let max_attempts = if self.kind == EnvironmentKind::Remote {
            1
        } else {
            5
        };
        if self.auth.is_managed_local()
            && self.auth_created.elapsed() >= Duration::from_secs(55 * 60)
        {
            let new_session = ReadSession::issue_scopes(&SCOPES, "1h")
                .map_err(|e| EnvironmentError::Auth(e.to_string()))?;
            self.auth = AuthKind::ManagedLocal(new_session);
            self.auth_created = Instant::now();
        }
        let mut last = None;
        for attempt in 0..max_attempts {
            match self.try_connect_once(require_loopback, Duration::from_secs(5)) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    self.mark_disconnected();
                    if matches!(
                        error,
                        EnvironmentError::Auth(_) | EnvironmentError::Unsupported(_)
                    ) {
                        return Err(error);
                    }
                    last = Some(error);
                    if attempt + 1 < max_attempts {
                        std::thread::sleep(Duration::from_millis(100 * (1 << attempt)));
                    }
                }
            }
        }
        self.mark_disconnected();
        Err(match last {
            Some(EnvironmentError::Transport(reason)) => EnvironmentError::Unavailable(reason),
            Some(other) => other,
            None => EnvironmentError::Unavailable("Could not reconnect to T3.".into()),
        })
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
            connected: self.connected && !self.revoked,
            ssh_host: self.ssh_host.clone(),
        }
    }

    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        // Hub clients still need shell updates if the first snapshot loses its connection.
        self.shell_subscribed = true;
        let frame =
            self.subscribe_and_read_snapshot(Some(SHELL_SUB_KEY), shell_subscription(), false)?;
        decode::parse_shell(&self.id, &frame)
    }

    fn fetch_shell_for_reconcile(&mut self) -> Result<ReconcileShellSnapshot, EnvironmentError> {
        self.shell_subscribed = true;
        let frame =
            self.subscribe_and_read_snapshot(Some(SHELL_SUB_KEY), shell_subscription(), false)?;
        decode::parse_shell_for_reconcile(&self.id, &frame)
    }

    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        let keep = self.tracked_threads.contains(thread_id);
        let frame = self.snapshot_thread(thread_id, true, keep)?;
        decode::parse_thread(&self.id, &frame, self.shell.as_ref())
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
        let resolved = crate::files::resolve_project_directory(path, None)
            .map_err(EnvironmentError::Rejected)?;
        let existing_shell = self.fetch_shell()?;
        if let Some(existing) = existing_shell.projects.into_iter().find(|p| {
            !p.archived && crate::files::paths_refer_to_same_dir(&p.workspace_root, &resolved)
        }) {
            return Ok(existing);
        }
        let title = std::path::Path::new(&resolved)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(&resolved)
            .to_owned();
        let new_project_id = command_id();
        let value = self.rpc_checked(
            "projects.mutate",
            json!({
                "type": "project.create",
                "commandId": command_id(),
                "projectId": new_project_id,
                "title": title,
                "workspaceRoot": resolved,
            }),
        )?;
        if let Some(project) =
            value_to_project(&value).or_else(|| value_to_project(&value["project"]))
        {
            return Ok(project);
        }
        let shell = self.fetch_shell().map_err(|err| {
            EnvironmentError::Unconfirmed(format!("Project creation could not be confirmed: {err}"))
        })?;
        shell
            .projects
            .into_iter()
            .find(|p| {
                p.id == new_project_id
                    || crate::files::paths_refer_to_same_dir(&p.workspace_root, &resolved)
            })
            .ok_or_else(|| {
                EnvironmentError::Unconfirmed("Project creation was not confirmed.".into())
            })
    }

    fn create_thread(&mut self, spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        let workspace_strategy = match &spec.workspace {
            WorkspaceTarget::CurrentCheckout => {
                let mut obj = json!({"type": "root"});
                if let Some(branch) = spec.branch.as_deref().filter(|b| !b.is_empty()) {
                    obj["branch"] = json!(branch);
                }
                obj
            }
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
                let catalog = self.list_models().map_err(|err| match err {
                    EnvironmentError::Transport(reason) | EnvironmentError::Unconfirmed(reason) => {
                        EnvironmentError::Unavailable(format!(
                            "Could not load model catalog before launch: {reason}"
                        ))
                    }
                    other => other,
                })?;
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
        let launch_command_id = spec
            .command_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(command_id);
        let initial_message_id = spec
            .client_message_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(command_id);
        let mut payload = json!({
            "commandId": launch_command_id,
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
                "messageId": initial_message_id,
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

    fn create_side_chat(&mut self, spec: &CreateSideChatSpec) -> Result<String, EnvironmentError> {
        if spec.parent_thread_id.trim().is_empty() {
            return Err(EnvironmentError::Rejected(
                "Side chats require a saved parent Thread.".into(),
            ));
        }
        // Native T3 Code v0.1.13 side chat creation protocol (`EnvironmentCommands.forkSideChat`).
        let title = spec
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                spec.prompt
                    .lines()
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("Side chat");

        let is_retry = spec
            .target_thread_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let fork_command_id = spec
            .command_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(command_id);
        let target_thread_id = match spec
            .target_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(existing) => existing.to_owned(),
            None => {
                let target_thread_id = spec
                    .command_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(derive_uuid_variant)
                    .unwrap_or_else(command_id);
                if let Err(err) = self.command(json!({
                    "type": "thread.fork",
                    "commandId": fork_command_id,
                    "createdBy": "user",
                    "creationSource": "web",
                    "sourceThreadId": spec.parent_thread_id,
                    "targetThreadId": target_thread_id,
                    "sourcePoint": { "type": "latest_stable" },
                    "sideChat": true,
                    "title": title,
                    "createdAt": timestamp(),
                })) {
                    if matches!(
                        err,
                        EnvironmentError::Unconfirmed(_) | EnvironmentError::Transport(_)
                    ) {
                        return Err(EnvironmentError::SideChatUnconfirmed {
                            target_thread_id,
                            reason: err.to_string(),
                        });
                    }
                    return Err(err);
                }
                target_thread_id
            }
        };

        // Once thread.fork succeeds, retain target_thread_id on any subsequent failure so the
        // caller retries delivery against the SAME target without deleting or double-forking.
        // Only on a retry (`is_retry`) with an authoritative missing/deleted/archived error do we
        // emit `SideChatTargetMissing` so `+ New` does not stay wedged forever.
        let map_pre_dispatch_err = |err: EnvironmentError| {
            if is_retry && super::is_missing_thread_error(&err) {
                EnvironmentError::SideChatTargetMissing {
                    target_thread_id: target_thread_id.clone(),
                    reason: err.to_string(),
                }
            } else {
                EnvironmentError::SideChatPending {
                    target_thread_id: target_thread_id.clone(),
                    reason: err.to_string(),
                }
            }
        };
        if let Err(err) = self.set_runtime_mode(&target_thread_id, spec.runtime_mode) {
            return Err(map_pre_dispatch_err(err));
        }
        if let Err(err) = self.set_interaction_mode(&target_thread_id, spec.interaction_mode) {
            return Err(map_pre_dispatch_err(err));
        }
        let dispatch_message_id = spec
            .client_message_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(command_id);
        let dispatch_command_id = spec
            .client_message_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(derive_uuid_variant)
            .unwrap_or_else(command_id);
        let mut dispatch = json!({
            "type": "message.dispatch",
            "commandId": dispatch_command_id,
            "createdBy": "user",
            "creationSource": "web",
            "threadId": target_thread_id,
            "messageId": dispatch_message_id,
            "text": spec.prompt,
            "attachments": [],
            "deliveryIntent": "auto",
            "dispatchMode": { "type": "start_immediately" },
            "titleSeed": title,
        });
        if let Some(model) = &spec.model {
            let mut selection = json!({
                "instanceId": model.instance_id,
                "model": model.model,
            });
            if !model.options.is_empty() {
                selection["options"] = json!(model.options);
            }
            dispatch["modelSelection"] = selection;
        }
        if let Err(err) = self.command(dispatch) {
            if is_retry && super::is_missing_thread_error(&err) {
                return Err(EnvironmentError::SideChatTargetMissing {
                    target_thread_id,
                    reason: err.to_string(),
                });
            }
            if matches!(
                err,
                EnvironmentError::Unconfirmed(_) | EnvironmentError::Transport(_)
            ) {
                return Err(EnvironmentError::SideChatUnconfirmed {
                    target_thread_id,
                    reason: err.to_string(),
                });
            }
            return Err(EnvironmentError::SideChatPending {
                target_thread_id,
                reason: err.to_string(),
            });
        }
        Ok(target_thread_id)
    }

    fn send_message(
        &mut self,
        thread_id: &str,
        text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        let mid = command_id();
        self.send_message_with_id(thread_id, text, &mid)
    }

    fn send_message_with_id(
        &mut self,
        thread_id: &str,
        text: &str,
        client_message_id: &str,
    ) -> Result<SendResult, EnvironmentError> {
        let busy = self.thread_is_busy(thread_id)?;
        let dispatch_mode = if busy {
            json!({"type": "queue_after_active"})
        } else {
            json!({"type": "start_immediately"})
        };
        let message_id = if client_message_id.trim().is_empty() {
            command_id()
        } else {
            client_message_id.to_owned()
        };
        let value = self.command(json!({
            "type": "message.dispatch",
            "commandId": command_id(),
            "createdBy": "user",
            "creationSource": "web",
            "threadId": thread_id,
            "messageId": message_id,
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
        self.thread_activity.remove(thread_id);
        self.drop_thread_snapshot(thread_id);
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
        let key = thread_sub_key(thread_id);
        self.retried_subscriptions.remove(&key);
        if self.tracker.subscription_id(&key).is_none() {
            self.start_subscription(Some(&key), thread_subscription(thread_id, true))?;
        }
        self.tracked_threads.insert(thread_id.to_owned());
        Ok(())
    }

    fn unsubscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.tracked_threads.remove(thread_id);
        self.drop_thread_snapshot(thread_id);
        self.pending_events.retain(|event| {
            !matches!(event, EnvEvent::ThreadUpdated(snapshot) if snapshot.meta.thread_id == thread_id)
        });
        let key = thread_sub_key(thread_id);
        self.retried_subscriptions.remove(&key);
        if let Some(id) = self.tracker.unsubscribe(&key)
            && self.connected
            && write_frame(&mut self.socket, RpcFrame::Interrupt { id }.encode()).is_err()
        {
            self.socket_write_failed = true;
            self.mark_disconnected();
        }
        Ok(())
    }

    fn poll_events(&mut self, timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        self.poll_events_inner(timeout)
    }

    fn revoke_connection(&mut self) {
        self.revoked = true;
        self.auth.clear_token();
        self.shell_subscribed = false;
        self.tracked_threads.clear();
        self.retried_subscriptions.clear();
        self.pending_events.clear();
        if !self.socket_write_failed && self.socket.get_ref().set_nonblocking(true).is_ok() {
            let _ = self.socket.close(None);
        }
        let _ = self.socket.get_ref().shutdown(std::net::Shutdown::Both);
        self.mark_disconnected();
    }
}
