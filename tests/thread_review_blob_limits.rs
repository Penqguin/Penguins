use penguins::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use penguins::protocol::*;
use penguins::review::hash::git_blob_oid_hex;
use penguins::review::{
    CaptureIntegrity, CollapseHint, FileChangeKind, ReviewError, ReviewScope,
    ReviewSnapshotRequest, SnapshotLimits, capture_review_snapshot,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-review-blob-limits-{label}-{}-{}",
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

fn git_with_stdin(root: &Path, args: &[&str], stdin_bytes: &[u8]) -> String {
    let mut child = Command::new("git")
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin_bytes).unwrap();
    let out = child.wait_with_output().unwrap();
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
            thread_id: "t-blob-limits".into(),
            project_id: "p1".into(),
            title: "Thread blob limits".into(),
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

fn make_12kib_text_with_seed(seed: usize) -> String {
    let header = format!("seed-{seed:06}\n");
    let line = format!("row-{seed:06}-abcdefghijklmnopqrstuvwxyz-0123456789\n");
    let mut out = String::with_capacity(12 * 1024 + 64);
    out.push_str(&header);
    while out.len() + line.len() <= 12 * 1024 {
        out.push_str(&line);
    }
    let rem = 12 * 1024 - out.len();
    if rem > 0 {
        out.push_str(&"x".repeat(rem - 1));
        out.push('\n');
    }
    assert_eq!(out.len(), 12 * 1024);
    out
}

fn make_8kib_blob(index: usize) -> Vec<u8> {
    let prefix = format!("blob-{index:05}\n");
    let mut buf = Vec::with_capacity(8 * 1024);
    buf.extend_from_slice(prefix.as_bytes());
    buf.resize(8 * 1024 - 1, b'a');
    buf.push(b'\n');
    assert_eq!(buf.len(), 8 * 1024);
    buf
}

#[test]
fn committed_20k_distinct_8kib_blobs_max_files_1_bounds_work_and_reports_truncation() {
    let tmp = TempDir::new("20k-blobs");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");

    // Build commit `c_20k` with 20,000 distinct 8 KiB committed blobs via git fast-import,
    // then a clean child commit `m0` with only `init.txt`, so diffing `c_20k..m0` spans all
    // 20,000 distinct committed 8 KiB blobs without creating 20,000 working-tree files on disk.
    let mut stream = Vec::with_capacity(20_000 * 8_300);
    writeln!(stream, "commit refs/heads/bulk-base").unwrap();
    writeln!(stream, "mark :1").unwrap();
    writeln!(stream, "author Test <test@example.com> 1700000000 +0000").unwrap();
    writeln!(stream, "committer Test <test@example.com> 1700000000 +0000").unwrap();
    writeln!(stream, "data 4").unwrap();
    writeln!(stream, "bulk").unwrap();
    for i in 0..20_000 {
        let blob = make_8kib_blob(i);
        writeln!(stream, "M 100644 inline f_{i:05}.txt").unwrap();
        writeln!(stream, "data {}", blob.len()).unwrap();
        stream.extend_from_slice(&blob);
        writeln!(stream).unwrap();
    }
    writeln!(stream, "commit refs/heads/main").unwrap();
    writeln!(stream, "mark :2").unwrap();
    writeln!(stream, "author Test <test@example.com> 1700000001 +0000").unwrap();
    writeln!(stream, "committer Test <test@example.com> 1700000001 +0000").unwrap();
    writeln!(stream, "data 4").unwrap();
    writeln!(stream, "main").unwrap();
    writeln!(stream, "from :1").unwrap();
    writeln!(stream, "deleteall").unwrap();
    writeln!(stream, "M 100644 inline init.txt").unwrap();
    writeln!(stream, "data 5").unwrap();
    stream.extend_from_slice(b"init\n");
    writeln!(stream).unwrap();
    writeln!(stream, "done").unwrap();

    git_with_stdin(&repo, &["fast-import", "--quiet"], &stream);
    git(&repo, &["reset", "--hard", "refs/heads/main"]);
    let bulk_oid = git(&repo, &["rev-parse", "refs/heads/bulk-base"]);

    let thread = make_thread(&repo, Some("main"));
    let shell = single_thread_shell(&repo, &thread);
    let started = Instant::now();
    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Branch {
                base_ref: Some(bulk_oid),
            },
            limits: SnapshotLimits {
                max_files: 1,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let elapsed = started.elapsed();

    assert!(snap.files_truncated);
    assert_eq!(snap.files.len(), 1);
    assert_eq!(snap.files[0].path, "f_00000.txt");
    assert_eq!(snap.files[0].change_kind, FileChangeKind::Deleted);
    assert!(!snap.files[0].diff_truncated);
    assert!(!snap.files[0].hunks.is_empty());
    assert!(snap.integrity.is_incomplete());
    assert!(
        snap.integrity
            .reasons()
            .iter()
            .any(|r| r.contains("max_files"))
    );
    assert!(snap.to_reviewed_baseline().incomplete);
    assert!(
        elapsed.as_secs() < 10,
        "expected bounded work for 20k blobs with max_files=1, took {elapsed:?}"
    );

    // Deterministic proof that blobs past `max_files=1` are never inspected or fetched:
    // build a 20k-entry tree where only `f_00000.txt` has an existing blob object and
    // `f_00001.txt..f_19999.txt` point to non-existent OIDs.
    let real_blob_oid =
        git_with_stdin(&repo, &["hash-object", "-w", "--stdin"], &make_8kib_blob(0));
    let mut mktree_input = Vec::new();
    writeln!(mktree_input, "100644 blob {real_blob_oid}\tf_00000.txt").unwrap();
    for i in 1..20_000usize {
        writeln!(
            mktree_input,
            "100644 blob {:040x}\tf_{i:05}.txt",
            i + 0x10_0000
        )
        .unwrap();
    }
    let missing_tree_oid = git_with_stdin(&repo, &["mktree", "--missing"], &mktree_input);
    let missing_commit_oid = git(&repo, &["commit-tree", &missing_tree_oid, "-m", "missing"]);
    let child_on_missing = git(
        &repo,
        &[
            "commit-tree",
            &git(&repo, &["rev-parse", "HEAD^{tree}"]),
            "-p",
            &missing_commit_oid,
            "-m",
            "on-missing",
        ],
    );
    git(&repo, &["reset", "--hard", &child_on_missing]);

    let bounded = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Branch {
                base_ref: Some(missing_commit_oid.clone()),
            },
            limits: SnapshotLimits {
                max_files: 1,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert!(bounded.files_truncated);
    assert_eq!(bounded.files.len(), 1);
    assert_eq!(bounded.files[0].path, "f_00000.txt");

    // Asking for 2 files touches `f_00001.txt` and fails because its blob does not exist.
    let err = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Branch {
                base_ref: Some(missing_commit_oid),
            },
            limits: SnapshotLimits {
                max_files: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err, ReviewError::GitFailed(_)));
}

#[test]
fn reverse_oid_path_order_12kib_blobs_honors_truncation_and_deterministic_budgets() {
    // Pick two 12 KiB text payloads whose Git blob OID order is opposite their path order:
    // `a.txt` has a lexicographically larger OID than `b.txt`.
    let mut high_text = None;
    let mut low_text = None;
    for seed in 0..256 {
        let candidate = make_12kib_text_with_seed(seed);
        let oid = git_blob_oid_hex(candidate.as_bytes());
        if oid.starts_with('f') && high_text.is_none() {
            high_text = Some((candidate, oid));
        } else if oid.starts_with('0') && low_text.is_none() {
            low_text = Some((candidate, oid));
        }
        if high_text.is_some() && low_text.is_some() {
            break;
        }
    }
    let (a_text, a_oid) = high_text.expect("find high-OID 12 KiB text");
    let (b_text, b_oid) = low_text.expect("find low-OID 12 KiB text");
    assert!(a_oid > b_oid, "expected OID(a.txt) > OID(b.txt)");

    let tmp = TempDir::new("reverse-oid-path");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("init.txt"), "init\n").unwrap();
    commit_all(&repo, "m0");

    git(&repo, &["checkout", "-b", "feat/order"]);
    fs::write(repo.join("a.txt"), &a_text).unwrap();
    fs::write(repo.join("b.txt"), &b_text).unwrap();
    commit_all(&repo, "add a and b");

    let thread = make_thread(&repo, Some("feat/order"));
    let shell = single_thread_shell(&repo, &thread);
    let limits = SnapshotLimits {
        max_total_inline_bytes: 12 * 1024,
        max_preview_bytes: 8 * 1024,
        ..Default::default()
    };

    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            limits: limits.clone(),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(snap.integrity, CaptureIntegrity::Complete);
    assert_eq!(snap.files.len(), 2);

    // `a.txt` is first in path order, so it gets the 12 KiB inline budget and full hunks.
    let first = &snap.files[0];
    assert_eq!(first.path, "a.txt");
    assert!(!first.diff_truncated);
    assert_eq!(first.collapse_hint, CollapseHint::None);
    assert!(!first.hunks.is_empty());
    let expected_lines = a_text.lines().count();
    assert_eq!(first.stats.added_lines, expected_lines);
    assert!(!first.new_version.as_ref().unwrap().sha256.is_empty());

    // `b.txt` exceeds the remaining inline budget (0) and was read as a truncated 8 KiB preview.
    // It must NEVER be labeled complete Text or produce partial hunks.
    let second = &snap.files[1];
    assert_eq!(second.path, "b.txt");
    assert!(second.diff_truncated);
    assert_eq!(second.collapse_hint, CollapseHint::Oversized);
    assert!(second.hunks.is_empty());
    assert_eq!(second.stats.added_lines, 0);
    assert!(
        second
            .preview_note
            .as_deref()
            .is_some_and(|n| n.contains("bounded preview retained"))
    );

    // Swapping the blobs (now OID order matches path order) produces the exact same path-order allocation.
    fs::write(repo.join("a.txt"), &b_text).unwrap();
    fs::write(repo.join("b.txt"), &a_text).unwrap();
    commit_all(&repo, "swap a and b");
    let snap_same_order = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            limits,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(snap_same_order.files[0].path, "a.txt");
    assert!(!snap_same_order.files[0].diff_truncated);
    assert!(!snap_same_order.files[0].hunks.is_empty());
    assert_eq!(snap_same_order.files[1].path, "b.txt");
    assert!(snap_same_order.files[1].diff_truncated);
    assert!(snap_same_order.files[1].hunks.is_empty());
}

#[test]
fn binary_blob_before_text_blob_preserves_inline_budget_and_bounds_previews() {
    let tmp = TempDir::new("binary-and-preview");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("init.txt"), "init\n").unwrap();
    commit_all(&repo, "m0");

    git(&repo, &["checkout", "-b", "feat/bin-text"]);
    let mut bin_bytes = vec![0x42u8; 12 * 1024];
    bin_bytes[16] = 0;
    fs::write(repo.join("a.bin"), &bin_bytes).unwrap();
    let text_body = make_12kib_text_with_seed(7);
    fs::write(repo.join("b.txt"), &text_body).unwrap();
    commit_all(&repo, "add bin and text");

    let thread = make_thread(&repo, Some("feat/bin-text"));
    let shell = single_thread_shell(&repo, &thread);
    let snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            limits: SnapshotLimits {
                max_total_inline_bytes: 12 * 1024,
                max_preview_bytes: 8 * 1024,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(snap.files.len(), 2);
    assert_eq!(snap.files[0].path, "a.bin");
    assert_eq!(snap.files[0].collapse_hint, CollapseHint::Binary);
    assert!(snap.files[0].new_version.as_ref().unwrap().is_binary);
    assert!(snap.files[0].hunks.is_empty());

    // Because `a.bin` is binary, it must not consume the 12 KiB text inline budget needed by `b.txt`.
    assert_eq!(snap.files[1].path, "b.txt");
    assert!(!snap.files[1].diff_truncated);
    assert_eq!(snap.files[1].collapse_hint, CollapseHint::None);
    assert!(!snap.files[1].hunks.is_empty());

    // Aggregate preview cap across many committed oversized files.
    let tmp_agg = TempDir::new("agg-committed-previews");
    let repo_agg = tmp_agg.0.join("repo");
    init_repo(&repo_agg, "main");
    fs::write(repo_agg.join("init.txt"), "init\n").unwrap();
    commit_all(&repo_agg, "m0");

    git(&repo_agg, &["checkout", "-b", "feat/agg"]);
    for i in 0..12 {
        fs::write(repo_agg.join(format!("big_{i:02}.txt")), "Z".repeat(512)).unwrap();
    }
    commit_all(&repo_agg, "add 12 big files");

    let t_agg = make_thread(&repo_agg, Some("feat/agg"));
    let s_agg = single_thread_shell(&repo_agg, &t_agg);
    let agg_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &t_agg,
        &s_agg,
        &ReviewSnapshotRequest {
            limits: SnapshotLimits {
                max_file_content_bytes: 100,
                max_preview_bytes: 64,
                max_total_inline_bytes: 256,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(agg_snap.files.len(), 12);
    assert!(agg_snap.files.iter().all(|f| {
        f.diff_truncated && f.hunks.is_empty() && f.collapse_hint == CollapseHint::Oversized
    }));
    let retained_count = agg_snap
        .files
        .iter()
        .filter(|f| {
            f.preview_note
                .as_deref()
                .is_some_and(|n| n.contains("bounded preview retained"))
        })
        .count();
    let omitted_count = agg_snap
        .files
        .iter()
        .filter(|f| {
            f.preview_note
                .as_deref()
                .is_some_and(|n| n.contains("diff omitted"))
        })
        .count();
    assert!(retained_count <= 4, "retained_count={retained_count}");
    assert!(omitted_count >= 8, "omitted_count={omitted_count}");
}

#[test]
fn rename_pairing_precedes_max_files_and_preserves_commit_equivalence() {
    let tmp = TempDir::new("renames-and-equiv");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    let movable_body = make_12kib_text_with_seed(11);
    fs::write(repo.join("a_move_me.txt"), &movable_body).unwrap();
    fs::write(repo.join("b_modify.txt"), "before\n").unwrap();
    fs::write(repo.join("empty_del.txt"), "").unwrap();
    commit_all(&repo, "m0");

    git(&repo, &["checkout", "-b", "feat/rename"]);
    fs::remove_file(repo.join("a_move_me.txt")).unwrap();
    fs::write(repo.join("c_moved.txt"), &movable_body).unwrap();
    fs::write(repo.join("b_modify.txt"), "after\n").unwrap();
    fs::write(repo.join("d_extra.txt"), "extra\n").unwrap();
    commit_all(&repo, "rename and edit");

    let thread = make_thread(&repo, Some("feat/rename"));
    let shell = single_thread_shell(&repo, &thread);
    // With max_files=2 after pairing (`a_move_me.txt` consumed into `c_moved.txt`),
    // the retained changes are `b_modify.txt` (Modified) and `c_moved.txt` (Renamed).
    let snap_limited = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            limits: SnapshotLimits {
                max_files: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert!(snap_limited.files_truncated);
    assert_eq!(snap_limited.files.len(), 2);
    assert_eq!(snap_limited.files[0].path, "b_modify.txt");
    assert_eq!(snap_limited.files[0].change_kind, FileChangeKind::Modified);
    assert_eq!(snap_limited.files[1].path, "c_moved.txt");
    assert_eq!(snap_limited.files[1].change_kind, FileChangeKind::Renamed);
    assert_eq!(
        snap_limited.files[1].old_path.as_deref(),
        Some("a_move_me.txt")
    );

    // 0-byte deleted + 0-byte added must NOT pair as a rename.
    fs::remove_file(repo.join("empty_del.txt")).unwrap();
    fs::write(repo.join("empty_add.txt"), "").unwrap();
    // Uncommitted working-tree edits captured before commit, then committed verbatim -> 0 diff.
    fs::write(repo.join("wt_new.txt"), "equiv\n").unwrap();
    let pre_commit_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert!(!pre_commit_snap.files_truncated);
    assert!(
        pre_commit_snap
            .files
            .iter()
            .any(|f| f.path == "empty_del.txt" && f.change_kind == FileChangeKind::Deleted)
    );
    assert!(
        pre_commit_snap
            .files
            .iter()
            .any(|f| f.path == "empty_add.txt" && f.change_kind == FileChangeKind::Added)
    );

    let baseline = pre_commit_snap.to_reviewed_baseline();
    commit_all(&repo, "commit reviewed working tree");

    let post_commit_snap = capture_review_snapshot(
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
    assert!(post_commit_snap.files.is_empty());
    assert_eq!(post_commit_snap.integrity, CaptureIntegrity::Complete);
}
