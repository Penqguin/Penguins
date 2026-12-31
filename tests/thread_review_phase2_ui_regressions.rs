//! Phase 2 UI regressions: standalone pin isolation, failed initial capture recovery,
//! error-variant handling, stale-origin prevention, and narrow header pin reservation.

mod review_support;

use penguins::config::Config;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::review::ReviewScope;
use penguins::state::WorkspaceState;
use penguins::tui::review::{ReviewPane, ReviewRenderMode, ReviewWorkspace};
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::{PaneFocus, ThreadPane};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use review_support::*;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as SysCommand;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = Path::new("/tmp").join(format!(
            "penguins-p2-reg-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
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

fn git(dir: &Path, args: &[&str]) {
    let out = SysCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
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
}

fn init_repo(dir: &Path, file: &str, contents: &str) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join(file), "initial\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);
    fs::write(dir.join(file), contents).unwrap();
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

struct MultiCheckoutEnv {
    env_id: String,
    projects: Vec<ProjectRecord>,
    threads: Vec<ThreadShellRecord>,
    snapshots: BTreeMap<String, ThreadSnapshotData>,
}

impl Environment for MultiCheckoutEnv {
    fn id(&self) -> &str {
        &self.env_id
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.env_id.clone(),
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
        Ok(vec![BranchInfo {
            name: "main".into(),
            is_default: true,
            is_remote: false,
        }])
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
        Ok("t-new".into())
    }
    fn send_message(
        &mut self,
        thread_id: &str,
        _text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        Ok(SendResult {
            thread_id: thread_id.into(),
            run_id: Some("run-1".into()),
            queued: false,
        })
    }
    fn interrupt_turn(
        &mut self,
        _thread_id: &str,
        _run_id: &str,
        _hold_queue: bool,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn respond_request(
        &mut self,
        _thread_id: &str,
        _request_id: &str,
        _response: RequestResponse,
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
    fn edit_queued_message(&mut self, _: &str, _: &str, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn cancel_queued_message(&mut self, _: &str, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn resume_held_queue(&mut self, _: &str) -> Result<(), EnvironmentError> {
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
}

fn make_thread_entry(
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    title: &str,
    root: &Path,
    run_id: &str,
) -> (ProjectRecord, ThreadShellRecord, ThreadSnapshotData) {
    let root_s = root.to_string_lossy().into_owned();
    let proj = ProjectRecord {
        id: project_id.into(),
        title: format!("Proj {project_id}"),
        workspace_root: root_s.clone(),
        archived: false,
    };
    let meta = make_meta(env_id, project_id, thread_id, title);
    let mut snap = make_snap(
        meta.clone(),
        &format!("Completed work on {title}"),
        AttentionState::Idle,
    );
    snap.project_root = root_s;
    snap.messages = vec![
        TranscriptMessage {
            id: format!("u-{thread_id}"),
            role: "user".into(),
            text: format!("Do {title}"),
            run_id: Some(run_id.into()),
            streaming: false,
        },
        TranscriptMessage {
            id: format!("a-{thread_id}"),
            role: "assistant".into(),
            text: format!("Finished {title}"),
            run_id: Some(run_id.into()),
            streaming: false,
        },
    ];
    snap.activity = vec![ActivityEntry {
        id: format!("act-{thread_id}"),
        run_id: run_id.into(),
        ordinal: 1,
        status: "completed".into(),
        kind: ActivityEntryKind::FileChange {
            verb: "Edited".into(),
            paths: vec![format!("{thread_id}.rs")],
        },
    }];
    let record = ThreadShellRecord {
        meta,
        pending_request_ids: vec![],
        queued_count: 0,
        last_run_failed: false,
    };
    (proj, record, snap)
}

#[test]
fn standalone_pin_isolation_across_all_entrypoints_and_unpin_follow() {
    let dir = TempDirGuard::new("pin-iso");
    let repo_a = dir.path().join("repo_a");
    let repo_b = dir.path().join("repo_b");
    let repo_c = dir.path().join("repo_c");
    init_repo(&repo_a, "alpha.rs", "pub fn alpha_only() {}\n");
    init_repo(&repo_b, "beta.rs", "pub fn beta_only() {}\n");
    init_repo(&repo_c, "gamma.rs", "pub fn gamma_only() {}\n");

    let (pa, ta_rec, ta_snap) =
        make_thread_entry("local", "pa", "ta", "Thread A", &repo_a, "run-a");
    let (pb, tb_rec, tb_snap) =
        make_thread_entry("local", "pb", "tb", "Thread B", &repo_b, "run-b");
    let (pc, tc_rec, tc_snap) =
        make_thread_entry("local", "pc", "tc", "Thread C", &repo_c, "run-c");

    let env = MultiCheckoutEnv {
        env_id: "local".into(),
        projects: vec![pa, pb, pc],
        threads: vec![ta_rec, tb_rec, tc_rec],
        snapshots: BTreeMap::from([
            ("ta".into(), ta_snap),
            ("tb".into(), tb_snap),
            ("tc".into(), tc_snap),
        ]),
    };
    let mut client = RecordingClient {
        requests: vec![],
        responses: VecDeque::new(),
        fallback: Box::new(StandaloneHubClient::new(Box::new(env))),
    };

    let mut pane = ThreadPane::new_with_state(
        "standalone".into(),
        "local".into(),
        Some("ta".into()),
        Some("pa".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.standalone_mode = true;
    pane.sync_initial(&mut client).unwrap();

    // Open review on Thread A and pin it.
    pane.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    pane.handle_key(key(KeyCode::Char('P'), KeyModifiers::SHIFT), &mut client)
        .unwrap();
    assert!(pane.review.pinned);
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );

    // Esc closes review overlay while keeping pin and origin on Thread A.
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(!pane.review.is_open());
    assert!(pane.review.pinned);

    // Switch ThreadPane to Thread B.
    pane.switch_thread(
        "local".into(),
        Some("tb".into()),
        Some("pb".into()),
        &mut client,
    )
    .unwrap();

    let mut term = Terminal::new(TestBackend::new(100, 26)).unwrap();

    // 1) Ctrl+R on Thread B must reopen pinned Thread A (not replace A with B).
    pane.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    assert!(pane.review.pinned);
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    assert_eq!(
        pane.review
            .follow_target
            .as_ref()
            .map(|o| o.thread_id.as_str()),
        Some("tb")
    );
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let screen = buffer_text(&term);
    assert!(screen.contains("Thread A (ta)"), "{screen}");
    assert!(screen.contains("[PINNED]"), "{screen}");
    assert!(screen.contains("alpha.rs"), "{screen}");
    assert!(!screen.contains("beta.rs"), "{screen}");
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();

    // 2) `/review uncommitted` on Thread B keeps pinned Thread A and its Auto scope intact.
    pane.composer.set_draft("/review uncommitted");
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    assert_eq!(
        pane.review.active_session().unwrap().scope,
        ReviewScope::Auto
    );
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();

    // 3) Completed Turn `r` and click hitbox on Thread B keep pinned Thread A.
    pane.focus = PaneFocus::Transcript;
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let transcript_buf = buffer_text(&term);
    let click_row = transcript_buf
        .lines()
        .position(|line| line.contains("[Review Turn · r]"))
        .expect("Review Turn row must render on Thread B") as u16;
    pane.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    assert!(
        pane.review
            .active_session()
            .unwrap()
            .fallback_turn_id
            .is_none()
    );
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();

    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: click_row,
            modifiers: KeyModifiers::NONE,
        },
        &mut client,
    )
    .unwrap();
    assert!(pane.review.is_open());
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();

    // 4) Command Palette OpenReview on Thread B keeps pinned Thread A.
    pane.focus = PaneFocus::Composer;
    pane.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    for ch in "review".chars() {
        pane.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();

    // 5) Narrow Left Sidebar overlay (`d` and `Ctrl+R`) keeps pinned Thread A and updates follow_target.
    let mut narrow_term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    narrow_term.draw(|f| pane.render(f, f.area())).unwrap();
    pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    pane.left_sidebar_overlay
        .as_mut()
        .unwrap()
        .select_thread("tc");
    pane.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    assert_eq!(
        pane.review
            .follow_target
            .as_ref()
            .map(|o| o.thread_id.as_str()),
        Some("tc")
    );
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();

    // 6) HubEvent::OpenReviewTarget respects pin and reopens pinned A.
    pane.apply_hub_event(
        HubEvent::OpenReviewTarget {
            env_id: "local".into(),
            thread_id: "tb".into(),
            scope: None,
            fallback_turn_id: None,
        },
        &mut client,
    )
    .unwrap();
    assert!(pane.review.is_open());
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    assert_eq!(
        pane.review
            .follow_target
            .as_ref()
            .map(|o| o.thread_id.as_str()),
        Some("tb")
    );
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();

    // 7) Switching threads while review is closed tracks latest selected thread (`tc`) so unpinning follows `tc`.
    pane.switch_thread(
        "local".into(),
        Some("tc".into()),
        Some("pc".into()),
        &mut client,
    )
    .unwrap();
    pane.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    pane.handle_key(key(KeyCode::Char('P'), KeyModifiers::SHIFT), &mut client)
        .unwrap();
    assert!(!pane.review.pinned);
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("tc")
    );
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let unpinned_screen = buffer_text(&term);
    assert!(
        unpinned_screen.contains("Thread C (tc)"),
        "{unpinned_screen}"
    );
    assert!(unpinned_screen.contains("[FOLLOWING]"), "{unpinned_screen}");
    assert!(unpinned_screen.contains("gamma.rs"), "{unpinned_screen}");

    // 8) Pin on Thread C, Esc, switch to `+ New Thread` (None), Ctrl+R still reopens pinned C.
    pane.handle_key(key(KeyCode::Char('P'), KeyModifiers::SHIFT), &mut client)
        .unwrap();
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    pane.switch_thread("local".into(), None, Some("pc".into()), &mut client)
        .unwrap();
    pane.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("tc")
    );
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();

    // 9) Remote thread selected while pinned keeps local pinned origin; unpinning enforces remote refusal.
    let mut rt_meta = make_meta("remote-1", "rp", "rt", "Remote Thread");
    rt_meta.branch = Some("main".into());
    let rt_snap = make_snap(rt_meta, "remote work", AttentionState::Idle);
    client
        .responses
        .push_back(Ok(HubResponse::Thread(Some(rt_snap))));
    pane.switch_thread(
        "remote-1".into(),
        Some("rt".into()),
        Some("rp".into()),
        &mut client,
    )
    .unwrap();
    pane.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("tc")
    );
    client.responses.push_back(Ok(HubResponse::Error(
        "Local review is unavailable for Environment `remote-1` (remote review is deferred; zero local fallback).".into(),
    )));
    pane.handle_key(key(KeyCode::Char('P'), KeyModifiers::SHIFT), &mut client)
        .unwrap();
    assert!(!pane.review.pinned);
    assert_eq!(
        pane.review.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("rt")
    );
    assert!(pane.review.active_session().is_none());
    assert!(
        pane.review
            .active_error()
            .unwrap_or_default()
            .contains("remote review is deferred")
    );
}

#[test]
fn failed_initial_tmux_capture_recovers_on_follow_refresh_and_error_variants() {
    let dir = TempDirGuard::new("tmux-recover");
    let missing_repo = dir.path().join("missing_until_fixed");
    let valid_repo = dir.path().join("valid_repo");
    init_repo(&valid_repo, "valid.rs", "pub fn valid_change() {}\n");

    let (p_bad, t_bad_rec, t_bad_snap) = make_thread_entry(
        "local",
        "p_bad",
        "t_bad",
        "Missing Checkout",
        &missing_repo,
        "run-bad",
    );
    let (p_good, t_good_rec, t_good_snap) = make_thread_entry(
        "local",
        "p_good",
        "t_good",
        "Valid Checkout",
        &valid_repo,
        "run-good",
    );

    let env = MultiCheckoutEnv {
        env_id: "local".into(),
        projects: vec![p_bad, p_good],
        threads: vec![t_bad_rec, t_good_rec],
        snapshots: BTreeMap::from([("t_bad".into(), t_bad_snap), ("t_good".into(), t_good_snap)]),
    };
    let mut client = RecordingClient {
        requests: vec![],
        responses: VecDeque::new(),
        fallback: Box::new(StandaloneHubClient::new(Box::new(env))),
    };

    // 1) Initial tmux capture fails with unavailable local checkout -> open stays true and follow works!
    let mut pane = ReviewPane::new("review-1".into(), &Config::default());
    pane.workspace.persist_layout = false;
    pane.sync_initial("local", Some("t_bad"), None, &mut client)
        .unwrap();
    assert!(
        pane.workspace.is_open(),
        "failed initial tmux capture must not disable follow by leaving open=false"
    );
    assert_eq!(
        pane.workspace.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("t_bad")
    );
    assert!(pane.workspace.active_session().is_none());
    assert!(pane.workspace.active_error().is_some());

    // Selecting a valid thread via FollowReviewTarget recovers cleanly.
    pane.apply_hub_event(
        HubEvent::FollowReviewTarget {
            env_id: "local".into(),
            thread_id: "t_good".into(),
        },
        &mut client,
    );
    assert_eq!(
        pane.workspace.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("t_good")
    );
    assert!(pane.workspace.active_error().is_none());
    assert!(pane.workspace.active_session().is_some());

    // 2) Switching from valid t_good to failing t_bad with Err(...) and Ok(HubResponse::Ok)
    // must update origin and NEVER show stale t_good session data!
    client
        .responses
        .push_back(Err("ipc socket disconnected".into()));
    pane.apply_hub_event(
        HubEvent::FollowReviewTarget {
            env_id: "local".into(),
            thread_id: "t_bad".into(),
        },
        &mut client,
    );
    assert!(pane.workspace.is_open());
    assert_eq!(
        pane.workspace.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("t_bad")
    );
    assert!(pane.workspace.active_session().is_none());
    assert_eq!(
        pane.workspace.active_error(),
        Some("ipc socket disconnected")
    );

    // Refresh (`r`) rejects an unexpected checkout response and keeps active_session None.
    client.responses.push_back(Ok(HubResponse::Ok));
    pane.workspace
        .handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(pane.workspace.active_session().is_none());
    assert!(
        pane.workspace
            .active_error()
            .unwrap_or_default()
            .contains("Unexpected Hub response")
    );

    // 3) Create missing checkout on disk and press `r` -> recovers cleanly!
    init_repo(&missing_repo, "recovered.rs", "pub fn recovered() {}\n");
    pane.workspace
        .handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(pane.workspace.active_error().is_none());
    let sess = pane.workspace.active_session().expect("recovered session");
    assert!(sess.snapshot.files.iter().any(|f| f.path == "recovered.rs"));

    // 4) Returning to previously cached t_good after t_good fails on refresh must NOT restore stale t_good.
    pane.apply_hub_event(
        HubEvent::FollowReviewTarget {
            env_id: "local".into(),
            thread_id: "t_good".into(),
        },
        &mut client,
    );
    assert!(pane.workspace.active_session().is_some());
    client.responses.push_back(Ok(client
        .fallback
        .request(HubRequest::ResolveThreadCheckout {
            env_id: "local".into(),
            thread_id: "t_good".into(),
        })
        .unwrap()));
    client
        .responses
        .push_back(Ok(HubResponse::Error("checkout removed".into())));
    pane.workspace
        .handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(pane.workspace.active_session().is_none());
    assert_eq!(pane.workspace.active_error(), Some("checkout removed"));

    pane.apply_hub_event(
        HubEvent::FollowReviewTarget {
            env_id: "local".into(),
            thread_id: "t_bad".into(),
        },
        &mut client,
    );
    assert!(pane.workspace.active_session().is_some());

    // Switching back to t_good while t_good is still failing stays errored (not stale cached session).
    client.responses.push_back(Ok(client
        .fallback
        .request(HubRequest::ResolveThreadCheckout {
            env_id: "local".into(),
            thread_id: "t_good".into(),
        })
        .unwrap()));
    client
        .responses
        .push_back(Ok(HubResponse::Error("still unavailable".into())));
    pane.apply_hub_event(
        HubEvent::FollowReviewTarget {
            env_id: "local".into(),
            thread_id: "t_good".into(),
        },
        &mut client,
    );
    assert!(pane.workspace.active_session().is_none());
    assert_eq!(pane.workspace.active_error(), Some("still unavailable"));

    // Re-selecting t_good once valid recovers.
    pane.apply_hub_event(
        HubEvent::FollowReviewTarget {
            env_id: "local".into(),
            thread_id: "t_good".into(),
        },
        &mut client,
    );
    assert!(pane.workspace.active_error().is_none());
    assert!(pane.workspace.active_session().is_some());

    // 5) Initial capture with explicit scope & fallback_turn_id failing preserves them on refresh recovery,
    // and initial Err(_) / Ok(_) error variants in TmuxPane mode still leave open=true and followable.
    let missing_repo2 = dir.path().join("missing_2");
    let (p_bad2, t_bad2_rec, t_bad2_snap) = make_thread_entry(
        "local",
        "p_bad2",
        "t_bad2",
        "Scoped Missing",
        &missing_repo2,
        "run-b2",
    );
    let env2 = MultiCheckoutEnv {
        env_id: "local".into(),
        projects: vec![p_bad2],
        threads: vec![t_bad2_rec],
        snapshots: BTreeMap::from([("t_bad2".into(), t_bad2_snap)]),
    };
    let mut client2 = RecordingClient {
        requests: vec![],
        responses: VecDeque::from([Err("initial transport failure".into())]),
        fallback: Box::new(StandaloneHubClient::new(Box::new(env2))),
    };
    let mut ws = ReviewWorkspace::new(ReviewRenderMode::TmuxPane { zoomed: false }, false, false);
    assert!(ws.is_open());
    assert!(
        ws.open_for(
            "local",
            "t_bad2",
            Some(ReviewScope::Uncommitted),
            Some("turn-99".into()),
            &mut client2,
        )
        .is_err()
    );
    assert!(ws.is_open());
    assert_eq!(
        ws.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("t_bad2")
    );
    assert_eq!(ws.active_error(), Some("initial transport failure"));

    init_repo(&missing_repo2, "scoped.rs", "pub fn scoped() {}\n");
    ws.refresh_active(&mut client2);
    assert!(ws.active_error().is_none());
    let recovered = ws.active_session().unwrap();
    assert_eq!(recovered.scope, ReviewScope::Uncommitted);
    assert_eq!(recovered.fallback_turn_id.as_deref(), Some("turn-99"));

    // 6) Remote refusal stays active when following to remote thread and in closed standalone mode.
    client2.responses.push_back(Ok(HubResponse::Error(
        "Local review is unavailable for Environment `remote-1` (remote review is deferred; zero local fallback).".into(),
    )));
    ws.follow_thread("remote-1", "rt", &mut client2);
    assert!(ws.active_session().is_none());
    assert!(
        ws.active_error()
            .unwrap_or_default()
            .contains("remote review is deferred")
    );

    let mut closed_ws = ReviewWorkspace::new(ReviewRenderMode::StandaloneFullscreen, false, false);
    client2.responses.push_back(Ok(HubResponse::Error(
        "Local review is unavailable for Environment `remote-1` (remote review is deferred; zero local fallback).".into(),
    )));
    assert!(
        closed_ws
            .open_for("remote-1", "rt", None, None, &mut client2)
            .is_err()
    );
    assert!(!closed_ws.is_open());
}

#[test]
fn narrow_headers_reserve_visible_pin_state_and_error_panel_pin_state() {
    let dir = TempDirGuard::new("narrow-hdr");
    let repo = dir.path().join("repo");
    init_repo(&repo, "file.rs", "pub fn changed() {}\n");

    let long_title = "Implement comprehensive end-to-end review workflow isolation";
    let (proj, rec, snap) =
        make_thread_entry("local", "proj", "thread-abcdef", long_title, &repo, "run-1");
    let env = MultiCheckoutEnv {
        env_id: "local".into(),
        projects: vec![proj],
        threads: vec![rec],
        snapshots: BTreeMap::from([("thread-abcdef".into(), snap)]),
    };
    let mut client = StandaloneHubClient::new(Box::new(env));

    for mode in [
        ReviewRenderMode::StandaloneFullscreen,
        ReviewRenderMode::TmuxPane { zoomed: false },
    ] {
        let mut ws = ReviewWorkspace::new(mode, false, false);
        ws.open_for("local", "thread-abcdef", None, None, &mut client)
            .unwrap();

        for width in [60u16, 48, 36, 28] {
            let mut term = Terminal::new(TestBackend::new(width, 16)).unwrap();
            ws.pinned = false;
            term.draw(|f| ws.render(f, f.area())).unwrap();
            let following_txt = buffer_text(&term);
            let row0 = following_txt.lines().next().unwrap_or_default();
            assert!(
                row0.contains("[FOLLOWING]"),
                "width={width} row0 missing [FOLLOWING]: {row0}"
            );
            assert!(
                row0.contains("Review"),
                "width={width} row0 missing Review: {row0}"
            );

            ws.pinned = true;
            term.draw(|f| ws.render(f, f.area())).unwrap();
            let pinned_txt = buffer_text(&term);
            let row0_pin = pinned_txt.lines().next().unwrap_or_default();
            assert!(
                row0_pin.contains("[PINNED]"),
                "width={width} row0 missing [PINNED]: {row0_pin}"
            );
            assert!(
                row0_pin.contains("Review"),
                "width={width} row0 missing Review: {row0_pin}"
            );
        }
    }

    // Error panel at narrow width also shows pin state.
    let mut err_ws =
        ReviewWorkspace::new(ReviewRenderMode::TmuxPane { zoomed: false }, false, false);
    let mut err_client = RecordingClient {
        requests: vec![],
        responses: VecDeque::from([Ok(HubResponse::Error("checkout unavailable".into()))]),
        fallback: Box::new(client),
    };
    let _ = err_ws.open_for("local", "missing-t", None, None, &mut err_client);
    let mut term = Terminal::new(TestBackend::new(44, 14)).unwrap();
    term.draw(|f| err_ws.render(f, f.area())).unwrap();
    assert!(buffer_text(&term).contains("[FOLLOWING]"));

    err_ws.pinned = true;
    term.draw(|f| err_ws.render(f, f.area())).unwrap();
    assert!(buffer_text(&term).contains("[PINNED]"));
}
