//! Shared private atomic file storage, advisory locking, symlink-safe traversal,
//! and outside-repo safety checks for Thread review preferences and persisted review state.

use crate::review::types::{ReviewError, WorktreeIdentity};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_SYMLINK_DEPTH: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrivateEntryKind {
    RegularFile,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PrivateDirEntry {
    pub name: String,
    pub kind: PrivateEntryKind,
}

pub(crate) fn validate_worktree_identity(worktree: &WorktreeIdentity) -> Result<(), ReviewError> {
    if worktree.checkout_path.as_os_str().is_empty()
        || worktree.git_dir.as_os_str().is_empty()
        || worktree.git_common_dir.as_os_str().is_empty()
        || worktree.worktree_key.trim().is_empty()
    {
        return Err(ReviewError::CheckoutUnavailable(
            "Worktree identity is incomplete; cannot scope review state.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn ensure_outside_git_dir(
    path: &Path,
    worktree: &WorktreeIdentity,
) -> Result<(), ReviewError> {
    let resolved = canonicalize_deepest_ancestor(path);
    let lexical = absolutize_lexical(path);
    for forbidden in [
        &worktree.checkout_path,
        &worktree.git_dir,
        &worktree.git_common_dir,
    ] {
        let resolved_forbidden = canonicalize_deepest_ancestor(forbidden);
        let lexical_forbidden = absolutize_lexical(forbidden);
        if resolved.starts_with(forbidden)
            || resolved.starts_with(&resolved_forbidden)
            || lexical.starts_with(&lexical_forbidden)
            || path.starts_with(forbidden)
        {
            return Err(ReviewError::Io(format!(
                "Refusing to store review state inside repository path `{}`.",
                forbidden.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn canonicalize_deepest_ancestor(path: &Path) -> PathBuf {
    let abs = if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    resolve_deepest_ancestor(&abs, 0)
}

fn absolutize_lexical(path: &Path) -> PathBuf {
    let abs = if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    normalize_lexical(&abs)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    out.pop();
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn resolve_deepest_ancestor(path: &Path, depth: usize) -> PathBuf {
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            return join_normalized_tail(canon, &tail);
        }
        if depth < MAX_SYMLINK_DEPTH
            && let Ok(meta) = fs::symlink_metadata(cur)
            && meta.file_type().is_symlink()
            && let Ok(target) = fs::read_link(cur)
        {
            let next = if target.is_relative() {
                cur.parent().map(|p| p.join(&target)).unwrap_or(target)
            } else {
                target
            };
            let resolved_target = resolve_deepest_ancestor(&next, depth + 1);
            return join_normalized_tail(resolved_target, &tail);
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return normalize_lexical(path),
        }
    }
}

fn join_normalized_tail(mut base: PathBuf, tail_rev: &[std::ffi::OsString]) -> PathBuf {
    for seg in tail_rev.iter().rev() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            if !matches!(
                base.components().next_back(),
                Some(Component::RootDir | Component::Prefix(_)) | None
            ) {
                base.pop();
            }
            continue;
        }
        base.push(seg);
    }
    base
}

fn is_protected_storage_subdir_name(name: Option<&OsStr>) -> bool {
    matches!(name.and_then(|n| n.to_str()), Some("threads" | "snapshots"))
}

fn reject_if_protected_parent_symlink(path: &Path) -> Result<(), ReviewError> {
    let path = absolutize_lexical(path);
    let mut prefix = PathBuf::new();
    let mut inside_private_tree = false;
    for component in path.components() {
        prefix.push(component.as_os_str());
        if is_protected_storage_subdir_name(Some(component.as_os_str())) {
            inside_private_tree = true;
        }
        if !inside_private_tree {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(ReviewError::Io(format!(
                    "Refusing symlinked review storage path `{}`.",
                    prefix.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) => {
                return Err(ReviewError::Io(format!(
                    "Failed inspecting review storage path `{}`: {e}",
                    prefix.display()
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), ReviewError> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    if dir.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ReviewError::Io(format!(
            "Refusing parent-traversal segment in review storage path `{}`.",
            dir.display()
        )));
    }
    reject_if_protected_parent_symlink(dir)?;
    safe_fs::ensure_private_dir_preserving_ancestors(dir)?;
    Ok(())
}

pub(crate) fn ensure_parent_dir(path: &Path) -> Result<(), ReviewError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    Ok(())
}

pub(crate) fn read_private_file_to_string(path: &Path) -> Result<Option<String>, ReviewError> {
    reject_if_protected_parent_symlink(path)?;
    let (parent_path, leaf_name) = split_parent_and_leaf(path)?;
    let Some(parent_fd) = safe_fs::open_existing_dir_allow_ancestor_symlinks(parent_path)? else {
        return Ok(None);
    };
    let Some(mut file) = safe_fs::open_existing_regular_nofollow(&parent_fd, leaf_name, path)?
    else {
        return Ok(None);
    };
    let mut buf = String::new();
    file.read_to_string(&mut buf).map_err(|e| {
        ReviewError::Io(format!(
            "Failed reading review storage file `{}`: {e}",
            path.display()
        ))
    })?;
    Ok(Some(buf))
}

pub(crate) fn with_file_lock<T>(
    path: &Path,
    op: impl FnOnce(&Path) -> Result<T, ReviewError>,
) -> Result<T, ReviewError> {
    ensure_parent_dir(path)?;
    let (parent_path, leaf_name) = split_parent_and_leaf(path)?;
    let lock_path = path.with_extension("lock");
    reject_if_protected_parent_symlink(&lock_path)?;
    let (_, lock_name) = split_parent_and_leaf(&lock_path)?;
    let parent_fd = safe_fs::open_dir_nofollow_abs(parent_path)?;
    let lock_file = safe_fs::open_rw_lock_nofollow(&parent_fd, lock_name, &lock_path)?;
    safe_fs::ensure_leaf_not_symlink(&parent_fd, leaf_name, path)?;
    lock_file.lock().map_err(|e| {
        ReviewError::Io(format!(
            "Failed locking review file `{}`: {e}",
            lock_path.display()
        ))
    })?;
    let res = op(path);
    let _ = lock_file.unlock();
    res
}

pub(crate) fn write_private_atomic_bytes(path: &Path, encoded: &[u8]) -> Result<(), ReviewError> {
    ensure_parent_dir(path)?;
    let (parent_path, leaf_name) = split_parent_and_leaf(path)?;
    let parent_fd = safe_fs::open_dir_nofollow_abs(parent_path)?;
    write_atomic_into_dir_fd(&parent_fd, parent_path, leaf_name, path, encoded)
}

pub(crate) fn list_private_dir_entries_under(
    root: &Path,
    rel_dir: &Path,
) -> Result<Option<Vec<PrivateDirEntry>>, ReviewError> {
    let segs = rel_segments(rel_dir)?;
    let Some(dir_fd) = open_existing_dir_under_nofollow(root, &segs)? else {
        return Ok(None);
    };
    let dir_path = root.join(rel_dir);
    let entries = safe_fs::read_dir_verified(&dir_fd, &dir_path)?;
    Ok(Some(entries))
}

pub(crate) fn prune_private_json_dir_under(
    root: &Path,
    rel_dir: &Path,
    keep_stems: &BTreeSet<String>,
    remove_dir_if_empty: bool,
) -> Result<usize, ReviewError> {
    let segs = rel_segments(rel_dir)?;
    let Some((leaf_dir, parent_dirs)) = segs.split_last() else {
        return Err(ReviewError::Io(
            "Review storage directory path cannot be empty.".into(),
        ));
    };
    let Some(parent_fd) = open_existing_dir_under_nofollow(root, parent_dirs)? else {
        return Ok(0);
    };
    let dir_path = root.join(rel_dir);
    let Some(dir_fd) = safe_fs::open_child_dir_nofollow(&parent_fd, leaf_dir, &dir_path)? else {
        return Ok(0);
    };
    let entries = safe_fs::read_dir_verified(&dir_fd, &dir_path)?;
    let mut removed = 0usize;
    for entry in entries {
        if entry.kind != PrivateEntryKind::RegularFile {
            continue;
        }
        let entry_path = Path::new(&entry.name);
        if entry_path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let stem = entry_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if !keep_stems.contains(stem) {
            let entry_full = dir_path.join(&entry.name);
            let Ok(Some(_)) = safe_fs::open_existing_regular_nofollow(
                &dir_fd,
                OsStr::new(&entry.name),
                &entry_full,
            ) else {
                continue;
            };
            if safe_fs::unlink_in_dir(&dir_fd, OsStr::new(&entry.name), false).is_ok() {
                removed += 1;
            }
        }
    }
    drop(dir_fd);
    if remove_dir_if_empty && keep_stems.is_empty() {
        let _ = safe_fs::unlink_in_dir(&parent_fd, leaf_dir, true);
    }
    Ok(removed)
}

fn write_atomic_into_dir_fd(
    parent_fd: &safe_fs::DirHandle,
    parent_path: &Path,
    leaf_name: &OsStr,
    full_path: &Path,
    encoded: &[u8],
) -> Result<(), ReviewError> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    safe_fs::ensure_leaf_not_symlink(parent_fd, leaf_name, full_path)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut attempt = 0u64;
    let (tmp_name, mut tmp_file) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate_path = full_path.with_extension(format!(
            "tmp-{}-{}-{seq}-{attempt}",
            std::process::id(),
            nanos
        ));
        let (_, tmp_name_os) = split_parent_and_leaf(&candidate_path)?;
        let tmp_name = tmp_name_os.to_os_string();
        match safe_fs::create_exclusive_temp_nofollow(parent_fd, &tmp_name, &candidate_path) {
            Ok(file) => break (tmp_name, file),
            Err(err) if err.kind() == ErrorKind::AlreadyExists && attempt < 32 => {
                attempt += 1;
            }
            Err(err) => {
                return Err(ReviewError::Io(format!(
                    "Failed creating temp review file `{}`: {err}",
                    candidate_path.display()
                )));
            }
        }
    };

    let write_res = tmp_file
        .write_all(encoded)
        .and_then(|()| tmp_file.sync_all());
    drop(tmp_file);
    let tmp_display = parent_path.join(&tmp_name);
    if let Err(e) = write_res {
        let _ = safe_fs::unlink_in_dir(parent_fd, &tmp_name, false);
        return Err(ReviewError::Io(format!(
            "Failed writing temp review file `{}`: {e}",
            tmp_display.display()
        )));
    }
    safe_fs::rename_in_dir(parent_fd, &tmp_name, leaf_name).map_err(|e| {
        let _ = safe_fs::unlink_in_dir(parent_fd, &tmp_name, false);
        ReviewError::Io(format!(
            "Failed committing review file `{}`: {e}",
            full_path.display()
        ))
    })
}

fn rel_segments(rel: &Path) -> Result<Vec<&OsStr>, ReviewError> {
    if rel.is_absolute() {
        return Err(ReviewError::Io(format!(
            "Expected relative review storage path, got `{}`.",
            rel.display()
        )));
    }
    let mut segs = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => segs.push(seg),
            Component::CurDir => {}
            _ => {
                return Err(ReviewError::Io(format!(
                    "Unsafe path component in review storage path `{}`.",
                    rel.display()
                )));
            }
        }
    }
    Ok(segs)
}

fn split_parent_and_leaf(path: &Path) -> Result<(&Path, &OsStr), ReviewError> {
    let leaf = path.file_name().ok_or_else(|| {
        ReviewError::Io(format!(
            "Review storage path `{}` has no file name.",
            path.display()
        ))
    })?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    Ok((parent, leaf))
}

fn open_existing_dir_under_nofollow(
    root: &Path,
    dirs: &[&OsStr],
) -> Result<Option<safe_fs::DirHandle>, ReviewError> {
    let Some(mut cur_fd) = safe_fs::open_existing_dir_allow_ancestor_symlinks(root)? else {
        return Ok(None);
    };
    let mut cur_path = root.to_path_buf();
    for &seg in dirs {
        cur_path.push(seg);
        let Some(next_fd) = safe_fs::open_child_dir_nofollow(&cur_fd, seg, &cur_path)? else {
            return Ok(None);
        };
        cur_fd = next_fd;
    }
    Ok(Some(cur_fd))
}

#[path = "fs_util/safe_fs.rs"]
mod safe_fs;

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "penguins-fs-util-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn worktree_in(base: &Path) -> WorktreeIdentity {
        let checkout = base.join("checkout");
        let git_dir = checkout.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        WorktreeIdentity {
            checkout_path: fs::canonicalize(&checkout).unwrap(),
            git_dir: fs::canonicalize(&git_dir).unwrap(),
            git_common_dir: fs::canonicalize(&git_dir).unwrap(),
            is_linked_worktree: false,
            worktree_key: "wt-test".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn guards_symlinks_across_under_primitives_and_preserves_ancestors() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = TempDir::new("under");
        let wt = worktree_in(&tmp.0);

        let real_parent = tmp.0.join("real-parent");
        fs::create_dir_all(&real_parent).unwrap();
        let alias_ancestor = tmp.0.join("alias-ancestor");
        symlink(&real_parent, &alias_ancestor).unwrap();

        // Normal symlink ancestor above store root works.
        let store_dir = alias_ancestor.join("review-store");
        ensure_outside_git_dir(&store_dir, &wt).unwrap();
        let snap_path = store_dir.join("snapshots/key1/snap1.json");
        ensure_parent_dir(&snap_path).unwrap();
        write_private_atomic_bytes(&snap_path, br#"{"ok":true}"#).unwrap();
        assert!(read_private_file_to_string(&snap_path).unwrap().is_some());
        assert_eq!(
            read_private_file_to_string(&snap_path).unwrap().as_deref(),
            Some(r#"{"ok":true}"#)
        );

        // Dangling symlink pointing into checkout is rejected by ensure_outside_git_dir.
        let dangling_store = tmp.0.join("dangling-store");
        symlink(wt.checkout_path.join("future-dir"), &dangling_store).unwrap();
        assert!(ensure_outside_git_dir(&dangling_store, &wt).is_err());

        // Symlinked snapshots/<key> into checkout: no read, write, chmod, or prune deletion.
        let victim_dir = wt.checkout_path.join("victim-dir");
        fs::create_dir_all(&victim_dir).unwrap();
        fs::set_permissions(&victim_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let victim_file = victim_dir.join("keep.json");
        fs::write(&victim_file, r#"{"secret":"checkout"}"#).unwrap();
        fs::set_permissions(&victim_file, fs::Permissions::from_mode(0o644)).unwrap();

        symlink(&victim_dir, store_dir.join("snapshots/evil-key")).unwrap();
        assert!(ensure_private_dir(&store_dir.join("snapshots/evil-key")).is_err());
        assert!(
            write_private_atomic_bytes(&store_dir.join("snapshots/evil-key/new.json"), b"bad")
                .is_err()
        );
        assert!(
            read_private_file_to_string(&store_dir.join("snapshots/evil-key/keep.json")).is_err()
        );
        assert!(
            with_file_lock(&store_dir.join("snapshots/evil-key/rec.json"), |_| Ok(())).is_err()
        );
        assert!(
            prune_private_json_dir_under(
                &store_dir,
                Path::new("snapshots/evil-key"),
                &BTreeSet::new(),
                true
            )
            .is_err()
        );
        assert_eq!(
            fs::metadata(&victim_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&victim_file).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(
            fs::read_to_string(&victim_file).unwrap(),
            r#"{"secret":"checkout"}"#
        );
        assert!(!victim_dir.join("new.json").exists());
        assert!(!victim_dir.join("rec.lock").exists());

        // Pruning a real dir removes only regular unreferenced json files and ignores symlink entries.
        let real_key_dir = store_dir.join("snapshots/real-key");
        let old_path = store_dir.join("snapshots/real-key/old.json");
        ensure_parent_dir(&old_path).unwrap();
        write_private_atomic_bytes(&old_path, b"{}").unwrap();
        symlink(&victim_file, real_key_dir.join("sneaky.json")).unwrap();
        let entries = list_private_dir_entries_under(&store_dir, Path::new("snapshots/real-key"))
            .unwrap()
            .unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.name == "sneaky.json" && e.kind == PrivateEntryKind::Symlink)
        );
        let removed = prune_private_json_dir_under(
            &store_dir,
            Path::new("snapshots/real-key"),
            &BTreeSet::new(),
            true,
        )
        .unwrap();
        assert_eq!(removed, 1);
        assert!(victim_file.exists());
        assert_eq!(
            fs::read_to_string(&victim_file).unwrap(),
            r#"{"secret":"checkout"}"#
        );
    }
}

#[cfg(all(test, unix))]
mod outside_storage_path_tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn rejects_symlinked_snapshot_ancestor_before_path_based_io() {
        let base = std::env::temp_dir().join(format!(
            "penguins-fs-util-snapshots-link-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let store = base.join("store");
        let target = base.join("target");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&target).unwrap();
        let sentinel = target.join("keep.json");
        fs::write(&sentinel, "preserve").unwrap();
        fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, store.join("snapshots")).unwrap();

        let file = store.join("snapshots/key/keep.json");
        assert!(read_private_file_to_string(&file).is_err());
        assert!(write_private_atomic_bytes(&store.join("snapshots/key/new.json"), b"bad").is_err());
        assert!(with_file_lock(&store.join("snapshots/key/record.json"), |_| Ok(())).is_err());
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "preserve");
        assert_eq!(
            fs::metadata(&sentinel).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(!target.join("key/new.json").exists());
        let _ = fs::remove_dir_all(base);
    }
}
