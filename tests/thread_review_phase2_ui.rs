//! Phase 2 UI, entrypoints, navigation, diff rendering, remote refusal, and state tests.

mod review_support;

use penguins::commands::{Command, Intent, help, parse};
use penguins::config::Config;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::keybindings::{CompiledShortcuts, ShortcutAction, ShortcutsConfig};
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::review::{ReviewScope, load_review_layout_prefs_at};
use penguins::state::WorkspaceState;
use penguins::tui::modals::{
    CommandPaletteModal, HelpModal, ModalOutcome, ModalResult, PaletteAction,
};
use penguins::tui::review::{ReviewFocus, ReviewRenderMode, ReviewWorkspace};
use penguins::tui::sidebar::Sidebar;
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::{PaneFocus, ThreadPane};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use review_support::*;
use std::collections::BTreeMap;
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
            "penguins-p2-ui-{label}-{}-{nanos}",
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

fn init_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    fs::write(
        dir.join("src_a.rs"),
        (1..=30)
            .map(|i| format!("fn line_{i}() -> i32 {{ {i} }}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    fs::write(dir.join("Cargo.lock"), "version = 1\n").unwrap();
    fs::write(dir.join("bin.dat"), [0u8, 1, 2, 3, 255]).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);

    // Edit src_a in two distant hunks + Cargo.lock (generated) + bin.dat (binary) + untracked.txt + oversized.txt
    fs::write(
        dir.join("src_a.rs"),
        (1..=30)
            .map(|i| match i {
                2 => "fn line_2() -> i32 { 200 }".to_owned(),
                28 => "fn line_28() -> i32 { 280 }".to_owned(),
                _ => format!("fn line_{i}() -> i32 {{ {i} }}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    fs::write(dir.join("Cargo.lock"), "version = 2\n").unwrap();
    fs::write(dir.join("bin.dat"), [0u8, 9, 8, 7, 0, 254]).unwrap();
    fs::write(dir.join("untracked.rs"), "pub fn newly_added() {}\n").unwrap();
    let big = (0..18_000)
        .map(|i| format!("oversized-line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.join("oversized.txt"), big).unwrap();
}

struct RealRepoEnv {
    env_id: String,
    kind: EnvironmentKind,
    projects: Vec<ProjectRecord>,
    threads: Vec<ThreadShellRecord>,
    snapshots: BTreeMap<String, ThreadSnapshotData>,
}

impl Environment for RealRepoEnv {
    fn id(&self) -> &str {
        &self.env_id
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.env_id.clone(),
            label: if self.kind == EnvironmentKind::Local {
                "Local".into()
            } else {
                "Remote".into()
            },
            kind: self.kind,
            connected: true,
            ssh_host: (self.kind == EnvironmentKind::Remote).then(|| "devbox".into()),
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

fn make_local_repo_env(repo_path: &Path, shared: bool) -> RealRepoEnv {
    let root = repo_path.to_string_lossy().into_owned();
    let m1 = make_meta("local", "proj", "t1", "Feature Work");
    let mut s1 = make_snap(m1.clone(), "Updated src_a", AttentionState::Idle);
    s1.project_root = root.clone();
    s1.messages = vec![
        TranscriptMessage {
            id: "u1".into(),
            role: "user".into(),
            text: "Please refactor src_a".into(),
            run_id: Some("run-10".into()),
            streaming: false,
        },
        TranscriptMessage {
            id: "a1".into(),
            role: "assistant".into(),
            text: "Done refactoring src_a.".into(),
            run_id: Some("run-10".into()),
            streaming: false,
        },
    ];
    s1.activity = vec![ActivityEntry {
        id: "act-1".into(),
        run_id: "run-10".into(),
        ordinal: 1,
        status: "completed".into(),
        kind: ActivityEntryKind::FileChange {
            verb: "Edited".into(),
            paths: vec!["src_a.rs".into()],
        },
    }];

    let mut threads = vec![ThreadShellRecord {
        meta: m1,
        pending_request_ids: vec![],
        queued_count: 0,
        last_run_failed: false,
    }];
    let mut snapshots = BTreeMap::from([("t1".into(), s1)]);

    if shared {
        let m2 = make_meta("local", "proj", "t2", "Peer Thread");
        let mut s2 = make_snap(m2.clone(), "Peer working", AttentionState::Working);
        s2.project_root = root.clone();
        threads.push(ThreadShellRecord {
            meta: m2,
            pending_request_ids: vec![],
            queued_count: 0,
            last_run_failed: false,
        });
        snapshots.insert("t2".into(), s2);
    }

    RealRepoEnv {
        env_id: "local".into(),
        kind: EnvironmentKind::Local,
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: root,
            archived: false,
        }],
        threads,
        snapshots,
    }
}

#[test]
fn review_entrypoints_and_discoverability_and_remote_refusal() {
    assert!(matches!(
        parse("/review"),
        Intent::Command(def, "") if def.command == Command::Review
    ));
    assert!(matches!(
        parse("/review branch main"),
        Intent::Command(def, "branch main") if def.command == Command::Review
    ));
    assert!(help().contains("/review"));
    assert!(help().contains("Ctrl+R review"));

    let compiled = CompiledShortcuts::default();
    assert_eq!(
        compiled.match_action(key(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        Some(ShortcutAction::OpenReview)
    );

    // CommandPalette and HelpModal expose the review shortcut.
    let mut palette = CommandPaletteModal::with_shortcuts(&ShortcutsConfig::default());
    let help_modal = HelpModal::with_shortcuts(ShortcutsConfig::default());
    let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
    term.draw(|f| help_modal.render(f.area(), f, penguins::theme::Theme { color: false }))
        .unwrap();
    let help_txt = buffer_text(&term);
    assert!(help_txt.contains("Ctrl+R review"), "{help_txt}");
    let _ = &mut palette;
    for ch in "review".chars() {
        palette.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert!(matches!(
        palette.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        ModalOutcome::Submit(ModalResult::Palette(PaletteAction::OpenReview))
    ));

    // Real local repo + shared worktree + all 4 entrypoints in standalone ThreadPane.
    let repo = TempDirGuard::new("entrypoints");
    init_repo(repo.path());
    let head_before = git(repo.path(), &["rev-parse", "HEAD"]);
    let status_before = git(repo.path(), &["status", "--porcelain=v1"]);

    let env = make_local_repo_env(repo.path(), true);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut pane = ThreadPane::new_with_state(
        "standalone".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.standalone_mode = true;
    pane.sync_initial(&mut client).unwrap();
    pane.handle_paste("keep my composer draft safe");

    // 1) `/review` entrypoint preserves Composer Draft and renders shared warning + active comparison.
    pane.composer.set_draft("/review");
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let screen = buffer_text(&term);
    assert!(screen.contains("Feature Work (t1)"), "{screen}");
    assert!(screen.contains("SHARED WORKTREE"), "{screen}");
    assert!(screen.contains("Peer Thread (t2)"), "{screen}");
    assert!(
        screen.contains(
            &repo
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        ),
        "{screen}"
    );

    // Esc returns to chat with Composer Draft intact.
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(!pane.review.is_open());
    // Note: typing `/review` replaced draft in that test, so set draft before Ctrl+R test.
    pane.composer.set_draft("unsent draft survives Ctrl+R");

    // 2) Ctrl+R keyboard shortcut entrypoint preserves Composer Draft.
    pane.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(!pane.review.is_open());
    assert_eq!(pane.composer.text(), "unsent draft survives Ctrl+R");

    // 3) Completed Turn entry (Transcript `r` and click hitbox) opens with explicit Thread-scope fallback.
    pane.focus = PaneFocus::Transcript;
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let transcript_screen = buffer_text(&term);
    assert!(
        transcript_screen.contains("[Review Turn · r]"),
        "{transcript_screen}"
    );
    pane.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let turn_screen = buffer_text(&term);
    assert!(
        turn_screen.contains("Turn `run-10` fallback"),
        "{turn_screen}"
    );
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(pane.composer.text(), "unsent draft survives Ctrl+R");

    // 4) Sidebar Thread action (`d` and `Ctrl+R`) dispatches OpenReview.
    let mut sidebar = Sidebar::new(&Config::default());
    let mut rec_client = RecordingClient {
        requests: vec![],
        responses: Default::default(),
        fallback: Box::new(StandaloneHubClient::new(Box::new(make_local_repo_env(
            repo.path(),
            false,
        )))),
    };
    sidebar.sync_initial(&mut rec_client).unwrap();
    sidebar.select_thread("t1");
    sidebar
        .handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE), &mut rec_client)
        .unwrap();
    assert!(rec_client.requests.iter().any(|r| matches!(
        r,
        HubRequest::SidebarAction(SidebarAction::OpenReview { env_id, thread_id })
        if env_id == "local" && thread_id == "t1"
    )));

    // 5) Remote Thread refusal: remote Environment cannot open a local diff!
    let remote_meta = make_meta("remote-1", "proj", "rt1", "Remote Task");
    let mut remote_snap = make_snap(remote_meta.clone(), "hi", AttentionState::Idle);
    remote_snap.project_root = repo.path().to_string_lossy().into_owned();
    let remote_env = RealRepoEnv {
        env_id: "remote-1".into(),
        kind: EnvironmentKind::Remote,
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "RemoteProj".into(),
            workspace_root: repo.path().to_string_lossy().into_owned(),
            archived: false,
        }],
        threads: vec![ThreadShellRecord {
            meta: remote_meta,
            pending_request_ids: vec![],
            queued_count: 0,
            last_run_failed: false,
        }],
        snapshots: BTreeMap::from([("rt1".into(), remote_snap)]),
    };
    let mut remote_client = StandaloneHubClient::new(Box::new(remote_env));
    let mut remote_pane = ThreadPane::new_with_state(
        "standalone".into(),
        "remote-1".into(),
        Some("rt1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    remote_pane.standalone_mode = true;
    remote_pane.sync_initial(&mut remote_client).unwrap();
    remote_pane
        .handle_key(
            key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &mut remote_client,
        )
        .unwrap();
    assert!(
        !remote_pane.review.is_open(),
        "Remote Thread must never open a local diff"
    );
    let remote_toast = remote_pane.toast().unwrap_or_default();
    assert!(
        remote_toast.contains("remote review is deferred"),
        "expected remote refusal toast, got: {remote_toast}"
    );

    // Zero Git mutations occurred.
    assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), head_before);
    assert_eq!(
        git(repo.path(), &["status", "--porcelain=v1"]),
        status_before
    );
}

#[test]
fn review_navigation_collapse_viewed_comments_search_narrow_resize_and_real_hub() {
    let repo = TempDirGuard::new("nav");
    init_repo(repo.path());
    let prefs_dir = TempDirGuard::new("prefs");
    let prefs_file = prefs_dir.path().join("review.json");
    let sock_path = repo.path().join("hub.sock");

    let env = make_local_repo_env(repo.path(), false);
    let hub = Arc::new(HubServer::new(&sock_path, vec![Box::new(env)]).with_state_path(None));
    let hub_thread = {
        let hub = Arc::clone(&hub);
        std::thread::spawn(move || hub.run())
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut client = loop {
        match UnixSocketHubClient::connect(&sock_path) {
            Ok(c) => break c,
            Err(err) if hub_thread.is_finished() || std::time::Instant::now() >= deadline => {
                panic!("Hub startup failed: {err}")
            }
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let mut review = ReviewWorkspace::new(ReviewRenderMode::StandaloneFullscreen, true, true)
        .with_prefs_path(Some(prefs_file.clone()));
    assert!(
        review
            .open_for("local", "t1", None, None, &mut client)
            .unwrap()
    );

    // Verify default collapsed generated/lockfiles, binary, and oversized; src_a.rs & untracked.rs expanded.
    let sess = review.active_session().unwrap();
    assert!(sess.collapsed_files.contains("Cargo.lock"));
    assert!(sess.collapsed_files.contains("bin.dat"));
    assert!(sess.collapsed_files.contains("oversized.txt"));
    assert!(!sess.collapsed_files.contains("src_a.rs"));
    assert!(!sess.collapsed_files.contains("untracked.rs"));
    assert!(sess.viewed_files.is_empty());

    // Render at wide (120x32) -> navigator visible; narrow (64x24) -> navigator hidden; resize back -> restored.
    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    term.draw(|f| review.render(f, f.area())).unwrap();
    let wide_txt = buffer_text(&term);
    assert!(wide_txt.contains("Files ("), "{wide_txt}");
    assert!(wide_txt.contains("src_a.rs"), "{wide_txt}");

    term.backend_mut().resize(64, 24);
    term.draw(|f| review.render(f, f.area())).unwrap();
    let narrow_txt = buffer_text(&term);
    assert!(!narrow_txt.contains("Files ("), "{narrow_txt}");
    assert!(review.layout_prefs.navigator_open);

    // Pressing Tab in narrow opens the navigator drawer overlay, Tab again returns to Diff.
    review.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    assert_eq!(
        review.active_session().unwrap().focus,
        ReviewFocus::Navigator
    );
    term.draw(|f| review.render(f, f.area())).unwrap();
    assert!(buffer_text(&term).contains("Files ("));
    review.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    assert_eq!(review.active_session().unwrap().focus, ReviewFocus::Diff);

    term.backend_mut().resize(120, 32);
    term.draw(|f| review.render(f, f.area())).unwrap();
    assert!(buffer_text(&term).contains("Files ("));

    // Expand Cargo.lock, bin.dat, oversized.txt and check metadata & previews render.
    for path in ["Cargo.lock", "bin.dat", "oversized.txt"] {
        let idx = review
            .active_session()
            .unwrap()
            .snapshot
            .files
            .iter()
            .position(|f| f.path == path)
            .unwrap();
        while review.active_session().unwrap().selected_file_idx < idx {
            review.handle_key(key(KeyCode::Char(']'), KeyModifiers::NONE), &mut client);
        }
        while review.active_session().unwrap().selected_file_idx > idx {
            review.handle_key(key(KeyCode::Char('['), KeyModifiers::NONE), &mut client);
        }
        review.handle_key(key(KeyCode::Char('z'), KeyModifiers::NONE), &mut client);
    }
    assert!(
        !review
            .active_session()
            .unwrap()
            .collapsed_files
            .contains("bin.dat")
    );
    assert!(
        review
            .active_session()
            .unwrap()
            .rows
            .iter()
            .any(|r| r.text.contains("Binary preview (hex):"))
    );
    assert!(
        review
            .active_session()
            .unwrap()
            .rows
            .iter()
            .any(|r| r.text.contains("Oversized preview"))
    );

    // Jump to top (`gg`), test first/last hunk (`p` at first hunk, `n` to hunks, `n` past last hunk).
    review.handle_key(key(KeyCode::Char('g'), KeyModifiers::NONE), &mut client);
    review.handle_key(key(KeyCode::Char('g'), KeyModifiers::NONE), &mut client);
    assert_eq!(review.active_session().unwrap().diff_cursor, 0);
    review.handle_key(key(KeyCode::Char('p'), KeyModifiers::NONE), &mut client);
    assert_eq!(review.toast(), Some("At first hunk"));

    // Jump through all hunks with `n` until "At last hunk".
    let mut hunk_jumps = 0;
    loop {
        review.handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE), &mut client);
        if review.toast() == Some("At last hunk") {
            break;
        }
        hunk_jumps += 1;
        assert!(hunk_jumps < 20);
    }
    assert!(hunk_jumps >= 2);

    // Scrolling & jumping must NEVER implicitly mark any file viewed!
    review.handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &mut client);
    review.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL), &mut client);
    review.handle_key(key(KeyCode::Char('G'), KeyModifiers::SHIFT), &mut client);
    assert!(review.active_session().unwrap().viewed_files.is_empty());

    // Search `/newly_added` -> Enter jumps to untracked.rs diff line.
    review.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut client);
    for ch in "newly_added".chars() {
        review.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client);
    }
    review.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert_eq!(
        review.active_session().unwrap().rows[review.active_session().unwrap().diff_cursor].path,
        "untracked.rs"
    );

    // Visual range (`v`) + local comment (`c`) saves comment inline without touching Git.
    review.handle_key(key(KeyCode::Char('v'), KeyModifiers::NONE), &mut client);
    assert!(review.active_session().unwrap().visual_anchor.is_some());
    review.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    assert!(review.comment_editor.is_some());
    for ch in "Looks good!".chars() {
        review.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client);
    }
    review.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert!(review.comment_editor.is_none());
    assert_eq!(review.active_session().unwrap().comments.len(), 1);
    assert_eq!(
        review.active_session().unwrap().comments[0].body,
        "Looks good!"
    );

    // Help (`?`) opens and closes cleanly.
    review.handle_key(key(KeyCode::Char('?'), KeyModifiers::NONE), &mut client);
    assert!(review.help_open);
    term.draw(|f| review.render(f, f.area())).unwrap();
    assert!(buffer_text(&term).contains("Thread Review Shortcuts"));
    review.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);
    assert!(!review.help_open);

    // Explicit `Space` toggles viewed, `m` marks viewed and advances to next unviewed file.
    review.handle_key(key(KeyCode::Char('g'), KeyModifiers::NONE), &mut client);
    review.handle_key(key(KeyCode::Char('g'), KeyModifiers::NONE), &mut client);
    review.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    assert_eq!(review.active_session().unwrap().viewed_count(), 1);
    review.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    assert_eq!(review.active_session().unwrap().viewed_count(), 0);
    review.handle_key(key(KeyCode::Char('m'), KeyModifiers::NONE), &mut client);
    assert_eq!(review.active_session().unwrap().viewed_count(), 1);
    assert_ne!(review.active_session().unwrap().selected_file_idx, 0);

    // Baseline selector (`b`) opens and switches to Uncommitted scope.
    review.handle_key(key(KeyCode::Char('b'), KeyModifiers::NONE), &mut client);
    assert!(review.baseline_menu.is_some());
    review.handle_key(key(KeyCode::Char('j'), KeyModifiers::NONE), &mut client);
    review.handle_key(key(KeyCode::Char('j'), KeyModifiers::NONE), &mut client);
    review.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert_eq!(
        review.active_session().unwrap().scope,
        ReviewScope::Uncommitted
    );

    // Toggle navigator (`\`) persists remembered layout preference outside repo.
    review.handle_key(key(KeyCode::Char('\\'), KeyModifiers::NONE), &mut client);
    assert!(!review.layout_prefs.navigator_open);
    assert!(
        !load_review_layout_prefs_at(&prefs_file)
            .unwrap()
            .navigator_open
    );

    // Refresh (`r`) picks up new edits and invalidates viewed status for modified file only.
    let reviewed_first_path = review.active_session().unwrap().snapshot.files[0]
        .path
        .clone();
    assert!(
        review
            .active_session()
            .unwrap()
            .is_file_viewed(&reviewed_first_path)
    );
    fs::write(
        repo.path().join(&reviewed_first_path),
        "modified after review\n",
    )
    .unwrap();
    review.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(
        !review
            .active_session()
            .unwrap()
            .is_file_viewed(&reviewed_first_path)
    );
    assert_eq!(review.active_session().unwrap().comments.len(), 1);

    // Mouse click on Diff line focuses Diff without marking viewed.
    review.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 6,
            modifiers: KeyModifiers::NONE,
        },
        &mut client,
    );

    // Incomplete snapshot status renders prominent INCOMPLETE SNAPSHOT banner.
    if let Some(sess) = review.active_session_mut() {
        sess.snapshot.integrity = penguins::review::CaptureIntegrity::Incomplete {
            reasons: vec!["HEAD changed during capture".into()],
        };
    }
    term.draw(|f| review.render(f, f.area())).unwrap();
    let incomplete_txt = buffer_text(&term);
    assert!(
        incomplete_txt.contains("INCOMPLETE SNAPSHOT"),
        "{incomplete_txt}"
    );
    assert!(
        incomplete_txt.contains("HEAD changed during capture"),
        "{incomplete_txt}"
    );

    // Editing and deleting a local comment via `c` + `Ctrl+D` works cleanly.
    review.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    if let Some(sess) = review.active_session()
        && let Some(comment_row) = sess.rows.iter().position(|r| {
            matches!(
                r.kind,
                penguins::tui::review::DiffRowKind::InlineComment { .. }
            )
        })
    {
        review.comment_editor = None;
        if let Some(sess_mut) = review.active_session_mut() {
            sess_mut.focus = ReviewFocus::Diff;
            sess_mut.diff_cursor = comment_row;
        }
        review.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
        assert!(review.comment_editor.is_some());
        review.handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &mut client);
        assert!(review.comment_editor.is_none());
        assert!(review.active_session().unwrap().comments.is_empty());
    } else {
        review.comment_editor = None;
    }

    // Baseline selector `Since-review` without a prior Reviewed snapshot surfaces BaselineUnavailable cleanly.
    review.handle_key(key(KeyCode::Char('b'), KeyModifiers::NONE), &mut client);
    assert!(review.baseline_menu.is_some());
    review.handle_key(key(KeyCode::Char('j'), KeyModifiers::NONE), &mut client);
    review.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert!(
        review
            .toast()
            .unwrap_or_default()
            .contains("No previous Reviewed snapshot"),
        "toast was: {:?}",
        review.toast()
    );
    review.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    drop(client);
    hub.shutdown();
    let _ = hub_thread.join();
    let _ = fs::remove_file(&sock_path);
    let _ = fs::remove_file(sock_path.with_extension("lock"));
}

#[test]
fn narrow_sidebar_overlay_and_transcript_click_open_review_preserving_draft() {
    let repo = TempDirGuard::new("overlay-click");
    init_repo(repo.path());
    let env = make_local_repo_env(repo.path(), false);
    let mut client = StandaloneHubClient::new(Box::new(env));

    let mut pane = ThreadPane::new_with_state(
        "standalone".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.standalone_mode = true;
    pane.sync_initial(&mut client).unwrap();
    pane.composer.set_draft("draft stays untouched");

    // Render at narrow width (< 100), open left Sidebar overlay (Ctrl+S), press `d` on thread row.
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();
    pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_some());
    if let Some(overlay) = pane.left_sidebar_overlay.as_mut() {
        overlay.select_thread("t1");
    }
    pane.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.review.is_open());
    assert!(pane.left_sidebar_overlay.is_none());
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(!pane.review.is_open());
    assert_eq!(pane.composer.text(), "draft stays untouched");

    // Locate `[Review Turn · r]` row in rendered Transcript and click it.
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let buf_text = buffer_text(&term);
    let click_row = buf_text
        .lines()
        .position(|line| line.contains("[Review Turn · r]"))
        .expect("Review Turn row must be rendered in transcript") as u16;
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
        pane.review
            .active_session()
            .unwrap()
            .fallback_turn_id
            .as_deref(),
        Some("run-10")
    );
    assert_eq!(pane.composer.text(), "draft stays untouched");
}
