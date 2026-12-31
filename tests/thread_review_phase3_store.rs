//! Phase 3 persistence, identity isolation, concurrency, recovery, cleanup, reattachment,
//! and Phase 4 completion/delivery API tests.

use penguins::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use penguins::protocol::*;
use penguins::review::{
    CommentAnchor, CommentAnchorSide, DiffLineKind, MAX_NARROW_COMPLETIONS, MAX_REVIEW_HISTORY,
    PendingReviewDelivery, PersistedReviewFocus, PersistedReviewUiState, ReviewActionKind,
    ReviewCleanupOptions, ReviewComment, ReviewError, ReviewMergeBase, ReviewScope, ReviewSnapshot,
    ReviewSnapshotRequest, begin_pending_delivery_at, begin_pending_delivery_versioned_at,
    cancel_pending_delivery_at, capture_review_snapshot, cleanup_all_review_history_at,
    cleanup_thread_review_at, confirm_pending_delivery_at, default_review_store_dir,
    detect_newer_changes, load_thread_review_at, reattach_comments, record_review_action_at,
    save_review_progress_at, save_review_progress_versioned_at, save_unfinished_snapshot_at,
    sync_viewed_files_with_snapshot, thread_review_storage_key, viewed_version_digest,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-review-p3-store-{label}-{}-{}",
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

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
}

fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn make_thread(
    env_id: &str,
    project_id: &str,
    project_root: &Path,
    thread_id: &str,
    worktree_path: Option<&Path>,
    branch: Option<&str>,
) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: env_id.into(),
            thread_id: thread_id.into(),
            project_id: project_id.into(),
            title: format!("Thread {thread_id}"),
            status: "idle".into(),
            active_run_id: None,
            parent_thread_id: None,
            lineage: ThreadLineage::default(),
            worktree_path: worktree_path.map(|p| p.to_string_lossy().into_owned()),
            branch: branch.map(str::to_owned),
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            settled: false,
            updated_at: None,
        },
        project_root: project_root.to_string_lossy().into_owned(),
        messages: Vec::new(),
        activity: Vec::new(),
        pending_requests: Vec::new(),
        queued_messages: Vec::new(),
        context_usage: None,
        attention: ThreadAttention::default(),
    }
}

fn shell_for(project_id: &str, root: &Path, threads: &[&ThreadSnapshotData]) -> ShellSnapshot {
    ShellSnapshot {
        projects: vec![ProjectRecord {
            id: project_id.into(),
            title: "Proj".into(),
            workspace_root: root.to_string_lossy().into_owned(),
            archived: false,
        }],
        threads: threads
            .iter()
            .map(|t| ThreadShellRecord {
                meta: t.meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            })
            .collect(),
        workflows: Vec::new(),
    }
}

#[test]
fn store_enforces_outside_repo_private_perms_and_identity_isolation() {
    let tmp = TempDir::new("isolation");
    let repo_a = tmp.0.join("repo-a");
    let repo_b = tmp.0.join("repo-b");
    let store_dir = tmp.0.join("review-store");
    init_repo(&repo_a);
    init_repo(&repo_b);

    fs::write(repo_a.join("lib.rs"), "pub fn v1() {}\n").unwrap();
    commit_all(&repo_a, "init a");
    fs::write(repo_a.join("lib.rs"), "pub fn v2() {}\n").unwrap();

    fs::write(repo_b.join("lib.rs"), "pub fn b1() {}\n").unwrap();
    commit_all(&repo_b, "init b");
    fs::write(repo_b.join("lib.rs"), "pub fn b2() {}\n").unwrap();

    let t1_a = make_thread("local", "p1", &repo_a, "t1", None, Some("main"));
    let t2_a = make_thread("local", "p1", &repo_a, "t2", None, Some("main"));
    let t1_b = make_thread("local", "p2", &repo_b, "t1", None, Some("main"));

    let shell_a = shell_for("p1", &repo_a, &[&t1_a, &t2_a]);
    let shell_b = shell_for("p2", &repo_b, &[&t1_b]);

    let snap_t1_a = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &t1_a,
        &shell_a,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let snap_t2_a = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &t2_a,
        &shell_a,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let snap_t1_b = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &t1_b,
        &shell_b,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();

    // Refuse storing inside checkout, .git, or common dir.
    for bad in [
        repo_a.join("review-state"),
        repo_a.join(".git/review-state"),
        snap_t1_a.checkout.worktree.git_common_dir.join("review"),
    ] {
        let err = save_unfinished_snapshot_at(
            &bad,
            &snap_t1_a,
            PersistedReviewUiState::default(),
            BTreeMap::new(),
            Vec::new(),
        )
        .unwrap_err();
        assert!(matches!(err, ReviewError::Io(_)));
    }

    // Distinct keys across Thread IDs sharing the same worktree AND across different Projects/worktrees.
    let wt_a = &snap_t1_a.checkout.worktree;
    let wt_b = &snap_t1_b.checkout.worktree;
    let k_t1_a = thread_review_storage_key("local", "p1", "t1", wt_a).unwrap();
    let k_t2_a = thread_review_storage_key("local", "p1", "t2", wt_a).unwrap();
    let k_t1_a_other_env = thread_review_storage_key("remote-2", "p1", "t1", wt_a).unwrap();
    let k_t1_b = thread_review_storage_key("local", "p2", "t1", wt_b).unwrap();
    assert_eq!(
        BTreeSet::from([
            k_t1_a.clone(),
            k_t2_a.clone(),
            k_t1_a_other_env,
            k_t1_b.clone()
        ])
        .len(),
        4
    );

    let comment_a = ReviewComment {
        id: "c-t1".into(),
        path: "lib.rs".into(),
        anchor: CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 1,
        },
        target_digest: viewed_version_digest(&snap_t1_a.files[0]),
        excerpt: "pub fn v2() {}".into(),
        body: "Comment strictly for t1_a".into(),
        stale: false,
        stale_reason: None,
        created_at_ms: 100,
    };
    let ui_a = PersistedReviewUiState {
        focus: PersistedReviewFocus::Navigator,
        diff_cursor: 5,
        diff_scroll: 2,
        nav_scroll: 1,
        navigator_open: Some(false),
        ..PersistedReviewUiState::default()
    };
    let viewed_a = BTreeMap::from([(
        "lib.rs".into(),
        viewed_version_digest(&snap_t1_a.files[0]).unwrap(),
    )]);

    save_unfinished_snapshot_at(
        &store_dir,
        &snap_t1_a,
        ui_a.clone(),
        viewed_a,
        vec![comment_a],
    )
    .unwrap();
    save_unfinished_snapshot_at(
        &store_dir,
        &snap_t2_a,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        Vec::new(),
    )
    .unwrap();
    save_unfinished_snapshot_at(
        &store_dir,
        &snap_t1_b,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        Vec::new(),
    )
    .unwrap();

    // Verify private permissions on Unix (0700 dirs, 0600 files).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let record_mode = fs::metadata(store_dir.join("threads").join(format!("{k_t1_a}.json")))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(record_mode, 0o600);
        let snap_mode = fs::metadata(
            store_dir
                .join("snapshots")
                .join(&k_t1_a)
                .join(format!("{}.json", snap_t1_a.snapshot_id)),
        )
        .unwrap()
        .permissions()
        .mode()
            & 0o777;
        assert_eq!(snap_mode, 0o600);
        let dir_mode = fs::metadata(store_dir.join("threads"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    // Verify strict isolation on load.
    let loaded_t1_a = load_thread_review_at(&store_dir, "local", "p1", "t1", wt_a)
        .unwrap()
        .unwrap();
    assert_eq!(loaded_t1_a.record.comments.len(), 1);
    assert_eq!(loaded_t1_a.record.viewed_files.len(), 1);
    assert_eq!(loaded_t1_a.record.ui_state, Some(ui_a));
    assert_eq!(
        loaded_t1_a
            .unfinished_snapshot
            .as_ref()
            .map(|s| &s.snapshot_id),
        Some(&snap_t1_a.snapshot_id)
    );

    let loaded_t2_a = load_thread_review_at(&store_dir, "local", "p1", "t2", wt_a)
        .unwrap()
        .unwrap();
    assert!(loaded_t2_a.record.comments.is_empty());
    assert!(loaded_t2_a.record.viewed_files.is_empty());

    let loaded_t1_b = load_thread_review_at(&store_dir, "local", "p2", "t1", wt_b)
        .unwrap()
        .unwrap();
    assert!(loaded_t1_b.record.comments.is_empty());
    assert!(
        load_thread_review_at(&store_dir, "remote-2", "p1", "t1", wt_a)
            .unwrap()
            .is_none()
    );
}

#[test]
fn concurrent_progress_updates_and_stale_completion_guard_are_safe() {
    let tmp = TempDir::new("concurrency");
    let repo = tmp.0.join("repo");
    let store_dir = tmp.0.join("store");
    init_repo(&repo);
    fs::write(repo.join("a.rs"), "pub fn a() {}\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("a.rs"), "pub fn a() { 1 }\n").unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);
    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();

    save_unfinished_snapshot_at(
        &store_dir,
        &snap,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        Vec::new(),
    )
    .unwrap();

    let workers = 6usize;
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::new();
    for idx in 0..workers {
        let store = store_dir.clone();
        let snap_c = snap.clone();
        let bar = barrier.clone();
        handles.push(std::thread::spawn(move || {
            bar.wait();
            let c = &snap_c.checkout;
            for step in 0..5 {
                let ui = PersistedReviewUiState {
                    diff_cursor: idx * 10 + step,
                    diff_scroll: step,
                    ..PersistedReviewUiState::default()
                };
                let res = save_review_progress_at(
                    &store,
                    &c.env_id,
                    &c.project_id,
                    &c.thread_id,
                    &c.worktree,
                    Some(&snap_c.snapshot_id),
                    ui,
                    BTreeMap::new(),
                    Vec::new(),
                );
                assert!(res.is_ok());
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Complete review, then verify stale save_review_progress_at does not resurrect ui_state.
    let finished = record_review_action_at(
        &store_dir,
        &snap,
        ReviewActionKind::MarkReviewed,
        Vec::new(),
        999,
    )
    .unwrap();
    assert!(finished.active_snapshot_id.is_none());
    assert!(finished.reviewed_baseline.is_some());

    let stale_update = save_review_progress_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &snap.checkout.worktree,
        Some(&snap.snapshot_id),
        PersistedReviewUiState {
            diff_cursor: 77,
            ..PersistedReviewUiState::default()
        },
        BTreeMap::new(),
        Vec::new(),
    )
    .unwrap();
    assert!(stale_update.is_none());

    let stale_narrow = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Uncommitted,
            ..ReviewSnapshotRequest::default()
        },
    )
    .unwrap();
    save_unfinished_snapshot_at(
        &store_dir,
        &stale_narrow,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        Vec::new(),
    )
    .unwrap();
    fs::write(repo.join("a.rs"), "pub fn a() { 2 }\n").unwrap();
    let newer = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let newer_viewed = BTreeMap::from([(
        newer.files[0].path.clone(),
        newer.files[0].new_version.clone().unwrap(),
    )]);
    let newer_record = save_unfinished_snapshot_at(
        &store_dir,
        &newer,
        PersistedReviewUiState {
            diff_cursor: 7,
            ..PersistedReviewUiState::default()
        },
        newer_viewed.clone(),
        Vec::new(),
    )
    .unwrap();
    let stale_completion = record_review_action_at(
        &store_dir,
        &stale_narrow,
        ReviewActionKind::MarkReviewed,
        Vec::new(),
        1000,
    )
    .unwrap();
    assert_eq!(stale_completion.active_snapshot_id, Some(newer.snapshot_id));
    assert_eq!(stale_completion.ui_state, newer_record.ui_state);
    assert_eq!(stale_completion.viewed_files, newer_viewed);
    assert!(
        stale_completion
            .narrow_completions
            .iter()
            .any(|completion| completion.snapshot_id == stale_narrow.snapshot_id)
    );
}

#[test]
fn stale_progress_merges_nonempty_comment_edits_deletes_and_viewed_versions() {
    let tmp = TempDir::new("stale-merge");
    let repo = tmp.0.join("repo");
    let store_dir = tmp.0.join("store");
    init_repo(&repo);
    fs::write(repo.join("a.rs"), "pub fn a() {}\n").unwrap();
    fs::write(repo.join("b.rs"), "pub fn b() {}\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("a.rs"), "pub fn a() { 1 }\n").unwrap();
    fs::write(repo.join("b.rs"), "pub fn b() { 1 }\n").unwrap();
    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);
    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let digest = snap.files[0].new_version.clone().unwrap();
    let comments = vec![
        ReviewComment {
            id: "c-edit".into(),
            path: "a.rs".into(),
            anchor: CommentAnchor::File,
            target_digest: Some(digest.clone()),
            excerpt: "a.rs".into(),
            body: "base edit me".into(),
            stale: false,
            stale_reason: None,
            created_at_ms: 1,
        },
        ReviewComment {
            id: "c-delete".into(),
            path: "b.rs".into(),
            anchor: CommentAnchor::File,
            target_digest: Some(digest.clone()),
            excerpt: "b.rs".into(),
            body: "base delete me".into(),
            stale: false,
            stale_reason: None,
            created_at_ms: 2,
        },
        ReviewComment {
            id: "c-delete-edited".into(),
            path: "b.rs".into(),
            anchor: CommentAnchor::File,
            target_digest: Some(digest.clone()),
            excerpt: "b.rs".into(),
            body: "edited concurrently".into(),
            stale: false,
            stale_reason: None,
            created_at_ms: 3,
        },
    ];
    let initial = save_unfinished_snapshot_at(
        &store_dir,
        &snap,
        PersistedReviewUiState::default(),
        BTreeMap::from([("a.rs".into(), digest.clone())]),
        comments.clone(),
    )
    .unwrap();
    let base = ReviewMergeBase::from_record(&initial);

    // Pane A edits a comment, adds another, and observes a newer file version.
    let mut updated_digest = digest.clone();
    updated_digest.sha256 = "newer-version".into();
    let mut edited = comments[0].clone();
    edited.body = "pane A edit".into();
    let mut concurrently_edited = comments[2].clone();
    concurrently_edited.stale = true;
    concurrently_edited.stale_reason = Some("reattachment found no unique target".into());
    let added = ReviewComment {
        id: "c-added".into(),
        path: "b.rs".into(),
        anchor: CommentAnchor::File,
        target_digest: Some(digest.clone()),
        excerpt: "b.rs".into(),
        body: "concurrent comment".into(),
        stale: false,
        stale_reason: None,
        created_at_ms: 3,
    };
    save_review_progress_versioned_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &snap.checkout.worktree,
        Some(&snap.snapshot_id),
        PersistedReviewUiState::default(),
        BTreeMap::from([("a.rs".into(), updated_digest.clone())]),
        vec![edited, comments[1].clone(), concurrently_edited, added],
        Some(&base),
    )
    .unwrap()
    .unwrap();

    // Pane B writes from the same stale base, removing viewed progress and one unchanged comment.
    let conflicted = save_review_progress_versioned_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &snap.checkout.worktree,
        Some(&snap.snapshot_id),
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        Vec::new(),
        Some(&base),
    );
    assert!(matches!(conflicted, Err(ReviewError::Conflict(_))));
    let pane_a = load_thread_review_at(&store_dir, "local", "p1", "t1", &snap.checkout.worktree)
        .unwrap()
        .unwrap()
        .record;
    assert_eq!(pane_a.comments.len(), 4);
    assert_eq!(pane_a.viewed_files.get("a.rs"), Some(&updated_digest));

    // A refreshed pane can delete the unchanged comment without conflicting with the edits.
    let fresh_base = ReviewMergeBase::from_record(&pane_a);
    let remaining_comments = pane_a
        .comments
        .iter()
        .filter(|c| c.id != "c-delete")
        .cloned()
        .collect();
    let merged = save_review_progress_versioned_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &snap.checkout.worktree,
        Some(&snap.snapshot_id),
        PersistedReviewUiState::default(),
        pane_a.viewed_files.clone(),
        remaining_comments,
        Some(&fresh_base),
    )
    .unwrap()
    .unwrap();
    assert_eq!(merged.viewed_files.get("a.rs"), Some(&updated_digest));
    assert_eq!(merged.comments.len(), 3);
    assert_eq!(
        merged
            .comments
            .iter()
            .find(|c| c.id == "c-edit")
            .unwrap()
            .body,
        "pane A edit"
    );
    assert!(merged.comments.iter().any(|c| c.id == "c-added"));
    let concurrent_delete = merged
        .comments
        .iter()
        .find(|c| c.id == "c-delete-edited")
        .unwrap();
    assert!(concurrent_delete.stale);
    assert_eq!(
        concurrent_delete.stale_reason.as_deref(),
        Some("reattachment found no unique target")
    );
    assert!(!merged.comments.iter().any(|c| c.id == "c-delete"));
}

#[test]
fn overlapping_concurrent_panes_merge_comment_fields_and_viewed_paths() {
    let tmp = TempDir::new("overlapping-writes");
    let repo = tmp.0.join("repo");
    let store_dir = tmp.0.join("store");
    init_repo(&repo);
    fs::write(repo.join("a.rs"), "pub fn a() {}\n").unwrap();
    fs::write(repo.join("b.rs"), "pub fn b() {}\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("a.rs"), "pub fn a() { 1 }\n").unwrap();
    fs::write(repo.join("b.rs"), "pub fn b() { 1 }\n").unwrap();
    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);
    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let comment = ReviewComment {
        id: "c-shared".into(),
        path: "a.rs".into(),
        anchor: CommentAnchor::File,
        target_digest: snap.files[0].new_version.clone(),
        excerpt: "a.rs".into(),
        body: "base body".into(),
        stale: false,
        stale_reason: None,
        created_at_ms: 1,
    };
    let initial = save_unfinished_snapshot_at(
        &store_dir,
        &snap,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![comment.clone()],
    )
    .unwrap();
    let base = ReviewMergeBase::from_record(&initial);
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for (path, body, stale) in [("a.rs", "pane A body", false), ("b.rs", "base body", true)] {
        let store = store_dir.clone();
        let snap = snap.clone();
        let base = base.clone();
        let barrier = barrier.clone();
        let mut pane_comment = comment.clone();
        pane_comment.body = body.into();
        pane_comment.stale = stale;
        handles.push(std::thread::spawn(move || {
            let version = snap
                .files
                .iter()
                .find(|file| file.path == path)
                .unwrap()
                .new_version
                .clone()
                .unwrap();
            barrier.wait();
            save_review_progress_versioned_at(
                &store,
                "local",
                "p1",
                "t1",
                &snap.checkout.worktree,
                Some(&snap.snapshot_id),
                PersistedReviewUiState::default(),
                BTreeMap::from([(path.into(), version)]),
                vec![pane_comment],
                Some(&base),
            )
            .unwrap()
            .unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let loaded = load_thread_review_at(&store_dir, "local", "p1", "t1", &snap.checkout.worktree)
        .unwrap()
        .unwrap()
        .record;
    let merged_comment = loaded.comments.iter().find(|c| c.id == "c-shared").unwrap();
    assert_eq!(merged_comment.body, "pane A body");
    assert!(merged_comment.stale);
    assert_eq!(loaded.viewed_files.len(), 2);

    let conflict_base = ReviewMergeBase::from_record(&loaded);
    let mut first_edit = merged_comment.clone();
    first_edit.body = "first overlapping body".into();
    save_review_progress_versioned_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &snap.checkout.worktree,
        Some(&snap.snapshot_id),
        PersistedReviewUiState::default(),
        loaded.viewed_files.clone(),
        vec![first_edit.clone()],
        Some(&conflict_base),
    )
    .unwrap()
    .unwrap();
    let mut competing_edit = merged_comment.clone();
    competing_edit.body = "second overlapping body".into();
    assert!(matches!(
        save_review_progress_versioned_at(
            &store_dir,
            "local",
            "p1",
            "t1",
            &snap.checkout.worktree,
            Some(&snap.snapshot_id),
            PersistedReviewUiState::default(),
            loaded.viewed_files.clone(),
            vec![competing_edit],
            Some(&conflict_base),
        ),
        Err(ReviewError::Conflict(_))
    ));
    let after_conflict =
        load_thread_review_at(&store_dir, "local", "p1", "t1", &snap.checkout.worktree)
            .unwrap()
            .unwrap()
            .record;
    assert_eq!(after_conflict.comments[0].body, first_edit.body);
}

#[path = "thread_review_phase3_store/concurrent.rs"]
mod concurrent;
