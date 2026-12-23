//! Environment RPC seam abstracting local and remote T3 Code servers (ADR-0006).
//!
//! # Contract
//! - Every Penguins read, subscription, and mutation flows through [`Environment`]
//!   so local-first execution and direct remote T3 Code connections share identical
//!   Hub, Triage, and TUI logic.
//! - Implementations must distinguish definitive rejections (`EnvironmentError::Rejected`)
//!   from ambiguous transport/timeout failures (`EnvironmentError::Unconfirmed`) so
//!   ADR-0003 request rechecks never double-dispatch.

pub mod capabilities;
pub mod local;
pub mod local_cli;
pub mod remote;
pub mod rpc;

use crate::protocol::{
    BranchInfo, CreateSideChatSpec, CreateThreadSpec, EnvironmentSummary, InteractionMode,
    ModelCatalogEntry, ModelSelection, RequestResponse, RuntimeMode, ThreadMeta,
    ThreadSnapshotData, WorkflowSummary,
};
use crate::requests::RequestSnapshot;
use crate::skills::Skill;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Generates a unique, correlation-safe client message ID (UUIDv4-shaped) for ADR-0010 sends.
pub fn generate_client_message_id() -> String {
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

/// Checks whether an authoritative [`ThreadSnapshotData`] confirms delivery of `client_message_id`.
///
/// Per ADR-0010, correlation strictly requires matching the stable message ID and NEVER infers
/// receipt from matching prompt text alone.
pub fn correlate_sent_message(snapshot: &ThreadSnapshotData, client_message_id: &str) -> bool {
    let expected = client_message_id.trim();
    if expected.is_empty() {
        return false;
    }
    snapshot.messages.iter().any(|msg| msg.id == expected)
        || snapshot
            .queued_messages
            .iter()
            .any(|msg| msg.id == expected)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvironmentError {
    Unavailable(String),
    Auth(String),
    Rejected(String),
    Unconfirmed(String),
    Unsupported(String),
    Transport(String),
    SideChatPending {
        target_thread_id: String,
        reason: String,
    },
    SideChatUnconfirmed {
        target_thread_id: String,
        reason: String,
    },
    SideChatTargetMissing {
        target_thread_id: String,
        reason: String,
    },
}

/// Returns `true` only when `err` authoritatively reports that a thread is missing, deleted, or archived.
/// Never classifies transient `Unconfirmed`, `Transport`, or non-thread rejections (e.g. model errors) as missing.
pub fn is_missing_thread_error(err: &EnvironmentError) -> bool {
    let msg = match err {
        EnvironmentError::Rejected(msg) | EnvironmentError::Unavailable(msg) => {
            msg.to_ascii_lowercase()
        }
        _ => return false,
    };
    msg.contains("thread")
        && (msg.contains("not found")
            || msg.contains("missing")
            || msg.contains("does not exist")
            || msg.contains("unknown")
            || msg.contains("no such")
            || msg.contains("deleted")
            || msg.contains("archived"))
}

impl fmt::Display for EnvironmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg)
            | Self::Auth(msg)
            | Self::Rejected(msg)
            | Self::Unconfirmed(msg)
            | Self::Unsupported(msg)
            | Self::Transport(msg)
            | Self::SideChatPending { reason: msg, .. }
            | Self::SideChatUnconfirmed { reason: msg, .. }
            | Self::SideChatTargetMissing { reason: msg, .. } => f.write_str(msg),
        }
    }
}

impl std::error::Error for EnvironmentError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRecord {
    pub id: String,
    pub title: String,
    pub workspace_root: String,
    pub archived: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadShellRecord {
    pub meta: ThreadMeta,
    pub pending_request_ids: Vec<String>,
    pub queued_count: usize,
    pub last_run_failed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellSnapshot {
    pub projects: Vec<ProjectRecord>,
    pub threads: Vec<ThreadShellRecord>,
    pub workflows: Vec<WorkflowSummary>,
}

/// Fresh shell snapshot carrying reconciliation-only metadata without leaking archived
/// threads into active UI state (`ShellSnapshot::threads`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileShellSnapshot {
    pub shell: ShellSnapshot,
    /// `Some` only when `archivedThreads` was a valid array of valid thread records.
    pub archived_threads: Option<Vec<ThreadShellRecord>>,
    /// Project IDs whose raw `title` was missing, `null`, or not a string.
    pub projects_invalid_title: Vec<String>,
    pub projects_error: Option<String>,
    pub threads_error: Option<String>,
    pub archived_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendResult {
    pub thread_id: String,
    pub run_id: Option<String>,
    pub queued: bool,
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum EnvEvent {
    ShellUpdated(ShellSnapshot),
    ThreadUpdated(ThreadSnapshotData),
    ConnectionChanged {
        connected: bool,
        message: Option<String>,
    },
}

/// Core seam for local and remote T3 Code servers (ADR-0006).
///
/// # Invariants & Error Semantics
/// - `fetch_shell` and `fetch_thread` return authoritative snapshots from the Environment.
/// - `pending_requests_snapshot` must fetch a fresh server snapshot (never a stale local cache)
///   so callers can enforce ADR-0003 before calling `respond_request`.
/// - `delete_thread(..., remove_clean_worktree)` must fail closed and never delete a dirty worktree.
/// - `poll_events` drains incremental updates without blocking longer than `timeout`.
pub trait Environment: Send {
    fn id(&self) -> &str;
    fn summary(&self) -> EnvironmentSummary;

    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError>;
    /// Fetches a fresh shell snapshot preserving `archivedThreads` and raw-title facts
    /// for project mutation reconciliation. Fails closed on `archivedThreads` by default.
    fn fetch_shell_for_reconcile(&mut self) -> Result<ReconcileShellSnapshot, EnvironmentError> {
        Ok(ReconcileShellSnapshot {
            shell: self.fetch_shell()?,
            archived_threads: None,
            projects_invalid_title: Vec::new(),
            projects_error: None,
            threads_error: None,
            archived_error: Some(
                "Environment did not provide `archivedThreads` reconciliation data.".into(),
            ),
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError>;
    fn pending_requests_snapshot(
        &mut self,
        thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError>;
    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError>;
    fn list_skills(
        &mut self,
        project_root: &str,
        provider: Option<&str>,
    ) -> Result<Vec<Skill>, EnvironmentError>;
    fn list_branches(&mut self, project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError>;

    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError>;
    fn create_thread(&mut self, spec: &CreateThreadSpec) -> Result<String, EnvironmentError>;
    fn create_side_chat(&mut self, spec: &CreateSideChatSpec) -> Result<String, EnvironmentError> {
        let _ = spec;
        Err(EnvironmentError::Unsupported(
            "This Environment does not support native Side chats.".into(),
        ))
    }
    fn send_message(&mut self, thread_id: &str, text: &str)
    -> Result<SendResult, EnvironmentError>;
    /// Sends a message tagged with a caller-provided stable `client_message_id` (ADR-0010)
    /// so uncertain outcomes can be correlated against authoritative Thread snapshots on reconnect.
    fn send_message_with_id(
        &mut self,
        thread_id: &str,
        text: &str,
        _client_message_id: &str,
    ) -> Result<SendResult, EnvironmentError> {
        self.send_message(thread_id, text)
    }
    fn interrupt_turn(
        &mut self,
        thread_id: &str,
        run_id: &str,
        hold_queue: bool,
    ) -> Result<(), EnvironmentError>;
    fn respond_request(
        &mut self,
        thread_id: &str,
        request_id: &str,
        response: RequestResponse,
    ) -> Result<(), EnvironmentError>;
    fn set_model(
        &mut self,
        thread_id: &str,
        model: &ModelSelection,
    ) -> Result<(), EnvironmentError>;
    fn set_runtime_mode(
        &mut self,
        thread_id: &str,
        mode: RuntimeMode,
    ) -> Result<(), EnvironmentError>;
    fn set_interaction_mode(
        &mut self,
        thread_id: &str,
        mode: InteractionMode,
    ) -> Result<(), EnvironmentError>;
    fn rename_thread(&mut self, thread_id: &str, title: &str) -> Result<(), EnvironmentError>;
    fn archive_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError>;
    fn delete_thread(
        &mut self,
        thread_id: &str,
        remove_clean_worktree: bool,
    ) -> Result<(), EnvironmentError>;
    fn edit_queued_message(
        &mut self,
        thread_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<(), EnvironmentError>;
    fn cancel_queued_message(
        &mut self,
        thread_id: &str,
        message_id: &str,
    ) -> Result<(), EnvironmentError>;
    fn resume_held_queue(&mut self, thread_id: &str) -> Result<(), EnvironmentError>;

    fn subscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError>;
    fn unsubscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError>;
    fn poll_events(&mut self, timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError>;
    /// Revokes cached credentials, drops durable subscriptions, and closes any live transport.
    fn revoke_connection(&mut self) {}
}
