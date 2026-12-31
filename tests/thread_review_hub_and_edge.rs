use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::hub::transport::TransportLimits;
use penguins::hub::{MAX_REQUEST_FRAME_BYTES, MAX_RESPONSE_FRAME_BYTES};
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::review::{
    BaselineSource, CaptureIntegrity, CapturedContent, CollapseHint, CommentAnchor,
    CommentAnchorSide, FileChangeKind, FileMode, PersistedThreadReview, ReviewActionKind,
    ReviewComment, ReviewScope, ReviewSnapshot, ReviewSnapshotRequest, ReviewSummary,
    SnapshotLimits, WorktreeReviewPrefs, capture_review_snapshot,
};
use penguins::skills::Skill;
use penguins::tui::standalone::StandaloneHubClient;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "penguins-review-edge-{label}-{}-{}",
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

#[derive(Default)]
struct MockReviewEnvState {
    projects: Vec<ProjectRecord>,
    threads: Vec<ThreadShellRecord>,
    snapshots: BTreeMap<String, ThreadSnapshotData>,
}

struct MockReviewEnv {
    id: String,
    kind: EnvironmentKind,
    state: Arc<Mutex<MockReviewEnvState>>,
}

impl MockReviewEnv {
    fn local(state: Arc<Mutex<MockReviewEnvState>>) -> Self {
        Self {
            id: "local".into(),
            kind: EnvironmentKind::Local,
            state,
        }
    }

    fn remote(id: &str, state: Arc<Mutex<MockReviewEnvState>>) -> Self {
        Self {
            id: id.into(),
            kind: EnvironmentKind::Remote,
            state,
        }
    }
}

impl Environment for MockReviewEnv {
    fn id(&self) -> &str {
        &self.id
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.id.clone(),
            label: self.id.clone(),
            kind: self.kind,
            connected: true,
            ssh_host: None,
        }
    }
    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        let st = self.state.lock().unwrap();
        Ok(ShellSnapshot {
            projects: st.projects.clone(),
            threads: st.threads.clone(),
            workflows: Vec::new(),
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        let st = self.state.lock().unwrap();
        st.snapshots
            .get(thread_id)
            .cloned()
            .ok_or_else(|| EnvironmentError::Rejected(format!("Unknown thread {thread_id}")))
    }
    fn pending_requests_snapshot(&mut self, _: &str) -> Result<RequestSnapshot, EnvironmentError> {
        Ok(RequestSnapshot::default())
    }
    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(Vec::new())
    }
    fn list_skills(&mut self, _: &str, _: Option<&str>) -> Result<Vec<Skill>, EnvironmentError> {
        Ok(Vec::new())
    }
    fn list_branches(&mut self, _: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(Vec::new())
    }
    fn add_project(&mut self, _: &str) -> Result<ProjectRecord, EnvironmentError> {
        Err(EnvironmentError::Unsupported("unused".into()))
    }
    fn create_thread(&mut self, _: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        Err(EnvironmentError::Unsupported("unused".into()))
    }
    fn send_message(&mut self, _: &str, _: &str) -> Result<SendResult, EnvironmentError> {
        Err(EnvironmentError::Unsupported("unused".into()))
    }
    fn interrupt_turn(&mut self, _: &str, _: &str, _: bool) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn respond_request(
        &mut self,
        _: &str,
        _: &str,
        _: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_model(&mut self, _: &str, _: &ModelSelection) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_runtime_mode(&mut self, _: &str, _: RuntimeMode) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_interaction_mode(
        &mut self,
        _: &str,
        _: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn rename_thread(&mut self, _: &str, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn archive_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn delete_thread(&mut self, _: &str, _: bool) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn edit_queued_message(&mut self, _: &str, _: &str, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn cancel_queued_message(&mut self, _: &str, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn resume_held_queue(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn subscribe_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn unsubscribe_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn poll_events(&mut self, _: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(Vec::new())
    }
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
fn hub_server_standalone_parity_remote_refusal_and_downstream_serde() {
    let tmp = TempDir::new("hub-parity");
    let repo = tmp.0.join("repo");
    let wt = tmp.0.join("wt");
    init_repo(&repo, "main");
    fs::write(repo.join("Cargo.lock"), "lock\n").unwrap();
    fs::write(repo.join("bin.dat"), [0u8, 1, 2, 3, 255]).unwrap();
    fs::write(
        repo.join("move_me.txt"),
        "unique-content-for-rename-check\n",
    )
    .unwrap();
    commit_all(&repo, "m0");

    git(
        &repo,
        &["worktree", "add", "-b", "feat/hub", wt.to_str().unwrap()],
    );
    fs::write(wt.join("Cargo.lock"), "lock-updated\n").unwrap();
    fs::write(wt.join("bin.dat"), [0u8, 9, 8, 7]).unwrap();
    fs::rename(wt.join("move_me.txt"), wt.join("moved.txt")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(wt.join("script.sh"), "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(wt.join("script.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    let thread = make_thread("local", "p1", &repo, "t-hub", Some(&wt), Some("feat/hub"));
    let mut state = MockReviewEnvState::default();
    state.projects.push(ProjectRecord {
        id: "p1".into(),
        title: "Proj".into(),
        workspace_root: repo.to_string_lossy().into_owned(),
        archived: false,
    });
    state.threads.push(ThreadShellRecord {
        meta: thread.meta.clone(),
        pending_request_ids: Vec::new(),
        queued_count: 0,
        last_run_failed: false,
    });
    state.snapshots.insert("t-hub".into(), thread);
    let shared_state = Arc::new(Mutex::new(state));

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sock_path = std::env::temp_dir().join(format!("penguins-p1-hub-{nanos}.sock"));
    let server = HubServer::new(
        &sock_path,
        vec![
            Box::new(MockReviewEnv::local(shared_state.clone())),
            Box::new(MockReviewEnv::remote("remote-box", shared_state.clone())),
        ],
    )
    .with_state_path(None);
    let worker = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if sock_path.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let mut client = UnixSocketHubClient::connect(&sock_path).unwrap();
    let HubResponse::ThreadCheckout(resolved) = client
        .request(HubRequest::ResolveThreadCheckout {
            env_id: "local".into(),
            thread_id: "t-hub".into(),
        })
        .unwrap()
    else {
        panic!("expected ThreadCheckout");
    };
    assert_eq!(resolved.checkout_path, fs::canonicalize(&wt).unwrap());

    let HubResponse::ReviewSnapshot(hub_snap) = client
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "local".into(),
            thread_id: "t-hub".into(),
            request: ReviewSnapshotRequest::default(),
        })
        .unwrap()
    else {
        panic!("expected ReviewSnapshot");
    };

    // Remote Environment must fail closed with zero local fallback.
    let remote_resp = client
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "remote-box".into(),
            thread_id: "t-hub".into(),
            request: ReviewSnapshotRequest::default(),
        })
        .unwrap();
    assert!(
        matches!(remote_resp, HubResponse::Error(msg) if msg.contains("remote review is deferred"))
    );

    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    worker.join().unwrap();

    // StandaloneHubClient parity
    let mut standalone = StandaloneHubClient::new(Box::new(MockReviewEnv::local(shared_state)));
    let HubResponse::ReviewSnapshot(standalone_snap) = standalone
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "local".into(),
            thread_id: "t-hub".into(),
            request: ReviewSnapshotRequest::default(),
        })
        .unwrap()
    else {
        panic!("expected standalone ReviewSnapshot");
    };
    assert_eq!(hub_snap.files, standalone_snap.files);
    assert_eq!(
        hub_snap.comparison.base_commit_oid,
        standalone_snap.comparison.base_commit_oid
    );

    let lock = hub_snap
        .files
        .iter()
        .find(|f| f.path == "Cargo.lock")
        .unwrap();
    assert_eq!(lock.collapse_hint, CollapseHint::GeneratedOrLockfile);
    let bin = hub_snap.files.iter().find(|f| f.path == "bin.dat").unwrap();
    assert_eq!(bin.collapse_hint, CollapseHint::Binary);
    assert!(bin.new_version.as_ref().unwrap().is_binary);
    let renamed = hub_snap
        .files
        .iter()
        .find(|f| f.path == "moved.txt")
        .unwrap();
    assert_eq!(renamed.change_kind, FileChangeKind::Renamed);
    assert_eq!(renamed.old_path.as_deref(), Some("move_me.txt"));
    #[cfg(unix)]
    {
        let script = hub_snap
            .files
            .iter()
            .find(|f| f.path == "script.sh")
            .unwrap();
        assert_eq!(
            script.new_version.as_ref().unwrap().mode,
            FileMode::Executable
        );
    }
    assert!(matches!(
        hub_snap
            .working_tree_overrides
            .get("Cargo.lock")
            .and_then(|e| e.content.as_ref()),
        Some(CapturedContent::Text { .. })
    ));

    let persisted = PersistedThreadReview {
        schema_version: 1,
        env_id: "local".into(),
        project_id: "p1".into(),
        thread_id: "t-hub".into(),
        worktree: hub_snap.checkout.worktree.clone(),
        reviewed_baseline: Some(hub_snap.to_reviewed_baseline()),
        active_snapshot_id: Some(hub_snap.snapshot_id.clone()),
        viewed_files: BTreeMap::from([("Cargo.lock".into(), lock.new_version.clone().unwrap())]),
        comments: vec![ReviewComment {
            id: "c1".into(),
            path: "Cargo.lock".into(),
            anchor: CommentAnchor::Range {
                side: CommentAnchorSide::New,
                start_line: 1,
                end_line: 1,
            },
            target_digest: lock.new_version.clone(),
            excerpt: "lock-updated".into(),
            body: "Check lockfile update".into(),
            stale: false,
            stale_reason: None,
            created_at_ms: 123,
        }],
        worktree_prefs: Some(WorktreeReviewPrefs {
            worktree: hub_snap.checkout.worktree.clone(),
            remembered_base: Some("main".into()),
            preferred_scope: Some(ReviewScope::Auto),
        }),
        history: vec![ReviewSummary {
            snapshot_id: hub_snap.snapshot_id.clone(),
            captured_at_ms: hub_snap.captured_at_ms,
            finished_at_ms: Some(hub_snap.captured_at_ms + 1000),
            action: Some(ReviewActionKind::MarkReviewed),
            baseline_label: hub_snap.comparison.baseline_label.clone(),
            file_count: hub_snap.files.len(),
            comment_count: 1,
        }],
        ..PersistedThreadReview::default()
    };
    let encoded = serde_json::to_string(&persisted).unwrap();
    let decoded: PersistedThreadReview = serde_json::from_str(&encoded).unwrap();
    assert_eq!(persisted, decoded);
    let snap_encoded = serde_json::to_string(&*hub_snap).unwrap();
    let snap_decoded: ReviewSnapshot = serde_json::from_str(&snap_encoded).unwrap();
    assert_eq!(*hub_snap, snap_decoded);
    let _ = SnapshotLimits::default();
}

#[test]
fn unborn_repo_initial_commit_matches_reviewed_baseline_and_unsafe_git_config_fails_closed() {
    let tmp = TempDir::new("unborn-and-safety");
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("init_staged.txt"), "staged\n").unwrap();
    git(&repo, &["add", "init_staged.txt"]);
    fs::write(repo.join("init_untracked.txt"), "untracked\n").unwrap();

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
    assert_eq!(
        s1.comparison.baseline_source,
        BaselineSource::UncommittedFallback
    );
    assert!(s1.comparison.is_full_review_eligible);
    assert_eq!(s1.files.len(), 2);
    let baseline = s1.to_reviewed_baseline();

    // Commit exact reviewed files as initial commit.
    commit_all(&repo, "initial commit");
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

    // Unsafe [include] in .git/config must fail closed.
    let cfg_path = repo.join(".git/config");
    let prev_cfg = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        format!("{prev_cfg}\n[include]\n\tpath = /tmp/evil\n"),
    )
    .unwrap();
    let err = capture_review_snapshot(
        "local",
        EnvironmentKind::Local,
        &thread,
        &shell,
        &ReviewSnapshotRequest::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("[include]"));
}

fn setup_large_review_repo(label: &str) -> (TempDir, PathBuf, Arc<Mutex<MockReviewEnvState>>) {
    let tmp = TempDir::new(label);
    let repo = tmp.0.join("repo");
    init_repo(&repo, "main");
    fs::write(repo.join("README.md"), "base\n").unwrap();
    commit_all(&repo, "m0");

    // Branch commit diff + 16 untracked files (~480 KiB each, 500 lines/file so Myers diff
    // keeps full hunks and total ReviewSnapshot JSON exceeds 16 MiB MAX_RESPONSE_FRAME_BYTES
    // while staying within SnapshotLimits::default()).
    git(&repo, &["checkout", "-b", "feat/large"]);
    let line_template = format!("{}\n", "a".repeat(959));
    let file_body = line_template.repeat(500);
    for idx in 0..4 {
        fs::write(
            repo.join(format!("committed_{idx:02}.txt")),
            format!("committed-{idx:02}\n{file_body}"),
        )
        .unwrap();
    }
    commit_all(&repo, "branch-large");

    for idx in 0..16 {
        fs::write(
            repo.join(format!("large_{idx:02}.txt")),
            format!("file-{idx:02}\n{file_body}"),
        )
        .unwrap();
    }

    let thread = make_thread("local", "p1", &repo, "t-large", None, Some("feat/large"));
    let mut state = MockReviewEnvState::default();
    state.projects.push(ProjectRecord {
        id: "p1".into(),
        title: "Proj".into(),
        workspace_root: repo.to_string_lossy().into_owned(),
        archived: false,
    });
    state.threads.push(ThreadShellRecord {
        meta: thread.meta.clone(),
        pending_request_ids: Vec::new(),
        queued_count: 0,
        last_run_failed: false,
    });
    state.snapshots.insert("t-large".into(), thread);
    (tmp, repo, Arc::new(Mutex::new(state)))
}

#[test]
fn large_snapshot_and_over_5mib_baseline_roundtrip_through_unix_socket_hub_client() {
    let (_tmp, repo, shared_state) = setup_large_review_repo("large-roundtrip");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sock_path = std::env::temp_dir().join(format!("penguins-p1-large-{nanos}.sock"));
    let server = HubServer::new(
        &sock_path,
        vec![Box::new(MockReviewEnv::local(shared_state.clone()))],
    )
    .with_state_path(None);
    let worker = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if sock_path.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let mut client = UnixSocketHubClient::connect(&sock_path).unwrap();
    let HubResponse::ReviewSnapshot(hub_snap) = client
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "local".into(),
            thread_id: "t-large".into(),
            request: ReviewSnapshotRequest::default(),
        })
        .unwrap()
    else {
        panic!("expected ReviewSnapshot");
    };

    let wire_resp_bytes = serde_json::to_vec(&HubWireMessage::Response {
        id: 1,
        response: HubResponse::ReviewSnapshot(hub_snap.clone()),
    })
    .unwrap();
    assert!(
        wire_resp_bytes.len() > MAX_RESPONSE_FRAME_BYTES,
        "expected snapshot wire frame ({}) > MAX_RESPONSE_FRAME_BYTES ({MAX_RESPONSE_FRAME_BYTES})",
        wire_resp_bytes.len()
    );
    assert_eq!(hub_snap.files.len(), 20);
    assert_eq!(hub_snap.integrity, CaptureIntegrity::Complete);

    let baseline = hub_snap.to_reviewed_baseline();
    let baseline_json = serde_json::to_vec(&baseline).unwrap();
    assert!(
        baseline_json.len() > 5 * 1024 * 1024,
        "expected baseline ({}) > 5 MiB",
        baseline_json.len()
    );
    assert!(baseline_json.len() > MAX_REQUEST_FRAME_BYTES);

    // 1. Roundtrip >5 MiB previous_reviewed baseline with unchanged working tree.
    let HubResponse::ReviewSnapshot(unchanged_snap) = client
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "local".into(),
            thread_id: "t-large".into(),
            request: ReviewSnapshotRequest {
                previous_reviewed: Some(baseline.clone()),
                ..Default::default()
            },
        })
        .unwrap()
    else {
        panic!("expected unchanged ReviewSnapshot");
    };
    assert_eq!(
        unchanged_snap.comparison.baseline_source,
        BaselineSource::ReviewedSnapshot
    );
    assert!(unchanged_snap.files.is_empty());

    // 2. Commit exact reviewed files and verify >5 MiB baseline comparison yields empty diff.
    commit_all(&repo, "commit reviewed large files");
    let HubResponse::ReviewSnapshot(committed_snap) = client
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "local".into(),
            thread_id: "t-large".into(),
            request: ReviewSnapshotRequest {
                previous_reviewed: Some(baseline.clone()),
                ..Default::default()
            },
        })
        .unwrap()
    else {
        panic!("expected committed ReviewSnapshot");
    };
    assert!(committed_snap.files.is_empty());

    // 3. Edit one file and verify only that delta is reported against the >5 MiB baseline.
    fs::write(repo.join("large_00.txt"), "edited-after-review\n").unwrap();
    let HubResponse::ReviewSnapshot(edited_snap) = client
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "local".into(),
            thread_id: "t-large".into(),
            request: ReviewSnapshotRequest {
                previous_reviewed: Some(baseline),
                ..Default::default()
            },
        })
        .unwrap()
    else {
        panic!("expected edited ReviewSnapshot");
    };
    assert_eq!(edited_snap.files.len(), 1);
    assert_eq!(edited_snap.files[0].path, "large_00.txt");

    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    worker.join().unwrap();
    let _ = fs::remove_file(sock_path.with_extension("lock"));

    // StandaloneHubClient parity on the same >5 MiB baseline edit comparison.
    let mut standalone = StandaloneHubClient::new(Box::new(MockReviewEnv::local(shared_state)));
    let HubResponse::ReviewSnapshot(standalone_snap) = standalone
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "local".into(),
            thread_id: "t-large".into(),
            request: ReviewSnapshotRequest {
                previous_reviewed: Some(hub_snap.to_reviewed_baseline()),
                ..Default::default()
            },
        })
        .unwrap()
    else {
        panic!("expected standalone ReviewSnapshot");
    };
    assert_eq!(edited_snap.files, standalone_snap.files);
}

#[test]
fn hub_response_overflow_returns_explicit_error_and_keeps_connection_healthy() {
    let (_tmp, _repo, shared_state) = setup_large_review_repo("resp-overflow");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sock_path = std::env::temp_dir().join(format!("penguins-p1-overflow-{nanos}.sock"));
    let server = HubServer::new(
        &sock_path,
        vec![Box::new(MockReviewEnv::local(shared_state))],
    )
    .with_state_path(None)
    .with_transport_limits(TransportLimits {
        max_chunked_response_bytes: 17 * 1024 * 1024,
        ..TransportLimits::default()
    });
    let worker = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if sock_path.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let mut client = UnixSocketHubClient::connect(&sock_path).unwrap();
    let resp = client
        .request(HubRequest::CaptureReviewSnapshot {
            env_id: "local".into(),
            thread_id: "t-large".into(),
            request: ReviewSnapshotRequest::default(),
        })
        .unwrap();
    assert!(
        matches!(resp, HubResponse::Error(ref msg) if msg.contains("response transport limit")),
        "expected explicit overflow error, got {resp:?}"
    );
    assert!(matches!(
        client.request(HubRequest::Ping).unwrap(),
        HubResponse::Pong
    ));

    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    worker.join().unwrap();
    let _ = fs::remove_file(sock_path.with_extension("lock"));
}
