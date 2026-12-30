//! Phase 2 dedicated review pane safety tests and real compiled `__review` tmux smoke test.

mod review_support;

use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::tmux::{TmuxOutput, TmuxRunner};
use review_support::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as SysCommand;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = Path::new("/tmp").join(format!(
            "penguins-p2-safe-{label}-{}-{nanos}",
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
    assert!(out.status.success(), "git {:?} failed", args);
}

fn init_repo(dir: &Path, file: &str, contents: &str) {
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join(file), "initial\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);
    fs::write(dir.join(file), contents).unwrap();
}

struct SingleRepoEnv {
    project: ProjectRecord,
    thread: ThreadShellRecord,
    snap: ThreadSnapshotData,
}

impl SingleRepoEnv {
    fn new(repo: &Path) -> Self {
        let root = repo.to_string_lossy().into_owned();
        let meta = make_meta("local", "pa", "ta", "Thread A");
        let mut snap = make_snap(meta.clone(), "alpha", AttentionState::Idle);
        snap.project_root = root.clone();
        Self {
            project: ProjectRecord {
                id: "pa".into(),
                title: "Proj A".into(),
                workspace_root: root,
                archived: false,
            },
            thread: ThreadShellRecord {
                meta,
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
            snap,
        }
    }
}

impl Environment for SingleRepoEnv {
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
            projects: vec![self.project.clone()],
            threads: vec![self.thread.clone()],
            workflows: vec![],
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        if thread_id == "ta" {
            Ok(self.snap.clone())
        } else {
            Err(EnvironmentError::Unavailable(format!(
                "missing {thread_id}"
            )))
        }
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
            id: "pa".into(),
            title: "Proj A".into(),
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

#[derive(Clone)]
struct FakePane {
    window_id: String,
    pane_id: String,
    role: String,
    logical_id: String,
    active: bool,
}

#[derive(Default)]
struct MultiWindowTmuxState {
    session_windows: Vec<String>,
    active_window: String,
    panes: Vec<FakePane>,
    zoomed_windows: BTreeMap<String, bool>,
    calls: Vec<Vec<String>>,
    next_id: usize,
}

#[derive(Clone, Default)]
struct MultiWindowTmux(Arc<Mutex<MultiWindowTmuxState>>);

impl MultiWindowTmux {
    fn resolve_target_window(st: &MultiWindowTmuxState, target: Option<&str>) -> Option<String> {
        match target {
            Some(t) if t.starts_with('%') => st
                .panes
                .iter()
                .find(|p| p.pane_id == t)
                .map(|p| p.window_id.clone()),
            Some(t) if t.starts_with('@') => (st.session_windows.iter().any(|w| w == t)
                || st.panes.iter().any(|p| p.window_id == t))
            .then(|| t.to_owned()),
            _ => Some(st.active_window.clone()),
        }
    }
}

impl TmuxRunner for MultiWindowTmux {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        let mut st = self.0.lock().unwrap();
        st.calls
            .push(args.iter().map(|s| (*s).to_owned()).collect());
        let target = args
            .iter()
            .position(|&a| a == "-t")
            .and_then(|pos| args.get(pos + 1).copied());
        let (stdout, success) = match args.first().copied() {
            Some("has-session") => (String::new(), true),
            Some("list-windows") => (st.session_windows.join("\n"), true),
            Some("display-message") => {
                let fmt = args.last().copied().unwrap_or_default();
                match Self::resolve_target_window(&st, target) {
                    Some(win) => {
                        if fmt.contains("#{window_zoomed_flag}") {
                            let z = st.zoomed_windows.get(&win).copied().unwrap_or(false);
                            (if z { "1".into() } else { "0".into() }, true)
                        } else {
                            (win, true)
                        }
                    }
                    None => (String::new(), false),
                }
            }
            Some("list-panes") => match Self::resolve_target_window(&st, target) {
                Some(win) => {
                    let out = st
                        .panes
                        .iter()
                        .filter(|p| p.window_id == win)
                        .map(|p| {
                            format!(
                                "{}\t{}\t{}\t80\t{}\t0",
                                p.pane_id,
                                p.role,
                                p.logical_id,
                                if p.active { "1" } else { "0" }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    (out, true)
                }
                None => (String::new(), false),
            },
            Some("split-window") => match Self::resolve_target_window(&st, target) {
                Some(win) => {
                    st.next_id += 1;
                    let id = format!("%{}", 50 + st.next_id);
                    for p in st.panes.iter_mut().filter(|p| p.window_id == win) {
                        p.active = false;
                    }
                    st.panes.push(FakePane {
                        window_id: win,
                        pane_id: id.clone(),
                        role: String::new(),
                        logical_id: String::new(),
                        active: true,
                    });
                    (id, true)
                }
                None => (String::new(), false),
            },
            Some("set-option") => {
                if let (Some(tp), Some(opt), Some(val)) = (
                    target,
                    args.get(args.len().saturating_sub(2)).copied(),
                    args.last().copied(),
                ) && let Some(p) = st.panes.iter_mut().find(|p| p.pane_id == tp)
                {
                    if opt == "@penguins_pane_role" {
                        p.role = val.to_owned();
                    } else if opt == "@penguins_logical_id" {
                        p.logical_id = val.to_owned();
                    }
                }
                (String::new(), true)
            }
            Some("resize-pane") if args.contains(&"-Z") => {
                match Self::resolve_target_window(&st, target) {
                    Some(win) => {
                        let z = st.zoomed_windows.entry(win).or_insert(false);
                        *z = !*z;
                        (String::new(), true)
                    }
                    None => (String::new(), false),
                }
            }
            Some("select-pane") => match Self::resolve_target_window(&st, target) {
                Some(win) => {
                    if let Some(tp) = target.filter(|t| t.starts_with('%')) {
                        for p in st.panes.iter_mut().filter(|p| p.window_id == win) {
                            p.active = p.pane_id == tp;
                        }
                    }
                    (String::new(), true)
                }
                None => (String::new(), false),
            },
            Some("kill-pane") => {
                if let Some(tp) = target {
                    let before = st.panes.len();
                    st.panes.retain(|p| p.pane_id != tp);
                    (String::new(), st.panes.len() < before)
                } else {
                    (String::new(), false)
                }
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

fn connect_hub<T>(sock: &Path, hub_thread: &std::thread::JoinHandle<T>) -> UnixSocketHubClient {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match UnixSocketHubClient::connect(sock) {
            Ok(c) => return c,
            Err(err) if hub_thread.is_finished() || Instant::now() >= deadline => {
                panic!("Hub startup failed: {err}")
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn default_multi_window_state() -> Arc<Mutex<MultiWindowTmuxState>> {
    Arc::new(Mutex::new(MultiWindowTmuxState {
        session_windows: vec!["@1".into(), "@2".into()],
        active_window: "@1".into(),
        panes: vec![
            FakePane {
                window_id: "@1".into(),
                pane_id: "%1".into(),
                role: "sidebar".into(),
                logical_id: "sidebar".into(),
                active: false,
            },
            FakePane {
                window_id: "@1".into(),
                pane_id: "%2".into(),
                role: "thread".into(),
                logical_id: "browse".into(),
                active: true,
            },
            FakePane {
                window_id: "@1".into(),
                pane_id: "%3".into(),
                role: String::new(),
                logical_id: String::new(),
                active: false,
            },
            FakePane {
                window_id: "@2".into(),
                pane_id: "%10".into(),
                role: "sidebar".into(),
                logical_id: "sidebar".into(),
                active: false,
            },
            FakePane {
                window_id: "@2".into(),
                pane_id: "%11".into(),
                role: "thread".into(),
                logical_id: "thread-2".into(),
                active: true,
            },
            // %99 lives in @99, which is NOT in `session_windows` (simulates another tmux session).
            FakePane {
                window_id: "@99".into(),
                pane_id: "%99".into(),
                role: "review".into(),
                logical_id: "review-99".into(),
                active: true,
            },
        ],
        ..Default::default()
    }))
}

#[test]
fn review_pane_ops_fail_closed_on_wrong_role_caller_window_and_stale_pane() {
    let dir = TempDirGuard::new("safety");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo(&repo, "alpha.rs", "alpha updated\n");

    let tmux_state = default_multi_window_state();
    let sock = dir.path().join("hub.sock");
    let hub = Arc::new(
        HubServer::new(&sock, vec![Box::new(SingleRepoEnv::new(&repo))])
            .with_tmux(
                "penguins",
                Box::new(MultiWindowTmux(Arc::clone(&tmux_state))),
            )
            .with_review_command("echo review")
            .with_state_path(None),
    );
    let hub_thread = {
        let hub = Arc::clone(&hub);
        std::thread::spawn(move || hub.run())
    };

    let mut chat_client = connect_hub(&sock, &hub_thread);
    chat_client
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some("%2".into()),
        })
        .unwrap();
    assert_eq!(
        chat_client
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
    // Open a second review pane in window @2 (`%52`, `review-2`).
    let mut win2_chat = connect_hub(&sock, &hub_thread);
    win2_chat
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some("%11".into()),
        })
        .unwrap();
    assert_eq!(
        win2_chat
            .request(HubRequest::OpenReview {
                window_id: Some("@2".into()),
                env_id: "local".into(),
                thread_id: "ta".into(),
                scope: None,
                fallback_turn_id: None,
            })
            .unwrap(),
        HubResponse::Ok
    );

    // 1) Wrong role / wrong caller: chat pane %2 & manual pane %3 cannot subscribe or close/fullscreen.
    assert!(matches!(
        chat_client
            .request(HubRequest::SubscribeReview {
                pane_id: "review-1".into(),
                env_id: "local".into(),
                thread_id: Some("ta".into()),
            })
            .unwrap(),
        HubResponse::Error(_)
    ));
    assert!(matches!(
        chat_client
            .request(HubRequest::ReturnFromReview {
                window_id: Some("@1".into()),
                tmux_pane_id: Some("%2".into()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Error(_)
    ));
    assert!(matches!(
        chat_client
            .request(HubRequest::ReturnFromReview {
                window_id: Some("@1".into()),
                tmux_pane_id: Some("%51".into()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Error(_)
    ));

    let mut manual_client = connect_hub(&sock, &hub_thread);
    manual_client
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some("%3".into()),
        })
        .unwrap();
    assert!(matches!(
        manual_client
            .request(HubRequest::SubscribeReview {
                pane_id: "review-1".into(),
                env_id: "local".into(),
                thread_id: Some("ta".into()),
            })
            .unwrap(),
        HubResponse::Error(_)
    ));
    assert!(matches!(
        manual_client
            .request(HubRequest::ReturnFromReview {
                window_id: Some("@1".into()),
                tmux_pane_id: Some("%3".into()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Error(_)
    ));

    // Unbound client and bound-without-SubscribeReview client must fail closed.
    let mut unbound = connect_hub(&sock, &hub_thread);
    assert!(matches!(
        unbound
            .request(HubRequest::ReturnFromReview {
                window_id: Some("@1".into()),
                tmux_pane_id: Some("%51".into()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Error(_)
    ));
    assert!(matches!(
        unbound
            .request(HubRequest::ToggleReviewFullscreen {
                window_id: Some("@1".into()),
                tmux_pane_id: Some("%51".into()),
            })
            .unwrap(),
        HubResponse::Error(_)
    ));
    unbound
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some("%51".into()),
        })
        .unwrap();
    assert!(matches!(
        unbound
            .request(HubRequest::ReturnFromReview {
                window_id: None,
                tmux_pane_id: Some("%51".into()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Error(_)
    ));

    // Cross-session pane %99 in @99 cannot subscribe or run review actions.
    let mut foreign_client = connect_hub(&sock, &hub_thread);
    foreign_client
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some("%99".into()),
        })
        .unwrap();
    assert!(matches!(
        foreign_client
            .request(HubRequest::SubscribeReview {
                pane_id: "review-99".into(),
                env_id: "local".into(),
                thread_id: Some("ta".into()),
            })
            .unwrap(),
        HubResponse::Error(_)
    ));

    // 2) Legitimate bound review caller for `%51` (`review-1` in `@1`):
    let mut rev1 = connect_hub(&sock, &hub_thread);
    rev1.request(HubRequest::BindClientWindow {
        window_id: None,
        tmux_pane_id: Some("%51".into()),
    })
    .unwrap();
    // Mismatched logical ID fails SubscribeReview!
    assert!(matches!(
        rev1.request(HubRequest::SubscribeReview {
            pane_id: "review-wrong".into(),
            env_id: "local".into(),
            thread_id: Some("ta".into()),
        })
        .unwrap(),
        HubResponse::Error(_)
    ));
    assert_eq!(
        rev1.request(HubRequest::SubscribeReview {
            pane_id: "review-1".into(),
            env_id: "local".into(),
            thread_id: Some("ta".into()),
        })
        .unwrap(),
        HubResponse::Ok
    );

    // Even a legitimate ReviewPane caller cannot target chat %2, manual %3, review %52, or wrong window @2!
    for bad_req in [
        HubRequest::ReturnFromReview {
            window_id: None,
            tmux_pane_id: Some("%2".into()),
            close_pane: true,
        },
        HubRequest::ReturnFromReview {
            window_id: None,
            tmux_pane_id: Some("%3".into()),
            close_pane: true,
        },
        HubRequest::ReturnFromReview {
            window_id: None,
            tmux_pane_id: Some("%52".into()),
            close_pane: true,
        },
        HubRequest::ReturnFromReview {
            window_id: Some("@2".into()),
            tmux_pane_id: Some("%51".into()),
            close_pane: true,
        },
        HubRequest::ToggleReviewFullscreen {
            window_id: Some("@2".into()),
            tmux_pane_id: Some("%51".into()),
        },
        HubRequest::ToggleReviewFullscreen {
            window_id: None,
            tmux_pane_id: Some("%2".into()),
        },
    ] {
        assert!(matches!(
            rev1.request(bad_req).unwrap(),
            HubResponse::Error(_)
        ));
    }
    // Zero kill-pane calls should have been issued during all rejections.
    assert!(
        !tmux_state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c.first().map(String::as_str) == Some("kill-pane"))
    );

    // 3) Stale pane / role change / pane moved to another window must fail closed!
    {
        let mut st = tmux_state.lock().unwrap();
        st.panes
            .iter_mut()
            .find(|p| p.pane_id == "%51")
            .unwrap()
            .role = "thread".into();
    }
    assert!(matches!(
        rev1.request(HubRequest::ReturnFromReview {
            window_id: None,
            tmux_pane_id: Some("%51".into()),
            close_pane: true,
        })
        .unwrap(),
        HubResponse::Error(_)
    ));
    {
        let mut st = tmux_state.lock().unwrap();
        let p51 = st.panes.iter_mut().find(|p| p.pane_id == "%51").unwrap();
        p51.role = "review".into();
        p51.window_id = "@2".into(); // moved out of bound @1
    }
    assert!(matches!(
        rev1.request(HubRequest::ToggleReviewFullscreen {
            window_id: None,
            tmux_pane_id: Some("%51".into()),
        })
        .unwrap(),
        HubResponse::Error(_)
    ));
    {
        let mut st = tmux_state.lock().unwrap();
        st.panes
            .iter_mut()
            .find(|p| p.pane_id == "%51")
            .unwrap()
            .window_id = "@1".into();
    }

    // Legitimate close works, unzooms, focuses %2, and preserves %1, %2, %3, and %52!
    assert_eq!(
        rev1.request(HubRequest::ToggleReviewFullscreen {
            window_id: None,
            tmux_pane_id: Some("%51".into()),
        })
        .unwrap(),
        HubResponse::ReviewFullscreen { zoomed: true }
    );
    assert_eq!(
        rev1.request(HubRequest::ReturnFromReview {
            window_id: None,
            tmux_pane_id: Some("%51".into()),
            close_pane: true,
        })
        .unwrap(),
        HubResponse::Ok
    );
    // Calling ReturnFromReview again now that %51 is stale/gone fails closed!
    assert!(matches!(
        rev1.request(HubRequest::ReturnFromReview {
            window_id: None,
            tmux_pane_id: Some("%51".into()),
            close_pane: true,
        })
        .unwrap(),
        HubResponse::Error(_)
    ));
    {
        let st = tmux_state.lock().unwrap();
        assert!(!st.zoomed_windows.get("@1").copied().unwrap_or(false));
        assert!(st.panes.iter().any(|p| p.pane_id == "%1"));
        assert!(st.panes.iter().any(|p| p.pane_id == "%2" && p.active));
        assert!(st.panes.iter().any(|p| p.pane_id == "%3"));
        assert!(st.panes.iter().any(|p| p.pane_id == "%52"));
        assert!(!st.panes.iter().any(|p| p.pane_id == "%51"));
    }

    // Last pane in window protection: remove other panes in @2 so %52 is alone, then close fails closed.
    let mut rev2 = connect_hub(&sock, &hub_thread);
    rev2.request(HubRequest::BindClientWindow {
        window_id: None,
        tmux_pane_id: Some("%52".into()),
    })
    .unwrap();
    rev2.request(HubRequest::SubscribeReview {
        pane_id: "review-2".into(),
        env_id: "local".into(),
        thread_id: Some("ta".into()),
    })
    .unwrap();
    {
        let mut st = tmux_state.lock().unwrap();
        st.panes
            .retain(|p| p.window_id != "@2" || p.pane_id == "%52");
    }
    assert!(matches!(
        rev2.request(HubRequest::ReturnFromReview {
            window_id: None,
            tmux_pane_id: Some("%52".into()),
            close_pane: true,
        })
        .unwrap(),
        HubResponse::Error(_)
    ));
    assert!(
        tmux_state
            .lock()
            .unwrap()
            .panes
            .iter()
            .any(|p| p.pane_id == "%52")
    );

    drop(rev2);
    drop(rev1);
    drop(foreign_client);
    drop(unbound);
    drop(manual_client);
    drop(win2_chat);
    drop(chat_client);
    hub.shutdown();
    let _ = hub_thread.join();
    let _ = fs::remove_file(&sock);
    let _ = fs::remove_file(sock.with_extension("lock"));
}

#[test]
fn review_client_reconnect_replays_binding_and_subscription_cleanly() {
    let dir = TempDirGuard::new("reconnect");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo(&repo, "alpha.rs", "alpha updated\n");

    let tmux_state = default_multi_window_state();
    tmux_state.lock().unwrap().panes.push(FakePane {
        window_id: "@1".into(),
        pane_id: "%51".into(),
        role: "review".into(),
        logical_id: "review-1".into(),
        active: true,
    });
    let sock = dir.path().join("hub.sock");

    let hub1 = Arc::new(
        HubServer::new(&sock, vec![Box::new(SingleRepoEnv::new(&repo))])
            .with_tmux(
                "penguins",
                Box::new(MultiWindowTmux(Arc::clone(&tmux_state))),
            )
            .with_state_path(None),
    );
    let t1 = {
        let h = Arc::clone(&hub1);
        std::thread::spawn(move || h.run())
    };
    let mut rev_client = connect_hub(&sock, &t1);
    assert_eq!(
        rev_client
            .request(HubRequest::BindClientWindow {
                window_id: None,
                tmux_pane_id: Some("%51".into()),
            })
            .unwrap(),
        HubResponse::Ok
    );
    assert_eq!(
        rev_client
            .request(HubRequest::SubscribeReview {
                pane_id: "review-1".into(),
                env_id: "local".into(),
                thread_id: Some("ta".into()),
            })
            .unwrap(),
        HubResponse::Ok
    );

    // Stop hub1 cleanly (as during Hub restart) and start hub2 on the same socket.
    hub1.shutdown();
    let _ = t1.join();
    // Drain shutdown notice / detect EOF so client enters disconnected state.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if rev_client.poll_event(Duration::from_millis(50)).is_err() {
            break;
        }
    }

    let hub2 = Arc::new(
        HubServer::new(&sock, vec![Box::new(SingleRepoEnv::new(&repo))])
            .with_tmux(
                "penguins",
                Box::new(MultiWindowTmux(Arc::clone(&tmux_state))),
            )
            .with_state_path(None),
    );
    let t2 = {
        let h = Arc::clone(&hub2);
        std::thread::spawn(move || h.run())
    };
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ready_deadline {
        if let Ok(mut probe) = UnixSocketHubClient::connect(&sock)
            && matches!(probe.request(HubRequest::Ping), Ok(HubResponse::Pong))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // Reconnect transparently replays BindClientWindow + SubscribeReview on hub2!
    assert_eq!(
        rev_client
            .request(HubRequest::ToggleReviewFullscreen {
                window_id: None,
                tmux_pane_id: Some("%51".into()),
            })
            .unwrap(),
        HubResponse::ReviewFullscreen { zoomed: true }
    );
    assert_eq!(
        rev_client
            .request(HubRequest::ReturnFromReview {
                window_id: None,
                tmux_pane_id: Some("%51".into()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Ok
    );
    assert!(
        !tmux_state
            .lock()
            .unwrap()
            .panes
            .iter()
            .any(|p| p.pane_id == "%51")
    );

    drop(rev_client);
    hub2.shutdown();
    let _ = t2.join();
    let _ = fs::remove_file(&sock);
    let _ = fs::remove_file(sock.with_extension("lock"));
}
