//! Read-only Git inspection layer reusing L5 repository boundary and config hardening.
//!
//! Every Git invocation runs with `--no-optional-locks`, `--no-pager`, `GIT_OPTIONAL_LOCKS=0`,
//! disabled hooks/filters/diff-drivers/fsmonitor/ssh, process-group timeout enforcement, and
//! direct `.git` inspection (no ancestor discovery). Never writes Git objects, refs, or the index.

mod batch;
mod parser;
mod path_ops;

pub(crate) use batch::{CaptureBudgets, RawBlobData, materialize_blob};
pub(crate) use parser::{
    DiffTreeRawEntry, parse_diff_tree_paths_z, parse_diff_tree_raw_z,
    parse_status_porcelain_v2_z_checked, parse_tree_entries_z, parse_worktree_list_z_checked,
    validate_oid,
};
pub use parser::{TreeEntry, parse_status_porcelain_v2_z, validate_git_ref};
pub(crate) use path_ops::WorkingFileOutcome;
pub use path_ops::resolve_safe_rel_path;

use super::hash::sha256_hex;
use super::types::{
    CapturedContent, FileMode, FileVersionDigest, ReviewError, SnapshotLimits, WorktreeIdentity,
};
use crate::env::local_cli::LocalCliError;
use crate::env::local_cli::desktop::git::{
    SafeGitOutput, push_safe_git_base_args, run_safe_git_raw,
};
use crate::env::local_cli::desktop::git_config::{GitSuppressionOverrides, inspect_repo_path};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

pub(crate) const MAX_BLOB_READ_BYTES: usize = 32 * 1024 * 1024;

pub struct ReadOnlyGitContext {
    pub checkout_path: PathBuf,
    pub(crate) checkout_str: String,
    pub worktree: WorktreeIdentity,
    pub(crate) overrides: GitSuppressionOverrides,
    pub(crate) timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadState {
    pub head_oid: Option<String>,
    pub head_branch: Option<String>,
    pub upstream: Option<String>,
    pub detached: bool,
    pub unborn: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitStatusEntry {
    pub x: char,
    pub y: char,
    pub path: String,
    pub orig_path: Option<String>,
    pub head_mode: Option<FileMode>,
    pub index_mode: Option<FileMode>,
    pub worktree_mode: Option<FileMode>,
    pub head_oid: Option<String>,
    pub index_oid: Option<String>,
    pub untracked: bool,
    pub unmerged: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub head: HeadState,
    pub entries: Vec<GitStatusEntry>,
    pub raw_bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub head_oid: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexFingerprint {
    pub exists: bool,
    pub len: u64,
    pub modified_nanos: Option<u128>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStatFingerprint {
    pub exists: bool,
    pub len: u64,
    pub modified_nanos: Option<u128>,
    pub is_symlink: bool,
    pub is_executable: bool,
}

impl ReadOnlyGitContext {
    pub fn open(checkout_path: &Path, limits: &SnapshotLimits) -> Result<Self, ReviewError> {
        let limits = limits.clamped();
        let canonical = fs::canonicalize(checkout_path).map_err(|e| {
            ReviewError::CheckoutUnavailable(format!(
                "Cannot access checkout `{}`: {e}",
                checkout_path.display()
            ))
        })?;
        if !canonical.is_dir() {
            return Err(ReviewError::CheckoutUnavailable(format!(
                "Checkout `{}` is not a directory.",
                canonical.display()
            )));
        }
        let inspected = inspect_repo_path(&canonical).map_err(map_cli_err)?;
        let checkout_str = canonical
            .to_str()
            .ok_or_else(|| {
                ReviewError::CheckoutUnavailable("Checkout path is not valid UTF-8.".into())
            })?
            .to_owned();
        let is_linked_worktree = inspected.git_dir != inspected.common_dir;
        let key_input = format!("{}\0{}", inspected.git_dir.display(), canonical.display());
        let worktree_key = sha256_hex(key_input.as_bytes())[..16].to_owned();
        Ok(Self {
            checkout_path: canonical.clone(),
            checkout_str,
            worktree: WorktreeIdentity {
                checkout_path: canonical,
                git_dir: inspected.git_dir,
                git_common_dir: inspected.common_dir,
                is_linked_worktree,
                worktree_key,
            },
            overrides: inspected.overrides,
            timeout: Duration::from_millis(limits.git_timeout_ms),
        })
    }

    pub(crate) fn run_git(
        &self,
        sub_args: &[&str],
        max_bytes: usize,
        truncate_on_cap: bool,
    ) -> Result<SafeGitOutput, ReviewError> {
        let mut args = Vec::new();
        push_safe_git_base_args(&mut args, &self.overrides, &self.checkout_str);
        args.extend(sub_args.iter().map(|s| (*s).to_owned()));
        run_safe_git_raw(
            &self.checkout_path,
            None,
            &args,
            self.timeout,
            max_bytes,
            truncate_on_cap,
        )
        .map_err(map_cli_err)
    }

    fn run_git_ok(&self, sub_args: &[&str], max_bytes: usize) -> Result<Vec<u8>, ReviewError> {
        let out = self.run_git(sub_args, max_bytes, false)?;
        if !out.success {
            let msg = String::from_utf8_lossy(if out.stderr.is_empty() {
                &out.stdout
            } else {
                &out.stderr
            })
            .trim()
            .to_owned();
            return Err(ReviewError::GitFailed(if msg.is_empty() {
                format!("git {} failed", sub_args.first().copied().unwrap_or(""))
            } else {
                msg
            }));
        }
        Ok(out.stdout)
    }

    pub fn read_index_fingerprint(&self) -> IndexFingerprint {
        let index_path = self.worktree.git_dir.join("index");
        match fs::symlink_metadata(&index_path) {
            Ok(meta) => IndexFingerprint {
                exists: true,
                len: meta.len(),
                modified_nanos: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos()),
            },
            Err(_) => IndexFingerprint {
                exists: false,
                len: 0,
                modified_nanos: None,
            },
        }
    }

    pub fn read_status(&self) -> Result<StatusSnapshot, ReviewError> {
        let stdout = self.run_git_ok(
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                "--untracked-files=all",
                "--no-renames",
            ],
            16 * 1024 * 1024,
        )?;
        parse_status_porcelain_v2_z_checked(&stdout)
    }

    pub fn list_worktrees(&self) -> Result<Vec<WorktreeEntry>, ReviewError> {
        let stdout =
            self.run_git_ok(&["worktree", "list", "--porcelain", "-z"], 2 * 1024 * 1024)?;
        parse_worktree_list_z_checked(&stdout)
    }

    pub fn resolve_commit_oid(&self, rev: &str) -> Result<Option<String>, ReviewError> {
        validate_git_ref(rev)?;
        let spec = format!("{rev}^{{commit}}");
        let out = self.run_git(
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &spec,
            ],
            1024,
            false,
        )?;
        if out.success {
            let oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if oid.is_empty() {
                Ok(None)
            } else {
                Ok(Some(oid))
            }
        } else {
            Ok(None)
        }
    }

    pub fn commit_exists(&self, oid: &str) -> Result<bool, ReviewError> {
        validate_oid(oid)?;
        let spec = format!("{oid}^{{commit}}");
        let out = self.run_git(&["cat-file", "-e", &spec], 1024, false)?;
        Ok(out.success)
    }

    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>, ReviewError> {
        validate_oid(a)?;
        validate_oid(b)?;
        let out = self.run_git(&["merge-base", "--", a, b], 1024, false)?;
        if out.success {
            let oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            Ok((!oid.is_empty()).then_some(oid))
        } else if out.exit_code == Some(1) {
            Ok(None)
        } else {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(ReviewError::GitFailed(if msg.is_empty() {
                "git merge-base failed".into()
            } else {
                msg
            }))
        }
    }

    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, ReviewError> {
        validate_oid(ancestor)?;
        validate_oid(descendant)?;
        let out = self.run_git(
            &["merge-base", "--is-ancestor", "--", ancestor, descendant],
            1024,
            false,
        )?;
        if out.success {
            Ok(true)
        } else if out.exit_code == Some(1) {
            Ok(false)
        } else {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(ReviewError::GitFailed(if msg.is_empty() {
                "git merge-base --is-ancestor failed".into()
            } else {
                msg
            }))
        }
    }

    pub fn read_origin_head_branch(&self) -> Option<String> {
        let out = self
            .run_git(
                &[
                    "symbolic-ref",
                    "--quiet",
                    "--short",
                    "refs/remotes/origin/HEAD",
                ],
                1024,
                false,
            )
            .ok()?;
        if !out.success {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!s.is_empty()).then_some(s)
    }

    pub fn read_local_config(&self, key: &str) -> Option<String> {
        let out = self
            .run_git(&["config", "--local", "--get", key], 2048, false)
            .ok()?;
        if !out.success {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!s.is_empty()).then_some(s)
    }

    pub fn list_tree_entries(
        &self,
        commit_oid: &str,
    ) -> Result<BTreeMap<String, TreeEntry>, ReviewError> {
        validate_oid(commit_oid)?;
        let stdout = self.run_git_ok(&["ls-tree", "-r", "-z", commit_oid], 16 * 1024 * 1024)?;
        parse_tree_entries_z(&stdout)
    }

    pub fn diff_trees_paths(
        &self,
        from_oid: &str,
        to_oid: &str,
    ) -> Result<Vec<String>, ReviewError> {
        validate_oid(from_oid)?;
        validate_oid(to_oid)?;
        if from_oid == to_oid {
            return Ok(Vec::new());
        }
        let stdout = self.run_git_ok(
            &[
                "diff-tree",
                "-r",
                "--name-only",
                "-z",
                "--no-commit-id",
                "--no-renames",
                from_oid,
                to_oid,
            ],
            16 * 1024 * 1024,
        )?;
        parse_diff_tree_paths_z(&stdout)
    }

    pub(crate) fn diff_trees_raw(
        &self,
        from_oid: &str,
        to_oid: &str,
    ) -> Result<Vec<DiffTreeRawEntry>, ReviewError> {
        validate_oid(from_oid)?;
        validate_oid(to_oid)?;
        if from_oid == to_oid {
            return Ok(Vec::new());
        }
        let stdout = self.run_git_ok(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--no-commit-id",
                "--no-renames",
                from_oid,
                to_oid,
            ],
            16 * 1024 * 1024,
        )?;
        parse_diff_tree_raw_z(&stdout)
    }

    pub fn read_blob_version_and_content(
        &self,
        mode: FileMode,
        blob_oid: &str,
        limits: &SnapshotLimits,
        inline_budget: &mut usize,
    ) -> Result<(FileVersionDigest, Option<CapturedContent>), ReviewError> {
        if mode == FileMode::Gitlink {
            let digest = FileVersionDigest {
                mode,
                byte_len: 0,
                sha256: sha256_hex(blob_oid.as_bytes()),
                git_blob_oid: blob_oid.to_owned(),
                is_binary: false,
            };
            return Ok((
                digest,
                Some(CapturedContent::Gitlink {
                    commit_oid: blob_oid.to_owned(),
                }),
            ));
        }
        let limits = limits.clamped();
        let mut budgets = CaptureBudgets {
            remaining_inline_bytes: *inline_budget,
            remaining_preview_bytes: limits
                .max_preview_bytes
                .min(SnapshotLimits::HARD_MAX_TOTAL_PREVIEW_BYTES),
        };
        let blobs = self.batch_read_blobs(
            &[(mode, blob_oid.to_owned())],
            &limits,
            budgets.remaining_inline_bytes,
            budgets.remaining_preview_bytes,
        )?;
        let raw = blobs.get(blob_oid).ok_or_else(|| {
            ReviewError::GitFailed(format!("Missing blob `{blob_oid}` from batch read."))
        })?;
        let res = materialize_blob(mode, blob_oid, raw, &limits, &mut budgets);
        *inline_budget = budgets.remaining_inline_bytes;
        Ok(res)
    }

    pub fn read_working_file(
        &self,
        rel_path: &str,
        expected_mode: Option<FileMode>,
        limits: &SnapshotLimits,
        inline_budget: &mut usize,
    ) -> Result<
        Option<(
            FileVersionDigest,
            Option<CapturedContent>,
            FileStatFingerprint,
        )>,
        ReviewError,
    > {
        let limits = limits.clamped();
        let mut budgets = CaptureBudgets {
            remaining_inline_bytes: *inline_budget,
            remaining_preview_bytes: limits
                .max_preview_bytes
                .min(SnapshotLimits::HARD_MAX_TOTAL_PREVIEW_BYTES),
        };
        match self.read_working_file_with_budgets(rel_path, expected_mode, &limits, &mut budgets)? {
            WorkingFileOutcome::Missing | WorkingFileOutcome::Directory => Ok(None),
            WorkingFileOutcome::Captured {
                digest,
                content,
                stat,
                ..
            } => {
                *inline_budget = budgets.remaining_inline_bytes;
                Ok(Some((digest, content, stat)))
            }
            WorkingFileOutcome::Unavailable { reason, .. } => Err(ReviewError::Io(reason)),
        }
    }
}

pub(crate) fn map_cli_err(err: LocalCliError) -> ReviewError {
    ReviewError::GitFailed(err.to_string())
}
