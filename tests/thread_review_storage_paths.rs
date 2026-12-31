//! Isolated regressions for outside-repository review storage path handling.

use penguins::review::{ReviewError, WorktreeIdentity, load_thread_review_at};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-review-storage-paths-{label}-{}-{}",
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

fn worktree(base: &Path) -> WorktreeIdentity {
    let checkout = base.join("checkout");
    let git_dir = checkout.join(".git");
    fs::create_dir_all(&git_dir).unwrap();
    WorktreeIdentity {
        checkout_path: fs::canonicalize(&checkout).unwrap(),
        git_dir: fs::canonicalize(&git_dir).unwrap(),
        git_common_dir: fs::canonicalize(&git_dir).unwrap(),
        is_linked_worktree: false,
        worktree_key: "storage-path-test".into(),
    }
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_threads_directory_without_touching_target() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("threads-link");
    let wt = worktree(&tmp.0);
    let store = tmp.0.join("review-state");
    let target = tmp.0.join("outside-target");
    fs::create_dir_all(&target).unwrap();
    let sentinel = target.join("sentinel.json");
    fs::write(&sentinel, "preserve").unwrap();
    fs::create_dir_all(&store).unwrap();
    symlink(&target, store.join("threads")).unwrap();

    let err = load_thread_review_at(&store, "local", "project", "thread", &wt).unwrap_err();
    assert!(matches!(err, ReviewError::Io(_)));
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "preserve");
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_lock_file_without_reading_or_changing_target() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new("lock-link");
    let wt = worktree(&tmp.0);
    let store = tmp.0.join("review-state");
    let threads = store.join("threads");
    let target = tmp.0.join("outside-lock-target");
    fs::create_dir_all(&threads).unwrap();
    fs::create_dir_all(&target).unwrap();
    let sentinel = target.join("sentinel");
    fs::write(&sentinel, "preserve").unwrap();
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();

    let key =
        penguins::review::thread_review_storage_key("local", "project", "thread", &wt).unwrap();
    symlink(&sentinel, threads.join(format!("{key}.lock"))).unwrap();

    let err = load_thread_review_at(&store, "local", "project", "thread", &wt).unwrap_err();
    assert!(matches!(err, ReviewError::Io(_)));
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "preserve");
    assert_eq!(
        fs::metadata(&sentinel).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[cfg(unix)]
#[test]
fn permits_symlinked_ancestor_of_store_root() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("ancestor-link");
    let wt = worktree(&tmp.0);
    let real_parent = tmp.0.join("real-parent");
    fs::create_dir_all(&real_parent).unwrap();
    let alias = tmp.0.join("alias");
    symlink(&real_parent, &alias).unwrap();
    let store = alias.join("review-state");

    assert!(
        load_thread_review_at(&store, "local", "project", "thread", &wt)
            .unwrap()
            .is_none()
    );
    assert!(real_parent.join("review-state/threads").is_dir());
}
