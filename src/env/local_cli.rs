//! Hub-owned, typed, capability-aware async local `t3` CLI adapter (ADR-0016).
//!
//! # Security & Runtime Guarantees
//! - **Local-only trust boundary:** Strictly gated to `env_kind == EnvironmentKind::Local`
//!   and `env_id == "local"`. Remote or non-local targets return
//!   [`LocalCliError::Unsupported`] immediately with zero subprocess spawns.
//! - **No arbitrary argv:** Callers can submit only typed [`LocalCliOperation`] variants.
//!   Arguments are passed directly to `Command::new(binary).args(&argv)` (no shell).
//! - **Bounded resources:** Enforces `max_concurrent_jobs`, `max_pending_jobs`, per-command
//!   timeout with `kill()` + `wait()`, and bounded stdout/stderr reader threads capped at
//!   `max_output_bytes`.
//! - **Recursion guard:** Reuses [`crate::t3_cli`] guard validation, sets
//!   `PENGUINS_T3_FORWARD_GUARD`, and strips legacy `PENGUINS_T3_FORWARD_DEPTH`.
//! - **Shared in-process:** Owned by the Hub daemon (`src/hub/server.rs`) and shared
//!   in-process by `--no-tmux` standalone mode (`src/tui/standalone.rs`).
//!
//! # Extension Contract (Project / Workflow / Desktop Follow-ups)
//! To add a new local CLI capability lane without weakening the trust boundary:
//! 1. Add a typed sub-enum module under `src/env/local_cli/<area>.rs` with `validate(&self)`
//!    and `args(&self) -> Vec<String>` (never expose raw argv passthrough or blind `--json`).
//! 2. Add a variant to [`LocalCliOperation`] and classify it in [`LocalCliOperation::kind`]:
//!    - Read-only queries return [`LocalCliOpKind::ReadOnly`].
//!    - Mutating operations return [`LocalCliOpKind::Mutating`] with an optional idempotency
//!      key (`--id` / `--key`) and `reconcile_target`.
//! 3. Add a typed result variant to [`LocalCliResult`] (or `Accepted { reconcile_target }`
//!    for mutations without JSON output — exit code `0` means *acceptance only*, never
//!    authoritative final state).
//! 4. In `execute_operation`, decode JSON strictly for read queries, treat non-zero exits
//!    as [`LocalCliError::Rejected`] (or [`LocalCliError::Unsupported`] for unknown
//!    subcommand/flag errors, degrading the cached [`EnvironmentCapabilities`] entry), and
//!    never auto-retry [`LocalCliError::Unconfirmed`] on mutating operations.
//! 5. Reconcile authoritative state after mutating acceptance with a fresh RPC or JSON read.

pub mod desktop;
pub mod integration;
mod probe;
pub mod projects;
mod runner;
pub mod usage;
pub mod workflows;

pub use usage::{
    UsageAccountLimits, UsageBucket, UsageCostReport, UsageKind, UsageLimitDetails,
    UsageLimitWindow, UsageLimitsReport, UsagePricingInfo, UsageQuery, UsageReport,
    UsageResetCredits, UsageSourceStatus, UsageTokenTotals, UsageTokensReport, decode_usage_output,
    format_token_count,
};

use super::capabilities::{
    CapabilityCache, CapabilityKey, EnvironmentCapabilities, normalize_version,
};
use super::{EnvironmentError, ShellSnapshot};
use crate::protocol::EnvironmentKind;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub type ProjectShellFetcher =
    Arc<dyn Fn() -> Result<ShellSnapshot, EnvironmentError> + Send + Sync>;

/// Non-wire execution context resolved by the trusted Hub or Standalone layer.
#[derive(Clone, Default)]
pub(crate) struct JobContext {
    pub(crate) trusted_cwd: Option<PathBuf>,
    pub(crate) trusted_git_root: Option<desktop::TrustedProjectRoot>,
    pub(crate) await_external_reconcile: bool,
    pub(crate) project_shell_fetcher: Option<ProjectShellFetcher>,
}

/// A project CLI mutation that exited 0 and awaits fresh `fetch_shell()` RPC reconciliation.
pub struct PendingProjectReconcile {
    pub job_id: u64,
    pub env_id: String,
    pub op: projects::ProjectOperation,
}

mod types;
use types::MAX_RETAINED_FINISHED_JOBS;
pub use types::*;

struct QueuedJob {
    job_id: u64,
    env_id: String,
    op: LocalCliOperation,
    ctx: JobContext,
}

struct JobRecord {
    env_id: String,
    status: LocalCliJobStatus,
}

struct AdapterState {
    next_job_id: u64,
    queue: VecDeque<QueuedJob>,
    priority_queue: VecDeque<QueuedJob>,
    jobs: HashMap<u64, JobRecord>,
    finished_order: VecDeque<u64>,
    completed_updates: VecDeque<LocalCliJobUpdate>,
    pending_reconcile: HashMap<u64, PendingProjectReconcile>,
    pending_reconcile_order: VecDeque<u64>,
    reconciling_jobs: HashSet<u64>,
    active_project_jobs: HashMap<u64, String>,
    active_project_reads: HashMap<u64, String>,
    reserved_project: Option<String>,
    active_workers: usize,
    reserved_workers: usize,
    spawned_workers: usize,
    shutting_down: bool,
    cache: CapabilityCache,
    runtime_rejected: HashSet<(String, CapabilityKey, &'static str)>,
    server_versions: HashMap<String, Option<String>>,
    version_epochs: HashMap<String, u64>,
}

/// Holds an idle worker slot and project-write lock across fresh preflight and dispatch.
pub struct ProjectDispatchReservation<'a> {
    adapter: &'a LocalCliAdapter,
    env_id: String,
    project_id: String,
    active: bool,
}

impl ProjectDispatchReservation<'_> {
    /// Atomically hands the validated project mutation off to the reserved idle worker.
    pub fn dispatch(mut self, op: projects::ProjectOperation) -> Result<u64, LocalCliError> {
        op.validate()?;
        if op.target().project_id != self.project_id {
            return Err(LocalCliError::InvalidInput {
                reason: "Project dispatch did not match the reserved project identity.".into(),
            });
        }
        let ctx = JobContext {
            await_external_reconcile: true,
            ..JobContext::default()
        };
        let (job_id, should_spawn) = {
            let mut state = self
                .adapter
                .inner
                .state
                .lock()
                .map_err(|_| LocalCliError::Io {
                    reason: "Local CLI adapter lock unavailable.".into(),
                })?;
            if state.shutting_down {
                return Err(LocalCliError::Busy {
                    reason: "Local CLI adapter is shutting down.".into(),
                });
            }
            self.active = false;
            state.reserved_workers = state.reserved_workers.saturating_sub(1);
            state.reserved_project = None;
            let job_id = state.next_job_id;
            state.next_job_id += 1;
            state.jobs.insert(
                job_id,
                JobRecord {
                    env_id: self.env_id.clone(),
                    status: LocalCliJobStatus::Pending,
                },
            );
            state
                .active_project_jobs
                .insert(job_id, self.project_id.clone());
            state.priority_queue.push_back(QueuedJob {
                job_id,
                env_id: self.env_id.clone(),
                op: LocalCliOperation::Project(Box::new(op)),
                ctx,
            });
            let should_spawn = maybe_claim_worker_spawn(&mut state, &self.adapter.inner.config);
            self.adapter.inner.cv.notify_all();
            (job_id, should_spawn)
        };
        if should_spawn {
            spawn_worker(&self.adapter.inner, job_id, &self.env_id);
        }
        Ok(job_id)
    }
}

impl Drop for ProjectDispatchReservation<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let spawn = if let Ok(mut state) = self.adapter.inner.state.lock() {
            state.reserved_workers = state.reserved_workers.saturating_sub(1);
            if state.reserved_project.as_deref() == Some(self.project_id.as_str()) {
                state.reserved_project = None;
            }
            let spawn = maybe_claim_worker_spawn(&mut state, &self.adapter.inner.config);
            self.adapter.inner.cv.notify_all();
            spawn
        } else {
            false
        };
        if spawn {
            spawn_worker(&self.adapter.inner, 0, &self.env_id);
        }
    }
}

struct AdapterInner {
    config: LocalCliConfig,
    state: Mutex<AdapterState>,
    cv: Condvar,
}

/// Thread-safe, bounded async runner for typed local-only `t3` CLI operations.
pub struct LocalCliAdapter {
    inner: Arc<AdapterInner>,
}

impl Default for LocalCliAdapter {
    fn default() -> Self {
        Self::new(LocalCliConfig::default())
    }
}

impl Drop for LocalCliAdapter {
    fn drop(&mut self) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.shutting_down = true;
            self.inner.cv.notify_all();
        }
    }
}

impl LocalCliAdapter {
    pub fn new(config: LocalCliConfig) -> Self {
        let config = LocalCliConfig {
            max_concurrent_jobs: config.max_concurrent_jobs.max(1),
            max_pending_jobs: config.max_pending_jobs.max(1),
            max_output_bytes: config.max_output_bytes.max(128),
            timeout: if config.timeout.is_zero() {
                Duration::from_millis(50)
            } else {
                config.timeout
            },
            ..config
        };
        Self {
            inner: Arc::new(AdapterInner {
                config,
                state: Mutex::new(AdapterState {
                    next_job_id: 1,
                    queue: VecDeque::new(),
                    priority_queue: VecDeque::new(),
                    jobs: HashMap::new(),
                    finished_order: VecDeque::new(),
                    completed_updates: VecDeque::new(),
                    pending_reconcile: HashMap::new(),
                    pending_reconcile_order: VecDeque::new(),
                    reconciling_jobs: HashSet::new(),
                    active_project_jobs: HashMap::new(),
                    active_project_reads: HashMap::new(),
                    reserved_project: None,
                    active_workers: 0,
                    reserved_workers: 0,
                    spawned_workers: 0,
                    shutting_down: false,
                    cache: CapabilityCache::default(),
                    runtime_rejected: HashSet::new(),
                    server_versions: HashMap::new(),
                    version_epochs: HashMap::new(),
                }),
                cv: Condvar::new(),
            }),
        }
    }

    pub fn default_from_env() -> Self {
        Self::new(LocalCliConfig::default())
    }

    /// Strict ADR-0016 local-only gate. Never permits remote or secondary env IDs.
    pub fn ensure_local_allowed(
        env_id: &str,
        env_kind: EnvironmentKind,
    ) -> Result<(), LocalCliError> {
        if env_kind != EnvironmentKind::Local || env_id != "local" {
            return Err(LocalCliError::Unsupported {
                reason: format!(
                    "Local CLI adapter is disabled for Environment `{env_id}` (local-only; zero remote fallback)."
                ),
            });
        }
        Ok(())
    }

    /// Submits a typed local-only CLI operation without blocking on subprocess I/O.
    pub fn submit(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        op: LocalCliOperation,
    ) -> Result<u64, LocalCliError> {
        self.submit_inner(env_id, env_kind, op, JobContext::default())
    }

    /// Submits a typed local-only operation using a Hub-resolved trusted project cwd.
    pub fn submit_with_cwd(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        op: LocalCliOperation,
        trusted_cwd: Option<PathBuf>,
    ) -> Result<u64, LocalCliError> {
        self.submit_inner(
            env_id,
            env_kind,
            op,
            JobContext {
                trusted_cwd,
                ..JobContext::default()
            },
        )
    }

    /// Submits a read-only local git query against a Hub-resolved [`desktop::TrustedProjectRoot`].
    pub fn submit_git_with_root(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        query: desktop::DesktopGitQuery,
        trusted_root: desktop::TrustedProjectRoot,
    ) -> Result<u64, LocalCliError> {
        self.submit_inner(
            env_id,
            env_kind,
            LocalCliOperation::Git(Box::new(query)),
            JobContext {
                trusted_git_root: Some(trusted_root),
                ..JobContext::default()
            },
        )
    }

    /// Submits a local project mutation with an injected `fetch_shell` closure (runs full
    /// preflight -> single-shot CLI -> fresh reconcile on the background worker thread).
    pub fn submit_project_with_shell(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        op: projects::ProjectOperation,
        fetch_shell: ProjectShellFetcher,
    ) -> Result<u64, LocalCliError> {
        self.submit_inner(
            env_id,
            env_kind,
            LocalCliOperation::Project(Box::new(op)),
            JobContext {
                project_shell_fetcher: Some(fetch_shell),
                ..JobContext::default()
            },
        )
    }

    /// Reserves an idle worker and serializes project mutations through reconciliation.
    pub fn reserve_project_dispatch(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        project_id: &str,
    ) -> Result<ProjectDispatchReservation<'_>, LocalCliError> {
        Self::ensure_local_allowed(env_id, env_kind)?;
        let mut state = self.inner.state.lock().map_err(|_| LocalCliError::Io {
            reason: "Local CLI adapter lock unavailable.".into(),
        })?;
        self.check_outstanding_locked(&state)?;
        if has_any_project_in_flight(&state)
            || state.active_project_reads.values().any(|p| p == project_id)
        {
            return Err(LocalCliError::Busy {
                reason: "Another project mutation is still running or awaiting reconciliation. Try again shortly.".into(),
            });
        }
        if state.active_workers.saturating_add(state.reserved_workers)
            >= self.inner.config.max_concurrent_jobs
        {
            return Err(LocalCliError::Busy {
                reason: "No idle local CLI worker available to validate and dispatch project mutation immediately.".into(),
            });
        }
        state.reserved_workers += 1;
        state.reserved_project = Some(project_id.to_owned());
        Ok(ProjectDispatchReservation {
            adapter: self,
            env_id: env_id.to_owned(),
            project_id: project_id.to_owned(),
            active: true,
        })
    }

    /// Rejects operations targeting a project with an in-flight or reconciling mutation.
    pub fn ensure_project_idle(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        project_id: &str,
    ) -> Result<(), LocalCliError> {
        Self::ensure_local_allowed(env_id, env_kind)?;
        let state = self.inner.state.lock().map_err(|_| LocalCliError::Io {
            reason: "Local CLI adapter lock unavailable.".into(),
        })?;
        if has_project_conflict(&state, project_id) {
            return Err(LocalCliError::Busy {
                reason: format!(
                    "Project `{project_id}` has a mutation in progress or awaiting reconciliation."
                ),
            });
        }
        Ok(())
    }

    fn check_outstanding_locked(&self, state: &AdapterState) -> Result<(), LocalCliError> {
        if state.shutting_down {
            return Err(LocalCliError::Busy {
                reason: "Local CLI adapter is shutting down.".into(),
            });
        }
        if outstanding_count(state) >= self.max_outstanding() {
            return Err(LocalCliError::Busy {
                reason: format!(
                    "Local CLI outstanding job limit reached ({}). Drain completions or wait for reconciliation.",
                    self.max_outstanding()
                ),
            });
        }
        Ok(())
    }

    fn max_outstanding(&self) -> usize {
        self.inner
            .config
            .max_concurrent_jobs
            .saturating_add(self.inner.config.max_pending_jobs)
    }

    fn submit_inner(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        op: LocalCliOperation,
        ctx: JobContext,
    ) -> Result<u64, LocalCliError> {
        Self::ensure_local_allowed(env_id, env_kind)?;
        op.validate()?;
        if matches!(op, LocalCliOperation::Project(_))
            && !ctx.await_external_reconcile
            && ctx.project_shell_fetcher.is_none()
        {
            return Err(LocalCliError::InvalidInput {
                reason: "Project mutations require fresh shell RPC preflight and reconciliation (use Hub/Standalone or submit_project_with_shell).".into(),
            });
        }
        if matches!(op, LocalCliOperation::Git(_)) && ctx.trusted_git_root.is_none() {
            return Err(LocalCliError::InvalidInput {
                reason: "Git queries require a Hub-resolved trusted local project root (never caller paths).".into(),
            });
        }

        let (job_id, should_spawn) = {
            let mut state = self.inner.state.lock().map_err(|_| LocalCliError::Io {
                reason: "Local CLI adapter lock unavailable.".into(),
            })?;
            self.check_outstanding_locked(&state)?;
            let is_deferred_project =
                matches!(op, LocalCliOperation::Project(_)) && ctx.await_external_reconcile;
            let project_target = match &op {
                LocalCliOperation::Project(p) => Some(p.target().project_id.clone()),
                _ => None,
            };
            if project_target.as_deref().is_some_and(|pid| {
                has_any_project_in_flight(&state)
                    || state.active_project_reads.values().any(|p| p == pid)
            }) {
                return Err(LocalCliError::Busy {
                    reason: "Another project mutation is still running or awaiting reconciliation. Try again shortly.".into(),
                });
            }
            if let Some(pid) = operation_project_id(&op)
                && has_project_conflict(&state, pid)
            {
                return Err(LocalCliError::Busy {
                    reason: format!(
                        "Project `{pid}` has a mutation in progress or awaiting reconciliation."
                    ),
                });
            }
            if is_deferred_project {
                if state.active_workers.saturating_add(state.reserved_workers)
                    >= self.inner.config.max_concurrent_jobs
                {
                    return Err(LocalCliError::Busy {
                        reason: "No idle local CLI worker available to dispatch preflighted project mutation immediately.".into(),
                    });
                }
            } else if state.queue.len().saturating_add(state.priority_queue.len())
                >= self.inner.config.max_pending_jobs
            {
                return Err(LocalCliError::Busy {
                    reason: format!(
                        "Local CLI job queue is full ({} pending). Try again shortly.",
                        self.inner.config.max_pending_jobs
                    ),
                });
            }
            let job_id = state.next_job_id;
            state.next_job_id += 1;
            state.jobs.insert(
                job_id,
                JobRecord {
                    env_id: env_id.to_owned(),
                    status: LocalCliJobStatus::Pending,
                },
            );
            if let Some(pid) = project_target {
                state.active_project_jobs.insert(job_id, pid);
            }
            if let Some(pid) = operation_project_id(&op) {
                state.active_project_reads.insert(job_id, pid.to_owned());
            }
            let queued = QueuedJob {
                job_id,
                env_id: env_id.to_owned(),
                op,
                ctx,
            };
            if is_deferred_project {
                state.priority_queue.push_back(queued);
            } else {
                state.queue.push_back(queued);
            }
            let should_spawn = maybe_claim_worker_spawn(&mut state, &self.inner.config);
            self.inner.cv.notify_all();
            (job_id, should_spawn)
        };

        if should_spawn {
            spawn_worker(&self.inner, job_id, env_id);
        }

        Ok(job_id)
    }

    /// Polls the current state of `job_id` without blocking.
    pub fn poll(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        job_id: u64,
    ) -> Result<LocalCliJobStatus, LocalCliError> {
        Self::ensure_local_allowed(env_id, env_kind)?;
        let state = self.inner.state.lock().map_err(|_| LocalCliError::Io {
            reason: "Local CLI adapter lock unavailable.".into(),
        })?;
        match state.jobs.get(&job_id) {
            Some(record) if record.env_id == env_id => Ok(record.status.clone()),
            _ => Err(LocalCliError::Rejected {
                exit_code: None,
                reason: format!("Unknown local CLI job `{job_id}` for Environment `{env_id}`."),
            }),
        }
    }

    /// Drains newly completed/failed job updates for Hub/Standalone event fanout.
    pub fn drain_completed(&self) -> Vec<LocalCliJobUpdate> {
        let Ok(mut state) = self.inner.state.lock() else {
            return Vec::new();
        };
        state.completed_updates.drain(..).collect()
    }

    /// Returns `true` if `job_id` is still retained by this adapter.
    pub fn is_job_retained(&self, job_id: u64) -> bool {
        self.inner
            .state
            .lock()
            .is_ok_and(|s| s.jobs.contains_key(&job_id))
    }

    /// Takes a specific accepted project mutation awaiting fresh `fetch_shell()` reconciliation.
    pub fn take_pending_project_reconcile(&self, job_id: u64) -> Option<PendingProjectReconcile> {
        let mut state = self.inner.state.lock().ok()?;
        let pending = state.pending_reconcile.remove(&job_id)?;
        state.pending_reconcile_order.retain(|id| *id != job_id);
        state.reconciling_jobs.insert(job_id);
        Some(pending)
    }

    /// Takes all accepted project mutations awaiting fresh `fetch_shell()` reconciliation.
    pub fn take_all_pending_project_reconciles(&self) -> Vec<PendingProjectReconcile> {
        let Ok(mut state) = self.inner.state.lock() else {
            return Vec::new();
        };
        let ids: Vec<u64> = state.pending_reconcile_order.drain(..).collect();
        ids.into_iter()
            .filter_map(|id| {
                let pending = state.pending_reconcile.remove(&id)?;
                state.reconciling_jobs.insert(id);
                Some(pending)
            })
            .collect()
    }

    /// Records the authoritative post-reconciliation status for a deferred project mutation.
    pub fn finish_reconciled_job(&self, job_id: u64, env_id: String, status: LocalCliJobStatus) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.pending_reconcile.remove(&job_id);
            state.pending_reconcile_order.retain(|id| *id != job_id);
            state.reconciling_jobs.remove(&job_id);
            state.active_project_jobs.remove(&job_id);
            finish_job_locked(&mut state, job_id, env_id, status);
        }
    }

    /// Returns the cached capability snapshot for `env_id` verified against the actual
    /// binary identity, configured `base_dir`, and recorded `server_version` (no subprocesses).
    pub fn cached_capabilities(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
    ) -> EnvironmentCapabilities {
        if let Err(err) = Self::ensure_local_allowed(env_id, env_kind) {
            return EnvironmentCapabilities::unsupported_remote(env_id, err.to_string());
        }
        let binary_id = runner::current_binary_identity(&self.inner.config);
        let base_dir_str = self
            .inner
            .config
            .base_dir
            .as_ref()
            .map(|p| p.display().to_string());
        let Ok(state) = self.inner.state.lock() else {
            return EnvironmentCapabilities::local_unknown(env_id);
        };
        let known_srv = state.server_versions.get(env_id).and_then(|v| v.clone());
        if let (Some(bin_id), Some(cached)) =
            (binary_id.as_deref(), state.cache.latest_for_env(env_id))
            && integration::cached_key_matches(
                cached,
                bin_id,
                base_dir_str.as_deref(),
                known_srv.as_deref(),
            )
        {
            return cached.clone();
        }
        let mut unknown = EnvironmentCapabilities::local_unknown(env_id);
        unknown.server_version = known_srv;
        unknown
    }

    /// Clears cached capabilities, stale server version, and runtime rejections for `env_id`.
    pub fn invalidate_capabilities(&self, env_id: &str) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.cache.invalidate_env(env_id);
            state.runtime_rejected.retain(|(id, _, _)| id != env_id);
            state.server_versions.remove(env_id);
            bump_version_epoch(&mut state, env_id);
        }
    }

    /// Records the authoritative server version observed over RPC, invalidating stale cache entries.
    pub fn record_server_version(&self, env_id: &str, version: Option<String>) {
        let normalized = version
            .map(|v| normalize_version(&v))
            .filter(|v| !v.is_empty());
        if let Ok(mut state) = self.inner.state.lock() {
            let changed = state.server_versions.get(env_id) != Some(&normalized);
            state.server_versions.insert(env_id.to_owned(), normalized);
            if changed {
                state.cache.invalidate_env(env_id);
                state.runtime_rejected.retain(|(id, _, _)| id != env_id);
                bump_version_epoch(&mut state, env_id);
            }
        }
    }
}

fn bump_version_epoch(state: &mut AdapterState, env_id: &str) {
    let entry = state.version_epochs.entry(env_id.to_owned()).or_insert(0);
    *entry = entry.wrapping_add(1);
}

fn outstanding_count(state: &AdapterState) -> usize {
    state.queue.len()
        + state.priority_queue.len()
        + state.active_workers
        + state.reserved_workers
        + state.pending_reconcile.len()
        + state.reconciling_jobs.len()
        + state.completed_updates.len()
}

fn has_any_project_in_flight(state: &AdapterState) -> bool {
    state.reserved_project.is_some() || !state.active_project_jobs.is_empty()
}

fn has_project_conflict(state: &AdapterState, project_id: &str) -> bool {
    state.reserved_project.as_deref() == Some(project_id)
        || state.active_project_jobs.values().any(|p| p == project_id)
}

fn operation_project_id(op: &LocalCliOperation) -> Option<&str> {
    match op {
        LocalCliOperation::Desktop {
            project_id: Some(pid),
            ..
        } => Some(pid.as_str()),
        LocalCliOperation::Git(q) => Some(q.project_id()),
        _ => None,
    }
}

fn maybe_claim_worker_spawn(state: &mut AdapterState, config: &LocalCliConfig) -> bool {
    if state.spawned_workers >= config.max_concurrent_jobs {
        return false;
    }
    let idle_workers = state.spawned_workers.saturating_sub(state.active_workers);
    let normal_slots = config
        .max_concurrent_jobs
        .saturating_sub(state.active_workers.saturating_add(state.reserved_workers));
    let runnable = state
        .priority_queue
        .len()
        .saturating_add(state.queue.len().min(normal_slots));
    if runnable > idle_workers {
        state.spawned_workers += 1;
        true
    } else {
        false
    }
}

fn spawn_worker(inner: &Arc<AdapterInner>, job_id: u64, env_id: &str) {
    let worker_inner = inner.clone();
    let spawn_res = thread::Builder::new()
        .name("penguins-local-cli".into())
        .spawn(move || worker_loop(worker_inner));
    if let Err(err) = spawn_res
        && let Ok(mut state) = inner.state.lock()
    {
        state.spawned_workers = state.spawned_workers.saturating_sub(1);
        if job_id != 0 && state.spawned_workers == 0 {
            state.active_project_jobs.remove(&job_id);
            state.active_project_reads.remove(&job_id);
            state.queue.retain(|q| q.job_id != job_id);
            state.priority_queue.retain(|q| q.job_id != job_id);
            state.active_project_jobs.remove(&job_id);
            finish_job_locked(
                &mut state,
                job_id,
                env_id.to_owned(),
                LocalCliJobStatus::Failed {
                    error: LocalCliError::Io {
                        reason: format!("Failed to spawn local CLI worker: {err}"),
                    },
                },
            );
        }
    }
}

fn finish_job_locked(
    state: &mut AdapterState,
    job_id: u64,
    env_id: String,
    status: LocalCliJobStatus,
) {
    state.jobs.insert(
        job_id,
        JobRecord {
            env_id: env_id.clone(),
            status: status.clone(),
        },
    );
    state.completed_updates.push_back(LocalCliJobUpdate {
        env_id,
        job_id,
        status,
    });
    state.finished_order.push_back(job_id);
    while state.finished_order.len() > MAX_RETAINED_FINISHED_JOBS {
        if let Some(old_id) = state.finished_order.pop_front() {
            state.jobs.remove(&old_id);
        }
    }
}

fn worker_loop(inner: Arc<AdapterInner>) {
    loop {
        let job = {
            let Ok(mut state) = inner.state.lock() else {
                return;
            };
            loop {
                let can_pop_normal = !state.queue.is_empty()
                    && state.active_workers.saturating_add(state.reserved_workers)
                        < inner.config.max_concurrent_jobs;
                if !state.priority_queue.is_empty() || can_pop_normal {
                    break;
                }
                if state.shutting_down {
                    state.spawned_workers = state.spawned_workers.saturating_sub(1);
                    return;
                }
                let Ok(next) = inner.cv.wait(state) else {
                    return;
                };
                state = next;
            }
            let Some(job) = state
                .priority_queue
                .pop_front()
                .or_else(|| state.queue.pop_front())
            else {
                continue;
            };
            state.active_workers += 1;
            if let Some(record) = state.jobs.get_mut(&job.job_id) {
                record.status = LocalCliJobStatus::Running;
            }
            job
        };

        let outcome = runner::execute_operation(&inner, &job.env_id, &job.op, &job.ctx);

        if let Ok(mut state) = inner.state.lock() {
            state.active_workers = state.active_workers.saturating_sub(1);
            state.active_project_reads.remove(&job.job_id);
            match outcome {
                Ok(runner::ExecutionOutcome::Completed(result)) => {
                    state.active_project_jobs.remove(&job.job_id);
                    finish_job_locked(
                        &mut state,
                        job.job_id,
                        job.env_id,
                        LocalCliJobStatus::Completed { result },
                    );
                }
                Ok(runner::ExecutionOutcome::PendingProjectReconcile(op)) => {
                    state.pending_reconcile.insert(
                        job.job_id,
                        PendingProjectReconcile {
                            job_id: job.job_id,
                            env_id: job.env_id,
                            op,
                        },
                    );
                    state.pending_reconcile_order.push_back(job.job_id);
                }
                Err(error) => {
                    state.active_project_jobs.remove(&job.job_id);
                    finish_job_locked(
                        &mut state,
                        job.job_id,
                        job.env_id,
                        LocalCliJobStatus::Failed { error },
                    );
                }
            }
        }
    }
}
