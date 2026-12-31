use penguins::review::{
    ActiveComparison, BaselineSource, CaptureIntegrity, CommentAnchor, PendingReviewDelivery,
    PersistedReviewUiState, ResolvedThreadCheckout, ReviewActionKind, ReviewComment,
    ReviewMergeBase, ReviewScope, ReviewSnapshot, WorktreeIdentity, begin_pending_delivery_at,
    confirm_pending_delivery_at, save_review_progress_at, save_review_progress_versioned_at,
    save_unfinished_snapshot_at, thread_review_storage_key,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-review-blocker-{label}-{}-{}",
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

fn snapshot(root: &Path, id: &str) -> ReviewSnapshot {
    let worktree = WorktreeIdentity {
        checkout_path: root.join("repo"),
        git_dir: root.join("repo/.git"),
        git_common_dir: root.join("repo/.git"),
        is_linked_worktree: false,
        worktree_key: "main".into(),
    };
    ReviewSnapshot {
        schema_version: 1,
        snapshot_id: id.into(),
        captured_at_ms: 1,
        checkout: ResolvedThreadCheckout {
            env_id: "local".into(),
            thread_id: "thread".into(),
            thread_title: "Thread".into(),
            project_id: "project".into(),
            project_root: root.join("repo"),
            checkout_path: root.join("repo"),
            thread_branch: Some("main".into()),
            explicit_worktree: false,
            worktree,
            shared_worktree: None,
        },
        comparison: ActiveComparison {
            requested_scope: ReviewScope::Auto,
            baseline_source: BaselineSource::UncommittedFallback,
            baseline_label: "worktree".into(),
            base_ref: None,
            base_commit_oid: None,
            baseline_snapshot_id: None,
            head_oid: None,
            head_branch: Some("main".into()),
            is_detached: false,
            is_automatic_fallback: false,
            is_full_review_eligible: true,
            skipped_baselines: Vec::new(),
        },
        head_oid: None,
        head_branch: Some("main".into()),
        working_tree_overrides: BTreeMap::new(),
        files: Vec::new(),
        total_stats: Default::default(),
        files_truncated: false,
        integrity: CaptureIntegrity::Complete,
        available_turns: Vec::new(),
    }
}

fn comment(id: &str, body: &str) -> ReviewComment {
    ReviewComment {
        id: id.into(),
        path: "a.rs".into(),
        anchor: CommentAnchor::File,
        target_digest: None,
        excerpt: String::new(),
        body: body.into(),
        stale: false,
        stale_reason: None,
        created_at_ms: 1,
    }
}

fn delivery(snapshot: &ReviewSnapshot, included: &[&str], id: &str) -> PendingReviewDelivery {
    PendingReviewDelivery {
        action: ReviewActionKind::SendFeedback,
        snapshot_id: snapshot.snapshot_id.clone(),
        client_message_id: id.into(),
        payload_text: "feedback".into(),
        included_comment_ids: included.iter().map(|id| (*id).into()).collect(),
        created_at_ms: 2,
    }
}

#[test]
fn no_base_confirmation_keeps_concurrent_edit_and_does_not_revive_deleted_comment() {
    let tmp = TempDir::new("confirm");
    let repo = tmp.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let store = tmp.0.join("store");
    let snap = snapshot(&tmp.0, "snapshot");
    let a = comment("a", "submitted");
    let b = comment("b", "original");
    save_unfinished_snapshot_at(
        &store,
        &snap,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![a.clone(), b.clone()],
    )
    .unwrap();
    begin_pending_delivery_at(
        &store,
        &snap,
        delivery(&snap, &["a"], "message"),
        vec![a.clone(), b.clone()],
    )
    .unwrap();

    let edited_b = comment("b", "persisted concurrent edit");
    save_review_progress_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        Some("snapshot"),
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![a.clone(), edited_b.clone()],
    )
    .unwrap();
    let confirmed = confirm_pending_delivery_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        "message",
        vec![b.clone()],
        3,
    )
    .unwrap();
    assert_eq!(confirmed.comments, vec![edited_b]);

    let snap2 = snapshot(&tmp.0, "snapshot-2");
    begin_pending_delivery_at(
        &store,
        &snap2,
        delivery(&snap2, &["a"], "message-2"),
        vec![a.clone(), b.clone()],
    )
    .unwrap();
    save_review_progress_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        Some("snapshot"),
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![a],
    )
    .unwrap();
    let confirmed = confirm_pending_delivery_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        "message-2",
        vec![b],
        4,
    )
    .unwrap();
    assert!(confirmed.comments.is_empty());
}

#[test]
fn no_base_pending_registration_preserves_persisted_comment_edit() {
    let tmp = TempDir::new("register-merge");
    let repo = tmp.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let store = tmp.0.join("store");
    let snap = snapshot(&tmp.0, "snapshot");
    let current = comment("b", "persisted edit");
    save_unfinished_snapshot_at(
        &store,
        &snap,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![current.clone()],
    )
    .unwrap();
    let stale = comment("b", "stale version");
    let record =
        begin_pending_delivery_at(&store, &snap, delivery(&snap, &[], "message"), vec![stale])
            .unwrap();
    assert_eq!(record.comments, vec![current]);
}

#[test]
fn versioned_merge_rejects_different_concurrent_same_id_additions() {
    let tmp = TempDir::new("same-id");
    let repo = tmp.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let store = tmp.0.join("store");
    let snap = snapshot(&tmp.0, "snapshot");
    let initial = save_unfinished_snapshot_at(
        &store,
        &snap,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        Vec::new(),
    )
    .unwrap();
    let base = ReviewMergeBase::from_record(&initial);
    save_review_progress_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        Some("snapshot"),
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![comment("new", "persisted")],
    )
    .unwrap();
    let result = save_review_progress_versioned_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        Some("snapshot"),
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![comment("new", "different")],
        Some(&base),
    );
    assert!(result.is_err());

    let identical = save_review_progress_versioned_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        Some("snapshot"),
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![comment("new", "persisted")],
        Some(&base),
    )
    .unwrap();
    assert_eq!(
        identical.unwrap().comments,
        vec![comment("new", "persisted")]
    );
}

#[cfg(unix)]
#[test]
fn pending_registration_rejects_symlinked_snapshot_directory_on_first_try_and_retry() {
    let tmp = TempDir::new("snapshot-symlink");
    let repo = tmp.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let store = tmp.0.join("store");
    let snap = snapshot(&tmp.0, "snapshot");
    let key =
        thread_review_storage_key("local", "project", "thread", &snap.checkout.worktree).unwrap();
    let target = tmp.0.join("target");
    let target_key_dir = target.join(&key);
    fs::create_dir_all(&target_key_dir).unwrap();
    fs::create_dir_all(store.join("threads")).unwrap();
    fs::create_dir_all(store.join("snapshots")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, store.join("snapshots").join(&key)).unwrap();
    fs::write(
        target_key_dir.join("snapshot.json"),
        serde_json::to_vec(&snap).unwrap(),
    )
    .unwrap();
    assert!(
        begin_pending_delivery_at(&store, &snap, delivery(&snap, &[], "message"), Vec::new())
            .is_err()
    );

    fs::remove_file(store.join("snapshots").join(&key)).unwrap();
    fs::remove_dir(store.join("snapshots")).unwrap();
    fs::create_dir_all(store.join("repo-snapshots")).unwrap();
    // Create a normal registration first, then replace its snapshot directory with a symlink.
    begin_pending_delivery_at(&store, &snap, delivery(&snap, &[], "message"), Vec::new()).unwrap();
    fs::rename(
        store.join("snapshots").join(&key),
        store.join("repo-snapshots").join(&key),
    )
    .unwrap();
    fs::remove_dir(store.join("snapshots")).unwrap();
    fs::create_dir(store.join("snapshots")).unwrap();
    std::os::unix::fs::symlink(
        store.join("repo-snapshots").join(&key),
        store.join("snapshots").join(&key),
    )
    .unwrap();
    assert!(
        begin_pending_delivery_at(&store, &snap, delivery(&snap, &[], "message"), Vec::new())
            .is_err()
    );
}

#[test]
fn stale_confirmation_cannot_remove_a_revised_submitted_comment() {
    let tmp = TempDir::new("edited-submission");
    fs::create_dir_all(tmp.0.join("repo")).unwrap();
    let store = tmp.0.join("store");
    let snap = snapshot(&tmp.0, "snapshot");
    let original = comment("a", "submitted");
    let edited = comment("a", "edited after sending");
    begin_pending_delivery_at(
        &store,
        &snap,
        delivery(&snap, &["a"], "message"),
        vec![original.clone()],
    )
    .unwrap();
    save_review_progress_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        Some("snapshot"),
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![edited.clone()],
    )
    .unwrap()
    .unwrap();
    let confirmed = confirm_pending_delivery_at(
        &store,
        "local",
        "project",
        "thread",
        &snap.checkout.worktree,
        "message",
        vec![original],
        3,
    )
    .unwrap();
    assert_eq!(confirmed.comments, vec![edited]);
}
