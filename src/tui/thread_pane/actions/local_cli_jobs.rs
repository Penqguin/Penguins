//! Shared local CLI job tracking, capability-probe caching, and bounded poll recovery (ADR-0016).
//!
//! Fixes Sol findings uniformly across `/usage`, admin parity modals, and docked Sidebar:
//! - Requires exact `Some(job_id)` match on every result/error update (never `is_some_and`).
//! - Tracks capability probes independently from active modal jobs.
//! - Preserves full [`TrackedJob`] metadata across polled completions and terminal errors.
//! - Retains safe read-only workflow refresh operations (never writes) for `r`.
//! - Keeps tracking detached mutating jobs after `Esc`/cancel so outcomes and uncertainty
//!   are reported without stealing focus or auto-retrying.
//! - Avoids re-probing capabilities on every modal open when already cached for `env_id`.
//! - Recovers lost `HubEvent::LocalCliJobUpdated` events via bounded fallback polling.

use crate::env::capabilities::EnvironmentCapabilities;
use crate::env::local_cli::workflows::WorkflowOperation;
use crate::env::local_cli::{LocalCliJobStatus, LocalCliJobUpdate, LocalCliOperation};
use crate::protocol::{HubClient, HubRequest, HubResponse};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub(in crate::tui) const INITIAL_POLL_DELAY: Duration = Duration::from_millis(250);
pub(in crate::tui) const MAX_POLL_INTERVAL: Duration = Duration::from_millis(1_000);
pub(in crate::tui) const MAX_POLL_ATTEMPTS: u32 = 30;
pub(in crate::tui) const MAX_JOB_WAIT: Duration = Duration::from_secs(20);
pub(in crate::tui) const MAX_CONSECUTIVE_POLL_ERRORS: u32 = 2;
const MAX_DETACHED_JOBS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum TrackedJobKind {
    Probe,
    Usage,
    Project,
    Workflow,
    Desktop,
    Git,
}

impl TrackedJobKind {
    pub fn from_op(op: &LocalCliOperation) -> Self {
        match op {
            LocalCliOperation::ProbeCapabilities
            | LocalCliOperation::ProbeVersion
            | LocalCliOperation::ProbeStatus => Self::Probe,
            LocalCliOperation::Usage(_) => Self::Usage,
            LocalCliOperation::Project(_) => Self::Project,
            LocalCliOperation::Workflow(_) => Self::Workflow,
            LocalCliOperation::Desktop { .. } => Self::Desktop,
            LocalCliOperation::Git(_) => Self::Git,
        }
    }
}

/// Extracts a safe read-only [`WorkflowOperation`] for modal refresh (`r`).
/// Mutating operations ALWAYS return `None` so writes are never replayed.
pub(in crate::tui) fn safe_workflow_refresh_op(
    op: &LocalCliOperation,
) -> Option<WorkflowOperation> {
    match op {
        LocalCliOperation::Workflow(wf) => match wf.as_ref() {
            WorkflowOperation::List(_)
            | WorkflowOperation::Show(_)
            | WorkflowOperation::Questions(_) => Some((**wf).clone()),
            WorkflowOperation::Start(_)
            | WorkflowOperation::Resume(_)
            | WorkflowOperation::Cancel(_)
            | WorkflowOperation::Signal(_)
            | WorkflowOperation::Withdraw(_) => None,
        },
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct TrackedJob {
    pub env_id: String,
    pub job_id: u64,
    pub kind: TrackedJobKind,
    pub label: String,
    pub is_mutating: bool,
    pub workflow_refresh_op: Option<WorkflowOperation>,
    pub detached: bool,
    pub started_at: Instant,
    pub next_poll_at: Instant,
    pub attempts: u32,
    pub consecutive_errors: u32,
}

impl TrackedJob {
    fn new(
        env_id: String,
        job_id: u64,
        kind: TrackedJobKind,
        label: String,
        is_mutating: bool,
        workflow_refresh_op: Option<WorkflowOperation>,
        now: Instant,
    ) -> Self {
        Self {
            env_id,
            job_id,
            kind,
            label,
            is_mutating,
            workflow_refresh_op: if is_mutating {
                None
            } else {
                workflow_refresh_op
            },
            detached: false,
            started_at: now,
            next_poll_at: now + INITIAL_POLL_DELAY,
            attempts: 0,
            consecutive_errors: 0,
        }
    }

    fn next_backoff(&self) -> Duration {
        match self.attempts {
            0..=2 => INITIAL_POLL_DELAY,
            3..=5 => Duration::from_millis(500),
            _ => MAX_POLL_INTERVAL,
        }
    }
}

#[derive(Clone, Debug)]
pub(in crate::tui) enum PollOutcome {
    Finished {
        update: Box<LocalCliJobUpdate>,
        tracked: Box<TrackedJob>,
    },
    TerminalError {
        tracked: Box<TrackedJob>,
        message: String,
        unconfirmed: bool,
    },
}

#[derive(Default)]
pub(in crate::tui) struct LocalCliJobTracker {
    active_job: Option<TrackedJob>,
    detached_jobs: Vec<TrackedJob>,
    probe_job: Option<TrackedJob>,
    cached_caps: HashMap<String, EnvironmentCapabilities>,
}

impl LocalCliJobTracker {
    pub fn track_active(
        &mut self,
        env_id: String,
        job_id: u64,
        op: &LocalCliOperation,
        is_mutating: bool,
        now: Instant,
    ) {
        let kind = TrackedJobKind::from_op(op);
        let label = op.label();
        let refresh = safe_workflow_refresh_op(op);
        self.active_job = Some(TrackedJob::new(
            env_id,
            job_id,
            kind,
            label,
            is_mutating,
            refresh,
            now,
        ));
    }

    pub fn track_active_usage(&mut self, env_id: String, job_id: u64, now: Instant) {
        self.active_job = Some(TrackedJob::new(
            env_id,
            job_id,
            TrackedJobKind::Usage,
            "usage".into(),
            false,
            None,
            now,
        ));
    }

    /// Moves a running mutating active job into `detached_jobs` so `Esc`/cancel/new submits
    /// never stop tracking its outcome or unconfirmed failure. Read-only jobs are dropped.
    pub fn detach_active_if_mutating(&mut self) -> Option<TrackedJob> {
        let mut job = self.active_job.take()?;
        if !job.is_mutating {
            return None;
        }
        job.detached = true;
        if self.detached_jobs.len() >= MAX_DETACHED_JOBS {
            self.detached_jobs.remove(0);
        }
        self.detached_jobs.push(job.clone());
        Some(job)
    }

    pub fn finish_active_if_matches(&mut self, env_id: &str, job_id: u64) -> Option<TrackedJob> {
        if self
            .active_job
            .as_ref()
            .is_some_and(|j| j.env_id == env_id && j.job_id == job_id)
        {
            self.active_job.take()
        } else {
            None
        }
    }

    pub fn finish_detached_if_matches(&mut self, env_id: &str, job_id: u64) -> Option<TrackedJob> {
        let pos = self
            .detached_jobs
            .iter()
            .position(|j| j.env_id == env_id && j.job_id == job_id)?;
        Some(self.detached_jobs.remove(pos))
    }

    pub fn track_probe(&mut self, env_id: String, job_id: u64, now: Instant) {
        self.probe_job = Some(TrackedJob::new(
            env_id,
            job_id,
            TrackedJobKind::Probe,
            "probe capabilities".into(),
            false,
            None,
            now,
        ));
    }

    pub fn finish_probe_if_matches(&mut self, env_id: &str, job_id: u64) -> bool {
        if self
            .probe_job
            .as_ref()
            .is_some_and(|j| j.env_id == env_id && j.job_id == job_id)
        {
            self.probe_job = None;
            true
        } else {
            false
        }
    }

    pub fn cache_capabilities(&mut self, caps: EnvironmentCapabilities) {
        if caps.key.is_some() || caps.cli_version.is_some() {
            self.cached_caps.insert(caps.env_id.clone(), caps);
        }
    }

    pub fn invalidate_capabilities(&mut self, env_id: &str) {
        self.cached_caps.remove(env_id);
        if self.probe_job.as_ref().is_some_and(|j| j.env_id == env_id) {
            self.probe_job = None;
        }
    }

    /// Returns cached capabilities when probed, querying Hub once if not cached locally.
    /// Does NOT submit a probe subprocess when capabilities are already known or a probe is in flight.
    pub fn resolve_capabilities(
        &mut self,
        env_id: &str,
        client: &mut dyn HubClient,
        now: Instant,
    ) -> EnvironmentCapabilities {
        if env_id != "local" {
            return EnvironmentCapabilities::unsupported_remote(
                env_id,
                format!(
                    "Local CLI adapter is disabled for Environment `{env_id}` (local-only; zero remote fallback)."
                ),
            );
        }
        if let Some(cached) = self.cached_caps.get(env_id) {
            return cached.clone();
        }
        let caps = match client.request(HubRequest::GetCapabilities {
            env_id: env_id.to_owned(),
            refresh: false,
        }) {
            Ok(HubResponse::Capabilities(caps)) => {
                self.cache_capabilities(caps.clone());
                caps
            }
            _ => EnvironmentCapabilities::local_unknown(env_id),
        };
        let already_probed = caps.key.is_some() || caps.cli_version.is_some();
        let probe_in_flight = self.probe_job.as_ref().is_some_and(|j| j.env_id == env_id);
        if !already_probed
            && !probe_in_flight
            && let Ok(HubResponse::LocalCliJobSubmitted { job_id }) =
                client.request(HubRequest::SubmitLocalCliJob {
                    env_id: env_id.to_owned(),
                    op: LocalCliOperation::ProbeCapabilities,
                })
        {
            self.track_probe(env_id.to_owned(), job_id, now);
        }
        caps
    }

    /// Polls any due capability probe, active job, and detached mutating jobs using bounded
    /// backoff and timeouts while preserving full [`TrackedJob`] metadata.
    pub fn poll_due(&mut self, now: Instant, client: &mut dyn HubClient) -> Vec<PollOutcome> {
        let mut outcomes = Vec::new();
        if let Some(outcome) = poll_slot(&mut self.probe_job, now, client) {
            outcomes.push(outcome);
        }
        if let Some(outcome) = poll_slot(&mut self.active_job, now, client) {
            outcomes.push(outcome);
        }
        let mut still_running = Vec::with_capacity(self.detached_jobs.len());
        for job in self.detached_jobs.drain(..) {
            let mut slot = Some(job);
            if let Some(outcome) = poll_slot(&mut slot, now, client) {
                outcomes.push(outcome);
            }
            if let Some(remaining) = slot {
                still_running.push(remaining);
            }
        }
        self.detached_jobs = still_running;
        outcomes
    }
}

fn poll_slot(
    slot: &mut Option<TrackedJob>,
    now: Instant,
    client: &mut dyn HubClient,
) -> Option<PollOutcome> {
    let job = slot.as_mut()?;
    if now < job.next_poll_at {
        return None;
    }
    if job.attempts >= MAX_POLL_ATTEMPTS || now.duration_since(job.started_at) >= MAX_JOB_WAIT {
        let done = slot.take()?;
        let msg = if done.is_mutating {
            format!(
                "Timed out waiting for `{}` job `{}` (outcome unconfirmed; do not auto-retry).",
                done.label, done.job_id
            )
        } else {
            format!(
                "Timed out waiting for local CLI job `{}` (no response from Hub).",
                done.job_id
            )
        };
        let unconfirmed = done.is_mutating;
        return Some(PollOutcome::TerminalError {
            tracked: Box::new(done),
            message: msg,
            unconfirmed,
        });
    }

    job.attempts += 1;
    job.next_poll_at = now + job.next_backoff();
    let (env_id, job_id, is_mutating) = (job.env_id.clone(), job.job_id, job.is_mutating);

    match client.request(HubRequest::PollLocalCliJob {
        env_id: env_id.clone(),
        job_id,
    }) {
        Ok(HubResponse::LocalCliJob(LocalCliJobStatus::Pending | LocalCliJobStatus::Running)) => {
            job.consecutive_errors = 0;
            None
        }
        Ok(HubResponse::LocalCliJob(status)) => {
            let tracked = slot.take()?;
            Some(PollOutcome::Finished {
                update: Box::new(LocalCliJobUpdate {
                    env_id,
                    job_id,
                    status,
                }),
                tracked: Box::new(tracked),
            })
        }
        Ok(HubResponse::Error(err)) => {
            let done = slot.take()?;
            let classified = classify_poll_error(&err, job_id, is_mutating);
            Some(PollOutcome::TerminalError {
                tracked: Box::new(done),
                message: classified,
                unconfirmed: is_mutating,
            })
        }
        Ok(_) => {
            let done = slot.take()?;
            Some(PollOutcome::TerminalError {
                tracked: Box::new(done),
                message: format!(
                    "Unexpected Hub response while polling job `{job_id}`{}",
                    if is_mutating {
                        " (outcome unconfirmed; do not auto-retry)."
                    } else {
                        "."
                    }
                ),
                unconfirmed: is_mutating,
            })
        }
        Err(err) => {
            job.consecutive_errors += 1;
            if is_immediate_terminal_error(&err)
                || job.consecutive_errors >= MAX_CONSECUTIVE_POLL_ERRORS
            {
                let done = slot.take()?;
                Some(PollOutcome::TerminalError {
                    tracked: Box::new(done),
                    message: classify_poll_error(&err, job_id, is_mutating),
                    unconfirmed: is_mutating,
                })
            } else {
                None
            }
        }
    }
}

pub(in crate::tui) fn is_immediate_terminal_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    [
        "unauthorized",
        "forbidden",
        "permission denied",
        "auth",
        "token",
        "unknown local cli job",
        "unknown environment",
        "unsupported",
        "disabled",
        "stale",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn classify_poll_error(err: &str, job_id: u64, is_mutating: bool) -> String {
    let lower = err.to_ascii_lowercase();
    let kind = if lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("auth")
        || lower.contains("permission")
    {
        "Unauthorized"
    } else if lower.contains("unknown local cli job") || lower.contains("stale") {
        "Stale or unknown job"
    } else if lower.contains("disconnect")
        || lower.contains("broken pipe")
        || lower.contains("connection reset")
        || lower.contains("eof")
        || lower.contains("closed")
    {
        "Hub disconnected"
    } else {
        "Job poll failed"
    };
    if is_mutating {
        format!(
            "{kind} while checking job `{job_id}` (outcome unconfirmed; do not auto-retry): {err}"
        )
    } else {
        format!("{kind} while checking job `{job_id}`: {err}")
    }
}
