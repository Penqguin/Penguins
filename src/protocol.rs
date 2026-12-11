//! Frozen IPC and domain data-transfer contracts shared between the Hub,
//! Environment adapters, Triage engine, and alt-screen TUI views.
//!
//! # Contracts
//! - All wire types serialize deterministically as JSON over the Hub's
//!   newline-delimited Unix domain socket (`HubWireMessage`).
//! - Terminology matches `CONTEXT.md` (`Environment`, `Focused thread`,
//!   `Sidebar`, `Thread pane`, `Thread window`, `Companion shell`,
//!   `Attention state`, `Deferred request`, `Queued follow-up`).
//! - [`HubClient`] is the single synchronous seam across which TUI views talk
//!   to either the session-scoped Hub daemon (`UnixSocketHubClient`) or the
//!   direct `--no-tmux` adapter (`StandaloneHubClient`).

use crate::models::ContextUsage;
use crate::requests::{Request, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentKind {
    Local,
    Remote,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentSummary {
    pub id: String,
    pub label: String,
    pub kind: EnvironmentKind,
    pub connected: bool,
    pub ssh_host: Option<String>,
}

/// Sidebar triage state ordered from highest urgency to lowest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionState {
    Blocked,
    Failed,
    Working,
    DoneUnread,
    Idle,
}

impl AttentionState {
    pub fn priority_rank(self) -> u8 {
        match self {
            Self::Blocked => 0,
            Self::Failed => 1,
            Self::Working => 2,
            Self::DoneUnread => 3,
            Self::Idle => 4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Working => "working",
            Self::DoneUnread => "done",
            Self::Idle => "idle",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    ApprovalRequired,
    AutoAcceptEdits,
    #[default]
    FullAccess,
}

impl RuntimeMode {
    pub fn as_t3_str(self) -> &'static str {
        match self {
            Self::ApprovalRequired => "approval-required",
            Self::AutoAcceptEdits => "auto-accept-edits",
            Self::FullAccess => "full-access",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ApprovalRequired => "Supervised",
            Self::AutoAcceptEdits => "Auto-accept",
            Self::FullAccess => "Full access",
        }
    }

    pub fn from_t3_str(raw: &str) -> Self {
        match raw {
            "approval-required" | "supervised" => Self::ApprovalRequired,
            "auto-accept-edits" | "auto" => Self::AutoAcceptEdits,
            _ => Self::FullAccess,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::ApprovalRequired => Self::AutoAcceptEdits,
            Self::AutoAcceptEdits => Self::FullAccess,
            Self::FullAccess => Self::ApprovalRequired,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionMode {
    #[default]
    Default,
    Plan,
}

impl InteractionMode {
    pub fn as_t3_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Plan => "plan",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Plan => "Plan",
        }
    }

    pub fn from_t3_str(raw: &str) -> Self {
        match raw {
            "plan" => Self::Plan,
            _ => Self::Default,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Default => Self::Plan,
            Self::Plan => Self::Default,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceTarget {
    #[default]
    CurrentCheckout,
    NewWorktree {
        base_ref: String,
        branch_name: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOptionDef {
    pub id: String,
    pub label: String,
    pub values: Vec<String>,
    pub default: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogEntry {
    pub instance_id: String,
    pub provider_name: String,
    pub slug: String,
    pub display_name: String,
    pub options: Vec<ModelOptionDef>,
}

impl ModelCatalogEntry {
    pub fn qualified_name(&self) -> String {
        format!("{}/{}", self.instance_id, self.slug)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub instance_id: String,
    pub model: String,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
}

impl ModelSelection {
    pub fn qualified_name(&self) -> String {
        format!("{}/{}", self.instance_id, self.model)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateThreadSpec {
    pub env_id: String,
    pub project_id: String,
    pub project_root: String,
    pub workspace: WorkspaceTarget,
    pub model: Option<ModelSelection>,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub prompt: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub is_default: bool,
    pub is_remote: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    pub held: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptMessage {
    pub id: String,
    pub role: String,
    pub text: String,
    pub run_id: Option<String>,
    pub streaming: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActivityEntryKind {
    Command {
        command: String,
        exit_code: Option<i64>,
        output_preview: Option<String>,
    },
    FileChange {
        verb: String,
        paths: Vec<String>,
    },
    Reasoning {
        text: String,
    },
    WebSearch {
        query: String,
    },
    Tool {
        name: String,
        summary: Option<String>,
    },
    Subagent {
        title: String,
        progress: Option<String>,
        child_thread_id: Option<String>,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEntry {
    pub id: String,
    pub run_id: String,
    pub ordinal: i64,
    pub status: String,
    pub kind: ActivityEntryKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMeta {
    pub env_id: String,
    pub thread_id: String,
    pub project_id: String,
    pub title: String,
    pub status: String,
    pub active_run_id: Option<String>,
    pub parent_thread_id: Option<String>,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub model: Option<ModelSelection>,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadAttention {
    pub state: AttentionState,
    pub has_deferred: bool,
    pub deferred_request_ids: Vec<String>,
    pub queued_count: usize,
    pub bubbled_blocked: bool,
}

impl Default for ThreadAttention {
    fn default() -> Self {
        Self {
            state: AttentionState::Idle,
            has_deferred: false,
            deferred_request_ids: Vec::new(),
            queued_count: 0,
            bubbled_blocked: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarThreadNode {
    pub meta: ThreadMeta,
    pub attention: ThreadAttention,
    pub children: Vec<SidebarThreadNode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarProjectNode {
    pub env_id: String,
    pub id: String,
    pub title: String,
    pub workspace_root: String,
    pub threads: Vec<SidebarThreadNode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSummary {
    pub env_id: String,
    pub id: String,
    pub title: String,
    pub status: String,
    pub attention: AttentionState,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarSnapshot {
    pub environments: Vec<EnvironmentSummary>,
    pub projects: Vec<SidebarProjectNode>,
    pub workflows: Vec<WorkflowSummary>,
    pub focused_thread_id: Option<String>,
    pub open_window_thread_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThreadSnapshotData {
    pub meta: ThreadMeta,
    pub project_root: String,
    pub messages: Vec<TranscriptMessage>,
    pub activity: Vec<ActivityEntry>,
    pub pending_requests: Vec<Request>,
    pub queued_messages: Vec<QueuedMessage>,
    pub context_usage: Option<ContextUsage>,
    pub attention: ThreadAttention,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestResponse {
    Decision { decision: String },
    Answers { answers: Map<String, Value> },
}

impl From<Response> for RequestResponse {
    fn from(value: Response) -> Self {
        match value {
            Response::Decision(decision) => Self::Decision { decision },
            Response::Answers(answers) => Self::Answers { answers },
        }
    }
}

impl From<RequestResponse> for Response {
    fn from(value: RequestResponse) -> Self {
        match value {
            RequestResponse::Decision { decision } => Self::Decision(decision),
            RequestResponse::Answers { answers } => Self::Answers(answers),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RequestDispatchResult {
    Accepted,
    AlreadyResolved,
    CheckFailed { reason: String },
    Rejected { reason: String },
    Unconfirmed { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SidebarAction {
    Open {
        env_id: String,
        thread_id: String,
    },
    Peek {
        env_id: String,
        thread_id: String,
    },
    Split {
        env_id: String,
        thread_id: String,
        vertical: bool,
    },
    OpenWindow {
        env_id: String,
        thread_id: String,
    },
    NewThread {
        env_id: String,
        project_id: String,
    },
    NextBlocked {
        current_thread_id: Option<String>,
    },
    OpenShell {
        env_id: String,
        thread_id: String,
    },
    RenameThread {
        env_id: String,
        thread_id: String,
        title: String,
    },
    ArchiveThread {
        env_id: String,
        thread_id: String,
        remove_clean_worktree: bool,
    },
    DeleteThread {
        env_id: String,
        thread_id: String,
        remove_clean_worktree: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum ThreadCommand {
    CreateThread(CreateThreadSpec),
    SendMessage {
        env_id: String,
        thread_id: String,
        text: String,
    },
    InterruptTurn {
        env_id: String,
        thread_id: String,
        run_id: String,
        hold_queue: bool,
    },
    RespondRequest {
        env_id: String,
        thread_id: String,
        request_id: String,
        response: RequestResponse,
    },
    SetModel {
        env_id: String,
        thread_id: String,
        model: ModelSelection,
    },
    SetRuntimeMode {
        env_id: String,
        thread_id: String,
        mode: RuntimeMode,
    },
    SetInteractionMode {
        env_id: String,
        thread_id: String,
        mode: InteractionMode,
    },
    EditQueued {
        env_id: String,
        thread_id: String,
        message_id: String,
        text: String,
    },
    CancelQueued {
        env_id: String,
        thread_id: String,
        message_id: String,
    },
    ResumeQueue {
        env_id: String,
        thread_id: String,
    },
    DeferRequest {
        env_id: String,
        thread_id: String,
        request_id: String,
    },
    ReportFocusAtBottom {
        env_id: String,
        thread_id: String,
    },
    OpenCompanionShell {
        env_id: String,
        thread_id: String,
    },
    OpenActivitySplit {
        env_id: String,
        thread_id: String,
    },
    RenameThread {
        env_id: String,
        thread_id: String,
        title: String,
    },
    ArchiveThread {
        env_id: String,
        thread_id: String,
        remove_clean_worktree: bool,
    },
    DeleteThread {
        env_id: String,
        thread_id: String,
        remove_clean_worktree: bool,
    },
    AddProject {
        env_id: String,
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum HubRequest {
    Ping,
    SubscribeSidebar,
    SubscribeThread {
        pane_id: String,
        env_id: String,
        thread_id: Option<String>,
        project_id: Option<String>,
    },
    SidebarAction(SidebarAction),
    ThreadCommand(ThreadCommand),
    ListModels {
        env_id: String,
    },
    ListBranches {
        env_id: String,
        project_id: String,
    },
    ListProjects {
        env_id: String,
    },
    CheckShellJobs {
        env_id: String,
        thread_id: String,
    },
    /// Focuses or opens a registered project in the reusable browse window (dir-aware launch).
    FocusProject {
        env_id: String,
        project_id: String,
    },
    Shutdown,
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum HubResponse {
    Pong,
    Ok,
    Sidebar(SidebarSnapshot),
    Thread(Option<ThreadSnapshotData>),
    CreatedThread {
        env_id: String,
        thread_id: String,
    },
    Models(Vec<ModelCatalogEntry>),
    Branches(Vec<BranchInfo>),
    Projects(Vec<SidebarProjectNode>),
    NextBlockedResult {
        env_id: String,
        thread_id: String,
        expand_ancestors: Vec<String>,
    },
    NoBlockedThreads,
    ShellJobs(Vec<String>),
    RequestOutcome(RequestDispatchResult),
    Error(String),
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum HubEvent {
    SidebarUpdated(SidebarSnapshot),
    ThreadUpdated(ThreadSnapshotData),
    SwitchPaneTarget {
        env_id: String,
        thread_id: Option<String>,
        project_id: Option<String>,
    },
    Notice(String),
    Error(String),
    Shutdown,
}

/// Wire envelope sent over the Hub Unix socket (newline-delimited JSON).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HubWireMessage {
    Request { id: u64, request: HubRequest },
    Response { id: u64, response: HubResponse },
    Event { event: HubEvent },
}

/// Synchronous client seam used by Sidebar and ThreadPane views.
///
/// # Contract
/// - `request` sends one [`HubRequest`] and waits for the matching [`HubResponse`],
///   buffering any interleaved asynchronous [`HubEvent`] frames without dropping them.
/// - `poll_event` drains buffered events first and otherwise blocks up to `timeout`,
///   returning `Ok(None)` on idle timeout rather than an error.
pub trait HubClient: Send {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String>;
    fn poll_event(&mut self, timeout: Duration) -> Result<Option<HubEvent>, String>;
}
