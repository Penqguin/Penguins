//! Phase 3 end-to-end UI regression tests for both standalone (`ThreadPane`) and tmux (`ReviewPane` + Hub)
//! flows: restart recovery, frozen reading snapshots, non-blocking newer-edit notifications,
//! cross-scope viewed matching & edit invalidation, duplicated/ambiguous block reattachment,
//! automatic baseline after unchanged commit, explicit cleanup, and pane error surfacing.

mod review_support;

use penguins::config::Config;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::review::{
    BaselineSource, ReviewActionKind, ReviewError, ReviewScope, load_thread_review_at,
    record_review_action_at,
};
use penguins::state::WorkspaceState;
use penguins::tui::review::{ReviewFocus, ReviewPane, ReviewRenderMode, ReviewWorkspace};
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use review_support::*;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as SysCommand;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = Path::new("/tmp").join(format!(
            "penguins-p3-ui-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = SysCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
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

fn commit_all(dir: &Path, msg: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

fn buffer_text(term: &Terminal<TestBackend>) -> String {
    let buf = term.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut line = String::new();
        for x in 0..buf.area.width {
            line.push_str(buf[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

struct RepoEnv {
    projects: Vec<ProjectRecord>,
    threads: Vec<ThreadShellRecord>,
    snapshots: BTreeMap<String, ThreadSnapshotData>,
}

impl Environment for RepoEnv {
    fn id(&self) -> &str {
        "local"
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }
    }
    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        Ok(ShellSnapshot {
            projects: self.projects.clone(),
            threads: self.threads.clone(),
            workflows: vec![],
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        self.snapshots
            .get(thread_id)
            .cloned()
            .ok_or_else(|| EnvironmentError::Unavailable(format!("missing {thread_id}")))
    }
    fn subscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn unsubscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(vec![])
    }
    fn pending_requests_snapshot(
        &mut self,
        _thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        Ok(RequestSnapshot::default())
    }
    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(vec![sample_model()])
    }
    fn list_skills(
        &mut self,
        _project_root: &str,
        _provider_instance_id: Option<&str>,
    ) -> Result<Vec<penguins::skills::Skill>, EnvironmentError> {
        Ok(vec![])
    }
    fn list_branches(&mut self, _project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(vec![
            BranchInfo {
                name: "main".into(),
                is_default: true,
                is_remote: false,
            },
            BranchInfo {
                name: "feature".into(),
                is_default: false,
                is_remote: false,
            },
        ])
    }
    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        Ok(ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: path.into(),
            archived: false,
        })
    }
    fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        Ok("t1".into())
    }
    fn create_side_chat(&mut self, _spec: &CreateSideChatSpec) -> Result<String, EnvironmentError> {
        Ok("side".into())
    }
    fn send_message(&mut self, _tid: &str, _text: &str) -> Result<SendResult, EnvironmentError> {
        Ok(SendResult {
            thread_id: "t1".into(),
            run_id: Some("r1".into()),
            queued: false,
        })
    }
    fn interrupt_turn(
        &mut self,
        _tid: &str,
        _rid: &str,
        _hold: bool,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn respond_request(
        &mut self,
        _tid: &str,
        _rid: &str,
        _resp: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_model(&mut self, _tid: &str, _m: &ModelSelection) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_runtime_mode(&mut self, _tid: &str, _m: RuntimeMode) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_interaction_mode(
        &mut self,
        _tid: &str,
        _m: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn edit_queued_message(
        &mut self,
        _tid: &str,
        _mid: &str,
        _t: &str,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn cancel_queued_message(&mut self, _tid: &str, _mid: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn resume_held_queue(&mut self, _tid: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn rename_thread(&mut self, _tid: &str, _title: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn archive_thread(&mut self, _tid: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn delete_thread(&mut self, _tid: &str, _rm: bool) -> Result<(), EnvironmentError> {
        Ok(())
    }
}

fn setup_feature_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-b", "main"]);
    fs::write(repo.join("alpha.rs"), "fn alpha() -> i32 {\n    1\n}\n").unwrap();
    fs::write(
        repo.join("beta.rs"),
        "fn header() {}\nfn compute() -> i32 {\n    42\n}\n",
    )
    .unwrap();
    fs::write(repo.join("Cargo.lock"), "v = 1\n").unwrap();
    commit_all(repo, "base main");

    git(repo, &["checkout", "-b", "feature"]);
    // Committed change on feature branch in alpha.rs
    fs::write(repo.join("alpha.rs"), "fn alpha() -> i32 {\n    2\n}\n").unwrap();
    commit_all(repo, "branch commit alpha");

    // Uncommitted change in beta.rs and generated lockfile
    fs::write(
        repo.join("beta.rs"),
        "fn header() {}\nfn compute() -> i32 {\n    77\n}\n",
    )
    .unwrap();
    fs::write(repo.join("Cargo.lock"), "v = 2\n").unwrap();
}

fn make_feature_env(repo: &Path, thread_id: &str) -> RepoEnv {
    let mut meta = make_meta("local", "proj", thread_id, &format!("Thread {thread_id}"));
    meta.branch = Some("feature".into());
    meta.worktree_path = Some(repo.to_string_lossy().into_owned());
    let mut snap = make_snap(meta.clone(), "ready", AttentionState::Idle);
    snap.project_root = repo.to_string_lossy().into_owned();
    RepoEnv {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: repo.to_string_lossy().into_owned(),
            archived: false,
        }],
        threads: vec![ThreadShellRecord {
            meta,
            pending_request_ids: Vec::new(),
            queued_count: 0,
            last_run_failed: false,
        }],
        snapshots: BTreeMap::from([(thread_id.to_owned(), snap)]),
    }
}

fn start_hub(env: RepoEnv, sock: &Path) -> std::thread::JoinHandle<Result<(), String>> {
    let server = Arc::new(HubServer::new(sock, vec![Box::new(env)]).with_state_path(None));
    let hub_thread = {
        let s = Arc::clone(&server);
        std::thread::spawn(move || s.run())
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !sock.exists() && !hub_thread.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    hub_thread
}

fn stop_hub(sock: &Path, handle: std::thread::JoinHandle<Result<(), String>>) {
    let mut c = UnixSocketHubClient::connect(sock).unwrap();
    let _ = c.request(HubRequest::Shutdown);
    drop(c);
    handle.join().unwrap().unwrap();
}

fn type_comment(ws: &mut ReviewWorkspace, client: &mut dyn HubClient, text: &str) {
    ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), client);
    assert!(ws.comment_editor.is_some());
    for ch in text.chars() {
        ws.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), client);
    }
    ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), client);
    assert!(ws.comment_editor.is_none());
}

#[test]
fn standalone_roadmap_acceptance_restart_scope_duplicate_cleanup_and_unchanged_commit() {
    let dir = TempDirGuard::new("standalone-p3");
    let repo = dir.path().join("repo");
    setup_feature_repo(&repo);
    let state_path = dir.path().join("state.json");
    let store_dir = dir.path().join("review-state");

    // 1) Launch standalone ThreadPane with isolated WorkspaceState (never touches real HOME).
    let state1 = WorkspaceState::for_path(&state_path);
    let mut client1 = StandaloneHubClient::new(Box::new(make_feature_env(&repo, "t1")));
    let mut pane1 = ThreadPane::new_with_state(
        "standalone".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        state1,
    );
    pane1.standalone_mode = true;
    assert_eq!(pane1.review.store_dir.as_deref(), Some(store_dir.as_path()));
    pane1.sync_initial(&mut client1).unwrap();

    // Open review via `/review`.
    pane1
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut client1)
        .unwrap();
    for ch in "review".chars() {
        pane1
            .handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client1)
            .unwrap();
    }
    pane1
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client1)
        .unwrap();
    assert!(pane1.review.is_open());

    // Expand Cargo.lock, mark alpha.rs viewed, add a comment on alpha.rs and on `    77` in beta.rs.
    let snap1_id = pane1
        .review
        .active_session()
        .unwrap()
        .snapshot
        .snapshot_id
        .clone();
    // Navigate to beta.rs line `    77` and add a line comment.
    let beta_77_row = pane1
        .review
        .active_session()
        .unwrap()
        .rows
        .iter()
        .position(|r| r.path == "beta.rs" && r.text.contains("77"))
        .unwrap();
    {
        let sess = pane1.review.active_session_mut().unwrap();
        sess.diff_cursor = beta_77_row;
        sess.sync_selected_file_from_cursor();
    }
    type_comment(&mut pane1.review, &mut client1, "Check 77");

    // Mark alpha.rs viewed (`m` or navigate to alpha.rs and Space).
    let alpha_hdr = pane1
        .review
        .active_session()
        .unwrap()
        .rows
        .iter()
        .position(|r| r.path == "alpha.rs" && r.is_file_header())
        .unwrap();
    {
        let sess = pane1.review.active_session_mut().unwrap();
        sess.diff_cursor = alpha_hdr;
        sess.sync_selected_file_from_cursor();
    }
    pane1
        .review
        .handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client1);
    assert!(
        pane1
            .review
            .active_session()
            .unwrap()
            .is_file_viewed("alpha.rs")
    );

    // Toggle navigator closed (`\`), move cursor to beta_77_row, and flush on shutdown/save.
    pane1
        .review
        .handle_key(key(KeyCode::Char('\\'), KeyModifiers::NONE), &mut client1);
    assert!(!pane1.review.layout_prefs.navigator_open);
    pane1.review.active_session_mut().unwrap().diff_cursor = beta_77_row;
    pane1.review.active_session_mut().unwrap().diff_scroll = beta_77_row.saturating_sub(2);
    pane1.review.active_session_mut().unwrap().ui_dirty = true;
    pane1.flush_workspace_state().unwrap();

    // 2) While Penguins is closed, edit beta.rs on disk (duplicating the commented block!).
    //    Restarting must restore the FROZEN snapshot `snap1_id`, position, navigator state,
    //    viewed alpha.rs, and pending comment, AND notify on newer edits without blocking render().
    fs::write(
        repo.join("beta.rs"),
        "fn header() {}\nfn compute() -> i32 {\n    77\n}\nfn compute_dup() -> i32 {\n    77\n}\n",
    )
    .unwrap();

    let state2 = WorkspaceState::load_from_path(&state_path).unwrap();
    let mut client2 = StandaloneHubClient::new(Box::new(make_feature_env(&repo, "t1")));
    let mut pane2 = ThreadPane::new_with_state(
        "standalone".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        state2,
    );
    pane2.standalone_mode = true;
    pane2.sync_initial(&mut client2).unwrap();
    pane2
        .open_review_entrypoint(None, None, &mut client2)
        .unwrap();

    {
        let sess2 = pane2.review.active_session().unwrap();
        assert_eq!(sess2.snapshot.snapshot_id, snap1_id);
        assert!(!pane2.review.layout_prefs.navigator_open);
        assert!(sess2.is_file_viewed("alpha.rs"));
        assert_eq!(sess2.comments.len(), 1);
        assert_eq!(sess2.diff_cursor, beta_77_row);
        assert_eq!(sess2.diff_scroll, beta_77_row.saturating_sub(2));
    }

    // Non-blocking newer-edit check + render banner (frozen snapshot stays unchanged!).
    let notice = pane2.review.check_newer_changes_sync().unwrap();
    assert!(notice.summary.contains("updated"));
    let mut term = Terminal::new(TestBackend::new(110, 24)).unwrap();
    term.draw(|f| pane2.render(f, f.area())).unwrap();
    let screen_before_refresh = buffer_text(&term);
    assert!(screen_before_refresh.contains("NEWER EDITS DETECTED"));
    assert_eq!(
        pane2.review.active_session().unwrap().snapshot.snapshot_id,
        snap1_id
    );

    // 3) Switch scope to Uncommitted: alpha.rs is committed (absent), beta.rs has uncommitted dup.
    //    alpha.rs viewed state is retained in persisted_viewed_files for broader scope;
    //    beta.rs duplicated block comment becomes STALE visibly with original excerpt preserved!
    pane2
        .review
        .switch_scope(ReviewScope::Uncommitted, &mut client2);
    {
        let sess = pane2.review.active_session().unwrap();
        assert_eq!(sess.comments.len(), 1);
        assert!(sess.comments[0].stale);
        assert_eq!(sess.comments[0].excerpt, "    77");
        assert!(
            sess.comments[0]
                .stale_reason
                .as_deref()
                .unwrap_or_default()
                .contains("ambiguous")
        );
    }
    term.draw(|f| pane2.render(f, f.area())).unwrap();
    let screen_stale = buffer_text(&term);
    assert!(screen_stale.contains("STALE"));
    assert!(screen_stale.contains("    77"));

    // Mark beta.rs viewed in Uncommitted, then switch back to Auto -> BOTH alpha.rs & beta.rs viewed!
    let beta_idx = pane2
        .review
        .active_session()
        .unwrap()
        .snapshot
        .files
        .iter()
        .position(|f| f.path == "beta.rs")
        .unwrap();
    pane2.review.active_session_mut().unwrap().selected_file_idx = beta_idx;
    pane2.review.active_session_mut().unwrap().focus = ReviewFocus::Navigator;
    pane2.review.toggle_viewed_current();
    assert!(
        pane2
            .review
            .active_session()
            .unwrap()
            .is_file_viewed("beta.rs")
    );

    pane2.review.switch_scope(ReviewScope::Auto, &mut client2);
    assert!(
        pane2
            .review
            .active_session()
            .unwrap()
            .is_file_viewed("alpha.rs")
    );
    assert!(
        pane2
            .review
            .active_session()
            .unwrap()
            .is_file_viewed("beta.rs")
    );

    // Now edit beta.rs again and refresh (`r`) -> beta.rs viewed invalidated, alpha.rs stays viewed!
    fs::write(
        repo.join("beta.rs"),
        "fn header() {}\nfn compute() -> i32 {\n    88\n}\n",
    )
    .unwrap();
    pane2
        .review
        .handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client2);
    assert!(
        pane2
            .review
            .active_session()
            .unwrap()
            .is_file_viewed("alpha.rs")
    );
    assert!(
        !pane2
            .review
            .active_session()
            .unwrap()
            .is_file_viewed("beta.rs")
    );

    // Explicit cleanup (`X` and `/review cleanup`) preserves unfinished snapshot & stale comment!
    pane2
        .review
        .handle_key(key(KeyCode::Char('X'), KeyModifiers::SHIFT), &mut client2);
    assert!(
        pane2
            .review
            .toast()
            .unwrap_or_default()
            .contains("preserved 1 unfinished, 1 comments")
    );

    // 4) Complete full review (via Phase 4 store API), commit exact reviewed contents, and verify
    //    reopening review automatically picks ReviewedSnapshot baseline with 0 changed files!
    let reviewed_snap = pane2.review.active_session().unwrap().snapshot.clone();
    let wt = reviewed_snap.checkout.worktree.clone();
    assert!(matches!(
        pane2.review.apply_review_action_completion(
            "local",
            "t1",
            "stale-snapshot-id",
            ReviewActionKind::MarkReviewed,
            Vec::new(),
            8999,
        ),
        Err(ReviewError::Conflict(_))
    ));
    assert_eq!(
        pane2.review.active_session().unwrap().snapshot.snapshot_id,
        reviewed_snap.snapshot_id
    );
    pane2
        .review
        .apply_review_action_completion(
            "local",
            "t1",
            &reviewed_snap.snapshot_id,
            ReviewActionKind::MarkReviewed,
            Vec::new(),
            9000,
        )
        .unwrap();
    commit_all(&repo, "commit reviewed contents");

    // Simulate restart in a brand new ThreadPane.
    let state3 = WorkspaceState::load_from_path(&state_path).unwrap();
    let mut client3 = StandaloneHubClient::new(Box::new(make_feature_env(&repo, "t1")));
    let mut pane3 = ThreadPane::new_with_state(
        "standalone".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        state3,
    );
    pane3.standalone_mode = true;
    pane3.sync_initial(&mut client3).unwrap();
    pane3
        .open_review_entrypoint(None, None, &mut client3)
        .unwrap();

    let sess3 = pane3.review.active_session().unwrap();
    assert_eq!(
        sess3.snapshot.comparison.baseline_source,
        BaselineSource::ReviewedSnapshot
    );
    assert!(sess3.snapshot.files.is_empty());

    // Subsequent edit shows only the delta!
    fs::write(repo.join("delta.rs"), "pub fn delta() {}\n").unwrap();
    pane3.review.refresh_active(&mut client3);
    let paths: Vec<_> = pane3
        .review
        .active_session()
        .unwrap()
        .snapshot
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(paths, vec!["delta.rs"]);

    // Verify cleanup on disk preserves reviewed_baseline.
    pane3.review.open = false;
    pane3
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut client3)
        .unwrap();
    for ch in "review cleanup".chars() {
        pane3
            .handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client3)
            .unwrap();
    }
    pane3
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client3)
        .unwrap();
    let loaded = load_thread_review_at(&store_dir, "local", "proj", "t1", &wt)
        .unwrap()
        .unwrap();
    assert!(loaded.record.reviewed_baseline.is_some());
}

#[test]
fn tmux_review_pane_restart_persists_state_auto_baseline_and_surfaces_subscribe_errors() {
    let dir = TempDirGuard::new("tmux-p3");
    let repo = dir.path().join("repo");
    setup_feature_repo(&repo);
    let store_dir = dir.path().join("review-state");
    let prefs_file = dir.path().join("review-prefs.json");
    let sock = dir.path().join("hub.sock");

    // 1) Astra note: BindClientWindow / SubscribeReview errors must surface visibly in ReviewPane.
    let mut err_client = RecordingClient {
        requests: vec![],
        responses: VecDeque::from([Ok(HubResponse::Error("pane not bound in window".into()))]),
        fallback: Box::new(StandaloneHubClient::new(Box::new(make_feature_env(
            &repo, "t1",
        )))),
    };
    let mut err_pane = ReviewPane::new("review-1".into(), &Config::default())
        .with_store_dir(Some(store_dir.clone()));
    err_pane.tmux_pane_id = None;
    let err = err_pane
        .sync_initial("local", Some("t1"), None, &mut err_client)
        .unwrap_err();
    assert!(err.contains("pane not bound in window"));
    let mut err_term = Terminal::new(TestBackend::new(80, 14)).unwrap();
    err_term
        .draw(|f| err_pane.workspace.render(f, f.area()))
        .unwrap();
    assert!(buffer_text(&err_term).contains("pane not bound in window"));

    // BindClientWindow error when tmux_pane_id is Some(...) also surfaces!
    let mut bind_err_client = RecordingClient {
        requests: vec![],
        responses: VecDeque::from([Err("bind transport lost".into())]),
        fallback: Box::new(StandaloneHubClient::new(Box::new(make_feature_env(
            &repo, "t1",
        )))),
    };
    let mut bind_err_pane = ReviewPane::new("review-1".into(), &Config::default())
        .with_store_dir(Some(store_dir.clone()));
    bind_err_pane.tmux_pane_id = Some("%99".into());
    let bind_err = bind_err_pane
        .sync_initial("local", None, None, &mut bind_err_client)
        .unwrap_err();
    assert!(bind_err.contains("bind transport lost"));
    err_term
        .draw(|f| bind_err_pane.workspace.render(f, f.area()))
        .unwrap();
    assert!(buffer_text(&err_term).contains("bind transport lost"));

    // 2) Start real HubServer + UnixSocketHubClient and run ReviewPane session #1.
    let hub_thread = start_hub(make_feature_env(&repo, "t1"), &sock);
    let mut client1 = UnixSocketHubClient::connect(&sock).unwrap();

    let mut pane1 = ReviewPane::new("review-1".into(), &Config::default())
        .with_store_dir(Some(store_dir.clone()));
    pane1.tmux_pane_id = None;
    pane1.workspace = pane1
        .workspace
        .with_prefs_path(Some(prefs_file.clone()))
        .with_change_watch(false);
    pane1
        .sync_initial("local", Some("t1"), None, &mut client1)
        .unwrap();
    assert_eq!(
        pane1.workspace.mode,
        ReviewRenderMode::TmuxPane { zoomed: false }
    );

    // Mark alpha.rs viewed, add a comment on alpha.rs, move cursor, and trigger HubEvent::Shutdown flush!
    let alpha_hdr = pane1
        .workspace
        .active_session()
        .unwrap()
        .rows
        .iter()
        .position(|r| r.path == "alpha.rs" && r.is_file_header())
        .unwrap();
    pane1.workspace.active_session_mut().unwrap().diff_cursor = alpha_hdr + 2;
    pane1.workspace.active_session_mut().unwrap().diff_scroll = alpha_hdr;
    pane1.workspace.active_session_mut().unwrap().ui_dirty = true;
    pane1
        .workspace
        .active_session_mut()
        .unwrap()
        .sync_selected_file_from_cursor();
    pane1.workspace.toggle_viewed_current();
    type_comment(&mut pane1.workspace, &mut client1, "Tmux comment");
    let snap1_id = pane1
        .workspace
        .active_session()
        .unwrap()
        .snapshot
        .snapshot_id
        .clone();

    // Quit/flush via `q` action (simulating return/close) and shut down Hub #1.
    pane1
        .workspace
        .handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE), &mut client1);
    pane1.workspace.flush_persistence().unwrap();
    drop(client1);
    stop_hub(&sock, hub_thread);

    // Edit beta.rs on disk while closed, then restart Hub #2 + ReviewPane #2!
    fs::write(
        repo.join("beta.rs"),
        "fn header() {}\nfn compute() -> i32 {\n    123\n}\n",
    )
    .unwrap();

    let sock2 = dir.path().join("hub2.sock");
    let hub_thread2 = start_hub(make_feature_env(&repo, "t1"), &sock2);
    let mut client2 = UnixSocketHubClient::connect(&sock2).unwrap();
    let mut pane2 = ReviewPane::new("review-2".into(), &Config::default())
        .with_store_dir(Some(store_dir.clone()));
    pane2.tmux_pane_id = None;
    pane2.workspace = pane2
        .workspace
        .with_prefs_path(Some(prefs_file))
        .with_change_watch(false);
    pane2
        .sync_initial("local", Some("t1"), None, &mut client2)
        .unwrap();

    {
        let sess2 = pane2.workspace.active_session().unwrap();
        assert_eq!(sess2.snapshot.snapshot_id, snap1_id);
        assert!(sess2.is_file_viewed("alpha.rs"));
        assert_eq!(sess2.comments.len(), 1);
        assert_eq!(sess2.comments[0].body, "Tmux comment");
        assert_eq!(sess2.diff_cursor, alpha_hdr + 2);
        assert_eq!(sess2.diff_scroll, alpha_hdr);
    }

    // Complete full review, commit unchanged reviewed contents, and verify automatic ReviewedSnapshot baseline!
    let refreshed_snap = {
        pane2.workspace.refresh_active(&mut client2);
        pane2.workspace.active_session().unwrap().snapshot.clone()
    };
    record_review_action_at(
        &store_dir,
        &refreshed_snap,
        ReviewActionKind::MarkReviewed,
        Vec::new(),
        9999,
    )
    .unwrap();
    pane2.workspace.sessions.clear();
    commit_all(&repo, "commit tmux reviewed");

    let mut pane3 =
        ReviewPane::new("review-3".into(), &Config::default()).with_store_dir(Some(store_dir));
    pane3.tmux_pane_id = None;
    pane3
        .sync_initial("local", Some("t1"), None, &mut client2)
        .unwrap();
    let sess3 = pane3.workspace.active_session().unwrap();
    assert_eq!(
        sess3.snapshot.comparison.baseline_source,
        BaselineSource::ReviewedSnapshot
    );
    assert!(sess3.snapshot.files.is_empty());

    drop(client2);
    stop_hub(&sock2, hub_thread2);
}

#[test]
fn background_change_watch_notifies_without_blocking_render_and_in_memory_tests_stay_isolated() {
    let dir = TempDirGuard::new("watch-bg");
    let repo = dir.path().join("repo");
    setup_feature_repo(&repo);

    // WorkspaceState::in_memory() disables disk persistence completely.
    let mut pane = ThreadPane::new_with_state(
        "test".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    assert!(!pane.review.is_store_enabled());
    assert!(pane.review.store_dir.is_none());

    let mut client = StandaloneHubClient::new(Box::new(make_feature_env(&repo, "t1")));
    pane.sync_initial(&mut client).unwrap();
    pane.open_review_entrypoint(None, None, &mut client)
        .unwrap();
    let snap_id = pane
        .review
        .active_session()
        .unwrap()
        .snapshot
        .snapshot_id
        .clone();

    // Modify disk and trigger non-blocking background probe.
    fs::write(repo.join("new_bg.rs"), "pub fn bg() {}\n").unwrap();
    pane.review.trigger_change_check();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while pane
        .review
        .active_session()
        .unwrap()
        .newer_changes
        .is_none()
        && std::time::Instant::now() < deadline
    {
        pane.review.poll_change_probe();
        std::thread::sleep(Duration::from_millis(10));
    }
    let notice = pane
        .review
        .active_session()
        .unwrap()
        .newer_changes
        .as_ref()
        .expect("background probe detected edit");
    assert!(notice.summary.contains("new"));
    assert_eq!(
        pane.review.active_session().unwrap().snapshot.snapshot_id,
        snap_id
    );

    // Rendering shows banner while frozen snapshot remains intact until `r`.
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| pane.review.render(f, f.area())).unwrap();
    assert!(buffer_text(&term).contains("NEWER EDITS DETECTED"));
}

#[test]
fn checkout_change_keeps_conflicting_dirty_comments_on_refresh_reopen_and_scope_switch() {
    let dir = TempDirGuard::new("dirty-checkout-change");
    let repo = dir.path().join("repo-old");
    let changed_repo = dir.path().join("repo-new");
    setup_feature_repo(&repo);
    setup_feature_repo(&changed_repo);
    let store_dir = dir.path().join("review-store");
    let sock = dir.path().join("hub-old.sock");
    let hub_thread = start_hub(make_feature_env(&repo, "t1"), &sock);
    let mut client1 = UnixSocketHubClient::connect(&sock).unwrap();

    let mut first = ReviewWorkspace::new(ReviewRenderMode::StandaloneFullscreen, false, false)
        .with_store_dir(Some(store_dir.clone()));
    first
        .open_for("local", "t1", None, None, &mut client1)
        .unwrap();
    type_comment(&mut first, &mut client1, "shared comment");
    first.flush_persistence().unwrap();

    let mut second = ReviewWorkspace::new(ReviewRenderMode::StandaloneFullscreen, false, false)
        .with_store_dir(Some(store_dir.clone()));
    second
        .open_for("local", "t1", None, None, &mut client1)
        .unwrap();
    assert_eq!(second.active_session().unwrap().comments.len(), 1);

    first.active_session_mut().unwrap().comments[0].body = "pane one edit".into();
    first.active_session_mut().unwrap().ui_dirty = true;
    second.active_session_mut().unwrap().comments[0].body = "pane two edit".into();
    second.active_session_mut().unwrap().ui_dirty = true;
    first.flush_persistence().unwrap();

    let changed_sock = dir.path().join("hub-new.sock");
    let changed_hub = start_hub(make_feature_env(&changed_repo, "t1"), &changed_sock);
    let mut changed_client = UnixSocketHubClient::connect(&changed_sock).unwrap();

    second.refresh_active(&mut changed_client);
    assert!(second.active_session().unwrap().ui_dirty);
    assert_eq!(
        second.active_session().unwrap().comments[0].body,
        "pane two edit"
    );
    assert_eq!(
        second
            .active_session()
            .unwrap()
            .snapshot
            .checkout
            .checkout_path,
        fs::canonicalize(&repo).unwrap()
    );
    assert!(second.active_error().is_none());

    let reopen = second.open_for("local", "t1", None, None, &mut changed_client);
    assert!(reopen.is_err());
    assert_eq!(
        second.active_session().unwrap().comments[0].body,
        "pane two edit"
    );
    assert!(second.active_session().unwrap().ui_dirty);

    second.switch_scope(ReviewScope::Uncommitted, &mut changed_client);
    assert_eq!(
        second.active_session().unwrap().comments[0].body,
        "pane two edit"
    );
    assert!(second.active_session().unwrap().ui_dirty);

    let HubResponse::ThreadCheckout(changed_checkout) = changed_client
        .request(HubRequest::ResolveThreadCheckout {
            env_id: "local".into(),
            thread_id: "t1".into(),
        })
        .unwrap()
    else {
        panic!("expected changed checkout");
    };
    assert!(
        load_thread_review_at(
            &store_dir,
            &changed_checkout.env_id,
            &changed_checkout.project_id,
            &changed_checkout.thread_id,
            &changed_checkout.worktree,
        )
        .unwrap()
        .is_none(),
        "old checkout comments must not be written into the changed checkout"
    );

    drop(client1);
    stop_hub(&sock, hub_thread);
    drop(changed_client);
    stop_hub(&changed_sock, changed_hub);
}
