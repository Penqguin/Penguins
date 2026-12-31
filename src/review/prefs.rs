//! Per-worktree manual base persistence stored outside Git repositories.
//!
//! Only explicitly selected manual bases are persisted; automatic branch detection
//! (`BranchDivergence`, `UncommittedFallback`, or `.git/config` fallbacks) is never saved here.
//! Concurrent readers/writers coordinate via an advisory `.lock` file and private `0600` atomic
//! renames, matching [`crate::state::WorkspaceState`].

use crate::review::fs_util::{
    ensure_outside_git_dir, validate_worktree_identity, with_file_lock, write_private_atomic_bytes,
};
use crate::review::git_ro::validate_git_ref;
use crate::review::hash::sha256_hex;
use crate::review::types::{
    REVIEW_SCHEMA_VERSION, ReviewError, ReviewScope, WorktreeIdentity, WorktreeReviewPrefs,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const PREFS_PATH_ENV: &str = "PENGUINS_REVIEW_PREFS_PATH";

/// Remembered UI layout preferences for Thread code review (Phase 2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewLayoutPrefs {
    pub navigator_open: bool,
    pub navigator_width: u16,
}

impl Default for ReviewLayoutPrefs {
    fn default() -> Self {
        Self {
            navigator_open: true,
            navigator_width: 30,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct PersistedReviewPrefs {
    schema_version: u32,
    layout: ReviewLayoutPrefs,
    worktrees: BTreeMap<String, WorktreeReviewPrefs>,
}

impl Default for PersistedReviewPrefs {
    fn default() -> Self {
        Self {
            schema_version: REVIEW_SCHEMA_VERSION,
            layout: ReviewLayoutPrefs::default(),
            worktrees: BTreeMap::new(),
        }
    }
}

/// Returns the default outside-repo file path for persisted per-worktree review preferences.
pub fn default_prefs_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(PREFS_PATH_ENV)
        && !explicit.trim().is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Ok(state_path) = std::env::var("PENGUINS_STATE_PATH")
        && !state_path.trim().is_empty()
    {
        return Some(PathBuf::from(state_path).with_file_name("review-prefs.json"));
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("penguins/review-prefs.json"));
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".local/state/penguins/review-prefs.json"))
}

/// Stable full-length key scoped to a canonical Git worktree identity.
pub fn worktree_storage_key(worktree: &WorktreeIdentity) -> String {
    let raw = format!(
        "{}\0{}\0{}",
        worktree.git_common_dir.display(),
        worktree.git_dir.display(),
        worktree.checkout_path.display()
    );
    sha256_hex(raw.as_bytes())
}

/// Loads persisted preferences for `worktree` from [`default_prefs_path`], if configured.
pub fn load_worktree_prefs(
    worktree: &WorktreeIdentity,
) -> Result<Option<WorktreeReviewPrefs>, ReviewError> {
    let Some(path) = default_prefs_path() else {
        return Ok(None);
    };
    load_worktree_prefs_at(&path, worktree)
}

/// Loads persisted preferences for `worktree` from `path`.
pub fn load_worktree_prefs_at(
    path: &Path,
    worktree: &WorktreeIdentity,
) -> Result<Option<WorktreeReviewPrefs>, ReviewError> {
    validate_worktree_identity(worktree)?;
    let store = read_prefs_file(path)?;
    let key = worktree_storage_key(worktree);
    let Some(entry) = store.worktrees.get(&key) else {
        return Ok(None);
    };
    if &entry.worktree != worktree {
        return Err(ReviewError::Io(format!(
            "Persisted review prefs entry for `{}` does not match worktree identity.",
            worktree.checkout_path.display()
        )));
    }
    if let Some(base) = entry.remembered_base.as_deref() {
        validate_git_ref(base).map_err(|e| {
            ReviewError::BaselineUnavailable(format!(
                "Persisted manual base `{base}` is invalid: {e}"
            ))
        })?;
    }
    Ok(Some(entry.clone()))
}

/// Loads the remembered manual base branch/commit for `worktree` from [`default_prefs_path`].
pub fn load_manual_base(worktree: &WorktreeIdentity) -> Result<Option<String>, ReviewError> {
    let Some(path) = default_prefs_path() else {
        return Ok(None);
    };
    load_manual_base_at(&path, worktree)
}

/// Loads the remembered manual base branch/commit for `worktree` from `path`.
pub fn load_manual_base_at(
    path: &Path,
    worktree: &WorktreeIdentity,
) -> Result<Option<String>, ReviewError> {
    let Some(entry) = load_worktree_prefs_at(path, worktree)? else {
        return Ok(None);
    };
    Ok(entry
        .remembered_base
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty()))
}

/// Persists a manually selected base branch/commit for `worktree` at [`default_prefs_path`].
pub fn save_manual_base(worktree: &WorktreeIdentity, base_ref: &str) -> Result<(), ReviewError> {
    let path = default_prefs_path().ok_or_else(|| {
        ReviewError::Io("Cannot persist manual base: no state directory is configured.".into())
    })?;
    save_manual_base_at(&path, worktree, base_ref)
}

/// Persists a manually selected base branch/commit for `worktree` at `path`.
pub fn save_manual_base_at(
    path: &Path,
    worktree: &WorktreeIdentity,
    base_ref: &str,
) -> Result<(), ReviewError> {
    validate_worktree_identity(worktree)?;
    let trimmed = base_ref.trim();
    if trimmed.is_empty() {
        return Err(ReviewError::BaselineUnavailable(
            "Manual base branch or commit cannot be empty.".into(),
        ));
    }
    validate_git_ref(trimmed)?;
    ensure_outside_git_dir(path, worktree)?;

    with_file_lock(path, |locked_path| {
        let mut store = read_prefs_file(locked_path)?;
        let key = worktree_storage_key(worktree);
        let preferred_scope = store
            .worktrees
            .get(&key)
            .and_then(|prev| prev.preferred_scope.clone());
        store.worktrees.insert(
            key,
            WorktreeReviewPrefs {
                worktree: worktree.clone(),
                remembered_base: Some(trimmed.to_owned()),
                preferred_scope,
            },
        );
        write_private_atomic(locked_path, &store)
    })
}

/// Clears any persisted manual base for `worktree` at [`default_prefs_path`].
pub fn clear_manual_base(worktree: &WorktreeIdentity) -> Result<(), ReviewError> {
    let Some(path) = default_prefs_path() else {
        return Ok(());
    };
    clear_manual_base_at(&path, worktree)
}

/// Clears any persisted manual base for `worktree` at `path`.
pub fn clear_manual_base_at(path: &Path, worktree: &WorktreeIdentity) -> Result<(), ReviewError> {
    validate_worktree_identity(worktree)?;
    if !path.exists() {
        return Ok(());
    }
    ensure_outside_git_dir(path, worktree)?;
    with_file_lock(path, |locked_path| {
        let mut store = read_prefs_file(locked_path)?;
        let key = worktree_storage_key(worktree);
        let remove_entry = match store.worktrees.get_mut(&key) {
            Some(entry) => {
                entry.remembered_base = None;
                entry.preferred_scope.is_none()
            }
            None => false,
        };
        if remove_entry {
            store.worktrees.remove(&key);
        }
        write_private_atomic(locked_path, &store)
    })
}

/// Persists preferred scope alongside `worktree` prefs at `path` (helper for downstream phases).
pub fn save_preferred_scope_at(
    path: &Path,
    worktree: &WorktreeIdentity,
    scope: Option<ReviewScope>,
) -> Result<(), ReviewError> {
    validate_worktree_identity(worktree)?;
    ensure_outside_git_dir(path, worktree)?;
    with_file_lock(path, |locked_path| {
        let mut store = read_prefs_file(locked_path)?;
        let key = worktree_storage_key(worktree);
        let remembered_base = store
            .worktrees
            .get(&key)
            .and_then(|prev| prev.remembered_base.clone());
        if remembered_base.is_none() && scope.is_none() {
            store.worktrees.remove(&key);
        } else {
            store.worktrees.insert(
                key,
                WorktreeReviewPrefs {
                    worktree: worktree.clone(),
                    remembered_base,
                    preferred_scope: scope,
                },
            );
        }
        write_private_atomic(locked_path, &store)
    })
}

/// Loads remembered review layout preferences from [`default_prefs_path`].
pub fn load_review_layout_prefs() -> ReviewLayoutPrefs {
    let Some(path) = default_prefs_path() else {
        return ReviewLayoutPrefs::default();
    };
    load_review_layout_prefs_at(&path).unwrap_or_default()
}

/// Loads remembered review layout preferences from `path`.
pub fn load_review_layout_prefs_at(path: &Path) -> Result<ReviewLayoutPrefs, ReviewError> {
    let mut layout = read_prefs_file(path)?.layout;
    layout.navigator_width = layout.navigator_width.clamp(20, 60);
    Ok(layout)
}

/// Saves remembered review layout preferences at [`default_prefs_path`].
pub fn save_review_layout_prefs(layout: &ReviewLayoutPrefs) -> Result<(), ReviewError> {
    let Some(path) = default_prefs_path() else {
        return Ok(());
    };
    save_review_layout_prefs_at(&path, layout)
}

/// Saves remembered review layout preferences at `path`.
pub fn save_review_layout_prefs_at(
    path: &Path,
    layout: &ReviewLayoutPrefs,
) -> Result<(), ReviewError> {
    let mut normalized = layout.clone();
    normalized.navigator_width = normalized.navigator_width.clamp(20, 60);
    with_file_lock(path, |locked_path| {
        let mut store = read_prefs_file(locked_path)?;
        if store.layout != normalized {
            store.layout = normalized;
            write_private_atomic(locked_path, &store)?;
        }
        Ok(())
    })
}

fn read_prefs_file(path: &Path) -> Result<PersistedReviewPrefs, ReviewError> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(PersistedReviewPrefs::default()),
        Err(e) => {
            return Err(ReviewError::Io(format!(
                "Failed reading review prefs `{}`: {e}",
                path.display()
            )));
        }
    };
    if raw.trim().is_empty() {
        return Ok(PersistedReviewPrefs::default());
    }
    let parsed: PersistedReviewPrefs = serde_json::from_str(&raw).map_err(|e| {
        ReviewError::Io(format!(
            "Failed parsing review prefs `{}`: {e}",
            path.display()
        ))
    })?;
    if parsed.schema_version != REVIEW_SCHEMA_VERSION {
        return Err(ReviewError::Io(format!(
            "Unsupported review prefs schema version {} in `{}` (expected {REVIEW_SCHEMA_VERSION}).",
            parsed.schema_version,
            path.display()
        )));
    }
    Ok(parsed)
}

fn write_private_atomic(path: &Path, store: &PersistedReviewPrefs) -> Result<(), ReviewError> {
    let encoded = serde_json::to_vec_pretty(store)
        .map_err(|e| ReviewError::Io(format!("Failed serializing review prefs: {e}")))?;
    write_private_atomic_bytes(path, &encoded)
}
