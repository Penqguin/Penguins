//! Record and snapshot file helpers for the Thread review store.

use super::*;
use crate::review::fs_util::{prune_private_json_dir_under, read_private_file_to_string};

pub(super) fn validate_identity(
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
) -> Result<(), ReviewError> {
    if env_id.trim().is_empty() || project_id.trim().is_empty() || thread_id.trim().is_empty() {
        return Err(ReviewError::CheckoutUnavailable(
            "Review identity requires non-empty env_id, project_id, and thread_id.".into(),
        ));
    }
    validate_worktree_identity(worktree)
}

pub(super) fn validate_snapshot_id(snapshot_id: &str) -> Result<(), ReviewError> {
    if snapshot_id.is_empty()
        || !snapshot_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ReviewError::Io(format!(
            "Invalid review snapshot identifier `{snapshot_id}`."
        )));
    }
    Ok(())
}

pub(super) fn thread_record_path(store_dir: &Path, key: &str) -> PathBuf {
    store_dir.join("threads").join(format!("{key}.json"))
}

pub(super) fn snapshot_dir_for_key(store_dir: &Path, key: &str) -> PathBuf {
    store_dir.join("snapshots").join(key)
}

pub(super) fn snapshot_file_path(
    store_dir: &Path,
    key: &str,
    snapshot_id: &str,
) -> Result<PathBuf, ReviewError> {
    validate_snapshot_id(snapshot_id)?;
    Ok(snapshot_dir_for_key(store_dir, key).join(format!("{snapshot_id}.json")))
}

pub(super) fn read_raw_record_file(path: &Path) -> Result<PersistedThreadReview, ReviewError> {
    let root = path.parent().and_then(Path::parent).ok_or_else(|| {
        ReviewError::Io(format!("Invalid review record path `{}`.", path.display()))
    })?;
    let rel = Path::new("threads").join(path.file_name().ok_or_else(|| {
        ReviewError::Io(format!("Invalid review record path `{}`.", path.display()))
    })?);
    let raw = read_private_file_to_string(&root.join(rel))?.ok_or_else(|| {
        ReviewError::Io(format!(
            "Review state file `{}` is missing.",
            path.display()
        ))
    })?;
    if raw.trim().is_empty() {
        return Err(ReviewError::Io(format!(
            "Review state file `{}` is empty.",
            path.display()
        )));
    }
    let record: PersistedThreadReview = serde_json::from_str(&raw)
        .map_err(|e| ReviewError::Io(format!("Failed parsing `{}`: {e}", path.display())))?;
    if record.schema_version != REVIEW_SCHEMA_VERSION {
        return Err(ReviewError::Io(format!(
            "Unsupported review state schema version {} in `{}` (expected {REVIEW_SCHEMA_VERSION}).",
            record.schema_version,
            path.display()
        )));
    }
    Ok(record)
}

pub(super) fn read_or_init_record(
    path: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
) -> Result<PersistedThreadReview, ReviewError> {
    match read_record_file(path, env_id, project_id, thread_id, worktree)? {
        Some(record) => Ok(record),
        None => Ok(PersistedThreadReview {
            schema_version: REVIEW_SCHEMA_VERSION,
            env_id: env_id.to_owned(),
            project_id: project_id.to_owned(),
            thread_id: thread_id.to_owned(),
            worktree: worktree.clone(),
            ..PersistedThreadReview::default()
        }),
    }
}

pub(super) fn read_record_file(
    path: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
) -> Result<Option<PersistedThreadReview>, ReviewError> {
    let root = path.parent().and_then(Path::parent).ok_or_else(|| {
        ReviewError::Io(format!("Invalid review record path `{}`.", path.display()))
    })?;
    let rel = Path::new("threads").join(path.file_name().ok_or_else(|| {
        ReviewError::Io(format!("Invalid review record path `{}`.", path.display()))
    })?);
    let Some(raw) = read_private_file_to_string(&root.join(rel))? else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Err(ReviewError::Io(format!(
            "Review state file `{}` is empty.",
            path.display()
        )));
    }
    let parsed: PersistedThreadReview = serde_json::from_str(&raw).map_err(|e| {
        ReviewError::Io(format!(
            "Failed parsing review state `{}`: {e}",
            path.display()
        ))
    })?;
    if parsed.schema_version != REVIEW_SCHEMA_VERSION {
        return Err(ReviewError::Io(format!(
            "Unsupported review state schema version {} in `{}` (expected {REVIEW_SCHEMA_VERSION}).",
            parsed.schema_version,
            path.display()
        )));
    }
    if parsed.env_id != env_id
        || parsed.project_id != project_id
        || parsed.thread_id != thread_id
        || &parsed.worktree != worktree
    {
        return Err(ReviewError::Io(format!(
            "Review state identity mismatch in `{}`.",
            path.display()
        )));
    }
    Ok(Some(parsed))
}

pub(super) fn write_record_atomic(
    path: &Path,
    record: &PersistedThreadReview,
) -> Result<(), ReviewError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let encoded = serde_json::to_vec_pretty(record)
        .map_err(|e| ReviewError::Io(format!("Failed serializing review state: {e}")))?;
    write_private_atomic_bytes(path, &encoded)
}

pub(super) fn load_snapshot_file(
    store_dir: &Path,
    key: &str,
    snapshot_id: &str,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
) -> Result<ReviewSnapshot, ReviewError> {
    let path = snapshot_file_path(store_dir, key, snapshot_id)?;
    let rel = Path::new("snapshots")
        .join(key)
        .join(format!("{snapshot_id}.json"));
    let raw = read_private_file_to_string(&store_dir.join(rel))?.ok_or_else(|| {
        ReviewError::Io(format!(
            "Failed reading snapshot `{}`: file is missing",
            path.display()
        ))
    })?;
    let snap: ReviewSnapshot = serde_json::from_str(&raw).map_err(|e| {
        ReviewError::Io(format!("Failed parsing snapshot `{}`: {e}", path.display()))
    })?;
    if snap.schema_version != REVIEW_SCHEMA_VERSION {
        return Err(ReviewError::Io(format!(
            "Unsupported snapshot schema version {}.",
            snap.schema_version
        )));
    }
    if snap.snapshot_id != snapshot_id
        || snap.checkout.env_id != env_id
        || snap.checkout.project_id != project_id
        || snap.checkout.thread_id != thread_id
        || &snap.checkout.worktree != worktree
    {
        return Err(ReviewError::Io(
            "Saved snapshot identity does not match Thread/worktree identity.".into(),
        ));
    }
    Ok(snap)
}

/// Validates a pre-existing snapshot blob or safely publishes the supplied snapshot when absent.
/// Caller holds the per-thread lock so the check and publication are serialized.
pub(super) fn ensure_snapshot_file(
    store_dir: &Path,
    key: &str,
    snapshot: &ReviewSnapshot,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
) -> Result<(), ReviewError> {
    let path = snapshot_file_path(store_dir, key, &snapshot.snapshot_id)?;
    let rel = Path::new("snapshots")
        .join(key)
        .join(format!("{}.json", snapshot.snapshot_id));
    if read_private_file_to_string(&store_dir.join(rel))?.is_some() {
        let stored = load_snapshot_file(
            store_dir,
            key,
            &snapshot.snapshot_id,
            env_id,
            project_id,
            thread_id,
            worktree,
        )?;
        if stored != *snapshot {
            return Err(ReviewError::Io(format!(
                "Saved snapshot `{}` does not match the inspected snapshot contents.",
                path.display()
            )));
        }
        return Ok(());
    }
    let encoded = serde_json::to_vec(snapshot)
        .map_err(|e| ReviewError::Io(format!("Failed serializing review snapshot: {e}")))?;
    write_private_atomic_bytes(&path, &encoded)
}

pub(super) fn prune_unreferenced_snapshots_for_key(
    store_dir: &Path,
    key: &str,
    record: &PersistedThreadReview,
) -> Result<usize, ReviewError> {
    let mut keep = BTreeSet::new();
    if let Some(id) = &record.active_snapshot_id {
        keep.insert(id.clone());
    }
    if let Some(pending) = &record.pending_delivery {
        keep.insert(pending.snapshot_id.clone());
    }
    prune_private_json_dir_under(store_dir, &Path::new("snapshots").join(key), &keep, true)
}

pub(super) fn prune_orphan_dir_without_record(
    store_dir: &Path,
    key: &str,
) -> Result<usize, ReviewError> {
    prune_private_json_dir_under(
        store_dir,
        &Path::new("snapshots").join(key),
        &BTreeSet::new(),
        true,
    )
}
