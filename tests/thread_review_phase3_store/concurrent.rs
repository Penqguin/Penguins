use super::*;

#[test]
fn pending_delivery_retry_conflict_and_send_feedback_confirmation_are_safe() {
    let tmp = TempDir::new("pending-delivery");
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
    let comment = ReviewComment {
        id: "c-sent".into(),
        path: "a.rs".into(),
        anchor: CommentAnchor::File,
        target_digest: snap.files[0].new_version.clone(),
        excerpt: "a.rs".into(),
        body: "Please review this".into(),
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
    fs::write(repo.join("a.rs"), "pub fn a() { 2 }\n").unwrap();
    let newer_snapshot = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    save_unfinished_snapshot_at(
        &store_dir,
        &newer_snapshot,
        PersistedReviewUiState {
            diff_cursor: 4,
            ..PersistedReviewUiState::default()
        },
        BTreeMap::from([(
            newer_snapshot.files[0].path.clone(),
            newer_snapshot.files[0].new_version.clone().unwrap(),
        )]),
        vec![comment.clone()],
    )
    .unwrap();
    let delivery = PendingReviewDelivery {
        action: ReviewActionKind::SendFeedback,
        snapshot_id: snap.snapshot_id.clone(),
        client_message_id: "cmid-feedback".into(),
        payload_text: "Please review this".into(),
        included_comment_ids: vec![comment.id.clone()],
        created_at_ms: 10,
    };
    let first = begin_pending_delivery_versioned_at(
        &store_dir,
        &snap,
        delivery.clone(),
        vec![comment.clone()],
        Some(&base),
    )
    .unwrap();
    let mut retry = delivery.clone();
    retry.created_at_ms = 11;
    let idempotent = begin_pending_delivery_versioned_at(
        &store_dir,
        &snap,
        retry,
        vec![comment.clone()],
        Some(&base),
    )
    .unwrap();
    assert_eq!(idempotent.revision, first.revision);
    assert_eq!(idempotent.comments, vec![comment.clone()]);

    let mut conflicting = delivery.clone();
    conflicting.payload_text.push_str(" with another request");
    assert!(
        begin_pending_delivery_versioned_at(
            &store_dir,
            &snap,
            conflicting,
            Vec::new(),
            Some(&base),
        )
        .is_err()
    );
    assert!(
        record_review_action_at(
            &store_dir,
            &snap,
            ReviewActionKind::SendFeedback,
            Vec::new(),
            12,
        )
        .is_err()
    );

    let persisted = load_thread_review_at(&store_dir, "local", "p1", "t1", &snap.checkout.worktree)
        .unwrap()
        .unwrap()
        .record;
    assert_eq!(persisted.pending_delivery, Some(delivery.clone()));
    assert_eq!(persisted.comments, vec![comment.clone()]);

    let mut edited_after_send = persisted.comments[0].clone();
    edited_after_send.body = "Please review this updated note".into();
    save_review_progress_versioned_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &snap.checkout.worktree,
        Some(&newer_snapshot.snapshot_id),
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![edited_after_send.clone()],
        Some(&base),
    )
    .unwrap()
    .unwrap();

    let confirmed = confirm_pending_delivery_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &snap.checkout.worktree,
        &delivery.client_message_id,
        Vec::new(),
        20,
    )
    .unwrap();
    assert!(confirmed.pending_delivery.is_none());
    assert_eq!(
        confirmed.active_snapshot_id.as_deref(),
        Some(newer_snapshot.snapshot_id.as_str())
    );
    assert!(confirmed.reviewed_baseline.is_none());
    assert_eq!(confirmed.comments, vec![edited_after_send]);
}

#[test]
fn recoverable_errors_preserve_comments_and_baseline_when_snapshot_or_record_corrupts() {
    let tmp = TempDir::new("recovery");
    let repo = tmp.0.join("repo");
    let store_dir = tmp.0.join("store");
    init_repo(&repo);
    fs::write(repo.join("a.rs"), "pub fn a() {}\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("a.rs"), "pub fn a() { 1 }\n").unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);
    let snap1 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();

    // Finish snap1 to establish reviewed_baseline, then start snap2 with a pending comment.
    record_review_action_at(
        &store_dir,
        &snap1,
        ReviewActionKind::MarkReviewed,
        Vec::new(),
        10,
    )
    .unwrap();
    fs::write(repo.join("a.rs"), "pub fn a() { 2 }\n").unwrap();
    let snap2 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            previous_reviewed: Some(snap1.to_reviewed_baseline()),
            ..ReviewSnapshotRequest::default()
        },
    )
    .unwrap();
    let comment = ReviewComment {
        id: "c-keep".into(),
        path: "a.rs".into(),
        anchor: CommentAnchor::File,
        target_digest: viewed_version_digest(&snap2.files[0]),
        excerpt: "a.rs".into(),
        body: "Must survive corrupt snapshot file".into(),
        stale: false,
        stale_reason: None,
        created_at_ms: 20,
    };
    save_unfinished_snapshot_at(
        &store_dir,
        &snap2,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        vec![comment],
    )
    .unwrap();

    // Corrupt the snapshot blob file on disk.
    let key = thread_review_storage_key("local", "p1", "t1", &snap2.checkout.worktree).unwrap();
    let snap_file = store_dir
        .join("snapshots")
        .join(&key)
        .join(format!("{}.json", snap2.snapshot_id));
    fs::write(&snap_file, "{not valid json").unwrap();

    let loaded = load_thread_review_at(&store_dir, "local", "p1", "t1", &snap2.checkout.worktree)
        .unwrap()
        .unwrap();
    assert!(loaded.unfinished_snapshot.is_none());
    assert!(loaded.snapshot_recovery_warning.is_some());
    assert_eq!(loaded.record.comments.len(), 1);
    assert_eq!(loaded.record.comments[0].id, "c-keep");
    assert_eq!(
        loaded
            .record
            .reviewed_baseline
            .as_ref()
            .map(|b| &b.snapshot_id),
        Some(&snap1.snapshot_id)
    );

    // Corrupt metadata record itself -> returns explicit recoverable error without deleting data.
    let rec_file = store_dir.join("threads").join(format!("{key}.json"));
    fs::write(&rec_file, "{corrupt").unwrap();
    let err = load_thread_review_at(&store_dir, "local", "p1", "t1", &snap2.checkout.worktree)
        .unwrap_err();
    assert!(matches!(err, ReviewError::Io(_)));
    assert!(rec_file.exists());
}

#[test]
fn bounded_history_narrow_completions_cleanup_and_phase4_delivery_apis() {
    let tmp = TempDir::new("phase4-and-cleanup");
    let repo = tmp.0.join("repo");
    let store_dir = tmp.0.join("store");
    init_repo(&repo);
    fs::write(repo.join("f.rs"), "pub fn v() -> i32 { 0 }\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("f.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);

    // 1) Create > MAX_REVIEW_HISTORY full reviews and verify history stays bounded.
    let mut latest_full = None;
    for i in 1..=(MAX_REVIEW_HISTORY + 5) {
        fs::write(repo.join("f.rs"), format!("pub fn v() -> i32 {{ {i} }}\n")).unwrap();
        let snap = capture_review_snapshot(
            "local",
            EnvironmentKind::Local,
            &thread,
            &shell,
            &ReviewSnapshotRequest::default(),
        )
        .unwrap();
        let saved = record_review_action_at(
            &store_dir,
            &snap,
            ReviewActionKind::MarkReviewed,
            Vec::new(),
            i as u64 * 100,
        )
        .unwrap();
        assert!(saved.history.len() <= MAX_REVIEW_HISTORY);
        latest_full = Some(snap);
    }
    let full_baseline_snap = latest_full.unwrap();

    // 2) SendFeedback keeps unfinished snapshot open and does not advance baseline.
    fs::write(repo.join("f.rs"), "pub fn v() -> i32 { 99 }\n").unwrap();
    let open_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            previous_reviewed: Some(full_baseline_snap.to_reviewed_baseline()),
            ..ReviewSnapshotRequest::default()
        },
    )
    .unwrap();
    save_unfinished_snapshot_at(
        &store_dir,
        &open_snap,
        PersistedReviewUiState::default(),
        BTreeMap::new(),
        Vec::new(),
    )
    .unwrap();
    let after_send = record_review_action_at(
        &store_dir,
        &open_snap,
        ReviewActionKind::SendFeedback,
        vec![ReviewComment {
            id: "c-rem".into(),
            path: "f.rs".into(),
            anchor: CommentAnchor::File,
            target_digest: viewed_version_digest(&open_snap.files[0]),
            excerpt: "f.rs".into(),
            body: "Still unresolved".into(),
            stale: false,
            stale_reason: None,
            created_at_ms: 5000,
        }],
        5001,
    )
    .unwrap();
    assert_eq!(
        after_send.active_snapshot_id.as_deref(),
        Some(open_snap.snapshot_id.as_str())
    );
    assert_eq!(
        after_send
            .reviewed_baseline
            .as_ref()
            .map(|b| b.snapshot_id.as_str()),
        Some(full_baseline_snap.snapshot_id.as_str())
    );

    // 3) Narrow completion (Uncommitted) records NarrowCompletionRecord without advancing Thread-wide baseline.
    for j in 0..(MAX_NARROW_COMPLETIONS + 2) {
        let narrow_snap = capture_review_snapshot(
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
        let after_narrow = record_review_action_at(
            &store_dir,
            &narrow_snap,
            ReviewActionKind::MarkReviewed,
            after_send.comments.clone(),
            6000 + j as u64,
        )
        .unwrap();
        assert!(after_narrow.narrow_completions.len() <= MAX_NARROW_COMPLETIONS);
        assert_eq!(
            after_narrow
                .reviewed_baseline
                .as_ref()
                .map(|b| b.snapshot_id.as_str()),
            Some(full_baseline_snap.snapshot_id.as_str())
        );
    }

    // 4) Phase 4 PendingDelivery: begin -> newer edits on disk -> cancel -> begin -> confirm advances ONLY to inspected snapshot.
    fs::write(repo.join("f.rs"), "pub fn v() -> i32 { 100 }\n").unwrap();
    let inspected_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            previous_reviewed: Some(full_baseline_snap.to_reviewed_baseline()),
            ..ReviewSnapshotRequest::default()
        },
    )
    .unwrap();
    let delivery = PendingReviewDelivery {
        action: ReviewActionKind::RequestChanges,
        snapshot_id: inspected_snap.snapshot_id.clone(),
        client_message_id: "cmid-1".into(),
        payload_text: "Please fix v()".into(),
        included_comment_ids: vec!["c-rem".into()],
        created_at_ms: 7000,
    };
    begin_pending_delivery_at(
        &store_dir,
        &inspected_snap,
        delivery.clone(),
        after_send.comments.clone(),
    )
    .unwrap();

    // Cancel keeps review open and comments editable.
    let cancelled = cancel_pending_delivery_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &inspected_snap.checkout.worktree,
        "cmid-1",
    )
    .unwrap();
    assert!(cancelled.pending_delivery.is_none());
    assert_eq!(
        cancelled.active_snapshot_id.as_deref(),
        Some(inspected_snap.snapshot_id.as_str())
    );
    assert_eq!(cancelled.comments.len(), 1);

    // Re-begin pending delivery, then write newer edit (101) on disk and create an orphan snapshot file.
    begin_pending_delivery_at(
        &store_dir,
        &inspected_snap,
        delivery,
        after_send.comments.clone(),
    )
    .unwrap();
    fs::write(repo.join("f.rs"), "pub fn v() -> i32 { 101 }\n").unwrap();
    let key =
        thread_review_storage_key("local", "p1", "t1", &inspected_snap.checkout.worktree).unwrap();
    let orphan_file = store_dir
        .join("snapshots")
        .join(&key)
        .join("rev-orphan-stale.json");
    fs::write(&orphan_file, "{}").unwrap();

    // Explicit cleanup prunes history, narrow completions, and orphan snapshot, while preserving
    // protected pending_delivery + its snapshot + unresolved comments + reviewed_baseline!
    let report =
        cleanup_all_review_history_at(&store_dir, ReviewCleanupOptions::default()).unwrap();
    assert_eq!(report.removed_history_entries, MAX_REVIEW_HISTORY);
    assert_eq!(report.removed_narrow_completions, MAX_NARROW_COMPLETIONS);
    assert!(report.removed_orphan_snapshots >= 1);
    assert_eq!(report.preserved_unfinished_snapshots, 1);
    assert_eq!(report.preserved_unresolved_comments, 1);
    assert_eq!(report.preserved_reviewed_baselines, 1);
    assert_eq!(report.preserved_pending_deliveries, 1);
    assert!(!orphan_file.exists());

    // Confirming pending delivery advances baseline strictly to `inspected_snap` (value 100), not 101!
    let confirmed = confirm_pending_delivery_at(
        &store_dir,
        "local",
        "p1",
        "t1",
        &inspected_snap.checkout.worktree,
        "cmid-1",
        Vec::new(),
        8000,
    )
    .unwrap();
    assert!(confirmed.pending_delivery.is_none());
    assert!(confirmed.active_snapshot_id.is_none());
    assert_eq!(
        confirmed
            .reviewed_baseline
            .as_ref()
            .map(|b| b.snapshot_id.as_str()),
        Some(inspected_snap.snapshot_id.as_str())
    );
    let delta_after_confirm = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            previous_reviewed: confirmed.reviewed_baseline.clone(),
            ..ReviewSnapshotRequest::default()
        },
    )
    .unwrap();
    assert_eq!(delta_after_confirm.files.len(), 1);
    assert!(matches!(
        delta_after_confirm.files[0].hunks[0]
            .lines
            .iter()
            .find(|l| l.kind == DiffLineKind::Added)
            .map(|l| l.text.as_str()),
        Some(txt) if txt.contains("101")
    ));

    // Also test direct per-thread cleanup on a clean thread with no record.
    let clean_report = cleanup_thread_review_at(
        &store_dir,
        "local",
        "p1",
        "t-never-existed",
        &inspected_snap.checkout.worktree,
        ReviewCleanupOptions::default(),
    )
    .unwrap();
    assert_eq!(clean_report.removed_history_entries, 0);
    let _ = default_review_store_dir();
}

#[test]
fn reattach_viewed_cross_scope_deleted_file_and_change_detection() {
    let tmp = TempDir::new("reattach-watch");
    let repo = tmp.0.join("repo");
    init_repo(&repo);
    fs::write(
        repo.join("mod.rs"),
        "fn keep_top() {}\nfn unique_block() -> i32 {\n    42\n}\n",
    )
    .unwrap();
    fs::write(repo.join("gone.rs"), "pub fn bye() {}\n").unwrap();
    commit_all(&repo, "init");

    // Edit mod.rs and delete gone.rs.
    fs::write(
        repo.join("mod.rs"),
        "fn keep_top() {}\nfn unique_block() -> i32 {\n    99\n}\n",
    )
    .unwrap();
    fs::remove_file(repo.join("gone.rs")).unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);
    let snap1: ReviewSnapshot = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert!(detect_newer_changes(&snap1).is_none());

    // Mark both mod.rs and deleted gone.rs viewed.
    let mut persisted_viewed = BTreeMap::new();
    for f in &snap1.files {
        persisted_viewed.insert(f.path.clone(), viewed_version_digest(f).unwrap());
    }
    let active1 = sync_viewed_files_with_snapshot(&mut persisted_viewed, &snap1);
    assert_eq!(active1.len(), 2);

    // Comment on line `    99` of mod.rs.
    let mod_file = snap1.files.iter().find(|f| f.path == "mod.rs").unwrap();
    let mut comments = vec![ReviewComment {
        id: "c1".into(),
        path: "mod.rs".into(),
        anchor: CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3,
        },
        target_digest: viewed_version_digest(mod_file),
        excerpt: "    99".into(),
        body: "Check 99".into(),
        stale: false,
        stale_reason: None,
        created_at_ms: 1,
    }];

    // 1) Shift line down by inserting lines above -> unambiguous reattachment!
    fs::write(
        repo.join("mod.rs"),
        "fn a1() {}\nfn a2() {}\nfn keep_top() {}\nfn unique_block() -> i32 {\n    99\n}\n",
    )
    .unwrap();
    let notice = detect_newer_changes(&snap1).expect("edit detected");
    assert!(notice.summary.contains("updated"));

    let snap2 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    // mod.rs edited -> invalidated; deleted gone.rs untouched -> stays viewed!
    let active2 = sync_viewed_files_with_snapshot(&mut persisted_viewed, &snap2);
    assert!(!active2.contains_key("mod.rs"));
    assert!(active2.contains_key("gone.rs"));

    reattach_comments(&mut comments, &snap2);
    assert!(!comments[0].stale);
    assert_eq!(
        comments[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 5
        }
    );

    // 2) Duplicate the commented block -> ambiguous -> flagged stale with original excerpt preserved!
    fs::write(
        repo.join("mod.rs"),
        "fn a1() {}\nfn a2() {}\nfn keep_top() {}\nfn unique_block() -> i32 {\n    99\n}\nfn duplicate_block() -> i32 {\n    99\n}\n",
    )
    .unwrap();
    // Recreating gone.rs invalidates deleted-file viewed status.
    fs::write(repo.join("gone.rs"), "pub fn back() {}\n").unwrap();
    let snap3 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let active3 = sync_viewed_files_with_snapshot(&mut persisted_viewed, &snap3);
    assert!(!active3.contains_key("gone.rs"));

    reattach_comments(&mut comments, &snap3);
    assert!(comments[0].stale);
    assert!(
        comments[0]
            .stale_reason
            .as_deref()
            .unwrap_or_default()
            .contains("ambiguous")
    );
    assert_eq!(comments[0].excerpt, "    99");
    assert_eq!(
        comments[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 5
        }
    );
}

#[test]
fn unchanged_untracked_file_does_not_trigger_change_watch() {
    let tmp = TempDir::new("watch-untracked");
    let repo = tmp.0.join("repo");
    init_repo(&repo);
    fs::write(repo.join("tracked.rs"), "pub fn tracked() {}\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("new.rs"), "pub fn new_file() {}\n").unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);
    let snapshot = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert!(detect_newer_changes(&snapshot).is_none());

    fs::write(repo.join("new.rs"), "pub fn new_file() { 1 }\n").unwrap();
    assert!(detect_newer_changes(&snapshot).is_some());
}
