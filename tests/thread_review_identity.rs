use penguins::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use penguins::protocol::*;
use penguins::review::baseline::prefs;
use penguins::review::{
    BaselineSource, CapturedFileEntry, ReviewError, ReviewScope, ReviewSnapshotRequest,
    ReviewedBaseline, SnapshotLimits, capture_review_snapshot, resolve_thread_checkout,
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
            "penguins-review-id-{label}-{}-{}",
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

fn resolve_err(thread: &ThreadSnapshotData, shell: &ShellSnapshot) -> ReviewError {
    resolve_thread_checkout(
        "local",
        EnvironmentKind::Local,
        thread,
        shell,
        &SnapshotLimits::default(),
    )
    .map(|(resolved, _)| resolved)
    .unwrap_err()
}

#[test]
fn checkout_rejects_branch_mismatch_inaccessible_parent_and_unrelated_repo() {
    let tmp = TempDir::new("checkout-guards");
    let repo_a = tmp.0.join("repo-a");
    let repo_b = tmp.0.join("repo-b");
    let wt_a = tmp.0.join("wt-a");

    init_repo(&repo_a, "main");
    fs::write(repo_a.join("a.txt"), "a\n").unwrap();
    commit_all(&repo_a, "a0");
    git(
        &repo_a,
        &["worktree", "add", "-b", "feat/a", wt_a.to_str().unwrap()],
    );

    init_repo(&repo_b, "main");
    fs::write(repo_b.join("b.txt"), "b\n").unwrap();
    commit_all(&repo_b, "b0");

    // 1. Branch mismatch on explicit worktree_path (wt_a is on feat/a, Thread claims main).
    let wrong_branch_wt = make_thread("local", "p1", &repo_a, "t-bm", Some(&wt_a), Some("main"));
    let shell_bm = shell_for("p1", &repo_a, &[&wrong_branch_wt]);
    let err = resolve_err(&wrong_branch_wt, &shell_bm);
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));
    assert!(err.to_string().contains("branch mismatch"));

    // 2. Branch mismatch on detached HEAD when Thread expects a branch.
    git(&wt_a, &["checkout", "--detach", "HEAD"]);
    let detached_wt = make_thread("local", "p1", &repo_a, "t-det", Some(&wt_a), Some("feat/a"));
    let shell_det = shell_for("p1", &repo_a, &[&detached_wt]);
    let err = resolve_err(&detached_wt, &shell_det);
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));
    assert!(err.to_string().contains("detached HEAD"));
    git(&wt_a, &["checkout", "feat/a"]);

    // 3. Branch mismatch on Project root even when branch is not checked out elsewhere.
    let wrong_branch_root = make_thread("local", "p1", &repo_a, "t-bm-root", None, Some("no-such"));
    let shell_bm_root = shell_for("p1", &repo_a, &[&wrong_branch_root]);
    let err = resolve_err(&wrong_branch_root, &shell_bm_root);
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));
    assert!(err.to_string().contains("branch mismatch"));

    // 4. Unrelated checkout (different Git common dir) must be rejected even if branch name matches.
    let unrelated = make_thread(
        "local",
        "p1",
        &repo_a,
        "t-unrel",
        Some(&repo_b),
        Some("main"),
    );
    let shell_unrel = shell_for("p1", &repo_a, &[&unrelated]);
    let err = resolve_err(&unrelated, &shell_unrel);
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));
    assert!(err.to_string().contains("unrelated checkout"));

    // 5. Inaccessible parent worktree_path must NEVER fall back silently to Project root.
    let deleted_parent_wt = tmp.0.join("deleted-parent-wt");
    let mut parent = make_thread(
        "local",
        "p1",
        &repo_a,
        "t-parent",
        Some(&deleted_parent_wt),
        Some("feat/a"),
    );
    parent.meta.title = "Parent".into();
    let mut child = make_thread("local", "p1", &repo_a, "t-child", None, Some("main"));
    child.meta.parent_thread_id = Some("t-parent".into());
    child.meta.lineage.parent_thread_id = Some("t-parent".into());
    let shell_parent_inaccessible = shell_for("p1", &repo_a, &[&parent, &child]);
    let err = resolve_err(&child, &shell_parent_inaccessible);
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));
    assert!(err.to_string().contains("inaccessible"));

    // 6. Missing parent record in shell metadata while child has no worktree_path fails closed.
    let shell_parent_missing = shell_for("p1", &repo_a, &[&child]);
    let err = resolve_err(&child, &shell_parent_missing);
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));
    assert!(err.to_string().contains("Parent Thread"));
}

#[test]
fn checkout_rejects_conflicting_shell_metadata() {
    let tmp = TempDir::new("shell-conflicts");
    let repo = tmp.0.join("repo");
    let wt = tmp.0.join("wt");
    init_repo(&repo, "main");
    fs::write(repo.join("f.txt"), "base\n").unwrap();
    commit_all(&repo, "m0");
    git(
        &repo,
        &["worktree", "add", "-b", "feat/x", wt.to_str().unwrap()],
    );

    let thread = make_thread("local", "p1", &repo, "t1", Some(&wt), Some("feat/x"));

    // Empty shell.projects -> unregistered project fails closed.
    let empty_shell = ShellSnapshot::default();
    let err = resolve_err(&thread, &empty_shell);
    assert!(matches!(err, ReviewError::CheckoutUnavailable(_)));

    // Conflicting branch in shell.threads.
    let mut bad_branch_shell = shell_for("p1", &repo, &[&thread]);
    bad_branch_shell.threads[0].meta.branch = Some("main".into());
    let err = resolve_err(&thread, &bad_branch_shell);
    assert!(err.to_string().contains("Conflicting shell metadata"));

    // Conflicting worktree_path in shell.threads.
    let mut bad_wt_shell = shell_for("p1", &repo, &[&thread]);
    bad_wt_shell.threads[0].meta.worktree_path = None;
    let err = resolve_err(&thread, &bad_wt_shell);
    assert!(err.to_string().contains("Conflicting shell metadata"));

    // Conflicting project_id in shell.threads.
    let mut bad_proj_shell = shell_for("p1", &repo, &[&thread]);
    bad_proj_shell.threads[0].meta.project_id = "other-proj".into();
    let err = resolve_err(&thread, &bad_proj_shell);
    assert!(err.to_string().contains("Conflicting shell metadata"));

    // Duplicate thread record in shell.threads.
    let mut dup_shell = shell_for("p1", &repo, &[&thread, &thread]);
    dup_shell.threads[1].meta.title = "Dup".into();
    let err = resolve_err(&thread, &dup_shell);
    assert!(err.to_string().contains("duplicate records"));

    // Internal parent_thread_id conflict with lineage.parent_thread_id.
    let mut conflict_lineage = thread.clone();
    conflict_lineage.meta.parent_thread_id = Some("p-a".into());
    conflict_lineage.meta.lineage.parent_thread_id = Some("p-b".into());
    let ok_shell = shell_for("p1", &repo, &[&thread]);
    let err = resolve_err(&conflict_lineage, &ok_shell);
    assert!(err.to_string().contains("Conflicting parent metadata"));
}

#[test]
fn reviewed_baseline_validates_schema_identity_eligibility_and_incomplete() {
    let tmp = TempDir::new("baseline-val");
    let repo = tmp.0.join("repo");
    let wt_other = tmp.0.join("wt-other");
    init_repo(&repo, "main");
    fs::write(repo.join("f.txt"), "one\n").unwrap();
    commit_all(&repo, "m0");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/other",
            wt_other.to_str().unwrap(),
        ],
    );

    fs::write(repo.join("f.txt"), "two\n").unwrap();

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);
    let full_snap = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap();
    let valid = full_snap.to_reviewed_baseline();

    let assert_rejected_and_skipped = |bad: ReviewedBaseline, needle: &str| {
        let err = capture_review_snapshot(
            "local",
            EnvironmentKind::Local,
            &thread,
            &shell,
            &ReviewSnapshotRequest {
                scope: ReviewScope::SinceReview,
                previous_reviewed: Some(bad.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, ReviewError::BaselineUnavailable(_)),
            "expected BaselineUnavailable for {needle}, got {err:?}"
        );
        assert!(
            err.to_string().contains(needle),
            "expected `{needle}` in `{err}`"
        );

        let auto_snap = capture_review_snapshot(
            "local",
            EnvironmentKind::Local,
            &thread,
            &shell,
            &ReviewSnapshotRequest {
                scope: ReviewScope::Auto,
                previous_reviewed: Some(bad),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(
            auto_snap.comparison.baseline_source,
            BaselineSource::ReviewedSnapshot
        );
        assert!(auto_snap.comparison.skipped_baselines.iter().any(|s| {
            s.source == BaselineSource::ReviewedSnapshot && s.reason.contains(needle)
        }));
    };

    // 1. Schema version mismatch.
    let mut bad_schema = valid.clone();
    bad_schema.schema_version = 99;
    assert_rejected_and_skipped(bad_schema, "schema version");

    // 2. Environment / Project / Thread identity mismatches.
    let mut bad_env = valid.clone();
    bad_env.env_id = "remote-1".into();
    assert_rejected_and_skipped(bad_env, "Environment");

    let mut bad_proj = valid.clone();
    bad_proj.project_id = "other-proj".into();
    assert_rejected_and_skipped(bad_proj, "Project");

    let mut bad_thread = valid.clone();
    bad_thread.thread_id = "other-thread".into();
    assert_rejected_and_skipped(bad_thread, "Thread");

    // 3. Worktree identity mismatch even if worktree_key is forged to match.
    let mut forged_wt = valid.clone();
    forged_wt.worktree.checkout_path = fs::canonicalize(&wt_other).unwrap();
    assert_rejected_and_skipped(forged_wt, "different worktree");

    // 4. Not full_review_eligible (e.g., from explicit Uncommitted scope).
    let uncommitted_snap = capture_review_snapshot(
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
    let ineligible = uncommitted_snap.to_reviewed_baseline();
    assert!(!ineligible.full_review_eligible);
    assert_rejected_and_skipped(ineligible, "full-review eligible");

    // 5. Incomplete baseline rejected.
    let mut incomplete = valid.clone();
    incomplete.incomplete = true;
    assert_rejected_and_skipped(incomplete, "incomplete");

    // 6. Invalid override path rejected.
    let mut bad_override = valid;
    bad_override.file_overrides.insert(
        "../escape.txt".into(),
        CapturedFileEntry {
            path: "../escape.txt".into(),
            exists: false,
            version: None,
            content: None,
            from_untracked: false,
            staged: false,
            unstaged: false,
        },
    );
    assert_rejected_and_skipped(bad_override, "invalid file override path");
}

#[test]
fn prefs_store_rejects_in_repo_paths_invalid_refs_and_supports_clear() {
    let tmp = TempDir::new("prefs-unit");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("f.txt"), "base\n").unwrap();
    commit_all(&repo, "m0");

    let thread = make_thread("local", "p1", &repo, "t1", None, Some("main"));
    let shell = shell_for("p1", &repo, &[&thread]);
    let (resolved, _) = resolve_thread_checkout(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &SnapshotLimits::default(),
    )
    .unwrap();

    // Refuses saving inside repo working tree or .git directory.
    let inside_repo = repo.join("review-prefs.json");
    assert!(prefs::save_manual_base_at(&inside_repo, &resolved.worktree, "main").is_err());
    let inside_git = repo.join(".git/review-prefs.json");
    assert!(prefs::save_manual_base_at(&inside_git, &resolved.worktree, "main").is_err());

    // Refuses unsafe or empty ref names.
    let external = tmp.0.join("state/review-prefs.json");
    assert!(prefs::save_manual_base_at(&external, &resolved.worktree, "").is_err());
    assert!(prefs::save_manual_base_at(&external, &resolved.worktree, "..").is_err());
    assert!(prefs::save_manual_base_at(&external, &resolved.worktree, "--evil").is_err());

    // Save, load, clear roundtrip outside repo.
    prefs::save_manual_base_at(&external, &resolved.worktree, "main").unwrap();
    assert_eq!(
        prefs::load_manual_base_at(&external, &resolved.worktree).unwrap(),
        Some("main".into())
    );
    prefs::clear_manual_base_at(&external, &resolved.worktree).unwrap();
    assert_eq!(
        prefs::load_manual_base_at(&external, &resolved.worktree).unwrap(),
        None
    );

    // Corrupted JSON fails closed on direct load.
    fs::write(&external, "{not-valid-json").unwrap();
    assert!(prefs::load_manual_base_at(&external, &resolved.worktree).is_err());
}
