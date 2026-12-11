//! Environment RPC seam abstracting local and remote T3 Code servers (ADR-0006).
//!
//! # Contract
//! - Every Penguins read, subscription, and mutation flows through [`Environment`]
//!   so local-first execution and direct remote T3 Code connections share identical
//!   Hub, Triage, and TUI logic.
//! - Implementations must distinguish definitive rejections (`EnvironmentError::Rejected`)
//!   from ambiguous transport/timeout failures (`EnvironmentError::Unconfirmed`) so
//!   ADR-0003 request rechecks never double-dispatch.

pub mod local;
pub mod rpc;

use crate::protocol::{
    BranchInfo, CreateThreadSpec, EnvironmentSummary, InteractionMode, ModelCatalogEntry,
    ModelSelection, RequestResponse, RuntimeMode, ThreadMeta, ThreadSnapshotData, WorkflowSummary,
};
use crate::requests::RequestSnapshot;
use crate::skills::Skill;
use std::fmt;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvironmentError {
    Unavailable(String),
    Auth(String),
    Rejected(String),
    Unconfirmed(String),
    Unsupported(String),
    Transport(String),
}

impl fmt::Display for EnvironmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg)
            | Self::Auth(msg)
            | Self::Rejected(msg)
            | Self::Unconfirmed(msg)
            | Self::Unsupported(msg)
            | Self::Transport(msg) => f.write_str(msg),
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
    fn send_message(&mut self, thread_id: &str, text: &str)
    -> Result<SendResult, EnvironmentError>;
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
}
