//! Public API regressions for symlink-safe Thread review store reads and cleanup.

use penguins::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use penguins::protocol::*;
use penguins::review::{
    ReviewCleanupOptions, ReviewSnapshotRequest, WorktreeIdentity, capture_review_snapshot,
    cleanup_all_review_history_at, cleanup_thread_review_at, load_thread_review_at,
    save_unfinished_snapshot_at, thread_review_storage_key,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-review-store-paths-{label}-{}-{}",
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

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn snapshot_fixture(base: &Path, store: &Path) -> (String, WorktreeIdentity) {
    let repo = base.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("a.rs"), "pub fn a() {}\n").unwrap();
    git(&repo, &["add", "a.rs"]);
    git(&repo, &["commit", "-m", "init"]);
    fs::write(repo.join("a.rs"), "pub fn a() { 1 }\n").unwrap();

    let thread = ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: "thread".into(),
            project_id: "project".into(),
            title: "Thread".into(),
            status: "idle".into(),
            active_run_id: None,
            parent_thread_id: None,
            lineage: ThreadLineage::default(),
            worktree_path: None,
            branch: Some("main".into()),
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            settled: false,
            updated_at: None,
        },
        project_root: repo.to_string_lossy().into_owned(),
        messages: Vec::new(),
        activity: Vec::new(),
        pending_requests: Vec::new(),
        queued_messages: Vec::new(),
        context_usage: None,
        attention: ThreadAttention::default(),
    };
    let shell = ShellSnapshot {
        projects: vec![ProjectRecord {
            id: "project".into(),
            title: "Project".into(),
            workspace_root: repo.to_string_lossy().into_owned(),
            archived: false,
        }],
        threads: vec![ThreadShellRecord {
            meta: thread.meta.clone(),
            pending_request_ids: Vec::new(),
            queued_count: 0,
            last_run_failed: false,
        }],
        workflows: Vec::new(),
    };
    let snapshot = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let key = thread_review_storage_key("local", "project", "thread", &snapshot.checkout.worktree)
        .unwrap();
    save_unfinished_snapshot_at(
        store,
        &snapshot,
        Default::default(),
        BTreeMap::new(),
        Vec::new(),
    )
    .unwrap();
    (key, snapshot.checkout.worktree)
}

#[cfg(unix)]
#[test]
fn snapshot_key_symlink_cannot_read_or_prune_outside_files() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new("snapshot-link");
    let store = tmp.0.join("store");
    let (key, worktree) = snapshot_fixture(&tmp.0, &store);
    let snapshot_dir = store.join("snapshots").join(&key);
    let outside = tmp.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("sentinel.json");
    fs::copy(
        fs::read_dir(&snapshot_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path(),
        &sentinel,
    )
    .unwrap();
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();
    let before = fs::read(&sentinel).unwrap();
    fs::remove_dir_all(&snapshot_dir).unwrap();
    symlink(&outside, &snapshot_dir).unwrap();

    let loaded = load_thread_review_at(&store, "local", "project", "thread", &worktree)
        .unwrap()
        .unwrap();
    assert!(loaded.unfinished_snapshot.is_none());
    assert!(loaded.snapshot_recovery_warning.is_some());
    assert!(
        cleanup_thread_review_at(
            &store,
            "local",
            "project",
            "thread",
            &worktree,
            ReviewCleanupOptions {
                prune_orphan_snapshots: true,
                ..ReviewCleanupOptions::default()
            },
        )
        .is_err()
    );
    assert_eq!(fs::read(&sentinel).unwrap(), before);
    assert_eq!(
        fs::metadata(&sentinel).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[cfg(unix)]
#[test]
fn threads_symlink_cannot_read_or_change_outside_files_during_global_cleanup() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new("threads-link");
    let store = tmp.0.join("store");
    let outside = tmp.0.join("outside");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("record.json");
    fs::write(&sentinel, "preserve me").unwrap();
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();
    symlink(&outside, store.join("threads")).unwrap();

    assert!(cleanup_all_review_history_at(&store, ReviewCleanupOptions::default()).is_err());
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "preserve me");
    assert_eq!(
        fs::metadata(&sentinel).unwrap().permissions().mode() & 0o777,
        0o644
    );
}
