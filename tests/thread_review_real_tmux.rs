//! End-to-end smoke test exercising the compiled `penguins __review` binary in isolated tmux.

mod review_support;

use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::review::ReviewScope;
use penguins::tmux::RealTmux;
use penguins::tmux::TmuxRunner;
use penguins::tmux::layout::TmuxLayout;
use review_support::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as SysCommand;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = Path::new("/tmp").join(format!(
            "penguins-p2-real-{label}-{}-{nanos}",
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

fn init_repo(dir: &Path, file: &str, contents: &str) {
    for args in [
        vec!["init", "-b", "main"],
        vec!["add", "."],
        vec!["commit", "-m", "init"],
    ] {
        if args[0] == "add" {
            fs::write(dir.join(file), "initial\n").unwrap();
        }
        let out = SysCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(&args)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
    }
    fs::write(dir.join(file), contents).unwrap();
}

struct SmokeRepoEnv {
    project: ProjectRecord,
    thread: ThreadShellRecord,
    snap: ThreadSnapshotData,
}

impl SmokeRepoEnv {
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

impl Environment for SmokeRepoEnv {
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

#[test]
fn real_compiled_review_binary_in_isolated_private_tmux_with_fixture_hub() {
    if !SysCommand::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }

    let dir = TempDirGuard::new("real-bin");
    let repo = dir.path().join("repo");
    let xdg_cfg = dir.path().join("xdg_config");
    let xdg_state = dir.path().join("xdg_state");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&xdg_state).unwrap();
    init_repo(&repo, "alpha.rs", "alpha updated line\n");

    let sock_name = format!("penguins-p2-real-review-{}", std::process::id());
    struct TmuxServerGuard(String);
    impl Drop for TmuxServerGuard {
        fn drop(&mut self) {
            let _ = SysCommand::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .output();
        }
    }
    let _tmux_guard = TmuxServerGuard(sock_name.clone());

    let init_status = SysCommand::new("tmux")
        .args([
            "-L",
            &sock_name,
            "new-session",
            "-d",
            "-x",
            "160",
            "-y",
            "40",
            "-s",
            "penguins",
            "-n",
            "browse",
            "-c",
            &repo.to_string_lossy(),
            "sleep 60",
        ])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .status()
        .unwrap();
    assert!(init_status.success());

    let runner = RealTmux::new(Some(sock_name.clone()));
    for (k, v) in [
        ("XDG_CONFIG_HOME", xdg_cfg.to_string_lossy().into_owned()),
        ("XDG_STATE_HOME", xdg_state.to_string_lossy().into_owned()),
        (
            "PENGUINS_STATE_PATH",
            dir.path().join("state.json").to_string_lossy().into_owned(),
        ),
        (
            "PENGUINS_REVIEW_PREFS_PATH",
            dir.path()
                .join("review-prefs.json")
                .to_string_lossy()
                .into_owned(),
        ),
    ] {
        assert!(
            runner
                .run(&["set-environment", "-g", k, &v])
                .unwrap()
                .success
        );
    }

    let layout = TmuxLayout::new(&runner, "penguins");
    let win_id = layout.window_id(None).unwrap();
    let sidebar_pane = layout
        .list_window_panes(Some(&win_id))
        .into_iter()
        .next()
        .unwrap()
        .tmux_pane_id;
    layout.tag_pane_role(&sidebar_pane, "sidebar", "sidebar");
    let chat_pane = runner
        .run(&[
            "split-window",
            "-h",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &sidebar_pane,
            "sleep 60",
        ])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    layout.tag_pane_role(&chat_pane, "thread", "browse");
    layout.set_last_chat_pane(&win_id, &chat_pane);
    let manual_pane = runner
        .run(&[
            "split-window",
            "-v",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &chat_pane,
            "sleep 60",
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
    runner.run(&["select-pane", "-t", &chat_pane]).unwrap();

    let hub_sock = dir.path().join("hub.sock");
    let hub = Arc::new(
        HubServer::new(&hub_sock, vec![Box::new(SmokeRepoEnv::new(&repo))])
            .with_tmux("penguins", Box::new(RealTmux::new(Some(sock_name.clone()))))
            .with_tmux_socket(Some(sock_name.clone()))
            .with_review_binary(env!("CARGO_BIN_EXE_penguins"))
            .with_state_path(None),
    );
    let hub_thread = {
        let h = Arc::clone(&hub);
        std::thread::spawn(move || h.run())
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut chat_caller = loop {
        match UnixSocketHubClient::connect(&hub_sock) {
            Ok(c) => break c,
            Err(err) if hub_thread.is_finished() || Instant::now() >= deadline => {
                panic!("Hub startup failed: {err}")
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    chat_caller
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some(chat_pane.clone()),
        })
        .unwrap();

    assert_eq!(
        chat_caller
            .request(HubRequest::OpenReview {
                window_id: Some(win_id.clone()),
                env_id: "local".into(),
                thread_id: "ta".into(),
                scope: Some(ReviewScope::Auto),
                fallback_turn_id: Some("run-42".into()),
            })
            .unwrap(),
        HubResponse::Ok
    );

    let review_pane = layout
        .review_pane_in_window(Some(&win_id))
        .expect("review pane created")
        .tmux_pane_id;
    assert_eq!(layout.list_window_panes(Some(&win_id)).len(), 4);

    let render_deadline = Instant::now() + Duration::from_secs(8);
    let mut rendered = String::new();
    while Instant::now() < render_deadline {
        rendered = runner
            .run(&["capture-pane", "-p", "-t", &review_pane])
            .unwrap()
            .stdout;
        if rendered.contains("alpha.rs") && rendered.contains("run-42") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        rendered.contains("alpha.rs") && rendered.contains("run-42"),
        "expected compiled __review pane to render alpha.rs and forwarded turn run-42, got:\n{rendered}"
    );

    assert!(matches!(
        chat_caller
            .request(HubRequest::ReturnFromReview {
                window_id: Some(win_id.clone()),
                tmux_pane_id: Some(review_pane.clone()),
                close_pane: true,
            })
            .unwrap(),
        HubResponse::Error(_)
    ));
    assert_eq!(layout.list_window_panes(Some(&win_id)).len(), 4);

    assert!(
        runner
            .run(&["send-keys", "-t", &review_pane, "f"])
            .unwrap()
            .success
    );
    let zoom_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < zoom_deadline && !layout.is_window_zoomed(Some(&win_id)) {
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(layout.is_window_zoomed(Some(&win_id)));

    assert!(
        runner
            .run(&["send-keys", "-t", &review_pane, "Escape"])
            .unwrap()
            .success
    );
    let unzoom_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < unzoom_deadline
        && (layout.is_window_zoomed(Some(&win_id))
            || layout
                .active_pane_in_window(Some(&win_id))
                .is_none_or(|p| p.tmux_pane_id != chat_pane))
    {
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(!layout.is_window_zoomed(Some(&win_id)));
    assert_eq!(
        layout
            .active_pane_in_window(Some(&win_id))
            .unwrap()
            .tmux_pane_id,
        chat_pane
    );
    assert_eq!(layout.list_window_panes(Some(&win_id)).len(), 4);

    runner.run(&["select-pane", "-t", &review_pane]).unwrap();
    assert!(
        runner
            .run(&["send-keys", "-t", &review_pane, "q"])
            .unwrap()
            .success
    );
    let close_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < close_deadline && layout.list_window_panes(Some(&win_id)).len() > 3 {
        std::thread::sleep(Duration::from_millis(30));
    }
    let remaining = layout.list_window_panes(Some(&win_id));
    assert_eq!(remaining.len(), 3);
    assert!(remaining.iter().all(|p| p.role != "review"));
    assert!(remaining.iter().any(|p| p.tmux_pane_id == manual_pane));
    assert_eq!(
        layout
            .active_pane_in_window(Some(&win_id))
            .unwrap()
            .tmux_pane_id,
        chat_pane
    );
    let manual_pid_after = runner
        .run(&["display-message", "-p", "-t", &manual_pane, "#{pane_pid}"])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    assert_eq!(manual_pid, manual_pid_after);

    drop(chat_caller);
    hub.shutdown();
    let _ = hub_thread.join();
    let _ = fs::remove_file(&hub_sock);
    let _ = fs::remove_file(hub_sock.with_extension("lock"));
}
