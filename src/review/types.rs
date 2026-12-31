//! Serialized domain types for Thread review snapshots, baselines, attribution, and diffs.
//!
//! Designed for Phase 1 snapshot capture/comparison and directly reusable by downstream
//! Phases 2–4 (diff navigation, persistent progress outside repositories, and feedback delivery).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

pub const REVIEW_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewError {
    /// Non-local or remote Thread cannot open a local checkout diff.
    UnsupportedEnvironment(String),
    /// Thread checkout could not be resolved safely (e.g. missing worktree, no fallback allowed).
    CheckoutUnavailable(String),
    /// Shared-worktree or missing-attribution guard prevents Turn-scoped comparison.
    AttributionUnavailable(String),
    /// Requested scope/baseline cannot be satisfied reliably.
    BaselineUnavailable(String),
    /// Concurrent review state changed in a way that conflicts with this pane's edit.
    Conflict(String),
    /// Read-only Git safety inspection or command failed.
    GitFailed(String),
    /// Local filesystem I/O error outside Git writes.
    Io(String),
}

impl fmt::Display for ReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedEnvironment(msg)
            | Self::CheckoutUnavailable(msg)
            | Self::AttributionUnavailable(msg)
            | Self::BaselineUnavailable(msg)
            | Self::Conflict(msg)
            | Self::GitFailed(msg)
            | Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ReviewError {}

/// Canonical Git worktree identity used to scope per-worktree bases and persistent review state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeIdentity {
    pub checkout_path: PathBuf,
    pub git_dir: PathBuf,
    pub git_common_dir: PathBuf,
    pub is_linked_worktree: bool,
    pub worktree_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticipatingThread {
    pub thread_id: String,
    pub title: String,
    pub kind_label: String,
    pub status: String,
    #[serde(default)]
    pub active_run_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// Prominent shared-checkout metadata and attribution limits surfaced whenever multiple active
/// Threads point to the same canonical worktree directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedWorktreeWarning {
    pub checkout_path: PathBuf,
    pub originating_thread_id: String,
    pub participating_threads: Vec<ParticipatingThread>,
    pub warning: String,
    pub attribution_limits: Vec<String>,
}

/// Hub-resolved local checkout bound strictly to the originating Thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedThreadCheckout {
    pub env_id: String,
    pub thread_id: String,
    pub thread_title: String,
    pub project_id: String,
    pub project_root: PathBuf,
    pub checkout_path: PathBuf,
    #[serde(default)]
    pub thread_branch: Option<String>,
    pub explicit_worktree: bool,
    pub worktree: WorktreeIdentity,
    #[serde(default)]
    pub shared_worktree: Option<SharedWorktreeWarning>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum ReviewScope {
    #[default]
    Auto,
    SinceReview,
    Branch {
        #[serde(default)]
        base_ref: Option<String>,
    },
    Uncommitted,
    Turn {
        run_id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaselineSource {
    ReviewedSnapshot,
    ConfiguredBase,
    BranchDivergence,
    UncommittedFallback,
    HeadUncommitted,
    TurnScoped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedBaseline {
    pub source: BaselineSource,
    pub label: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveComparison {
    pub requested_scope: ReviewScope,
    pub baseline_source: BaselineSource,
    pub baseline_label: String,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub base_commit_oid: Option<String>,
    #[serde(default)]
    pub baseline_snapshot_id: Option<String>,
    #[serde(default)]
    pub head_oid: Option<String>,
    #[serde(default)]
    pub head_branch: Option<String>,
    pub is_detached: bool,
    pub is_automatic_fallback: bool,
    pub is_full_review_eligible: bool,
    #[serde(default)]
    pub skipped_baselines: Vec<SkippedBaseline>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnAttributionState {
    Reliable {
        paths: Vec<String>,
        #[serde(default)]
        notes: Vec<String>,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAttributionSummary {
    pub run_id: String,
    pub status: String,
    pub state: TurnAttributionState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileMode {
    Regular,
    Executable,
    Symlink,
    Gitlink,
    Other(u32),
}

impl FileMode {
    pub fn from_git_mode_str(raw: &str) -> Option<Self> {
        match raw.trim() {
            "000000" => None,
            "100644" => Some(Self::Regular),
            "100755" => Some(Self::Executable),
            "120000" => Some(Self::Symlink),
            "160000" => Some(Self::Gitlink),
            other => u32::from_str_radix(other, 8).ok().map(Self::Other),
        }
    }

    pub fn as_git_mode_str(self) -> String {
        match self {
            Self::Regular => "100644".into(),
            Self::Executable => "100755".into(),
            Self::Symlink => "120000".into(),
            Self::Gitlink => "160000".into(),
            Self::Other(mode) => format!("{mode:06o}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersionDigest {
    pub mode: FileMode,
    pub byte_len: u64,
    pub sha256: String,
    pub git_blob_oid: String,
    pub is_binary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CapturedContent {
    Text {
        text: String,
    },
    Binary {
        preview_hex: String,
    },
    Oversized {
        #[serde(default)]
        preview_text: Option<String>,
        preview_truncated: bool,
    },
    Symlink {
        target: String,
    },
    Gitlink {
        commit_oid: String,
    },
}

/// Captured resulting state of a file relative to `head_oid` (or full tree if `head_oid` is None).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedFileEntry {
    pub path: String,
    pub exists: bool,
    #[serde(default)]
    pub version: Option<FileVersionDigest>,
    #[serde(default)]
    pub content: Option<CapturedContent>,
    #[serde(default)]
    pub from_untracked: bool,
    #[serde(default)]
    pub staged: bool,
    #[serde(default)]
    pub unstaged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    ModeChanged,
    TypeChanged,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollapseHint {
    #[default]
    None,
    GeneratedOrLockfile,
    Oversized,
    Binary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    #[serde(default)]
    pub old_line: Option<usize>,
    #[serde(default)]
    pub new_line: Option<usize>,
    pub text: String,
    #[serde(default)]
    pub no_trailing_newline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLineStats {
    pub added_lines: usize,
    pub removed_lines: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFileChange {
    pub path: String,
    #[serde(default)]
    pub old_path: Option<String>,
    pub change_kind: FileChangeKind,
    #[serde(default)]
    pub old_version: Option<FileVersionDigest>,
    #[serde(default)]
    pub new_version: Option<FileVersionDigest>,
    #[serde(default)]
    pub hunks: Vec<DiffHunk>,
    pub stats: DiffLineStats,
    #[serde(default)]
    pub collapse_hint: CollapseHint,
    #[serde(default)]
    pub diff_truncated: bool,
    #[serde(default)]
    pub preview_note: Option<String>,
    #[serde(default)]
    pub untracked: bool,
    #[serde(default)]
    pub staged: bool,
    #[serde(default)]
    pub unstaged: bool,
    #[serde(default)]
    pub attributed_runs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotLimits {
    pub max_file_content_bytes: usize,
    pub max_preview_bytes: usize,
    pub max_total_inline_bytes: usize,
    pub max_diff_lines_per_file: usize,
    pub max_files: usize,
    pub git_timeout_ms: u64,
}

impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            max_file_content_bytes: 512 * 1024,
            max_preview_bytes: 8 * 1024,
            max_total_inline_bytes: 8 * 1024 * 1024,
            max_diff_lines_per_file: 10_000,
            max_files: 2_000,
            git_timeout_ms: 10_000,
        }
    }
}

impl SnapshotLimits {
    pub const HARD_MAX_FILE_CONTENT_BYTES: usize = 2 * 1024 * 1024;
    pub const HARD_MAX_PREVIEW_BYTES: usize = 32 * 1024;
    pub const HARD_MAX_TOTAL_INLINE_BYTES: usize = 16 * 1024 * 1024;
    pub const HARD_MAX_DIFF_LINES_PER_FILE: usize = 12_000;
    pub const HARD_MAX_FILES: usize = 5_000;
    pub const HARD_MIN_GIT_TIMEOUT_MS: u64 = 500;
    pub const HARD_MAX_GIT_TIMEOUT_MS: u64 = 60_000;
    pub const HARD_MAX_TOTAL_PREVIEW_BYTES: usize = 1024 * 1024;
    pub const HARD_MAX_TOTAL_DIFF_LINES: usize = 50_000;
    pub const HARD_MAX_TOTAL_DIFF_BYTES: usize = 16 * 1024 * 1024;

    /// Clamps caller-supplied limits to server-enforced hard ceilings.
    pub fn clamped(&self) -> Self {
        Self {
            max_file_content_bytes: self
                .max_file_content_bytes
                .min(Self::HARD_MAX_FILE_CONTENT_BYTES),
            max_preview_bytes: self.max_preview_bytes.min(Self::HARD_MAX_PREVIEW_BYTES),
            max_total_inline_bytes: self
                .max_total_inline_bytes
                .min(Self::HARD_MAX_TOTAL_INLINE_BYTES),
            max_diff_lines_per_file: self
                .max_diff_lines_per_file
                .min(Self::HARD_MAX_DIFF_LINES_PER_FILE),
            max_files: self.max_files.min(Self::HARD_MAX_FILES),
            git_timeout_ms: self
                .git_timeout_ms
                .clamp(Self::HARD_MIN_GIT_TIMEOUT_MS, Self::HARD_MAX_GIT_TIMEOUT_MS),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewSnapshotRequest {
    pub scope: ReviewScope,
    pub remembered_base: Option<String>,
    pub previous_reviewed: Option<ReviewedBaseline>,
    pub limits: SnapshotLimits,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CaptureIntegrity {
    Complete,
    Incomplete { reasons: Vec<String> },
}

impl CaptureIntegrity {
    pub fn is_incomplete(&self) -> bool {
        matches!(self, Self::Incomplete { .. })
    }

    pub fn reasons(&self) -> &[String] {
        match self {
            Self::Complete => &[],
            Self::Incomplete { reasons } => reasons,
        }
    }
}

/// Complete, frozen snapshot captured for a single local Thread review session (ADR-0017).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSnapshot {
    pub schema_version: u32,
    pub snapshot_id: String,
    pub captured_at_ms: u64,
    pub checkout: ResolvedThreadCheckout,
    pub comparison: ActiveComparison,
    #[serde(default)]
    pub head_oid: Option<String>,
    #[serde(default)]
    pub head_branch: Option<String>,
    #[serde(default)]
    pub working_tree_overrides: BTreeMap<String, CapturedFileEntry>,
    #[serde(default)]
    pub files: Vec<ReviewFileChange>,
    pub total_stats: DiffLineStats,
    #[serde(default)]
    pub files_truncated: bool,
    pub integrity: CaptureIntegrity,
    #[serde(default)]
    pub available_turns: Vec<TurnAttributionSummary>,
}

impl ReviewSnapshot {
    /// Converts this snapshot into a self-contained [`ReviewedBaseline`] that preserves
    /// uncommitted and untracked file versions outside Git for subsequent comparisons.
    pub fn to_reviewed_baseline(&self) -> ReviewedBaseline {
        ReviewedBaseline {
            schema_version: REVIEW_SCHEMA_VERSION,
            snapshot_id: self.snapshot_id.clone(),
            env_id: self.checkout.env_id.clone(),
            project_id: self.checkout.project_id.clone(),
            thread_id: self.checkout.thread_id.clone(),
            worktree: self.checkout.worktree.clone(),
            head_oid: self.head_oid.clone(),
            head_branch: self.head_branch.clone(),
            captured_at_ms: self.captured_at_ms,
            baseline_source: self.comparison.baseline_source,
            full_review_eligible: self.comparison.is_full_review_eligible,
            file_overrides: self.working_tree_overrides.clone(),
            incomplete: self.integrity.is_incomplete() || self.files_truncated,
        }
    }
}

/// Persisted Reviewed baseline stored outside repositories for Phase 3/4 `since-review` comparisons.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedBaseline {
    pub schema_version: u32,
    pub snapshot_id: String,
    pub env_id: String,
    pub project_id: String,
    pub thread_id: String,
    pub worktree: WorktreeIdentity,
    #[serde(default)]
    pub head_oid: Option<String>,
    #[serde(default)]
    pub head_branch: Option<String>,
    pub captured_at_ms: u64,
    pub baseline_source: BaselineSource,
    pub full_review_eligible: bool,
    #[serde(default)]
    pub file_overrides: BTreeMap<String, CapturedFileEntry>,
    #[serde(default)]
    pub incomplete: bool,
}

/// Per-worktree persisted base branch/commit and scope preference (Phase 1 & Phase 3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeReviewPrefs {
    pub worktree: WorktreeIdentity,
    #[serde(default)]
    pub remembered_base: Option<String>,
    #[serde(default)]
    pub preferred_scope: Option<ReviewScope>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentAnchorSide {
    Old,
    New,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommentAnchor {
    File,
    Line {
        side: CommentAnchorSide,
        line: usize,
    },
    Range {
        side: CommentAnchorSide,
        start_line: usize,
        end_line: usize,
    },
}

/// Downstream Phase 3/4 comment anchored to a specific file version and line/range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewComment {
    pub id: String,
    pub path: String,
    pub anchor: CommentAnchor,
    #[serde(default)]
    pub target_digest: Option<FileVersionDigest>,
    pub excerpt: String,
    pub body: String,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub stale_reason: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewActionKind {
    SendFeedback,
    RequestChanges,
    MarkReviewed,
}

/// Lightweight review summary retained after bounded history cleanup (Phase 3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSummary {
    pub snapshot_id: String,
    pub captured_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub action: Option<ReviewActionKind>,
    pub baseline_label: String,
    pub file_count: usize,
    pub comment_count: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistedReviewFocus {
    Navigator,
    #[default]
    Diff,
}

/// Restorable UI cursor, scroll, navigator, and scope state for an unfinished Thread review.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedReviewUiState {
    pub scope: ReviewScope,
    pub remembered_base: Option<String>,
    pub fallback_turn_id: Option<String>,
    pub selected_path: Option<String>,
    pub selected_file_idx: usize,
    pub collapsed_files: BTreeSet<String>,
    pub known_paths: BTreeSet<String>,
    pub focus: PersistedReviewFocus,
    pub nav_scroll: usize,
    pub diff_scroll: usize,
    pub diff_cursor: usize,
    pub navigator_open: Option<bool>,
}

/// Completion record for a narrower review scope (`Uncommitted` / `Turn`) that must not
/// advance the Thread-wide baseline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NarrowCompletionRecord {
    pub snapshot_id: String,
    pub scope: ReviewScope,
    pub baseline_source: BaselineSource,
    pub baseline_label: String,
    #[serde(default)]
    pub head_oid: Option<String>,
    pub action: ReviewActionKind,
    pub completed_at_ms: u64,
    pub file_count: usize,
    pub comment_count: usize,
    #[serde(default)]
    pub viewed_files: BTreeMap<String, FileVersionDigest>,
}

/// Protected pending delivery state for Phase 4 reconciliation of uncertain feedback/requests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReviewDelivery {
    pub action: ReviewActionKind,
    pub snapshot_id: String,
    pub client_message_id: String,
    pub payload_text: String,
    #[serde(default)]
    pub included_comment_ids: Vec<String>,
    pub created_at_ms: u64,
}

/// Downstream Phase 3/4 persistent review state scoped by Environment, Project, Thread, and worktree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedThreadReview {
    pub schema_version: u32,
    pub env_id: String,
    pub project_id: String,
    pub thread_id: String,
    pub worktree: WorktreeIdentity,
    #[serde(default)]
    pub reviewed_baseline: Option<ReviewedBaseline>,
    #[serde(default)]
    pub active_snapshot_id: Option<String>,
    #[serde(default)]
    pub viewed_files: BTreeMap<String, FileVersionDigest>,
    #[serde(default)]
    pub comments: Vec<ReviewComment>,
    #[serde(default)]
    pub worktree_prefs: Option<WorktreeReviewPrefs>,
    #[serde(default)]
    pub ui_state: Option<PersistedReviewUiState>,
    #[serde(default)]
    pub narrow_completions: Vec<NarrowCompletionRecord>,
    #[serde(default)]
    pub pending_delivery: Option<PendingReviewDelivery>,
    /// Exact versions of comments included in `pending_delivery`, used to avoid deleting edits
    /// made after a submission began.
    #[serde(default)]
    pub pending_delivery_comment_versions: BTreeMap<String, ReviewComment>,
    #[serde(default)]
    pub history: Vec<ReviewSummary>,
    /// Monotonic persistence revision incremented on each committed metadata mutation.
    #[serde(default)]
    pub revision: u64,
}

impl Default for PersistedThreadReview {
    fn default() -> Self {
        Self {
            schema_version: REVIEW_SCHEMA_VERSION,
            env_id: String::new(),
            project_id: String::new(),
            thread_id: String::new(),
            worktree: WorktreeIdentity {
                checkout_path: PathBuf::new(),
                git_dir: PathBuf::new(),
                git_common_dir: PathBuf::new(),
                is_linked_worktree: false,
                worktree_key: String::new(),
            },
            reviewed_baseline: None,
            active_snapshot_id: None,
            viewed_files: BTreeMap::new(),
            comments: Vec::new(),
            worktree_prefs: None,
            ui_state: None,
            narrow_completions: Vec::new(),
            pending_delivery: None,
            pending_delivery_comment_versions: BTreeMap::new(),
            history: Vec::new(),
            revision: 0,
        }
    }
}

/// Baseline state captured when a caller loaded or last synced [`PersistedThreadReview`],
/// enabling three-way merge across concurrent writers on the same Thread review identity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewMergeBase {
    pub revision: u64,
    pub viewed_files: BTreeMap<String, FileVersionDigest>,
    pub comments: Vec<ReviewComment>,
    pub ui_state: Option<PersistedReviewUiState>,
}

impl ReviewMergeBase {
    /// Captures a merge base from a loaded or freshly persisted [`PersistedThreadReview`].
    pub fn from_record(record: &PersistedThreadReview) -> Self {
        Self {
            revision: record.revision,
            viewed_files: record.viewed_files.clone(),
            comments: record.comments.clone(),
            ui_state: record.ui_state.clone(),
        }
    }
}

/// Loaded review record paired with its optional protected unfinished snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedThreadReview {
    pub record: PersistedThreadReview,
    pub unfinished_snapshot: Option<ReviewSnapshot>,
    pub snapshot_recovery_warning: Option<String>,
}

/// Options controlling explicit bounded history cleanup (protected state is never deleted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewCleanupOptions {
    pub keep_recent_history: usize,
    pub keep_recent_narrow_completions: usize,
    pub prune_orphan_snapshots: bool,
}

impl Default for ReviewCleanupOptions {
    fn default() -> Self {
        Self {
            keep_recent_history: 0,
            keep_recent_narrow_completions: 0,
            prune_orphan_snapshots: true,
        }
    }
}

/// Summary of items removed and protected items preserved by explicit cleanup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewCleanupReport {
    pub removed_history_entries: usize,
    pub removed_narrow_completions: usize,
    pub removed_orphan_snapshots: usize,
    pub preserved_unfinished_snapshots: usize,
    pub preserved_unresolved_comments: usize,
    pub preserved_reviewed_baselines: usize,
    pub preserved_pending_deliveries: usize,
}
