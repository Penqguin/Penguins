use penguins::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use penguins::protocol::*;
use penguins::review::git_ro::ReadOnlyGitContext;
use penguins::review::{
    CaptureIntegrity, CapturedContent, CollapseHint, FileChangeKind, ReviewError, ReviewScope,
    ReviewSnapshotRequest, SnapshotLimits, capture_review_snapshot,
    capture_review_snapshot_with_hook,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-review-limits-{label}-{}-{}",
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

fn init_repo(dir: &Path, initial_branch: &str) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", initial_branch]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
}

fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn make_thread(project_root: &Path, branch: Option<&str>) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: "t-limits".into(),
            project_id: "p1".into(),
            title: "Thread limits".into(),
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

fn single_thread_shell(root: &Path, thread: &ThreadSnapshotData) -> ShellSnapshot {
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

#[test]
fn server_hard_ceilings_clamp_extreme_request_limits_and_oversized_content() {
    let extreme = SnapshotLimits {
        max_file_content_bytes: usize::MAX,
        max_preview_bytes: usize::MAX,
        max_total_inline_bytes: usize::MAX,
        max_diff_lines_per_file: usize::MAX,
        max_files: usize::MAX,
        git_timeout_ms: u64::MAX,
    };
    let clamped = extreme.clamped();
    assert_eq!(
        clamped.max_file_content_bytes,
        SnapshotLimits::HARD_MAX_FILE_CONTENT_BYTES
    );
    assert_eq!(
        clamped.max_preview_bytes,
        SnapshotLimits::HARD_MAX_PREVIEW_BYTES
    );
    assert_eq!(
        clamped.max_total_inline_bytes,
        SnapshotLimits::HARD_MAX_TOTAL_INLINE_BYTES
    );
    assert_eq!(
        clamped.max_diff_lines_per_file,
        SnapshotLimits::HARD_MAX_DIFF_LINES_PER_FILE
    );
    assert_eq!(clamped.max_files, SnapshotLimits::HARD_MAX_FILES);
    assert_eq!(
        clamped.git_timeout_ms,
        SnapshotLimits::HARD_MAX_GIT_TIMEOUT_MS
    );

    let tmp = TempDir::new("hard-ceiling");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("base.txt"), "ok\n").unwrap();
    commit_all(&repo, "m0");

    // Larger than HARD_MAX_FILE_CONTENT_BYTES (2 MiB).
    let oversized_len = SnapshotLimits::HARD_MAX_FILE_CONTENT_BYTES + 16_384;
    fs::write(repo.join("huge.txt"), "x".repeat(oversized_len)).unwrap();

    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);
    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            limits: extreme,
            ..Default::default()
        },
    )
    .unwrap();

    let huge_change = snap.files.iter().find(|f| f.path == "huge.txt").unwrap();
    assert!(huge_change.diff_truncated);
    assert_eq!(huge_change.collapse_hint, CollapseHint::Oversized);
    assert!(huge_change.hunks.is_empty());

    let ov = snap.working_tree_overrides.get("huge.txt").unwrap();
    match ov.content.as_ref().unwrap() {
        CapturedContent::Oversized {
            preview_text: Some(p),
            preview_truncated: true,
        } => assert!(p.len() <= SnapshotLimits::HARD_MAX_PREVIEW_BYTES),
        other => panic!("expected bounded Oversized preview, got {other:?}"),
    }
}

#[test]
fn truncated_snapshots_mark_reviewed_baseline_incomplete_and_refuse_since_review() {
    let tmp = TempDir::new("truncated-baseline");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("init.txt"), "init\n").unwrap();
    commit_all(&repo, "m0");

    for i in 0..5 {
        fs::write(repo.join(format!("u_{i}.txt")), format!("content-{i}\n")).unwrap();
    }

    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);

    let mut snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            limits: SnapshotLimits {
                max_files: 3,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert!(snap.files_truncated);
    assert!(snap.files.len() <= 3);
    assert!(snap.working_tree_overrides.len() <= 3);
    assert!(snap.integrity.is_incomplete());

    let baseline = snap.to_reviewed_baseline();
    assert!(baseline.incomplete);

    // Even if integrity were Complete, files_truncated alone must mark baseline incomplete.
    snap.integrity = CaptureIntegrity::Complete;
    assert!(snap.to_reviewed_baseline().incomplete);

    let err = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::SinceReview,
            previous_reviewed: Some(baseline),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("incomplete") || err.to_string().contains("truncated"));
}

#[test]
fn aggregate_preview_and_diff_budgets_bound_capture_across_many_files() {
    // 1. Aggregate preview budget across oversized + binary files.
    let tmp = TempDir::new("agg-budgets");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("init.txt"), "init\n").unwrap();
    commit_all(&repo, "m0");

    for i in 0..10 {
        fs::write(repo.join(format!("big_{i:02}.txt")), "Z".repeat(300)).unwrap();
    }
    for i in 0..4 {
        let mut bytes = vec![0u8; 300];
        bytes[10] = (i + 1) as u8;
        fs::write(repo.join(format!("bin_{i:02}.dat")), bytes).unwrap();
    }

    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);

    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            limits: SnapshotLimits {
                max_file_content_bytes: 50,
                max_preview_bytes: 64,
                max_total_inline_bytes: 256,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(snap.files.len(), 14);
    let total_preview_bytes: usize = snap
        .working_tree_overrides
        .values()
        .filter_map(|e| e.content.as_ref())
        .map(|c| match c {
            CapturedContent::Oversized {
                preview_text: Some(t),
                ..
            } => t.len(),
            CapturedContent::Binary { preview_hex } => preview_hex.len(),
            CapturedContent::Text { text } => text.len(),
            _ => 0,
        })
        .sum();
    assert!(
        total_preview_bytes <= 256,
        "expected total retained previews ({total_preview_bytes}) <= 256"
    );
    assert!(snap.working_tree_overrides.values().any(|e| matches!(
        e.content,
        Some(CapturedContent::Oversized {
            preview_text: None,
            preview_truncated: true
        })
    )));

    // 2. Aggregate diff line budget across 30 files * 2000 lines (= 60,000 > 50,000 ceiling).
    let tmp_diff = TempDir::new("agg-diff-budget");
    let repo_diff = tmp_diff.0.join("repo");
    init_repo(&repo_diff, "main");
    fs::write(repo_diff.join("init.txt"), "init\n").unwrap();
    commit_all(&repo_diff, "m0");

    let body_2k: String = (0..2000).map(|n| format!("L{n:04}\n")).collect();
    for i in 0..30 {
        fs::write(repo_diff.join(format!("f_{i:02}.txt")), &body_2k).unwrap();
    }
    let thread_diff = make_thread(&repo_diff, Some("main"));
    let shell_diff = single_thread_shell(&repo_diff, &thread_diff);
    let diff_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread_diff,
        &shell_diff,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();

    assert_eq!(diff_snap.files.len(), 30);
    let total_hunk_lines: usize = diff_snap
        .files
        .iter()
        .flat_map(|f| &f.hunks)
        .map(|h| h.lines.len())
        .sum();
    assert!(
        total_hunk_lines <= SnapshotLimits::HARD_MAX_TOTAL_DIFF_LINES,
        "expected total hunk lines ({total_hunk_lines}) <= {}",
        SnapshotLimits::HARD_MAX_TOTAL_DIFF_LINES
    );
    assert!(diff_snap.files.iter().any(|f| {
        f.diff_truncated
            && f.hunks.is_empty()
            && f.preview_note
                .as_deref()
                .is_some_and(|n| n.contains("aggregate diff budget"))
    }));
}

#[test]
fn oversized_and_binary_commit_cleanly_while_unhashable_file_flags_incomplete() {
    let tmp = TempDir::new("oversized-and-unavailable");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("init.txt"), "init\n").unwrap();
    commit_all(&repo, "m0");

    // 600 KiB text and 600 KiB binary (> default 512 KiB max_file_content_bytes, <= 32 MiB hash cap).
    fs::write(repo.join("big.txt"), "a".repeat(600 * 1024)).unwrap();
    let mut bin = vec![0x55u8; 600 * 1024];
    bin[128] = 0;
    fs::write(repo.join("big.bin"), bin).unwrap();

    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);
    let s1 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert_eq!(s1.integrity, CaptureIntegrity::Complete);
    let baseline = s1.to_reviewed_baseline();
    assert!(!baseline.incomplete);

    // Committing unchanged oversized + binary produces an empty diff.
    commit_all(&repo, "commit oversized and binary");
    let s2 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            previous_reviewed: Some(baseline),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s2.files.is_empty());
    assert_eq!(s2.integrity, CaptureIntegrity::Complete);

    // Sparse file > 32 MiB cannot be safely hashed -> must explicitly flag comparison incomplete.
    let huge_file = fs::File::create(repo.join("sparse_huge.bin")).unwrap();
    huge_file.set_len(33 * 1024 * 1024).unwrap();
    drop(huge_file);

    let s3 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert!(s3.integrity.is_incomplete());
    assert!(
        s3.integrity
            .reasons()
            .iter()
            .any(|r| r.contains("sparse_huge.bin") && r.contains("hashable"))
    );
    assert!(s3.to_reviewed_baseline().incomplete);
}

#[test]
fn submodule_verifies_actual_checked_out_head_instead_of_index() {
    let tmp = TempDir::new("submodule");
    let sub_origin = tmp.0.join("sub-origin");
    init_repo(&sub_origin, "main");
    fs::write(sub_origin.join("lib.txt"), "v1\n").unwrap();
    let c1 = commit_all(&sub_origin, "sub c1");
    fs::write(sub_origin.join("lib.txt"), "v2\n").unwrap();
    let c2 = commit_all(&sub_origin, "sub c2");

    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("README.md"), "root\n").unwrap();
    commit_all(&repo, "m0");

    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_origin.to_str().unwrap(),
            "sub",
        ],
    );
    git(&repo.join("sub"), &["checkout", &c1]);
    commit_all(&repo, "add submodule at c1");

    // Checkout c2 inside submodule WITHOUT staging `sub` in superproject (index remains c1).
    git(&repo.join("sub"), &["checkout", &c2]);

    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);
    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();

    assert_eq!(snap.integrity, CaptureIntegrity::Complete);
    let sub_change = snap.files.iter().find(|f| f.path == "sub").unwrap();
    assert_eq!(sub_change.change_kind, FileChangeKind::Modified);
    assert_eq!(sub_change.old_version.as_ref().unwrap().git_blob_oid, c1);
    assert_eq!(sub_change.new_version.as_ref().unwrap().git_blob_oid, c2);

    // Concurrent submodule HEAD switch during capture must be flagged incomplete.
    let c1_clone = c1.clone();
    let concurrent = capture_review_snapshot_with_hook(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
        move |checkout| {
            git(&checkout.join("sub"), &["checkout", &c1_clone]);
        },
    )
    .unwrap();
    assert!(concurrent.integrity.is_incomplete());
    assert!(
        concurrent
            .integrity
            .reasons()
            .iter()
            .any(|r| r.contains("Submodule `sub`"))
    );
}

#[cfg(unix)]
#[test]
fn intermediate_symlink_escapes_are_refused_including_concurrent_swap() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("symlink-escape");
    let outside = tmp.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "TOP_SECRET\n").unwrap();

    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::create_dir_all(repo.join("dir")).unwrap();
    fs::write(repo.join("dir/secret.txt"), "inside-v1\n").unwrap();
    commit_all(&repo, "m0");
    fs::write(repo.join("dir/secret.txt"), "inside-v2\n").unwrap();

    // Direct escape via symlinked intermediate directory must fail closed.
    symlink(&outside, repo.join("escape")).unwrap();
    let ctx = ReadOnlyGitContext::open(&repo, &SnapshotLimits::default()).unwrap();
    let mut inline = 1024;
    let direct_err = ctx
        .read_working_file(
            "escape/secret.txt",
            None,
            &SnapshotLimits::default(),
            &mut inline,
        )
        .unwrap_err();
    assert!(matches!(direct_err, ReviewError::CheckoutUnavailable(_)));
    assert!(direct_err.to_string().contains("symlink"));

    // Concurrent replacement of `dir` with symlink to `outside` during capture must fail closed.
    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);
    let err = capture_review_snapshot_with_hook(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
        move |checkout| {
            fs::remove_dir_all(checkout.join("dir")).unwrap();
            symlink(&outside, checkout.join("dir")).unwrap();
        },
    )
    .unwrap_err();
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));
    assert!(err.to_string().contains("symlink"));
}

#[test]
fn non_utf8_paths_in_git_trees_and_status_are_explicitly_rejected() {
    let tmp = TempDir::new("non-utf8");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("ok.txt"), "ok\n").unwrap();
    commit_all(&repo, "m0");

    // Inject a raw non-UTF-8 path directly into a Git tree + HEAD commit without touching APFS.
    let mut hash_cmd = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    hash_cmd
        .stdin
        .take()
        .unwrap()
        .write_all(b"non-utf8-content\n")
        .unwrap();
    let hash_out = hash_cmd.wait_with_output().unwrap();
    assert!(hash_out.status.success());
    let blob_oid = String::from_utf8(hash_out.stdout)
        .unwrap()
        .trim()
        .to_owned();

    let mut tree_entry = format!("100644 blob {blob_oid}\t").into_bytes();
    tree_entry.extend_from_slice(b"bad-\xff-name.txt\0");
    let mut mktree = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["mktree", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    mktree.stdin.take().unwrap().write_all(&tree_entry).unwrap();
    let mktree_out = mktree.wait_with_output().unwrap();
    assert!(mktree_out.status.success());
    let tree_oid = String::from_utf8(mktree_out.stdout)
        .unwrap()
        .trim()
        .to_owned();

    let parent_oid = git(&repo, &["rev-parse", "HEAD"]);
    let bad_commit = git(
        &repo,
        &[
            "commit-tree",
            &tree_oid,
            "-p",
            &parent_oid,
            "-m",
            "non-utf8",
        ],
    );
    git(&repo, &["update-ref", "refs/heads/main", &bad_commit]);

    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);
    let err = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap_err();
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));
    assert!(err.to_string().contains("non-UTF-8"));
}

#[cfg(unix)]
#[test]
fn untracked_regular_file_chmod_exec_during_capture_flags_incomplete() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("untracked-chmod-exec");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("init.txt"), "init\n").unwrap();
    commit_all(&repo, "m0");

    let script = repo.join("script.sh");
    fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();

    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);
    let snap = capture_review_snapshot_with_hook(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
        move |checkout| {
            let target = checkout.join("script.sh");
            let mut perms = fs::metadata(&target).unwrap().permissions();
            perms.set_mode(perms.mode() | 0o111);
            fs::set_permissions(&target, perms).unwrap();
        },
    )
    .unwrap();

    assert!(snap.integrity.is_incomplete());
    assert!(
        snap.integrity
            .reasons()
            .iter()
            .any(|r| r.contains("script.sh"))
    );
    assert!(snap.to_reviewed_baseline().incomplete);
}

#[cfg(unix)]
#[test]
fn submodule_concurrent_replacement_during_verification_fails_closed() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("submodule-race");
    let sub_origin = tmp.0.join("sub-origin");
    init_repo(&sub_origin, "main");
    fs::write(sub_origin.join("lib.txt"), "v1\n").unwrap();
    let sub_c1 = commit_all(&sub_origin, "sub c1");

    let outside = tmp.0.join("outside");
    init_repo(&outside, "main");
    fs::write(outside.join("evil.txt"), "evil\n").unwrap();
    let _outside_oid = commit_all(&outside, "outside c1");

    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("README.md"), "root\n").unwrap();
    commit_all(&repo, "m0");
    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_origin.to_str().unwrap(),
            "sub",
        ],
    );
    git(&repo.join("sub"), &["checkout", &sub_c1]);
    commit_all(&repo, "add sub");

    let ctx = ReadOnlyGitContext::open(&repo, &SnapshotLimits::default()).unwrap();
    let backup = tmp.0.join("sub-backup");

    // 1. Swapping submodule with a symlink right before git runs (after inspection) fails closed.
    let outside_1 = outside.clone();
    let backup_1 = backup.clone();
    let err_cmd_symlink = ctx
        .verify_submodule_head_with_hooks(
            "sub",
            |_| {},
            move |checkout| {
                fs::rename(checkout.join("sub"), &backup_1).unwrap();
                symlink(&outside_1, checkout.join("sub")).unwrap();
            },
        )
        .unwrap_err();
    assert!(matches!(
        err_cmd_symlink,
        ReviewError::CheckoutUnavailable(_)
    ));
    assert!(err_cmd_symlink.to_string().contains("symlink"));
    fs::remove_file(repo.join("sub")).unwrap();
    fs::rename(&backup, repo.join("sub")).unwrap();

    // 2. Swapping submodule with a symlink before inspection fails closed.
    let outside_2 = outside.clone();
    let backup_2 = backup.clone();
    let err_inspect_symlink = ctx
        .verify_submodule_head_with_hooks(
            "sub",
            move |checkout| {
                fs::rename(checkout.join("sub"), &backup_2).unwrap();
                symlink(&outside_2, checkout.join("sub")).unwrap();
            },
            |_| {},
        )
        .unwrap_err();
    assert!(matches!(
        err_inspect_symlink,
        ReviewError::CheckoutUnavailable(_)
    ));
    assert!(err_inspect_symlink.to_string().contains("symlink"));
    fs::remove_file(repo.join("sub")).unwrap();
    fs::rename(&backup, repo.join("sub")).unwrap();

    // 3. Replacing submodule with another real git repo directory before git runs fails closed.
    let backup_3 = backup.clone();
    let err_dir_swap = ctx
        .verify_submodule_head_with_hooks(
            "sub",
            |_| {},
            move |checkout| {
                let sub_path = checkout.join("sub");
                fs::rename(&sub_path, &backup_3).unwrap();
                init_repo(&sub_path, "main");
                fs::write(sub_path.join("evil.txt"), "evil\n").unwrap();
                commit_all(&sub_path, "evil");
            },
        )
        .unwrap_err();
    assert!(matches!(err_dir_swap, ReviewError::CheckoutUnavailable(_)));
    assert!(err_dir_swap.to_string().contains("replaced concurrently"));
    fs::remove_dir_all(repo.join("sub")).unwrap();
    fs::rename(&backup, repo.join("sub")).unwrap();

    // 4. Full snapshot capture fails closed if submodule is swapped with a symlink mid-capture.
    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);
    let outside_4 = outside.clone();
    let snap_err = capture_review_snapshot_with_hook(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
        move |checkout| {
            fs::remove_dir_all(checkout.join("sub")).unwrap();
            symlink(&outside_4, checkout.join("sub")).unwrap();
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            snap_err,
            ReviewError::CheckoutUnavailable(_) | ReviewError::GitFailed(_)
        ),
        "expected CheckoutUnavailable or GitFailed, got {snap_err:?}"
    );
    let err_msg = snap_err.to_string();
    assert!(
        err_msg.contains("symlink") || err_msg.contains("symbolic link"),
        "unexpected error message: {err_msg}"
    );
}
