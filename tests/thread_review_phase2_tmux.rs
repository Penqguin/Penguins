//! Phase 2 dedicated tmux review pane, fullscreen/return, pin/follow, and real tmux smoke tests.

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
use penguins::tmux::layout::TmuxLayout;
use penguins::tmux::{RealTmux, TmuxOutput, TmuxRunner};
use penguins::tui::review::{ReviewAction, ReviewPane};
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use review_support::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as SysCommand;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = Path::new("/tmp").join(format!(
            "penguins-p2-tmux-{label}-{}-{nanos}",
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
    assert!(out.status.success());
}

fn init_repo(dir: &Path, file: &str, contents: &str) {
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join(file), "initial\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);
    fs::write(dir.join(file), contents).unwrap();
}

struct MultiRepoEnv {
    envs: BTreeMap<
        String,
        (
            EnvironmentKind,
            ProjectRecord,
            ThreadShellRecord,
            ThreadSnapshotData,
        ),
    >,
    primary_env: String,
}

impl Environment for MultiRepoEnv {
    fn id(&self) -> &str {
        &self.primary_env
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.primary_env.clone(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }
    }
    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        let mut projects = Vec::new();
        let mut threads = Vec::new();
        for (_, proj, tr, _) in self.envs.values() {
            if !projects.iter().any(|p: &ProjectRecord| p.id == proj.id) {
                projects.push(proj.clone());
            }
            threads.push(tr.clone());
        }
        Ok(ShellSnapshot {
            projects,
            threads,
            workflows: vec![],
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        self.envs
            .get(thread_id)
            .map(|(_, _, _, snap)| snap.clone())
            .ok_or_else(|| EnvironmentError::Unavailable(format!("missing {thread_id}")))
    }
    fn subscribe_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn unsubscribe_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn poll_events(&mut self, _: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(vec![])
    }
    fn pending_requests_snapshot(&mut self, _: &str) -> Result<RequestSnapshot, EnvironmentError> {
        Ok(RequestSnapshot::default())
    }
    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(vec![sample_model()])
    }
    fn list_skills(
        &mut self,
        _: &str,
        _: Option<&str>,
    ) -> Result<Vec<penguins::skills::Skill>, EnvironmentError> {
        Ok(vec![])
    }
    fn list_branches(&mut self, _: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(vec![])
    }
    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        Ok(ProjectRecord {
            id: "p1".into(),
            title: "P1".into(),
            workspace_root: path.into(),
            archived: false,
        })
    }
    fn create_thread(&mut self, _: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        Ok("t-new".into())
    }
    fn send_message(&mut self, tid: &str, _: &str) -> Result<SendResult, EnvironmentError> {
        Ok(SendResult {
            thread_id: tid.into(),
            run_id: None,
            queued: false,
        })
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

#[derive(Default)]
struct SharedTmuxState {
    calls: Vec<Vec<String>>,
    panes: Vec<(String, String, String, bool)>, // (pane_id, role, logical_id, active)
    zoomed: bool,
    next_id: usize,
}

#[derive(Clone, Default)]
struct FakeReviewTmux(Arc<Mutex<SharedTmuxState>>);

impl TmuxRunner for FakeReviewTmux {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        let mut st = self.0.lock().unwrap();
        st.calls
            .push(args.iter().map(|s| (*s).to_owned()).collect());
        let (stdout, success) = match args.first().copied() {
            Some("list-windows") => ("@1".into(), true),
            Some("display-message") => {
                let fmt = args.last().copied().unwrap_or_default();
                let target = args
                    .iter()
                    .position(|&a| a == "-t")
                    .and_then(|pos| args.get(pos + 1).copied());
                let valid = match target {
                    Some(t) if t.starts_with('%') => st.panes.iter().any(|p| p.0 == t),
                    Some(t) if t.starts_with('@') => t == "@1",
                    _ => true,
                };
                if !valid {
                    (String::new(), false)
                } else if fmt.contains("#{window_zoomed_flag}") {
                    (if st.zoomed { "1".into() } else { "0".into() }, true)
                } else {
                    ("@1".into(), true)
                }
            }
            Some("list-panes") => (
                st.panes
                    .iter()
                    .map(|(id, role, lid, active)| {
                        format!(
                            "{id}\t{role}\t{lid}\t80\t{}\t0",
                            if *active { "1" } else { "0" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                true,
            ),
            Some("split-window") => {
                st.next_id += 1;
                let id = format!("%{}", 50 + st.next_id);
                for p in &mut st.panes {
                    p.3 = false;
                }
                st.panes
                    .push((id.clone(), String::new(), String::new(), true));
                (id, true)
            }
            Some("set-option") => {
                if let (Some(pos), Some(opt), Some(val)) = (
                    args.iter().position(|&a| a == "-t"),
                    args.get(args.len().saturating_sub(2)).copied(),
                    args.last().copied(),
                ) {
                    let target = args[pos + 1];
                    if let Some(p) = st.panes.iter_mut().find(|p| p.0 == target) {
                        if opt == "@penguins_pane_role" {
                            p.1 = val.to_owned();
                        } else if opt == "@penguins_logical_id" {
                            p.2 = val.to_owned();
                        }
                    }
                }
                (String::new(), true)
            }
            Some("resize-pane") if args.contains(&"-Z") => {
                st.zoomed = !st.zoomed;
                (String::new(), true)
            }
            Some("select-pane") => {
                if let Some(pos) = args.iter().position(|&a| a == "-t") {
                    let target = args[pos + 1];
                    for p in &mut st.panes {
                        p.3 = p.0 == target;
                    }
                }
                (String::new(), true)
            }
            Some("kill-pane") => {
                if let Some(pos) = args.iter().position(|&a| a == "-t") {
                    let target = args[pos + 1];
                    st.panes.retain(|p| p.0 != target);
                }
                (String::new(), true)
            }
            _ => (String::new(), true),
        };
        Ok(TmuxOutput {
            stdout,
            stderr: String::new(),
            success,
        })
    }
}

fn build_multi_thread_env(repo_a: &Path, repo_b: &Path) -> MultiRepoEnv {
    let root_a = repo_a.to_string_lossy().into_owned();
    let root_b = repo_b.to_string_lossy().into_owned();
    let m1 = make_meta("local", "pa", "ta", "Thread A");
    let mut s1 = make_snap(m1.clone(), "alpha", AttentionState::Idle);
    s1.project_root = root_a.clone();
    let m2 = make_meta("local", "pb", "tb", "Thread B");
    let mut s2 = make_snap(m2.clone(), "beta", AttentionState::Idle);
    s2.project_root = root_b.clone();
    MultiRepoEnv {
        primary_env: "local".into(),
        envs: BTreeMap::from([
            (
                "ta".into(),
                (
                    EnvironmentKind::Local,
                    ProjectRecord {
                        id: "pa".into(),
                        title: "Proj A".into(),
                        workspace_root: root_a,
                        archived: false,
                    },
                    ThreadShellRecord {
                        meta: m1,
                        pending_request_ids: vec![],
                        queued_count: 0,
                        last_run_failed: false,
                    },
                    s1,
                ),
            ),
            (
                "tb".into(),
                (
                    EnvironmentKind::Local,
                    ProjectRecord {
                        id: "pb".into(),
                        title: "Proj B".into(),
                        workspace_root: root_b,
                        archived: false,
                    },
                    ThreadShellRecord {
                        meta: m2,
                        pending_request_ids: vec![],
                        queued_count: 0,
                        last_run_failed: false,
                    },
                    s2,
                ),
            ),
        ]),
    }
}

#[test]
fn hub_tmux_dedicated_review_pane_fullscreen_and_return_preserve_manual_splits() {
    let dir = TempDirGuard::new("fake-tmux");
    let repo_a = dir.path().join("repo_a");
    let repo_b = dir.path().join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    init_repo(&repo_a, "alpha.rs", "alpha updated\n");
    init_repo(&repo_b, "beta.rs", "beta updated\n");

    let tmux_state = Arc::new(Mutex::new(SharedTmuxState {
        panes: vec![
            ("%1".into(), "sidebar".into(), "sidebar".into(), false),
            ("%2".into(), "thread".into(), "browse".into(), true),
            ("%3".into(), String::new(), String::new(), false), // manual split shell!
        ],
        ..Default::default()
    }));
    let tmux = FakeReviewTmux(Arc::clone(&tmux_state));
    let sock = dir.path().join("hub.sock");
    let hub = Arc::new(
        HubServer::new(
            &sock,
            vec![Box::new(build_multi_thread_env(&repo_a, &repo_b))],
        )
        .with_tmux("penguins", Box::new(tmux))
        .with_review_command("echo review")
        .with_state_path(None),
    );
    let hub_thread = {
        let hub = Arc::clone(&hub);
        std::thread::spawn(move || hub.run())
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut caller = loop {
        match UnixSocketHubClient::connect(&sock) {
            Ok(c) => break c,
            Err(err) if hub_thread.is_finished() || std::time::Instant::now() >= deadline => {
                panic!("Hub startup failed: {err}")
            }
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    caller
        .request(HubRequest::BindClientWindow {
            window_id: Some("@1".into()),
            tmux_pane_id: Some("%2".into()),
        })
        .unwrap();

    // Opening review splits beside chat pane %2, never touching manual pane %3 or sidebar %1.
    assert_eq!(
        caller
            .request(HubRequest::OpenReview {
                window_id: Some("@1".into()),
                env_id: "local".into(),
                thread_id: "ta".into(),
                scope: None,
                fallback_turn_id: None,
            })
            .unwrap(),
        HubResponse::Ok
    );
    {
        let st = tmux_state.lock().unwrap();
        assert_eq!(st.panes.len(), 4);
        assert!(st.panes.iter().any(|p| p.0 == "%3" && p.1.is_empty()));
        assert!(st.panes.iter().any(|p| p.0 == "%51" && p.1 == "review"));
        let split_call = st
            .calls
            .iter()
            .find(|c| c.first().map(String::as_str) == Some("split-window"))
            .unwrap();
        assert!(split_call.windows(2).any(|w| w == ["-t", "%2"]));
    }

    // Chat caller %2 cannot execute fullscreen/return/close on review pane %51 or itself.
    assert!(matches!(
        caller
            .request(HubRequest::ReturnFromReview {
                window_id: Some("@1".into()),
                tmux_pane_id: Some("%51".into()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Error(_)
    ));
    assert_eq!(tmux_state.lock().unwrap().panes.len(), 4);

    // Connect legitimate bound ReviewPane caller (`%51`, `review-1`).
    let mut review_caller = UnixSocketHubClient::connect(&sock).unwrap();
    assert_eq!(
        review_caller
            .request(HubRequest::BindClientWindow {
                window_id: None,
                tmux_pane_id: Some("%51".into()),
            })
            .unwrap(),
        HubResponse::Ok
    );
    assert_eq!(
        review_caller
            .request(HubRequest::SubscribeReview {
                pane_id: "review-1".into(),
                env_id: "local".into(),
                thread_id: Some("ta".into()),
            })
            .unwrap(),
        HubResponse::Ok
    );

    // Fullscreen toggles zoom on %51; ReturnFromReview unzooms and restores focus to %2 while keeping %3 & %51.
    assert_eq!(
        review_caller
            .request(HubRequest::ToggleReviewFullscreen {
                window_id: None,
                tmux_pane_id: Some("%51".into()),
            })
            .unwrap(),
        HubResponse::ReviewFullscreen { zoomed: true }
    );
    assert!(tmux_state.lock().unwrap().zoomed);

    assert_eq!(
        review_caller
            .request(HubRequest::ReturnFromReview {
                window_id: None,
                tmux_pane_id: Some("%51".into()),
                close_pane: false,
            })
            .unwrap(),
        HubResponse::Ok
    );
    {
        let st = tmux_state.lock().unwrap();
        assert!(!st.zoomed);
        assert!(st.panes.iter().any(|p| p.0 == "%2" && p.3));
        assert!(st.panes.iter().any(|p| p.0 == "%3"));
        assert!(st.panes.iter().any(|p| p.0 == "%51"));
    }

    // Closing review pane (`q`) kills %51 and restores focus to %2, keeping %3 untouched.
    assert_eq!(
        review_caller
            .request(HubRequest::ReturnFromReview {
                window_id: None,
                tmux_pane_id: Some("%51".into()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Ok
    );
    {
        let st = tmux_state.lock().unwrap();
        assert_eq!(st.panes.len(), 3);
        assert!(!st.panes.iter().any(|p| p.1 == "review"));
        assert!(st.panes.iter().any(|p| p.0 == "%3"));
    }
    drop(review_caller);

    // Remote Thread refusal fails closed before splitting a pane!
    let remote_res = caller
        .request(HubRequest::OpenReview {
            window_id: Some("@1".into()),
            env_id: "remote-1".into(),
            thread_id: "rt".into(),
            scope: None,
            fallback_turn_id: None,
        })
        .unwrap();
    assert!(matches!(remote_res, HubResponse::Error(_)));
    assert_eq!(tmux_state.lock().unwrap().panes.len(), 3);

    drop(caller);
    hub.shutdown();
    let _ = hub_thread.join();
    let _ = fs::remove_file(&sock);
    let _ = fs::remove_file(sock.with_extension("lock"));
}

#[test]
fn review_pane_follows_selection_respects_pin_and_restores_per_thread_state() {
    let dir = TempDirGuard::new("pin-follow");
    let repo_a = dir.path().join("repo_a");
    let repo_b = dir.path().join("repo_b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    init_repo(&repo_a, "alpha.rs", "alpha updated\n");
    init_repo(&repo_b, "beta.rs", "beta updated\n");

    let sock = dir.path().join("hub.sock");
    let remote_env = MultiRepoEnv {
        primary_env: "remote-1".into(),
        envs: BTreeMap::new(),
    };
    struct RemoteStubEnv;
    impl Environment for RemoteStubEnv {
        fn id(&self) -> &str {
            "remote-1"
        }
        fn summary(&self) -> EnvironmentSummary {
            EnvironmentSummary {
                id: "remote-1".into(),
                label: "Remote".into(),
                kind: EnvironmentKind::Remote,
                connected: true,
                ssh_host: Some("devbox".into()),
            }
        }
        fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
            Ok(ShellSnapshot::default())
        }
        fn fetch_thread(&mut self, tid: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
            Ok(make_snap(
                make_meta("remote-1", "rp", tid, "Remote"),
                "hi",
                AttentionState::Idle,
            ))
        }
        fn subscribe_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn unsubscribe_thread(&mut self, _: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn poll_events(&mut self, _: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
            Ok(vec![])
        }
        fn pending_requests_snapshot(
            &mut self,
            _: &str,
        ) -> Result<RequestSnapshot, EnvironmentError> {
            Ok(RequestSnapshot::default())
        }
        fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
            Ok(vec![])
        }
        fn list_skills(
            &mut self,
            _: &str,
            _: Option<&str>,
        ) -> Result<Vec<penguins::skills::Skill>, EnvironmentError> {
            Ok(vec![])
        }
        fn list_branches(&mut self, _: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
            Ok(vec![])
        }
        fn add_project(&mut self, p: &str) -> Result<ProjectRecord, EnvironmentError> {
            Ok(ProjectRecord {
                id: "rp".into(),
                title: "R".into(),
                workspace_root: p.into(),
                archived: false,
            })
        }
        fn create_thread(&mut self, _: &CreateThreadSpec) -> Result<String, EnvironmentError> {
            Ok("rt".into())
        }
        fn send_message(&mut self, tid: &str, _: &str) -> Result<SendResult, EnvironmentError> {
            Ok(SendResult {
                thread_id: tid.into(),
                run_id: None,
                queued: false,
            })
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
        fn edit_queued_message(
            &mut self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), EnvironmentError> {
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
    let _ = remote_env;
    let hub = Arc::new(
        HubServer::new(
            &sock,
            vec![
                Box::new(build_multi_thread_env(&repo_a, &repo_b)),
                Box::new(RemoteStubEnv),
            ],
        )
        .with_state_path(None),
    );
    let hub_thread = {
        let hub = Arc::clone(&hub);
        std::thread::spawn(move || hub.run())
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut review_client = loop {
        match UnixSocketHubClient::connect(&sock) {
            Ok(c) => break c,
            Err(err) if hub_thread.is_finished() || std::time::Instant::now() >= deadline => {
                panic!("Hub startup failed: {err}")
            }
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut nav_client = UnixSocketHubClient::connect(&sock).unwrap();

    let mut pane = ReviewPane::new("review-1".into(), &Config::default());
    pane.workspace.persist_layout = false;
    pane.sync_initial("local", Some("ta"), None, &mut review_client)
        .unwrap();
    assert_eq!(
        pane.workspace.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );

    // Mark alpha.rs viewed and add a local comment on Thread A.
    pane.workspace.handle_key(
        key(KeyCode::Char(' '), KeyModifiers::NONE),
        &mut review_client,
    );
    pane.workspace.handle_key(
        key(KeyCode::Char('c'), KeyModifiers::NONE),
        &mut review_client,
    );
    for ch in "Comment on A".chars() {
        pane.workspace.handle_key(
            key(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut review_client,
        );
    }
    pane.workspace
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut review_client);
    assert_eq!(pane.workspace.active_session().unwrap().viewed_count(), 1);
    assert_eq!(pane.workspace.active_session().unwrap().comments.len(), 1);

    // SidebarAction::Open tb -> Hub emits FollowReviewTarget -> unpinned ReviewPane switches to tb!
    nav_client
        .request(HubRequest::SidebarAction(SidebarAction::Open {
            env_id: "local".into(),
            thread_id: "tb".into(),
        }))
        .unwrap();
    let ev = review_client
        .poll_event(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    pane.apply_hub_event(ev, &mut review_client);
    assert_eq!(
        pane.workspace.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("tb")
    );
    assert_eq!(pane.workspace.active_session().unwrap().viewed_count(), 0);
    assert!(
        pane.workspace
            .active_session()
            .unwrap()
            .snapshot
            .files
            .iter()
            .any(|f| f.path == "beta.rs")
    );

    // Pin on tb (`P`), switch selection back to ta -> stays pinned on tb!
    pane.workspace.handle_key(
        key(KeyCode::Char('P'), KeyModifiers::SHIFT),
        &mut review_client,
    );
    assert!(pane.workspace.pinned);
    nav_client
        .request(HubRequest::SidebarAction(SidebarAction::Open {
            env_id: "local".into(),
            thread_id: "ta".into(),
        }))
        .unwrap();
    let ev2 = review_client
        .poll_event(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    pane.apply_hub_event(ev2, &mut review_client);
    assert_eq!(
        pane.workspace.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("tb")
    );

    // Unpin (`P`) -> snaps to ta and restores Thread A's viewed file and local comment!
    pane.workspace.handle_key(
        key(KeyCode::Char('P'), KeyModifiers::SHIFT),
        &mut review_client,
    );
    assert!(!pane.workspace.pinned);
    assert_eq!(
        pane.workspace.origin.as_ref().map(|o| o.thread_id.as_str()),
        Some("ta")
    );
    assert_eq!(pane.workspace.active_session().unwrap().viewed_count(), 1);
    assert_eq!(pane.workspace.active_session().unwrap().comments.len(), 1);

    // Following to a remote Thread clears the active local diff and surfaces remote refusal!
    pane.workspace
        .follow_thread("remote-1", "rt", &mut review_client);
    assert!(pane.workspace.active_session().is_none());
    assert!(
        pane.workspace
            .active_error()
            .unwrap_or_default()
            .contains("remote review is deferred")
    );

    // `ToggleFullscreen` and `Return` propagate `ReviewAction` cleanly.
    assert_eq!(
        pane.workspace.handle_key(
            key(KeyCode::Char('f'), KeyModifiers::NONE),
            &mut review_client
        ),
        ReviewAction::ToggleFullscreen
    );

    drop(nav_client);
    drop(review_client);
    hub.shutdown();
    let _ = hub_thread.join();
    let _ = fs::remove_file(&sock);
    let _ = fs::remove_file(sock.with_extension("lock"));
}

#[test]
fn isolated_real_tmux_smoke_review_split_zoom_and_return_preserves_manual_pane() {
    if !SysCommand::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }

    let dir = TempDirGuard::new("real-tmux");
    let sock_name = format!("penguins-review-smoke-{}", std::process::id());
    struct TmuxServerGuard(String);
    impl Drop for TmuxServerGuard {
        fn drop(&mut self) {
            let _ = SysCommand::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .output();
        }
    }
    let _guard = TmuxServerGuard(sock_name.clone());

    let runner = RealTmux::new(Some(sock_name.clone()));
    let layout = TmuxLayout::new(&runner, "penguins");
    layout
        .ensure_browse_window(dir.path(), "sleep 30", "sleep 30", 24)
        .unwrap();
    let win_id = layout.browse_window_id().unwrap();
    let chat_pane = layout.last_chat_pane(Some(&win_id)).unwrap();

    // Create a manual shell split beside the chat pane.
    let manual_pane = runner
        .run(&[
            "split-window",
            "-v",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &chat_pane.tmux_pane_id,
            "sleep 30",
        ])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    let manual_pid = runner
        .run(&["display-message", "-p", "-t", &manual_pane, "#{pane_pid}"])
        .unwrap()
        .stdout
        .trim()
        .to_owned();

    // Focus back on chat pane, then open review pane beside chat pane.
    runner
        .run(&["select-pane", "-t", &chat_pane.tmux_pane_id])
        .unwrap();
    let review_pane = layout
        .open_review_pane_in_window(Some(&win_id), "review-1", dir.path(), "sleep 30")
        .unwrap();
    assert_eq!(layout.list_window_panes(Some(&win_id)).len(), 4);

    // Toggle zoom fullscreen -> unzoom -> return focus -> close review pane.
    assert!(
        layout
            .toggle_review_fullscreen(Some(&win_id), &review_pane)
            .unwrap()
    );
    assert!(layout.is_window_zoomed(Some(&win_id)));

    layout
        .return_from_review(
            Some(&win_id),
            &review_pane,
            Some(&chat_pane.tmux_pane_id),
            false,
        )
        .unwrap();
    assert!(!layout.is_window_zoomed(Some(&win_id)));
    assert!(
        layout
            .active_pane_in_window(Some(&win_id))
            .unwrap()
            .tmux_pane_id
            == chat_pane.tmux_pane_id
    );

    layout
        .return_from_review(
            Some(&win_id),
            &review_pane,
            Some(&chat_pane.tmux_pane_id),
            true,
        )
        .unwrap();
    let remaining = layout.list_window_panes(Some(&win_id));
    assert_eq!(remaining.len(), 3);
    assert!(remaining.iter().any(|p| p.tmux_pane_id == manual_pane));
    let manual_pid_after = runner
        .run(&["display-message", "-p", "-t", &manual_pane, "#{pane_pid}"])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    assert_eq!(manual_pid, manual_pid_after);
}
