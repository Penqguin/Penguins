//! Phase 3 comment reattachment, full-file ambiguity, and frozen-snapshot evidence tests.

use penguins::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use penguins::protocol::*;
use penguins::review::{
    CapturedContent, CommentAnchor, CommentAnchorSide, FileChangeKind, FileVersionDigest,
    ReviewComment, ReviewScope, ReviewSnapshot, ReviewSnapshotRequest, capture_review_snapshot,
    reattach_comments, viewed_version_digest,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-review-reattach-{label}-{}-{}",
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

fn make_thread(project_root: &Path, thread_id: &str, branch: Option<&str>) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: thread_id.into(),
            project_id: "p1".into(),
            title: format!("Thread {thread_id}"),
            status: "idle".into(),
            active_run_id: None,
            parent_thread_id: None,
            lineage: ThreadLineage::default(),
            worktree_path: None,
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

fn shell_for(root: &Path, thread: &ThreadSnapshotData) -> ShellSnapshot {
    ShellSnapshot {
        projects: vec![ProjectRecord {
            id: "p1".into(),
            title: "Proj".into(),
            workspace_root: root.to_string_lossy().into_owned(),
            archived: false,
        }],
        threads: vec![ThreadShellRecord {
            meta: thread.meta.clone(),
            pending_request_ids: Vec::new(),
            queued_count: 0,
            last_run_failed: false,
        }],
        workflows: Vec::new(),
    }
}

fn capture_branch_snapshot(
    thread: &ThreadSnapshotData,
    shell: &ShellSnapshot,
    base_ref: &str,
) -> ReviewSnapshot {
    capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        thread,
        shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Branch {
                base_ref: Some(base_ref.into()),
            },
            ..ReviewSnapshotRequest::default()
        },
    )
    .unwrap()
}

fn comment_with(
    id: &str,
    path: &str,
    anchor: CommentAnchor,
    target_digest: Option<FileVersionDigest>,
    excerpt: &str,
) -> ReviewComment {
    ReviewComment {
        id: id.into(),
        path: path.into(),
        anchor,
        target_digest,
        excerpt: excerpt.into(),
        body: format!("Note for {id}"),
        stale: false,
        stale_reason: None,
        created_at_ms: 1,
    }
}

fn padding_lines(count: usize, prefix: &str) -> String {
    (1..=count)
        .map(|i| format!("fn {prefix}_{i}() {{}}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn committed_duplicate_outside_visible_hunks_flags_shifted_and_same_line_and_range_ambiguous() {
    let tmp = TempDir::new("committed-dup");
    let repo = tmp.0.join("repo");
    init_repo(&repo);

    // Base on `main`: bottom block already contains `let needle = 42;\n    return needle;`.
    let pad = padding_lines(20, "pad");
    let base_src = format!(
        "fn header() {{}}\n{pad}\nfn bottom_copy() -> i32 {{\n    let needle = 42;\n    return needle;\n}}\n"
    );
    fs::write(repo.join("app.rs"), &base_src).unwrap();
    commit_all(&repo, "base");

    git(&repo, &["checkout", "-b", "feat"]);
    // Commit 1 on `feat`: add top block containing identical lines (bottom copy stays outside hunks).
    let feat_v1 = format!(
        "fn header() {{}}\nfn top_block() -> i32 {{\n    let needle = 42;\n    return needle;\n}}\n{pad}\nfn bottom_copy() -> i32 {{\n    let needle = 42;\n    return needle;\n}}\n"
    );
    fs::write(repo.join("app.rs"), &feat_v1).unwrap();
    commit_all(&repo, "add top_block");

    let thread = make_thread(&repo, "t1", Some("feat"));
    let shell = shell_for(&repo, &thread);
    let snap1 = capture_branch_snapshot(&thread, &shell, "main");
    assert!(snap1.working_tree_overrides.is_empty());
    let file1 = snap1.files.iter().find(|f| f.path == "app.rs").unwrap();
    assert_eq!(file1.hunks.len(), 1);
    let digest1 = viewed_version_digest(file1);

    let orig_line_anchor = CommentAnchor::Line {
        side: CommentAnchorSide::New,
        line: 3,
    };
    let orig_range_anchor = CommentAnchor::Range {
        side: CommentAnchorSide::New,
        start_line: 3,
        end_line: 4,
    };
    let orig_unprefixed_range_anchor = CommentAnchor::Range {
        side: CommentAnchorSide::New,
        start_line: 3,
        end_line: 4,
    };

    // Commit 2 on `feat`: edit line 1 in place so lines 3..=4 remain at the exact same coordinates
    // while file digest changes and bottom_copy remains outside visible hunks.
    let feat_v2_same_line = format!(
        "fn header_v2() {{}}\nfn top_block() -> i32 {{\n    let needle = 42;\n    return needle;\n}}\n{pad}\nfn bottom_copy() -> i32 {{\n    let needle = 42;\n    return needle;\n}}\n"
    );
    fs::write(repo.join("app.rs"), &feat_v2_same_line).unwrap();
    commit_all(&repo, "edit header in place");

    let snap2 = capture_branch_snapshot(&thread, &shell, "main");
    assert!(snap2.working_tree_overrides.is_empty());
    assert_eq!(snap2.files[0].hunks.len(), 1);

    let mut same_line_comments = vec![
        comment_with(
            "c-line-same",
            "app.rs",
            orig_line_anchor.clone(),
            digest1.clone(),
            "    let needle = 42;",
        ),
        comment_with(
            "c-range-same",
            "app.rs",
            orig_range_anchor.clone(),
            digest1.clone(),
            "+    let needle = 42;\n+    return needle;",
        ),
        comment_with(
            "c-range-unprefixed",
            "app.rs",
            orig_unprefixed_range_anchor.clone(),
            digest1.clone(),
            "    let needle = 42;\n    return needle;",
        ),
    ];
    reattach_comments(&mut same_line_comments, &snap2);
    for (c, expected_anchor) in same_line_comments.iter().zip([
        &orig_line_anchor,
        &orig_range_anchor,
        &orig_unprefixed_range_anchor,
    ]) {
        assert!(c.stale, "expected `{}` to be flagged stale", c.id);
        assert!(
            c.stale_reason
                .as_deref()
                .unwrap_or_default()
                .contains("ambiguous"),
            "unexpected reason for `{}`: {:?}",
            c.id,
            c.stale_reason
        );
        assert_eq!(&c.anchor, expected_anchor);
        assert_eq!(c.target_digest, digest1);
    }

    // Commit 3 on `feat`: insert lines above so lines 3..=4 shift down to 5..=6 (still committed,
    // still only 1 hunk at the top, duplicate still outside visible hunks).
    let feat_v3_shifted = format!(
        "fn prelude_a() {{}}\nfn prelude_b() {{}}\nfn header_v2() {{}}\nfn top_block() -> i32 {{\n    let needle = 42;\n    return needle;\n}}\n{pad}\nfn bottom_copy() -> i32 {{\n    let needle = 42;\n    return needle;\n}}\n"
    );
    fs::write(repo.join("app.rs"), &feat_v3_shifted).unwrap();
    commit_all(&repo, "shift top_block");

    let snap3 = capture_branch_snapshot(&thread, &shell, "main");
    assert!(snap3.working_tree_overrides.is_empty());
    assert_eq!(snap3.files[0].hunks.len(), 1);

    let mut shifted_comments = vec![
        comment_with(
            "c-line-shift",
            "app.rs",
            orig_line_anchor.clone(),
            digest1.clone(),
            "    let needle = 42;",
        ),
        comment_with(
            "c-range-shift",
            "app.rs",
            orig_range_anchor.clone(),
            digest1.clone(),
            "+    let needle = 42;\n+    return needle;",
        ),
    ];
    reattach_comments(&mut shifted_comments, &snap3);
    assert!(shifted_comments[0].stale);
    assert_eq!(shifted_comments[0].anchor, orig_line_anchor);
    assert_eq!(shifted_comments[0].target_digest, digest1);
    assert_eq!(shifted_comments[0].excerpt, "    let needle = 42;");
    assert!(shifted_comments[1].stale);
    assert_eq!(shifted_comments[1].anchor, orig_range_anchor);
    assert_eq!(shifted_comments[1].target_digest, digest1);
    assert_eq!(
        shifted_comments[1].excerpt,
        "+    let needle = 42;\n+    return needle;"
    );

    // Commit 4 on `feat`: remove the bottom duplicate so the committed blob is now unique -> recovers!
    let feat_v4_unique = format!(
        "fn prelude_a() {{}}\nfn prelude_b() {{}}\nfn header_v2() {{}}\nfn top_block() -> i32 {{\n    let needle = 42;\n    return needle;\n}}\n{pad}\nfn bottom_unique() -> i32 {{\n    return 0;\n}}\n"
    );
    fs::write(repo.join("app.rs"), &feat_v4_unique).unwrap();
    commit_all(&repo, "remove bottom duplicate");

    let snap4 = capture_branch_snapshot(&thread, &shell, "main");
    let digest4 = viewed_version_digest(&snap4.files[0]);
    reattach_comments(&mut shifted_comments, &snap4);
    assert!(!shifted_comments[0].stale);
    assert_eq!(
        shifted_comments[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 5
        }
    );
    assert_eq!(shifted_comments[0].target_digest, digest4);
    assert!(!shifted_comments[1].stale);
    assert_eq!(
        shifted_comments[1].anchor,
        CommentAnchor::Range {
            side: CommentAnchorSide::New,
            start_line: 5,
            end_line: 6
        }
    );
    assert_eq!(shifted_comments[1].target_digest, digest4);
}

#[test]
fn working_tree_same_line_and_range_after_edits_detect_ambiguity_and_unique_recovery() {
    let tmp = TempDir::new("wt-same-line");
    let repo = tmp.0.join("repo");
    init_repo(&repo);

    let pad = padding_lines(20, "pad");
    fs::write(
        repo.join("mod.rs"),
        format!("fn top() {{}}\n{pad}\nfn tail() -> i32 {{\n    let x = 7;\n    return x;\n}}\n"),
    )
    .unwrap();
    commit_all(&repo, "init");

    // Working-tree v1: add `first()` at top; `tail()` stays unchanged outside visible hunks.
    fs::write(
        repo.join("mod.rs"),
        format!(
            "fn top() {{}}\nfn first() -> i32 {{\n    let x = 7;\n    return x;\n}}\n{pad}\nfn tail() -> i32 {{\n    let x = 7;\n    return x;\n}}\n"
        ),
    )
    .unwrap();
    let thread = make_thread(&repo, "t1", Some("main"));
    let shell = shell_for(&repo, &thread);
    let snap1 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let digest1 = viewed_version_digest(&snap1.files[0]);

    let mut comments = vec![
        comment_with(
            "wt-line",
            "mod.rs",
            CommentAnchor::Line {
                side: CommentAnchorSide::New,
                line: 3,
            },
            digest1.clone(),
            "    let x = 7;",
        ),
        comment_with(
            "wt-range",
            "mod.rs",
            CommentAnchor::Range {
                side: CommentAnchorSide::New,
                start_line: 3,
                end_line: 4,
            },
            digest1.clone(),
            "+    let x = 7;\n+    return x;",
        ),
    ];

    // Edit line 1 only; lines 3..=4 stay at the exact same coordinates while tail() duplicates them.
    fs::write(
        repo.join("mod.rs"),
        format!(
            "fn top_edited() {{}}\nfn first() -> i32 {{\n    let x = 7;\n    return x;\n}}\n{pad}\nfn tail() -> i32 {{\n    let x = 7;\n    return x;\n}}\n"
        ),
    )
    .unwrap();
    let snap2 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    reattach_comments(&mut comments, &snap2);
    assert!(comments[0].stale);
    assert!(comments[1].stale);
    assert_eq!(comments[0].target_digest, digest1);
    assert_eq!(comments[1].target_digest, digest1);

    // Now remove the duplicate in tail() while keeping lines 3..=4 at the same coordinates -> unique!
    fs::write(
        repo.join("mod.rs"),
        format!(
            "fn top_edited() {{}}\nfn first() -> i32 {{\n    let x = 7;\n    return x;\n}}\n{pad}\nfn tail() -> i32 {{\n    return 0;\n}}\n"
        ),
    )
    .unwrap();
    let snap3 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let digest3 = viewed_version_digest(&snap3.files[0]);
    reattach_comments(&mut comments, &snap3);
    assert!(!comments[0].stale);
    assert!(!comments[1].stale);
    assert_eq!(
        comments[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3
        }
    );
    assert_eq!(
        comments[1].anchor,
        CommentAnchor::Range {
            side: CommentAnchorSide::New,
            start_line: 3,
            end_line: 4
        }
    );
    assert_eq!(comments[0].target_digest, digest3);
    assert_eq!(comments[1].target_digest, digest3);
}

#[test]
fn old_side_comments_check_committed_old_blob_for_duplicates_and_unique_reattach() {
    let tmp = TempDir::new("old-side");
    let repo = tmp.0.join("repo");
    init_repo(&repo);

    let pad = padding_lines(20, "pad");
    let base_src = format!(
        "fn header() {{}}\nfn removed_one() -> i32 {{\n    let old_magic = 9;\n    return old_magic;\n}}\n{pad}\nfn bottom_old() -> i32 {{\n    let old_magic = 9;\n    return old_magic;\n}}\n"
    );
    fs::write(repo.join("old.rs"), &base_src).unwrap();
    commit_all(&repo, "base");

    git(&repo, &["checkout", "-b", "feat"]);
    fs::write(
        repo.join("old.rs"),
        format!("fn header() {{}}\n{pad}\nfn bottom_old() -> i32 {{\n    let old_magic = 9;\n    return old_magic;\n}}\n"),
    )
    .unwrap();
    commit_all(&repo, "remove top");

    let thread = make_thread(&repo, "t1", Some("feat"));
    let shell = shell_for(&repo, &thread);
    let snap1 = capture_branch_snapshot(&thread, &shell, "main");
    let digest1 = viewed_version_digest(&snap1.files[0]);

    // Edit `feat` again (`new_version` changes so `!same_file_version`), while `old_version` on
    // `main` has `let old_magic = 9;` twice (top removed hunk + bottom unchanged copy).
    fs::write(
        repo.join("old.rs"),
        format!("fn header_v2() {{}}\n{pad}\nfn bottom_old() -> i32 {{\n    let old_magic = 9;\n    return old_magic;\n}}\n"),
    )
    .unwrap();
    commit_all(&repo, "edit header on feat");
    let snap2 = capture_branch_snapshot(&thread, &shell, "main");

    let mut dup_old_comments = vec![
        comment_with(
            "old-line-dup",
            "old.rs",
            CommentAnchor::Line {
                side: CommentAnchorSide::Old,
                line: 3,
            },
            digest1.clone(),
            "    let old_magic = 9;",
        ),
        comment_with(
            "old-range-dup",
            "old.rs",
            CommentAnchor::Range {
                side: CommentAnchorSide::Old,
                start_line: 3,
                end_line: 4,
            },
            digest1.clone(),
            "-    let old_magic = 9;\n-    return old_magic;",
        ),
    ];
    reattach_comments(&mut dup_old_comments, &snap2);
    assert!(dup_old_comments[0].stale);
    assert!(dup_old_comments[1].stale);
    assert_eq!(dup_old_comments[0].target_digest, digest1);
    assert_eq!(dup_old_comments[1].target_digest, digest1);

    // Now test unique `old_version` (no duplicate in base) after shifting `feat` edits -> reattaches!
    fs::write(
        repo.join("unique_old.rs"),
        "fn keep() {}\nfn gone() -> i32 {\n    let sole_old = 11;\n    return sole_old;\n}\n",
    )
    .unwrap();
    git(&repo, &["checkout", "main"]);
    fs::write(
        repo.join("unique_old.rs"),
        "fn keep() {}\nfn gone() -> i32 {\n    let sole_old = 11;\n    return sole_old;\n}\n",
    )
    .unwrap();
    commit_all(&repo, "base unique_old");

    git(&repo, &["checkout", "-b", "feat-unique"]);
    fs::write(repo.join("unique_old.rs"), "fn keep() {}\n").unwrap();
    commit_all(&repo, "remove sole_old");
    let thread_u = make_thread(&repo, "t2", Some("feat-unique"));
    let shell_u = shell_for(&repo, &thread_u);
    let snap_u1 = capture_branch_snapshot(&thread_u, &shell_u, "main");
    let digest_u1 = viewed_version_digest(
        snap_u1
            .files
            .iter()
            .find(|f| f.path == "unique_old.rs")
            .unwrap(),
    );

    fs::write(repo.join("unique_old.rs"), "fn keep_v2() {}\n").unwrap();
    commit_all(&repo, "edit keep on feat-unique");
    let snap_u2 = capture_branch_snapshot(&thread_u, &shell_u, "main");
    let digest_u2 = viewed_version_digest(
        snap_u2
            .files
            .iter()
            .find(|f| f.path == "unique_old.rs")
            .unwrap(),
    );

    let mut unique_old_comments = vec![comment_with(
        "old-line-unique",
        "unique_old.rs",
        CommentAnchor::Line {
            side: CommentAnchorSide::Old,
            line: 3,
        },
        digest_u1,
        "    let sole_old = 11;",
    )];
    reattach_comments(&mut unique_old_comments, &snap_u2);
    assert!(!unique_old_comments[0].stale);
    assert_eq!(
        unique_old_comments[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::Old,
            line: 3
        }
    );
    assert_eq!(unique_old_comments[0].target_digest, digest_u2);
}

#[test]
fn mixed_sigil_range_and_multiline_line_reattach_and_respect_truncation() {
    let tmp = TempDir::new("mixed-sigil");
    let repo = tmp.0.join("repo");
    init_repo(&repo);

    let pad = padding_lines(20, "pad");
    fs::write(
        repo.join("mix.rs"),
        format!("fn compute() -> i32 {{\n    old_val()\n}}\n{pad}\nfn other() -> i32 {{\n    new_val()\n}}\n"),
    )
    .unwrap();
    commit_all(&repo, "base");

    git(&repo, &["checkout", "-b", "feat"]);
    fs::write(
        repo.join("mix.rs"),
        format!("fn compute() -> i32 {{\n    new_val()\n}}\n{pad}\nfn other() -> i32 {{\n    new_val()\n}}\n"),
    )
    .unwrap();
    commit_all(&repo, "update compute");

    let thread = make_thread(&repo, "t1", Some("feat"));
    let shell = shell_for(&repo, &thread);
    let snap1 = capture_branch_snapshot(&thread, &shell, "main");
    let digest1 = viewed_version_digest(&snap1.files[0]);

    // Shift `compute()` down by 2 lines.
    fs::write(
        repo.join("mix.rs"),
        format!(
            "fn a() {{}}\nfn b() {{}}\nfn compute() -> i32 {{\n    new_val()\n}}\n{pad}\nfn other() -> i32 {{\n    new_val()\n}}\n"
        ),
    )
    .unwrap();
    commit_all(&repo, "shift compute");
    let mut snap2 = capture_branch_snapshot(&thread, &shell, "main");
    let digest2 = viewed_version_digest(&snap2.files[0]);

    let mut comments = vec![
        comment_with(
            "mix-range",
            "mix.rs",
            CommentAnchor::Range {
                side: CommentAnchorSide::New,
                start_line: 1,
                end_line: 3,
            },
            digest1.clone(),
            " fn compute() -> i32 {\n-    old_val()\n+    new_val()\n }",
        ),
        comment_with(
            "mix-single-new-line",
            "mix.rs",
            CommentAnchor::Line {
                side: CommentAnchorSide::New,
                line: 2,
            },
            digest1.clone(),
            "-    old_val()\n+    new_val()",
        ),
    ];
    reattach_comments(&mut comments, &snap2);
    assert!(!comments[0].stale);
    assert_eq!(
        comments[0].anchor,
        CommentAnchor::Range {
            side: CommentAnchorSide::New,
            start_line: 3,
            end_line: 5
        }
    );
    assert_eq!(comments[0].target_digest, digest2);
    // The changed new-side line also occurs in `other()`, outside the visible hunk. The mixed
    // excerpt cannot uniquely identify which occurrence the comment meant.
    assert!(comments[1].stale);
    assert_eq!(
        comments[1].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 2
        }
    );
    assert_eq!(comments[1].target_digest, digest1);

    // If diff_truncated is true, mixed-sigil reattachment lacks complete diff evidence -> keep stale!
    snap2.files[0].diff_truncated = true;
    let mut truncated_comments = vec![comment_with(
        "mix-trunc",
        "mix.rs",
        CommentAnchor::Range {
            side: CommentAnchorSide::New,
            start_line: 1,
            end_line: 3,
        },
        digest1.clone(),
        " fn compute() -> i32 {\n-    old_val()\n+    new_val()\n }",
    )];
    reattach_comments(&mut truncated_comments, &snap2);
    assert!(truncated_comments[0].stale);
    assert_eq!(truncated_comments[0].target_digest, digest1);
}

#[test]
fn unavailable_evidence_and_contradictory_live_worktree_preserve_frozen_context() {
    let tmp = TempDir::new("frozen-vs-live");
    let repo = tmp.0.join("repo");
    init_repo(&repo);

    let pad = padding_lines(20, "pad");
    fs::write(
        repo.join("live.rs"),
        format!("fn top() {{}}\n{pad}\nfn bottom() -> i32 {{\n    let v = 55;\n    v\n}}\n"),
    )
    .unwrap();
    commit_all(&repo, "base");

    git(&repo, &["checkout", "-b", "feat"]);
    fs::write(
        repo.join("live.rs"),
        format!(
            "fn top() {{}}\nfn inserted() -> i32 {{\n    let v = 55;\n    v\n}}\n{pad}\nfn bottom() -> i32 {{\n    let v = 55;\n    v\n}}\n"
        ),
    )
    .unwrap();
    commit_all(&repo, "feat v1");

    let thread = make_thread(&repo, "t1", Some("feat"));
    let shell = shell_for(&repo, &thread);
    let snap_with_dup = capture_branch_snapshot(&thread, &shell, "main");
    let digest_v1 = viewed_version_digest(&snap_with_dup.files[0]);

    // Commit v2 shifts `inserted()` down while keeping committed duplicate at bottom.
    fs::write(
        repo.join("live.rs"),
        format!(
            "fn shift() {{}}\nfn top() {{}}\nfn inserted() -> i32 {{\n    let v = 55;\n    v\n}}\n{pad}\nfn bottom() -> i32 {{\n    let v = 55;\n    v\n}}\n"
        ),
    )
    .unwrap();
    commit_all(&repo, "feat v2");
    let frozen_dup_snap = capture_branch_snapshot(&thread, &shell, "main");

    // Mutate the live worktree on disk to REMOVE the duplicate after `frozen_dup_snap` was captured.
    // Reattaching against `frozen_dup_snap` must NOT read the live worktree on disk!
    fs::write(
        repo.join("live.rs"),
        format!("fn shift() {{}}\nfn top() {{}}\nfn inserted() -> i32 {{\n    let v = 55;\n    v\n}}\n{pad}\n"),
    )
    .unwrap();
    let mut dup_comment = vec![comment_with(
        "c-frozen-dup",
        "live.rs",
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3,
        },
        digest_v1.clone(),
        "    let v = 55;",
    )];
    reattach_comments(&mut dup_comment, &frozen_dup_snap);
    assert!(dup_comment[0].stale);
    assert_eq!(
        dup_comment[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3
        }
    );
    assert_eq!(dup_comment[0].target_digest, digest_v1);

    // Opposite direction: commit unique v3, capture `frozen_unique_snap`, then write a duplicate
    // into the live worktree on disk. Reattachment against `frozen_unique_snap` must succeed!
    fs::write(
        repo.join("live.rs"),
        format!("fn shift() {{}}\nfn top() {{}}\nfn inserted() -> i32 {{\n    let v = 55;\n    v\n}}\n{pad}\n"),
    )
    .unwrap();
    commit_all(&repo, "feat v3 unique");
    let frozen_unique_snap = capture_branch_snapshot(&thread, &shell, "main");
    let digest_v3 = viewed_version_digest(&frozen_unique_snap.files[0]);

    fs::write(
        repo.join("live.rs"),
        format!(
            "fn shift() {{}}\nfn top() {{}}\nfn inserted() -> i32 {{\n    let v = 55;\n    v\n}}\n{pad}\nfn live_dup() -> i32 {{\n    let v = 55;\n    v\n}}\n"
        ),
    )
    .unwrap();
    let mut unique_comment = vec![comment_with(
        "c-frozen-unique",
        "live.rs",
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3,
        },
        digest_v1.clone(),
        "    let v = 55;",
    )];
    reattach_comments(&mut unique_comment, &frozen_unique_snap);
    assert!(!unique_comment[0].stale);
    assert_eq!(
        unique_comment[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 4
        }
    );
    assert_eq!(unique_comment[0].target_digest, digest_v3);

    // Working-tree override with missing content (`None`) or `Oversized`: even if live worktree on
    // disk has unique content, do NOT read live worktree; keep stale and preserve original context!
    let mut wt_omitted_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    wt_omitted_snap
        .working_tree_overrides
        .get_mut("live.rs")
        .unwrap()
        .content = None;
    let mut omitted_comment = vec![comment_with(
        "c-omitted",
        "live.rs",
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3,
        },
        digest_v1.clone(),
        "    let v = 55;",
    )];
    reattach_comments(&mut omitted_comment, &wt_omitted_snap);
    assert!(omitted_comment[0].stale);
    assert_eq!(
        omitted_comment[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3
        }
    );
    assert_eq!(omitted_comment[0].target_digest, digest_v1);
    assert_eq!(omitted_comment[0].excerpt, "    let v = 55;");

    wt_omitted_snap
        .working_tree_overrides
        .get_mut("live.rs")
        .unwrap()
        .content = Some(CapturedContent::Oversized {
        preview_text: Some("preview".into()),
        preview_truncated: true,
    });
    reattach_comments(&mut omitted_comment, &wt_omitted_snap);
    assert!(omitted_comment[0].stale);

    // Committed snapshot whose checkout path is inaccessible and has no inline override keeps stale.
    let mut missing_repo_snap = frozen_unique_snap.clone();
    missing_repo_snap.checkout.checkout_path = tmp.0.join("does-not-exist");
    let mut no_repo_comment = vec![comment_with(
        "c-no-repo",
        "live.rs",
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3,
        },
        digest_v1.clone(),
        "    let v = 55;",
    )];
    reattach_comments(&mut no_repo_comment, &missing_repo_snap);
    assert!(no_repo_comment[0].stale);
    assert_eq!(no_repo_comment[0].target_digest, digest_v1);
    assert_eq!(no_repo_comment[0].excerpt, "    let v = 55;");
}

#[test]
fn unchanged_content_attachments_are_preserved_even_with_duplicates_and_crlf() {
    let tmp = TempDir::new("unchanged-and-crlf");
    let repo = tmp.0.join("repo");
    init_repo(&repo);

    let pad = padding_lines(18, "pad");
    fs::write(
        repo.join("dup.rs"),
        format!("fn base() {{}}\n{pad}\nfn copy() {{\n    let dup = 1;\n    let dup2 = 2;\n}}\n"),
    )
    .unwrap();
    commit_all(&repo, "base");

    git(&repo, &["checkout", "-b", "feat"]);
    fs::write(
        repo.join("dup.rs"),
        format!(
            "fn base() {{}}\nfn added() {{\n    let dup = 1;\n    let dup2 = 2;\n}}\n{pad}\nfn copy() {{\n    let dup = 1;\n    let dup2 = 2;\n}}\n"
        ),
    )
    .unwrap();
    fs::write(repo.join("crlf.txt"), "one\r\ntwo\r\nthree\r\n").unwrap();
    commit_all(&repo, "feat");

    let thread = make_thread(&repo, "t1", Some("feat"));
    let shell = shell_for(&repo, &thread);
    let snap1 = capture_branch_snapshot(&thread, &shell, "main");
    let dup_file = snap1.files.iter().find(|f| f.path == "dup.rs").unwrap();
    let dup_digest = viewed_version_digest(dup_file);
    let crlf_file = snap1.files.iter().find(|f| f.path == "crlf.txt").unwrap();
    let crlf_digest = viewed_version_digest(crlf_file);

    // Comments anchored to `dup.rs` v1 despite pre-existing duplicates in the same file, plus CRLF.
    let mut comments = vec![
        comment_with(
            "unchanged-line",
            "dup.rs",
            CommentAnchor::Line {
                side: CommentAnchorSide::New,
                line: 3,
            },
            dup_digest.clone(),
            "    let dup = 1;",
        ),
        comment_with(
            "unchanged-range",
            "dup.rs",
            CommentAnchor::Range {
                side: CommentAnchorSide::New,
                start_line: 3,
                end_line: 4,
            },
            dup_digest.clone(),
            "+    let dup = 1;\n+    let dup2 = 2;",
        ),
        comment_with(
            "unchanged-file",
            "dup.rs",
            CommentAnchor::File,
            dup_digest.clone(),
            "dup.rs",
        ),
        comment_with(
            "crlf-line",
            "crlf.txt",
            CommentAnchor::Line {
                side: CommentAnchorSide::New,
                line: 2,
            },
            crlf_digest,
            "two",
        ),
    ];

    // Shift `crlf.txt` with `\r\n` endings (unique) while leaving `dup.rs` untouched (same digest).
    fs::write(repo.join("crlf.txt"), "zero\r\none\r\ntwo\r\nthree\r\n").unwrap();
    commit_all(&repo, "shift crlf");
    let snap2 = capture_branch_snapshot(&thread, &shell, "main");
    let crlf_digest2 =
        viewed_version_digest(snap2.files.iter().find(|f| f.path == "crlf.txt").unwrap());

    reattach_comments(&mut comments, &snap2);
    assert!(!comments[0].stale);
    assert_eq!(
        comments[0].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3
        }
    );
    assert!(!comments[1].stale);
    assert_eq!(
        comments[1].anchor,
        CommentAnchor::Range {
            side: CommentAnchorSide::New,
            start_line: 3,
            end_line: 4
        }
    );
    assert!(!comments[2].stale);
    assert_eq!(comments[2].target_digest, dup_digest);
    assert!(!comments[3].stale);
    assert_eq!(
        comments[3].anchor,
        CommentAnchor::Line {
            side: CommentAnchorSide::New,
            line: 3
        }
    );
    assert_eq!(comments[3].target_digest, crlf_digest2);

    let crlf_pad = (1..=20)
        .map(|i| format!("pad_{i}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    fs::write(
        repo.join("crlf.txt"),
        format!("zero\r\none\r\ntwo\r\nthree\r\n{crlf_pad}\r\ntwo\r\n"),
    )
    .unwrap();
    commit_all(&repo, "duplicate crlf");
    let snap3 = capture_branch_snapshot(&thread, &shell, "main");
    reattach_comments(&mut comments[3..], &snap3);
    assert!(comments[3].stale);
    assert_eq!(comments[3].target_digest, crlf_digest2);

    let mut del_snap = snap2.clone();
    let deleted = del_snap
        .files
        .iter_mut()
        .find(|f| f.path == "dup.rs")
        .unwrap();
    deleted.change_kind = FileChangeKind::Deleted;
    deleted.new_version = None;
    reattach_comments(&mut comments[2..3], &del_snap);
    assert!(comments[2].stale);
}
