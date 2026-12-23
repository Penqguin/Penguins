use super::{desktop, integration, projects, usage::*, workflows};
use crate::env::{EnvironmentError, capabilities::EnvironmentCapabilities};
use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf, time::Duration};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT_JOBS: usize = 2;
pub const DEFAULT_MAX_PENDING_JOBS: usize = 16;
pub(super) const MAX_RETAINED_FINISHED_JOBS: usize = 64;

#[derive(Clone, Debug)]
pub struct LocalCliConfig {
    pub binary_override: Option<PathBuf>,
    pub base_dir: Option<PathBuf>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub max_concurrent_jobs: usize,
    pub max_pending_jobs: usize,
}

impl Default for LocalCliConfig {
    fn default() -> Self {
        let base_dir = std::env::var_os("T3CODE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self {
            binary_override: None,
            base_dir,
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_concurrent_jobs: DEFAULT_MAX_CONCURRENT_JOBS,
            max_pending_jobs: DEFAULT_MAX_PENDING_JOBS,
        }
    }
}

/// Classifies whether an operation is safe to read/retry or mutates state (ADR-0016).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalCliOpKind {
    ReadOnly,
    Mutating {
        #[serde(default)]
        idempotency_key: Option<String>,
        reconcile_target: String,
    },
}

/// Typed local CLI operations accepted by [`LocalCliAdapter`]. Never carries arbitrary argv.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "args", rename_all = "snake_case")]
pub enum LocalCliOperation {
    ProbeVersion,
    ProbeStatus,
    ProbeCapabilities,
    Usage(UsageQuery),
    Project(Box<projects::ProjectOperation>),
    Workflow(Box<workflows::WorkflowOperation>),
    Desktop {
        #[serde(default)]
        project_id: Option<String>,
        operation: Box<desktop::DesktopOperation>,
    },
    Git(Box<desktop::DesktopGitQuery>),
}

impl LocalCliOperation {
    pub fn kind(&self) -> LocalCliOpKind {
        match self {
            Self::ProbeVersion
            | Self::ProbeStatus
            | Self::ProbeCapabilities
            | Self::Usage(_)
            | Self::Git(_) => LocalCliOpKind::ReadOnly,
            Self::Project(op) => op.kind(),
            Self::Workflow(op) => op.kind(),
            Self::Desktop { operation, .. } => operation.kind(),
        }
    }

    pub fn validate(&self) -> Result<(), LocalCliError> {
        match self {
            Self::ProbeVersion | Self::ProbeStatus | Self::ProbeCapabilities => Ok(()),
            Self::Usage(query) => query.validate(),
            Self::Project(op) => op.validate(),
            Self::Workflow(op) => op.validate(),
            Self::Desktop {
                project_id,
                operation,
            } => {
                integration::validate_optional_project_id(project_id.as_deref())?;
                operation.validate()
            }
            Self::Git(query) => query.validate(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::ProbeVersion => "t3 --version".into(),
            Self::ProbeStatus => "t3 status --json".into(),
            Self::ProbeCapabilities => "probe capabilities".into(),
            Self::Usage(query) => format!("t3 usage {}", query.kind.as_str()),
            Self::Project(op) => op.label(),
            Self::Workflow(op) => op.label(),
            Self::Desktop { operation, .. } => operation.label(),
            Self::Git(query) => match query.as_ref() {
                desktop::DesktopGitQuery::Status { .. } => "git status".into(),
                desktop::DesktopGitQuery::Diff { .. } => "git diff".into(),
                desktop::DesktopGitQuery::Branches { .. } => "git branches".into(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliVersionInfo {
    pub raw: String,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliServiceStatus {
    pub supported: bool,
    pub installed: bool,
    #[serde(default)]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub other_base_dir: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliStatusInfo {
    #[serde(default)]
    pub service: Option<CliServiceStatus>,
    #[serde(default)]
    pub connect_enabled: Option<bool>,
    #[serde(default)]
    pub lan_enabled: Option<bool>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum LocalCliResult {
    Version(CliVersionInfo),
    Status(CliStatusInfo),
    Capabilities(EnvironmentCapabilities),
    Usage(UsageReport),
    Admin { lines: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalCliError {
    Unsupported {
        reason: String,
    },
    Rejected {
        #[serde(default)]
        exit_code: Option<i32>,
        reason: String,
    },
    Unconfirmed {
        reason: String,
    },
    InvalidInput {
        reason: String,
    },
    Busy {
        reason: String,
    },
    OutputTooLarge {
        limit_bytes: usize,
    },
    ParseError {
        reason: String,
    },
    RecursionGuard {
        reason: String,
    },
    Io {
        reason: String,
    },
}

impl LocalCliError {
    pub fn to_environment_error(&self) -> EnvironmentError {
        match self {
            Self::Unsupported { reason } => EnvironmentError::Unsupported(reason.clone()),
            Self::Rejected { reason, .. } => EnvironmentError::Rejected(reason.clone()),
            Self::Unconfirmed { reason } => EnvironmentError::Unconfirmed(reason.clone()),
            Self::InvalidInput { reason } => EnvironmentError::Rejected(reason.clone()),
            Self::Busy { reason } => EnvironmentError::Unavailable(reason.clone()),
            Self::OutputTooLarge { limit_bytes } => EnvironmentError::Transport(format!(
                "Local CLI output exceeded limit ({limit_bytes} bytes)."
            )),
            Self::ParseError { reason } => EnvironmentError::Unconfirmed(reason.clone()),
            Self::RecursionGuard { reason } => EnvironmentError::Unsupported(reason.clone()),
            Self::Io { reason } => EnvironmentError::Unavailable(reason.clone()),
        }
    }
}

impl fmt::Display for LocalCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { reason }
            | Self::Rejected { reason, .. }
            | Self::Unconfirmed { reason }
            | Self::InvalidInput { reason }
            | Self::Busy { reason }
            | Self::ParseError { reason }
            | Self::RecursionGuard { reason }
            | Self::Io { reason } => f.write_str(reason),
            Self::OutputTooLarge { limit_bytes } => {
                write!(f, "Local CLI output exceeded {limit_bytes}-byte limit.")
            }
        }
    }
}

impl std::error::Error for LocalCliError {}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LocalCliJobStatus {
    Pending,
    Running,
    Completed { result: LocalCliResult },
    Failed { error: LocalCliError },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalCliJobUpdate {
    pub env_id: String,
    pub job_id: u64,
    pub status: LocalCliJobStatus,
}
