//! Typed local-only project rename/remove operations and reconciliation (L3, ADR-0016).
//!
//! # Verified Live Contract (`t3 v0.1.18-nightly.20261222.6640`)
//! - `t3 project rename [flags] <project> <title>`
//! - `t3 project remove [flags] <project>` (optional `--force` deletes the project and all threads)
//! - Neither command emits JSON or supports `--json`; exit code `0` means *acceptance only*.
//! - Both accept `--base-dir <dir>`, appended by [`LocalCliAdapter`](super::LocalCliAdapter) when
//!   `config.base_dir` is configured (`include_base_dir = true`).
//! - Authoritative final state must always be reconciled with a fresh `fetch_shell()` snapshot,
//!   never inferred from stdout/stderr, and mutating commands are never automatically retried.
//!
//! # Integration Contract
//! See `execute_project_operation`, `reconcile_with_fetch_shell`, and
//! `should_fallback_to_local_cli` for Hub/Standalone wiring after `local_cli.rs` exposes
//! `pub mod projects;`.

mod reconcile;

pub use reconcile::{
    ProjectReconciliation, classify_mutation_error, execute_project_operation,
    reconcile_project_operation, reconcile_project_snapshot, reconcile_with_fetch_shell,
};

use super::{LocalCliError, LocalCliOpKind};
use crate::env::{EnvironmentError, ProjectRecord, ShellSnapshot};
use crate::protocol::EnvironmentKind;
use serde::{Deserialize, Serialize};

pub const PROJECT_OP_ALLOW_AUTO_RETRY: bool = false;
pub const PROJECT_OP_USES_JSON_OUTPUT: bool = false;
pub const PROJECT_OP_INCLUDE_BASE_DIR: bool = true;
pub const MAX_PROJECT_ID_BYTES: usize = 256;
pub const MAX_PROJECT_TITLE_CHARS: usize = 200;

/// Strict ADR-0016 local-only gate matching `LocalCliAdapter::ensure_local_allowed`.
pub fn ensure_local_allowed(env_id: &str, env_kind: EnvironmentKind) -> Result<(), LocalCliError> {
    if env_kind != EnvironmentKind::Local || env_id != "local" {
        return Err(LocalCliError::Unsupported {
            reason: format!(
                "Local project CLI operations are disabled for Environment `{}` (local-only; zero remote fallback).",
                sanitize_display(env_id)
            ),
        });
    }
    Ok(())
}

/// Returns `true` only when a local RPC failure explicitly reports `Unsupported`
/// and may fall back to the local CLI adapter. Never falls back on `Rejected`,
/// `Unconfirmed`, `Auth`, `Unavailable`, `Transport`, or any remote Environment.
pub fn should_fallback_to_local_cli(
    rpc_err: &EnvironmentError,
    env_id: &str,
    env_kind: EnvironmentKind,
) -> bool {
    ensure_local_allowed(env_id, env_kind).is_ok()
        && matches!(rpc_err, EnvironmentError::Unsupported(_))
}

/// Stable project identity captured from a fresh [`ProjectRecord`] snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectIdentity {
    pub env_id: String,
    pub project_id: String,
    pub title: String,
    pub workspace_root: String,
    #[serde(default)]
    pub archived: bool,
}

impl ProjectIdentity {
    pub fn from_record(env_id: impl Into<String>, record: &ProjectRecord) -> Self {
        Self {
            env_id: env_id.into(),
            project_id: record.id.clone(),
            title: record.title.clone(),
            workspace_root: record.workspace_root.clone(),
            archived: record.archived,
        }
    }
}

/// Typed `/projects` slash-command parse result before snapshot resolution/confirmation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ProjectCliCommand {
    List,
    Rename {
        selector: String,
        new_title: String,
    },
    Remove {
        selector: String,
        #[serde(default)]
        force: bool,
    },
}

/// Typed local-only project rename request. Defaults to `confirmed = false`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRenameRequest {
    pub target: ProjectIdentity,
    pub new_title: String,
    #[serde(default)]
    pub confirmed: bool,
}

impl ProjectRenameRequest {
    pub fn new(target: ProjectIdentity, new_title: impl Into<String>) -> Self {
        Self {
            target,
            new_title: new_title.into(),
            confirmed: false,
        }
    }

    pub fn with_confirmed(mut self, confirmed: bool) -> Self {
        self.confirmed = confirmed;
        self
    }

    pub fn validate(&self) -> Result<(), LocalCliError> {
        validate_target_local(&self.target)?;
        validate_project_title(&self.new_title)?;
        if self.new_title == self.target.title {
            return Err(LocalCliError::InvalidInput {
                reason: "New project title must differ from the current title.".into(),
            });
        }
        if !self.confirmed {
            return Err(LocalCliError::InvalidInput {
                reason: "Project rename requires explicit confirmation before execution.".into(),
            });
        }
        Ok(())
    }
}

/// Typed local-only project remove request. Defaults to `force = false` and `confirmed = false`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRemoveRequest {
    pub target: ProjectIdentity,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub confirmed: bool,
}

impl ProjectRemoveRequest {
    pub fn new(target: ProjectIdentity) -> Self {
        Self {
            target,
            force: false,
            confirmed: false,
        }
    }

    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    pub fn with_confirmed(mut self, confirmed: bool) -> Self {
        self.confirmed = confirmed;
        self
    }

    pub fn validate(&self) -> Result<(), LocalCliError> {
        validate_target_local(&self.target)?;
        if !self.confirmed {
            return Err(LocalCliError::InvalidInput {
                reason: "Project removal requires explicit confirmation before execution.".into(),
            });
        }
        Ok(())
    }
}

/// Structured confirmation modal data derived from a [`ProjectOperation`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfirmationSummary {
    pub env_id: String,
    pub project_id: String,
    pub title: String,
    pub workspace_root: String,
    pub archived: bool,
    pub action: String,
    pub force: bool,
    pub warning: String,
}

/// Typed mutating project operations for the local CLI adapter. Never carries raw argv.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "args", rename_all = "snake_case")]
pub enum ProjectOperation {
    Rename(ProjectRenameRequest),
    Remove(ProjectRemoveRequest),
}

impl ProjectOperation {
    pub fn target(&self) -> &ProjectIdentity {
        match self {
            Self::Rename(req) => &req.target,
            Self::Remove(req) => &req.target,
        }
    }

    pub fn is_confirmed(&self) -> bool {
        match self {
            Self::Rename(req) => req.confirmed,
            Self::Remove(req) => req.confirmed,
        }
    }

    pub fn reconcile_target(&self) -> String {
        format!("project:{}", self.target().project_id)
    }

    /// Always mutating with no CLI idempotency flag and no automatic retry.
    pub fn kind(&self) -> LocalCliOpKind {
        LocalCliOpKind::Mutating {
            idempotency_key: None,
            reconcile_target: self.reconcile_target(),
        }
    }

    pub fn allow_auto_retry(&self) -> bool {
        PROJECT_OP_ALLOW_AUTO_RETRY
    }

    pub fn label(&self) -> String {
        match self {
            Self::Rename(req) => format!(
                "t3 project rename {}",
                sanitize_display(&req.target.project_id)
            ),
            Self::Remove(req) => {
                let id = sanitize_display(&req.target.project_id);
                if req.force {
                    format!("t3 project remove --force {id}")
                } else {
                    format!("t3 project remove {id}")
                }
            }
        }
    }

    pub fn confirmation_summary(&self) -> ProjectConfirmationSummary {
        let target = self.target();
        let env_id = sanitize_display(&target.env_id);
        let project_id = sanitize_display(&target.project_id);
        let title = sanitize_display(&target.title);
        let workspace_root = sanitize_display(&target.workspace_root);
        match self {
            Self::Rename(req) => {
                let new_title = sanitize_display(&req.new_title);
                ProjectConfirmationSummary {
                    env_id,
                    project_id,
                    title: title.clone(),
                    workspace_root,
                    archived: target.archived,
                    action: format!("Rename project `{title}` to `{new_title}`"),
                    force: false,
                    warning: "Verify project identity before renaming.".into(),
                }
            }
            Self::Remove(req) => {
                let warning = if req.force {
                    "--force is enabled: permanently deletes this project AND ALL of its threads."
                        .into()
                } else {
                    "Removes this project without --force (fails if threads remain). Enable --force only to delete the project and all of its threads."
                        .into()
                };
                ProjectConfirmationSummary {
                    env_id,
                    project_id,
                    title: title.clone(),
                    workspace_root,
                    archived: target.archived,
                    action: format!("Remove project `{title}`"),
                    force: req.force,
                    warning,
                }
            }
        }
    }

    /// Validates target locality, stable project ID, title rules, and explicit confirmation.
    pub fn validate(&self) -> Result<(), LocalCliError> {
        match self {
            Self::Rename(req) => req.validate(),
            Self::Remove(req) => req.validate(),
        }
    }

    /// Validates `self` and verifies current identity against a fresh [`ShellSnapshot`].
    pub fn validate_against_snapshot(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
        snapshot: &ShellSnapshot,
    ) -> Result<ProjectRecord, LocalCliError> {
        ensure_local_allowed(env_id, env_kind)?;
        check_target_env_matches(self.target(), env_id)?;
        self.validate()?;

        let target = self.target();
        let matches: Vec<&ProjectRecord> = snapshot
            .projects
            .iter()
            .filter(|p| p.id == target.project_id)
            .collect();
        let current = match matches.as_slice() {
            [] => {
                return Err(LocalCliError::Rejected {
                    exit_code: None,
                    reason: format!(
                        "Project `{}` no longer exists in Environment `{}`.",
                        sanitize_display(&target.project_id),
                        sanitize_display(env_id)
                    ),
                });
            }
            [only] => *only,
            _ => {
                return Err(LocalCliError::Rejected {
                    exit_code: None,
                    reason: format!(
                        "Ambiguous snapshot: multiple projects share id `{}` in Environment `{}`.",
                        sanitize_display(&target.project_id),
                        sanitize_display(env_id)
                    ),
                });
            }
        };

        if current.title != target.title {
            return Err(LocalCliError::Rejected {
                exit_code: None,
                reason: format!(
                    "Project `{}` title changed (expected `{}`, found `{}`). Refresh and re-confirm.",
                    sanitize_display(&target.project_id),
                    sanitize_display(&target.title),
                    sanitize_display(&current.title)
                ),
            });
        }
        if current.workspace_root != target.workspace_root {
            return Err(LocalCliError::Rejected {
                exit_code: None,
                reason: format!(
                    "Project `{}` workspace root changed (expected `{}`, found `{}`). Refresh and re-confirm.",
                    sanitize_display(&target.project_id),
                    sanitize_display(&target.workspace_root),
                    sanitize_display(&current.workspace_root)
                ),
            });
        }
        if current.archived != target.archived {
            return Err(LocalCliError::Rejected {
                exit_code: None,
                reason: format!(
                    "Project `{}` archived state changed (expected {}, found {}). Refresh and re-confirm.",
                    sanitize_display(&target.project_id),
                    target.archived,
                    current.archived
                ),
            });
        }
        Ok(current.clone())
    }

    /// Builds exact argv for `t3` after running [`Self::validate`].
    /// Never emits `--json` and never appends `--base-dir` (handled by `LocalCliAdapter`).
    pub fn args(&self) -> Result<Vec<String>, LocalCliError> {
        self.validate()?;
        let args = match self {
            Self::Rename(req) => vec![
                "project".to_owned(),
                "rename".to_owned(),
                req.target.project_id.clone(),
                req.new_title.clone(),
            ],
            Self::Remove(req) => {
                let mut argv = vec!["project".to_owned(), "remove".to_owned()];
                if req.force {
                    argv.push("--force".to_owned());
                }
                argv.push(req.target.project_id.clone());
                argv
            }
        };
        Ok(args)
    }

    /// Enforces the local-only Environment gate and builds exact typed argv.
    pub fn args_for(
        &self,
        env_id: &str,
        env_kind: EnvironmentKind,
    ) -> Result<Vec<String>, LocalCliError> {
        ensure_local_allowed(env_id, env_kind)?;
        check_target_env_matches(self.target(), env_id)?;
        self.args()
    }
}

/// Validates a stable project ID before it can be passed as a positional CLI argument.
pub fn validate_project_id(id: &str) -> Result<(), LocalCliError> {
    if id.is_empty() {
        return Err(LocalCliError::InvalidInput {
            reason: "Project id cannot be empty.".into(),
        });
    }
    if id.len() > MAX_PROJECT_ID_BYTES {
        return Err(LocalCliError::InvalidInput {
            reason: format!("Project id exceeds {MAX_PROJECT_ID_BYTES} bytes."),
        });
    }
    if id.trim() != id || id.chars().any(char::is_whitespace) {
        return Err(LocalCliError::InvalidInput {
            reason: "Project id cannot contain whitespace.".into(),
        });
    }
    if id.chars().any(char::is_control) {
        return Err(LocalCliError::InvalidInput {
            reason: "Project id cannot contain control characters.".into(),
        });
    }
    if id.starts_with('-') {
        return Err(LocalCliError::InvalidInput {
            reason: "Project id cannot start with `-`.".into(),
        });
    }
    if id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        return Err(LocalCliError::InvalidInput {
            reason: "Expected a stable project id, not a path.".into(),
        });
    }
    Ok(())
}

/// Validates a replacement project title before spawning `t3 project rename`.
pub fn validate_project_title(title: &str) -> Result<(), LocalCliError> {
    if title.trim().is_empty() {
        return Err(LocalCliError::InvalidInput {
            reason: "Project title cannot be empty.".into(),
        });
    }
    if title.trim() != title {
        return Err(LocalCliError::InvalidInput {
            reason: "Project title cannot have leading or trailing whitespace.".into(),
        });
    }
    if title.chars().count() > MAX_PROJECT_TITLE_CHARS {
        return Err(LocalCliError::InvalidInput {
            reason: format!("Project title exceeds {MAX_PROJECT_TITLE_CHARS} characters."),
        });
    }
    if title.chars().any(char::is_control) {
        return Err(LocalCliError::InvalidInput {
            reason: "Project title cannot contain control characters.".into(),
        });
    }
    if title.starts_with('-') {
        return Err(LocalCliError::InvalidInput {
            reason: "Project title cannot start with `-`.".into(),
        });
    }
    Ok(())
}

/// Resolves an `<id|title>` selector against a fresh [`ProjectRecord`] slice.
///
/// Exact stable `id` matches take precedence over exact `title` matches.
/// Ambiguous title matches fail explicitly rather than guessing.
pub fn resolve_project_selector(
    env_id: &str,
    selector: &str,
    projects: &[ProjectRecord],
) -> Result<ProjectIdentity, LocalCliError> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Err(LocalCliError::InvalidInput {
            reason: "Project selector cannot be empty.".into(),
        });
    }
    if selector.chars().any(char::is_control) {
        return Err(LocalCliError::InvalidInput {
            reason: "Project selector cannot contain control characters.".into(),
        });
    }

    let id_matches: Vec<&ProjectRecord> = projects.iter().filter(|p| p.id == trimmed).collect();
    if let [only] = id_matches.as_slice() {
        validate_project_id(&only.id)?;
        return Ok(ProjectIdentity::from_record(env_id, only));
    }
    if id_matches.len() > 1 {
        return Err(LocalCliError::Rejected {
            exit_code: None,
            reason: format!(
                "Ambiguous project snapshot: multiple projects share id `{}`.",
                sanitize_display(trimmed)
            ),
        });
    }

    let title_matches: Vec<&ProjectRecord> =
        projects.iter().filter(|p| p.title == trimmed).collect();
    match title_matches.as_slice() {
        [] => Err(LocalCliError::Rejected {
            exit_code: None,
            reason: format!(
                "Project `{}` was not found in Environment `{}`.",
                sanitize_display(trimmed),
                sanitize_display(env_id)
            ),
        }),
        [only] => {
            validate_project_id(&only.id)?;
            Ok(ProjectIdentity::from_record(env_id, only))
        }
        many => {
            let ids = many
                .iter()
                .map(|p| sanitize_display(&p.id))
                .collect::<Vec<_>>()
                .join(", ");
            Err(LocalCliError::InvalidInput {
                reason: format!(
                    "Project title `{}` is ambiguous ({ids}). Specify the stable project id.",
                    sanitize_display(trimmed)
                ),
            })
        }
    }
}

/// Parses `/projects [list|rename <id|title> <new-title>|remove <id|title> [--force]]`.
pub fn parse_project_command(raw: &str) -> Result<ProjectCliCommand, LocalCliError> {
    let tokens = split_quoted_tokens(raw)?;
    let Some((cmd, rest)) = tokens.split_first() else {
        return Ok(ProjectCliCommand::List);
    };
    match cmd.as_str() {
        "list" => {
            if !rest.is_empty() {
                return Err(LocalCliError::InvalidInput {
                    reason: "Unexpected arguments after `/projects list`.".into(),
                });
            }
            Ok(ProjectCliCommand::List)
        }
        "rename" => {
            if let Some(flag) = rest.iter().find(|tok| tok.starts_with('-')) {
                return Err(LocalCliError::InvalidInput {
                    reason: format!(
                        "Unexpected flag `{}` for `/projects rename`. Usage: /projects rename <id|title> <new-title>",
                        sanitize_display(flag)
                    ),
                });
            }
            if rest.len() < 2 {
                return Err(LocalCliError::InvalidInput {
                    reason: "Usage: /projects rename <id|title> <new-title>".into(),
                });
            }
            let selector = rest[0].clone();
            let new_title = rest[1..].join(" ");
            validate_project_title(&new_title)?;
            Ok(ProjectCliCommand::Rename {
                selector,
                new_title,
            })
        }
        "remove" => {
            let mut force = false;
            let mut selector: Option<String> = None;
            for tok in rest {
                if tok == "--force" {
                    if force {
                        return Err(LocalCliError::InvalidInput {
                            reason: "Duplicate `--force` flag.".into(),
                        });
                    }
                    force = true;
                } else if tok.starts_with('-') {
                    return Err(LocalCliError::InvalidInput {
                        reason: format!(
                            "Unexpected flag `{}` for `/projects remove`. Usage: /projects remove <id|title> [--force]",
                            sanitize_display(tok)
                        ),
                    });
                } else if selector.replace(tok.clone()).is_some() {
                    return Err(LocalCliError::InvalidInput {
                        reason: format!(
                            "Unexpected extra argument `{}`. Usage: /projects remove <id|title> [--force]",
                            sanitize_display(tok)
                        ),
                    });
                }
            }
            let Some(selector) = selector else {
                return Err(LocalCliError::InvalidInput {
                    reason: "Usage: /projects remove <id|title> [--force]".into(),
                });
            };
            Ok(ProjectCliCommand::Remove { selector, force })
        }
        other => Err(LocalCliError::InvalidInput {
            reason: format!(
                "Unknown /projects subcommand `{}`. Expected list, rename, or remove.",
                sanitize_display(other)
            ),
        }),
    }
}

fn validate_target_local(target: &ProjectIdentity) -> Result<(), LocalCliError> {
    if target.env_id != "local" {
        return Err(LocalCliError::Unsupported {
            reason: format!(
                "Local project CLI operations are disabled for target Environment `{}` (local-only; zero remote fallback).",
                sanitize_display(&target.env_id)
            ),
        });
    }
    validate_project_id(&target.project_id)?;
    if target.title.is_empty() {
        return Err(LocalCliError::InvalidInput {
            reason: "Expected current project title cannot be empty.".into(),
        });
    }
    if target.workspace_root.is_empty() {
        return Err(LocalCliError::InvalidInput {
            reason: "Expected project workspace root cannot be empty.".into(),
        });
    }
    Ok(())
}

fn check_target_env_matches(target: &ProjectIdentity, env_id: &str) -> Result<(), LocalCliError> {
    if target.env_id != "local" {
        return Err(LocalCliError::Unsupported {
            reason: format!(
                "Local project CLI operations are disabled for target Environment `{}` (local-only; zero remote fallback).",
                sanitize_display(&target.env_id)
            ),
        });
    }
    if target.env_id != env_id {
        return Err(LocalCliError::Rejected {
            exit_code: None,
            reason: format!(
                "Project target Environment `{}` does not match `{}`.",
                sanitize_display(&target.env_id),
                sanitize_display(env_id)
            ),
        });
    }
    Ok(())
}

fn sanitize_display(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for seq in chars.by_ref() {
                    if ('@'..='~').contains(&seq) {
                        break;
                    }
                }
            }
            continue;
        }
        if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn split_quoted_tokens(raw: &str) -> Result<Vec<String>, LocalCliError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;

    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => {
                current.push(ch);
            }
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                in_token = true;
            }
            None if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None => {
                current.push(ch);
                in_token = true;
            }
        }
    }

    if quote.is_some() {
        return Err(LocalCliError::InvalidInput {
            reason: "Unclosed quote in `/projects` arguments.".into(),
        });
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}
