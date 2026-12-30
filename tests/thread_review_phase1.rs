use penguins::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use penguins::protocol::*;
use penguins::review::baseline::prefs;
use penguins::review::{
    BaselineSource, FileChangeKind, ReviewError, ReviewScope, ReviewSnapshotRequest,
    TurnAttributionState, capture_review_snapshot, capture_review_snapshot_with_hook,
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
            "penguins-review-p1-{label}-{}-{}",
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

fn collect_git_tree_state(git_dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(cur).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(base, &path, out);
            } else {
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(git_dir, git_dir, &mut map);
    map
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

fn single_thread_shell(
    project_id: &str,
    root: &Path,
    thread: &ThreadSnapshotData,
) -> ShellSnapshot {
    ShellSnapshot {
        projects: vec![ProjectRecord {
            id: project_id.into(),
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
fn main_with_no_upstream_falls_back_to_full_review_uncommitted_and_leaves_git_untouched() {
    let tmp = TempDir::new("main-no-upstream");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join(".gitignore"), "ignored.log\n").unwrap();
    fs::write(repo.join("tracked.txt"), "line1\nline2\n").unwrap();
    fs::write(repo.join("removed.txt"), "bye\n").unwrap();
    commit_all(&repo, "initial");

    // Make tracked edit, deletion, eligible untracked file, and gitignored file.
    fs::write(repo.join("tracked.txt"), "line1\nline2-edited\n").unwrap();
    fs::remove_file(repo.join("removed.txt")).unwrap();
    fs::write(repo.join("new_note.md"), "hello\nworld\n").unwrap();
    fs::write(repo.join("ignored.log"), "secret ignored\n").unwrap();

    let git_before = collect_git_tree_state(&repo.join(".git"));
    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = single_thread_shell("p1", &repo, &thread);

    let auto_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();

    assert_eq!(
        auto_snap.comparison.baseline_source,
        BaselineSource::UncommittedFallback
    );
    assert!(auto_snap.comparison.is_automatic_fallback);
    assert!(auto_snap.comparison.is_full_review_eligible);
    assert_eq!(auto_snap.comparison.skipped_baselines.len(), 3);
    assert!(!auto_snap.integrity.is_incomplete());

    let paths: Vec<_> = auto_snap.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["new_note.md", "removed.txt", "tracked.txt"]);
    assert!(!paths.contains(&"ignored.log"));
    assert!(auto_snap.files[0].untracked);
    assert_eq!(auto_snap.files[0].change_kind, FileChangeKind::Added);
    assert_eq!(auto_snap.files[1].change_kind, FileChangeKind::Deleted);
    assert_eq!(auto_snap.files[2].change_kind, FileChangeKind::Modified);

    // Explicit Uncommitted scope is NOT an automatic fallback and cannot advance Thread-wide baseline.
    let explicit_uncommitted = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Uncommitted,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        explicit_uncommitted.comparison.baseline_source,
        BaselineSource::HeadUncommitted
    );
    assert!(!explicit_uncommitted.comparison.is_automatic_fallback);
    assert!(!explicit_uncommitted.comparison.is_full_review_eligible);

    // Verify Git repository internal files (.git/index, objects, refs, HEAD) are completely untouched.
    let git_after = collect_git_tree_state(&repo.join(".git"));
    assert_eq!(git_before, git_after);
}

#[test]
fn configured_base_and_divergent_feature_branch_include_uncommitted_edits() {
    let tmp = TempDir::new("branch-base");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("shared.txt"), "base\n").unwrap();
    let m0 = commit_all(&repo, "m0");

    // Diverge feature branch and also advance main.
    git(&repo, &["checkout", "-b", "feat/review"]);
    fs::write(repo.join("feat.rs"), "fn feat() {}\n").unwrap();
    commit_all(&repo, "feat commit");

    git(&repo, &["checkout", "main"]);
    fs::write(repo.join("main_only.txt"), "upstream work\n").unwrap();
    commit_all(&repo, "m1");

    git(&repo, &["checkout", "feat/review"]);
    fs::write(repo.join("feat.rs"), "fn feat() { println!(\"hi\"); }\n").unwrap();
    fs::write(repo.join("untracked_feat.txt"), "uncommitted\n").unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("feat/review"));
    let shell = single_thread_shell("p1", &repo, &thread);

    // Auto picks BranchDivergence against main (merge-base m0), ignoring m1's main_only.txt.
    let div_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert_eq!(
        div_snap.comparison.baseline_source,
        BaselineSource::BranchDivergence
    );
    assert_eq!(
        div_snap.comparison.base_commit_oid.as_deref(),
        Some(m0.as_str())
    );
    let div_paths: Vec<_> = div_snap.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(div_paths, vec!["feat.rs", "untracked_feat.txt"]);

    // Configured / remembered base takes precedence over BranchDivergence.
    let cfg_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            remembered_base: Some(m0.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        cfg_snap.comparison.baseline_source,
        BaselineSource::ConfiguredBase
    );
    assert_eq!(
        cfg_snap.comparison.base_commit_oid.as_deref(),
        Some(m0.as_str())
    );
    assert_eq!(
        cfg_snap
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        vec!["feat.rs", "untracked_feat.txt"]
    );
}

#[test]
fn rebase_updates_branch_divergence_and_skips_rewritten_reviewed_snapshot() {
    let tmp = TempDir::new("rebase");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("base.txt"), "v1\n").unwrap();
    commit_all(&repo, "m0");

    git(&repo, &["checkout", "-b", "feat/rb"]);
    fs::write(repo.join("feature.txt"), "f1\n").unwrap();
    commit_all(&repo, "f1");

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("feat/rb"));
    let shell = single_thread_shell("p1", &repo, &thread);
    let pre_rebase = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let baseline = pre_rebase.to_reviewed_baseline();

    // Advance main and rebase feat/rb onto new main.
    git(&repo, &["checkout", "main"]);
    fs::write(repo.join("upstream.txt"), "from main\n").unwrap();
    let m1 = commit_all(&repo, "m1");
    git(&repo, &["checkout", "feat/rb"]);
    git(&repo, &["rebase", "main"]);

    let post_rebase = capture_review_snapshot(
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

    // Previous Reviewed snapshot is explained as skipped (no longer an ancestor after rebase),
    // and Auto falls back to BranchDivergence anchored at m1 so main's upstream.txt isn't shown.
    assert_eq!(
        post_rebase.comparison.baseline_source,
        BaselineSource::BranchDivergence
    );
    assert_eq!(
        post_rebase.comparison.base_commit_oid.as_deref(),
        Some(m1.as_str())
    );
    assert!(post_rebase.comparison.skipped_baselines.iter().any(|s| {
        s.source == BaselineSource::ReviewedSnapshot && s.reason.contains("ancestor")
    }));
    assert_eq!(
        post_rebase
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        vec!["feature.txt"]
    );
}

#[test]
fn committing_reviewed_untracked_and_staged_files_produces_empty_diff_then_only_later_delta() {
    let tmp = TempDir::new("commit-reviewed");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("existing.txt"), "one\ntwo\n").unwrap();
    commit_all(&repo, "m0");

    // Stage one new file, edit existing, leave another new file untracked.
    fs::write(repo.join("staged_new.rs"), "pub fn staged() {}\n").unwrap();
    git(&repo, &["add", "staged_new.rs"]);
    fs::write(repo.join("existing.txt"), "one\ntwo-reviewed\n").unwrap();
    fs::write(
        repo.join("untracked_new.rs"),
        "pub fn a() {}\npub fn b() {}\n",
    )
    .unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = single_thread_shell("p1", &repo, &thread);
    let s1 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert_eq!(s1.files.len(), 3);
    let reviewed_b1 = s1.to_reviewed_baseline();

    // Commit the exact reviewed contents (staging + committing previously untracked & staged files).
    commit_all(&repo, "commit reviewed work");

    let s2 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            previous_reviewed: Some(reviewed_b1.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        s2.comparison.baseline_source,
        BaselineSource::ReviewedSnapshot
    );
    assert!(
        s2.files.is_empty(),
        "expected 0 changes after committing exact reviewed files, got {:?}",
        s2.files.iter().map(|f| &f.path).collect::<Vec<_>>()
    );

    // Later edit to the committed file shows ONLY the delta from B1.
    fs::write(
        repo.join("untracked_new.rs"),
        "pub fn a() {}\npub fn b() { /* edited */ }\n",
    )
    .unwrap();
    let s3 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            previous_reviewed: Some(reviewed_b1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(s3.files.len(), 1);
    assert_eq!(s3.files[0].path, "untracked_new.rs");
    assert_eq!(s3.files[0].stats.added_lines, 1);
    assert_eq!(s3.files[0].stats.removed_lines, 1);
}

#[test]
fn separate_and_shared_worktrees_refuse_silent_project_root_fallback_and_warn_on_sharing() {
    let tmp = TempDir::new("worktrees");
    let repo = tmp.0.join("repo");
    let wt_b = tmp.0.join("wt-b");
    init_repo(&repo, "main");
    fs::write(repo.join("root.txt"), "root\n").unwrap();
    commit_all(&repo, "m0");

    git(
        &repo,
        &["worktree", "add", "-b", "feat/wt", wt_b.to_str().unwrap()],
    );
    fs::write(repo.join("root.txt"), "root-dirty\n").unwrap();
    fs::write(wt_b.join("wt_only.txt"), "worktree edit\n").unwrap();

    // Thread B has explicit worktree_path wt_b -> must inspect wt_b, not repo!
    let t_b = make_thread("local", "p1", &repo, "t-b", Some(&wt_b), Some("feat/wt"));
    let shell_b = single_thread_shell("p1", &repo, &t_b);
    let snap_b = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &t_b,
        &shell_b,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert_eq!(
        snap_b.checkout.checkout_path,
        fs::canonicalize(&wt_b).unwrap()
    );
    assert!(snap_b.checkout.shared_worktree.is_none());
    assert_eq!(
        snap_b
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        vec!["wt_only.txt"]
    );

    // Missing explicit worktree_path must NEVER fall back silently to Project root.
    let missing_wt = tmp.0.join("missing-wt");
    let t_missing = make_thread(
        "local",
        "p1",
        &repo,
        "t-miss",
        Some(&missing_wt),
        Some("feat/wt"),
    );
    let shell_missing = single_thread_shell("p1", &repo, &t_missing);
    let err = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &t_missing,
        &shell_missing,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("inaccessible") || err.to_string().contains("worktree"));

    // Unset worktree_path when thread.branch lives in another worktree must NEVER substitute Project root.
    let t_unset = make_thread("local", "p1", &repo, "t-unset", None, Some("feat/wt"));
    let shell_unset = single_thread_shell("p1", &repo, &t_unset);
    let err_unset = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &t_unset,
        &shell_unset,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap_err();
    assert!(
        err_unset
            .to_string()
            .contains("refusing to substitute Project root")
    );

    // Shared worktree: Thread B and Thread C both point to wt_b -> prominent warning + participants.
    let t_c = make_thread("local", "p1", &repo, "t-c", Some(&wt_b), Some("feat/wt"));
    let shared_shell = ShellSnapshot {
        projects: vec![ProjectRecord {
            id: "p1".into(),
            title: "Proj".into(),
            workspace_root: repo.to_string_lossy().into_owned(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: t_b.meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: t_c.meta.clone(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        workflows: Vec::new(),
    };
    let shared_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &t_b,
        &shared_shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let warning = shared_snap
        .checkout
        .shared_worktree
        .as_ref()
        .expect("expected shared worktree warning");
    assert_eq!(warning.participating_threads.len(), 2);
    assert!(warning.warning.contains("Shared worktree"));
    assert!(!warning.attribution_limits.is_empty());
}

#[test]
fn turn_scope_is_disabled_without_exact_before_after_evidence() {
    let tmp = TempDir::new("turn-attr");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
    fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();
    commit_all(&repo, "m0");

    fs::write(repo.join("a.rs"), "fn a() { 1 }\n").unwrap();
    fs::write(repo.join("b.rs"), "fn b() { 2 }\n").unwrap();

    let mut thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    thread.activity = vec![
        ActivityEntry {
            id: "act-1".into(),
            run_id: "run-1".into(),
            ordinal: 1,
            status: "completed".into(),
            kind: ActivityEntryKind::FileChange {
                verb: "edited".into(),
                paths: vec!["a.rs".into()],
            },
        },
        ActivityEntry {
            id: "act-2".into(),
            run_id: "run-2".into(),
            ordinal: 2,
            status: "completed".into(),
            kind: ActivityEntryKind::Command {
                command: "echo hi".into(),
                exit_code: Some(0),
                output_preview: None,
            },
        },
    ];
    let shell = single_thread_shell("p1", &repo, &thread);

    // Paths alone on FileChange never establish Turn authorship without exact before/after evidence.
    let auto_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    assert!(matches!(
        auto_snap
            .available_turns
            .iter()
            .find(|t| t.run_id == "run-1")
            .map(|t| &t.state),
        Some(TurnAttributionState::Unavailable { reason })
            if reason.contains("before/after") && reason.contains("paths")
    ));
    assert!(matches!(
        auto_snap
            .available_turns
            .iter()
            .find(|t| t.run_id == "run-2")
            .map(|t| &t.state),
        Some(TurnAttributionState::Unavailable { reason }) if reason.contains("authorship")
    ));

    let err_run1 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Turn {
                run_id: "run-1".into(),
            },
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err_run1, ReviewError::AttributionUnavailable(_)));
    assert!(err_run1.to_string().contains("before/after"));

    let err_run2 = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Turn {
                run_id: "run-2".into(),
            },
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err_run2, ReviewError::AttributionUnavailable(_)));
    assert!(err_run2.to_string().contains("authorship"));

    // Shared worktree also disables Turn attribution.
    let mut t2 = make_thread("local", "p1", &repo, "t2", None, Some("main"));
    t2.meta.title = "Other".into();
    let mut shared_shell = shell;
    shared_shell.threads.push(ThreadShellRecord {
        meta: t2.meta,
        pending_request_ids: Vec::new(),
        queued_count: 0,
        last_run_failed: false,
    });
    let err_shared = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shared_shell,
        &ReviewSnapshotRequest {
            scope: ReviewScope::Turn {
                run_id: "run-1".into(),
            },
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err_shared, ReviewError::AttributionUnavailable(_)));
    assert!(err_shared.to_string().contains("shared"));
}

#[test]
fn manual_base_persists_outside_repo_per_worktree_across_restart_without_saving_auto_detection() {
    const STAGE_ENV: &str = "PENGUINS_P1_RESTART_STAGE";
    const REPO_ENV: &str = "PENGUINS_P1_RESTART_REPO";
    const WT_A_ENV: &str = "PENGUINS_P1_RESTART_WTA";
    const WT_B_ENV: &str = "PENGUINS_P1_RESTART_WTB";
    const M0_ENV: &str = "PENGUINS_P1_RESTART_M0";
    const M1_ENV: &str = "PENGUINS_P1_RESTART_M1";

    if let Ok(stage) = std::env::var(STAGE_ENV) {
        let repo = PathBuf::from(std::env::var(REPO_ENV).unwrap());
        let wt_a = PathBuf::from(std::env::var(WT_A_ENV).unwrap());
        let wt_b = PathBuf::from(std::env::var(WT_B_ENV).unwrap());
        let m0 = std::env::var(M0_ENV).unwrap();
        let m1 = std::env::var(M1_ENV).unwrap();

        let t_a = make_thread("local", "p1", &repo, "t-a", Some(&wt_a), Some("feat/a"));
        let t_b = make_thread("local", "p1", &repo, "t-b", Some(&wt_b), Some("feat/b"));
        let shell = ShellSnapshot {
            projects: vec![ProjectRecord {
                id: "p1".into(),
                title: "Proj".into(),
                workspace_root: repo.to_string_lossy().into_owned(),
                archived: false,
            }],
            threads: vec![
                ThreadShellRecord {
                    meta: t_a.meta.clone(),
                    pending_request_ids: Vec::new(),
                    queued_count: 0,
                    last_run_failed: false,
                },
                ThreadShellRecord {
                    meta: t_b.meta.clone(),
                    pending_request_ids: Vec::new(),
                    queued_count: 0,
                    last_run_failed: false,
                },
            ],
            workflows: Vec::new(),
        };

        if stage == "session1" {
            let snap_a = capture_review_snapshot(
                "local",
                EnvironmentKind::Local,
                &t_a,
                &shell,
                &ReviewSnapshotRequest {
                    scope: ReviewScope::Branch {
                        base_ref: Some("release-base".into()),
                    },
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                snap_a.comparison.baseline_source,
                BaselineSource::ConfiguredBase
            );
            assert_eq!(
                snap_a.comparison.base_commit_oid.as_deref(),
                Some(m0.as_str())
            );

            // Auto branch detection on wt_b must NOT persist to review prefs.
            let snap_b = capture_review_snapshot(
                "local",
                EnvironmentKind::Local,
                &t_b,
                &shell,
                &ReviewSnapshotRequest::default(),
            )
            .unwrap();
            assert_eq!(
                snap_b.comparison.baseline_source,
                BaselineSource::BranchDivergence
            );
            assert_eq!(
                snap_b.comparison.base_commit_oid.as_deref(),
                Some(m1.as_str())
            );
            assert_eq!(
                prefs::load_manual_base(&snap_b.checkout.worktree).unwrap(),
                None
            );
            return;
        }

        if stage == "session2" {
            // Fresh process with empty request remembers wt_a's manual base, but keeps wt_b isolated.
            let snap_a = capture_review_snapshot(
                "local",
                EnvironmentKind::Local,
                &t_a,
                &shell,
                &ReviewSnapshotRequest::default(),
            )
            .unwrap();
            assert_eq!(
                snap_a.comparison.baseline_source,
                BaselineSource::ConfiguredBase
            );
            assert_eq!(snap_a.comparison.base_ref.as_deref(), Some("release-base"));
            assert_eq!(
                snap_a.comparison.base_commit_oid.as_deref(),
                Some(m0.as_str())
            );
            let paths_a: Vec<_> = snap_a.files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(paths_a, vec!["a.txt", "a_uncommitted.txt", "v1.txt"]);

            let snap_b = capture_review_snapshot(
                "local",
                EnvironmentKind::Local,
                &t_b,
                &shell,
                &ReviewSnapshotRequest::default(),
            )
            .unwrap();
            assert_eq!(
                snap_b.comparison.baseline_source,
                BaselineSource::BranchDivergence
            );
            assert_eq!(snap_b.comparison.base_ref.as_deref(), Some("main"));
            assert_eq!(
                snap_b.comparison.base_commit_oid.as_deref(),
                Some(m1.as_str())
            );
            return;
        }

        panic!("unexpected stage {stage}");
    }

    let tmp = TempDir::new("prefs-restart");
    let repo = tmp.0.join("repo");
    let wt_a = tmp.0.join("wt-a");
    let wt_b = tmp.0.join("wt-b");
    let prefs_path = tmp.0.join("external-state/review-prefs.json");

    init_repo(&repo, "main");
    fs::write(repo.join("base.txt"), "base\n").unwrap();
    let m0 = commit_all(&repo, "m0");
    git(&repo, &["branch", "release-base", &m0]);

    fs::write(repo.join("v1.txt"), "v1\n").unwrap();
    let m1 = commit_all(&repo, "m1");

    git(
        &repo,
        &["worktree", "add", "-b", "feat/a", wt_a.to_str().unwrap()],
    );
    fs::write(wt_a.join("a.txt"), "a1\n").unwrap();
    commit_all(&wt_a, "a1");
    fs::write(wt_a.join("a_uncommitted.txt"), "wip\n").unwrap();

    git(
        &repo,
        &["worktree", "add", "-b", "feat/b", wt_b.to_str().unwrap()],
    );
    fs::write(wt_b.join("b.txt"), "b1\n").unwrap();
    commit_all(&wt_b, "b1");

    let git_before = collect_git_tree_state(&repo.join(".git"));
    let exe = std::env::current_exe().unwrap();

    for stage in ["session1", "session2"] {
        let status = Command::new(&exe)
            .args([
                "--exact",
                "manual_base_persists_outside_repo_per_worktree_across_restart_without_saving_auto_detection",
            ])
            .env(STAGE_ENV, stage)
            .env(prefs::PREFS_PATH_ENV, &prefs_path)
            .env(REPO_ENV, &repo)
            .env(WT_A_ENV, &wt_a)
            .env(WT_B_ENV, &wt_b)
            .env(M0_ENV, &m0)
            .env(M1_ENV, &m1)
            .status()
            .unwrap();
        assert!(status.success(), "{stage} child process failed");
    }

    assert!(prefs_path.is_file(), "expected prefs file outside repo");
    assert_eq!(git_before, collect_git_tree_state(&repo.join(".git")));
}

#[test]
fn concurrent_changes_during_capture_flag_incomplete_snapshot() {
    let tmp = TempDir::new("concurrent");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("file.txt"), "v1\n").unwrap();
    commit_all(&repo, "m0");
    fs::write(repo.join("file.txt"), "v2\n").unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = single_thread_shell("p1", &repo, &thread);

    let snap = capture_review_snapshot_with_hook(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
        |checkout| {
            fs::write(checkout.join("file.txt"), "v3-mutated-during-capture\n").unwrap();
            fs::write(checkout.join("late.txt"), "appeared mid-capture\n").unwrap();
        },
    )
    .unwrap();

    assert!(snap.integrity.is_incomplete());
    assert!(!snap.integrity.reasons().is_empty());
}
