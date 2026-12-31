//! History and orphan snapshot cleanup for the Thread review store.

use super::*;
use crate::review::fs_util::{PrivateEntryKind, list_private_dir_entries_under};

/// Explicitly cleans up bounded history and orphan snapshot files for one Thread identity,
/// strictly preserving unfinished snapshots, unresolved comments, pending deliveries, and the
/// latest full Reviewed baseline under the same per-identity lock.
pub fn cleanup_thread_review_at(
    store_dir: &Path,
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    worktree: &WorktreeIdentity,
    options: ReviewCleanupOptions,
) -> Result<ReviewCleanupReport, ReviewError> {
    let key = thread_review_storage_key(env_id, project_id, thread_id, worktree)?;
    ensure_outside_git_dir(store_dir, worktree)?;
    let record_path = thread_record_path(store_dir, &key);
    let mut report = ReviewCleanupReport::default();

    with_file_lock(&record_path, |locked_path| {
        if !locked_path.exists() {
            if options.prune_orphan_snapshots {
                report.removed_orphan_snapshots +=
                    prune_orphan_dir_without_record(store_dir, &key)?;
            }
            return Ok(());
        }
        let mut record = read_or_init_record(locked_path, env_id, project_id, thread_id, worktree)?;
        let prev_hist = record.history.len();
        let prev_narrow = record.narrow_completions.len();
        apply_cleanup_to_record(&mut record, options, &mut report);
        if record.history.len() != prev_hist || record.narrow_completions.len() != prev_narrow {
            record.revision = record.revision.saturating_add(1);
            write_record_atomic(locked_path, &record)?;
        }
        if options.prune_orphan_snapshots {
            report.removed_orphan_snapshots +=
                prune_unreferenced_snapshots_for_key(store_dir, &key, &record)?;
        }
        Ok(())
    })?;

    Ok(report)
}

/// Explicitly cleans up bounded history across all stored Thread records in `store_dir`,
/// serializing record updates, snapshot pruning, and orphan cleanup under each identity lock.
pub fn cleanup_all_review_history_at(
    store_dir: &Path,
    options: ReviewCleanupOptions,
) -> Result<ReviewCleanupReport, ReviewError> {
    let mut report = ReviewCleanupReport::default();
    let mut live_keys = BTreeSet::new();

    if let Some(entries) = list_private_dir_entries_under(store_dir, Path::new("threads"))? {
        for entry in entries {
            if entry.kind != PrivateEntryKind::RegularFile {
                continue;
            }
            let path = store_dir.join("threads").join(&entry.name);
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            live_keys.insert(stem.to_owned());
            with_file_lock(&path, |locked_path| {
                if !locked_path.exists() {
                    return Ok(());
                }
                let mut record = read_raw_record_file(locked_path)?;
                let prev_hist = record.history.len();
                let prev_narrow = record.narrow_completions.len();
                apply_cleanup_to_record(&mut record, options, &mut report);
                if record.history.len() != prev_hist
                    || record.narrow_completions.len() != prev_narrow
                {
                    record.revision = record.revision.saturating_add(1);
                    write_record_atomic(locked_path, &record)?;
                }
                if options.prune_orphan_snapshots {
                    report.removed_orphan_snapshots +=
                        prune_unreferenced_snapshots_for_key(store_dir, stem, &record)?;
                }
                Ok(())
            })?;
        }
    }

    if options.prune_orphan_snapshots
        && let Some(entries) = list_private_dir_entries_under(store_dir, Path::new("snapshots"))?
    {
        for entry in entries {
            if entry.kind != PrivateEntryKind::Directory {
                continue;
            }
            let key_name = entry.name.as_str();
            if live_keys.contains(key_name) || validate_snapshot_id(key_name).is_err() {
                continue;
            }
            // Acquire the identity lock and re-verify no record appeared concurrently before
            // removing the orphan directory.
            let lock_target = thread_record_path(store_dir, key_name);
            with_file_lock(&lock_target, |locked_path| {
                if !locked_path.exists() {
                    report.removed_orphan_snapshots +=
                        prune_orphan_dir_without_record(store_dir, key_name)?;
                } else if let Ok(record) = read_raw_record_file(locked_path) {
                    report.removed_orphan_snapshots +=
                        prune_unreferenced_snapshots_for_key(store_dir, key_name, &record)?;
                }
                Ok(())
            })?;
        }
    }

    Ok(report)
}
