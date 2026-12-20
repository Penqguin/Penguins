use super::*;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::tmux::TmuxOutput;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

fn meta(env_id: &str, project_id: &str, thread_id: &str) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        project_id: project_id.into(),
        title: thread_id.into(),
        status: "idle".into(),
        active_run_id: None,
        parent_thread_id: None,
        lineage: ThreadLineage::default(),
        worktree_path: None,
        branch: Some("main".into()),
        model: None,
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        settled: false,
        updated_at: None,
    }
}

fn snap(meta: ThreadMeta) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta,
        project_root: "/tmp/proj".into(),
        messages: vec![],
        activity: vec![],
        pending_requests: vec![],
        queued_messages: vec![],
        context_usage: None,
        attention: ThreadAttention::default(),
    }
}

struct MiniEnv {
    root: String,
}
impl Environment for MiniEnv {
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
            projects: vec![ProjectRecord {
                id: "proj".into(),
                title: "Proj".into(),
                workspace_root: self.root.clone(),
                archived: false,
            }],
            threads: vec![
                ThreadShellRecord {
                    meta: meta("local", "proj", "t1"),
                    pending_request_ids: vec![],
                    queued_count: 0,
                    last_run_failed: false,
                },
                ThreadShellRecord {
                    meta: meta("local", "proj", "t2"),
                    pending_request_ids: vec![],
                    queued_count: 0,
                    last_run_failed: false,
                },
            ],
            workflows: vec![],
        })
    }
    fn fetch_thread(&mut self, id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        Ok(snap(meta("local", "proj", id)))
    }
    fn pending_requests_snapshot(
        &mut self,
        _id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        Ok(RequestSnapshot::default())
    }
    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(vec![])
    }
    fn list_skills(
        &mut self,
        _root: &str,
        _provider: Option<&str>,
    ) -> Result<Vec<penguins::skills::Skill>, EnvironmentError> {
        Ok(vec![])
    }
    fn list_branches(&mut self, _project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(vec![])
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
        Ok("new".into())
    }
    fn send_message(&mut self, id: &str, _text: &str) -> Result<SendResult, EnvironmentError> {
        Ok(SendResult {
            thread_id: id.into(),
            run_id: None,
            queued: false,
        })
    }
    fn interrupt_turn(
        &mut self,
        _id: &str,
        _run_id: &str,
        _hold: bool,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn respond_request(
        &mut self,
        _id: &str,
        _req: &str,
        _resp: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_model(&mut self, _id: &str, _model: &ModelSelection) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_runtime_mode(&mut self, _id: &str, _mode: RuntimeMode) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_interaction_mode(
        &mut self,
        _id: &str,
        _mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn rename_thread(&mut self, _id: &str, _title: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn archive_thread(&mut self, _id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn delete_thread(&mut self, _id: &str, _rm_wt: bool) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn edit_queued_message(
        &mut self,
        _id: &str,
        _mid: &str,
        _text: &str,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn cancel_queued_message(&mut self, _id: &str, _mid: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn resume_held_queue(&mut self, _id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn subscribe_thread(&mut self, _id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn unsubscribe_thread(&mut self, _id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(vec![])
    }
}

struct TestTmuxGuard {
    socket: String,
    hub_sock: PathBuf,
    state_path: PathBuf,
}
impl Drop for TestTmuxGuard {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
        let _ = std::fs::remove_file(&self.hub_sock);
        let _ = std::fs::remove_file(self.hub_sock.with_extension("lock"));
        let _ = std::fs::remove_file(&self.state_path);
        let _ = std::fs::remove_file(self.state_path.with_extension("lock"));
    }
}

fn setup_hub(label: &str, cwd: &Path) -> (TestTmuxGuard, Arc<HubServer>, thread::JoinHandle<()>) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        % 10_000;
    let sock_name = format!("pg-cli-{label}-{}-{nanos}", std::process::id());
    let hub_sock = std::env::temp_dir().join(format!("{sock_name}.sock"));
    let state_path = std::env::temp_dir().join(format!("{sock_name}.json"));
    let server = Arc::new(
        HubServer::new(
            &hub_sock,
            vec![Box::new(MiniEnv {
                root: cwd.to_string_lossy().into_owned(),
            })],
        )
        .with_tmux(
            "penguins",
            Box::new(RealTmux {
                socket: Some(sock_name.clone()),
            }),
        )
        .with_tmux_socket(Some(sock_name.clone()))
        .with_state_path(Some(state_path.clone()))
        .with_sidebar_width(24)
        .with_sidebar_command("sleep 60"),
    );
    let srv_handle = {
        let s = Arc::clone(&server);
        thread::spawn(move || {
            let _ = s.run();
        })
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(mut c) = UnixSocketHubClient::connect(&hub_sock)
            && matches!(c.request(HubRequest::Ping), Ok(HubResponse::Pong))
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    (
        TestTmuxGuard {
            socket: sock_name,
            hub_sock,
            state_path,
        },
        server,
        srv_handle,
    )
}

#[test]
fn live_resume_preserves_active_split_pane_and_sends_no_switch() {
    if !tmux_available() {
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    let (guard, server, srv_handle) = setup_hub("resume", &cwd);
    let runner = RealTmux {
        socket: Some(guard.socket.clone()),
    };
    let layout = TmuxLayout::new(
        RealTmux {
            socket: Some(guard.socket.clone()),
        },
        "penguins",
    );

    layout
        .ensure_browse_window(&cwd, "sleep 60", "sleep 60", 24)
        .unwrap();
    let browse_win_id = layout.browse_window_id().unwrap();
    let pane_t1 = layout
        .list_window_panes(Some(&browse_win_id))
        .into_iter()
        .find(|p| p.role == "thread")
        .unwrap();
    let pane_t2_id = layout
        .split_thread_pane(Some(&browse_win_id), true, "split-t2", &cwd, "sleep 60")
        .unwrap();
    let _ = runner.run(&["select-pane", "-t", &pane_t2_id]);

    let mut c1 = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    c1.request(HubRequest::BindClientWindow {
        window_id: None,
        tmux_pane_id: Some(pane_t1.tmux_pane_id.clone()),
    })
    .unwrap();
    c1.request(HubRequest::SubscribeThread {
        pane_id: "browse".into(),
        env_id: "local".into(),
        thread_id: Some("t1".into()),
        project_id: Some("proj".into()),
    })
    .unwrap();

    let mut c2 = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    c2.request(HubRequest::BindClientWindow {
        window_id: None,
        tmux_pane_id: Some(pane_t2_id.clone()),
    })
    .unwrap();
    c2.request(HubRequest::SubscribeThread {
        pane_id: "split-t2".into(),
        env_id: "local".into(),
        thread_id: Some("t2".into()),
        project_id: Some("proj".into()),
    })
    .unwrap();

    // Stale saved state points to t1 while t2 is live and active!
    let mut saved = WorkspaceState::for_path(&guard.state_path);
    let scope = WorkspaceState::tmux_scope_key(Some(&guard.socket), "penguins");
    saved.set_last_workspace_for_scope(
        &scope,
        Some(LastWorkspaceView {
            env_id: "local".into(),
            project_id: Some("proj".into()),
            thread_id: Some("t1".into()),
            side_open: false,
            selected_side_chat_id: None,
        }),
    );

    let mut cli = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    prepare_tmux_launch(
        &cwd,
        None,
        true,
        Some(&guard.socket),
        "penguins",
        &guard.hub_sock,
        &Config::default(),
        &saved,
        "penguins",
        Some("sleep 60"),
        &mut cli,
        &layout,
    )
    .unwrap();

    let active = layout
        .list_window_panes(Some(&browse_win_id))
        .into_iter()
        .find(|p| p.active)
        .unwrap();
    assert_eq!(
        active.tmux_pane_id, pane_t2_id,
        "live --resume must preserve active t2 pane"
    );
    assert!(c1.poll_event(Duration::from_millis(80)).unwrap().is_none());
    assert!(c2.poll_event(Duration::from_millis(80)).unwrap().is_none());

    server.shutdown();
    let _ = srv_handle.join();
}

#[test]
fn plain_launch_resolves_renamed_browse_by_role_without_touching_manual_shell() {
    if !tmux_available() {
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    let (guard, server, srv_handle) = setup_hub("renamed", &cwd);
    let runner = RealTmux {
        socket: Some(guard.socket.clone()),
    };
    let layout = TmuxLayout::new(
        RealTmux {
            socket: Some(guard.socket.clone()),
        },
        "penguins",
    );

    layout
        .ensure_browse_window(&cwd, "sleep 60", "sleep 60", 24)
        .unwrap();
    let browse_win_id = layout.browse_window_id().unwrap();
    let browse_pane = layout
        .list_window_panes(Some(&browse_win_id))
        .into_iter()
        .find(|p| p.role == "thread")
        .unwrap();
    // Rename browse window away from "browse", hide its sidebar (expecting visible), and
    // focus a separate manual shell window.
    let _ = runner.run(&["rename-window", "-t", &browse_win_id, "my-chats"]);
    let sidebar_id = layout
        .sidebar_pane_in_window(Some(&browse_win_id))
        .unwrap()
        .tmux_pane_id;
    let _ = runner.run(&["kill-pane", "-t", &sidebar_id]);
    layout.set_window_sidebar_state(&browse_win_id, true, 24);
    let manual_win_id = runner
        .run(&[
            "new-window",
            "-P",
            "-F",
            "#{window_id}",
            "-t",
            "=penguins:",
            "-n",
            "manual-shell",
            "sleep 60",
        ])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    let _ = runner.run(&["select-window", "-t", &manual_win_id]);

    let mut browse_client = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    browse_client
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some(browse_pane.tmux_pane_id),
        })
        .unwrap();
    browse_client
        .request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("t1".into()),
            project_id: Some("proj".into()),
        })
        .unwrap();

    let mut cli = UnixSocketHubClient::connect(&guard.hub_sock).unwrap();
    let saved = WorkspaceState::in_memory();
    prepare_tmux_launch(
        &cwd,
        None,
        false,
        Some(&guard.socket),
        "penguins",
        &guard.hub_sock,
        &Config::default(),
        &saved,
        "penguins",
        Some("sleep 60"),
        &mut cli,
        &layout,
    )
    .unwrap();

    assert_eq!(
        layout.window_id(None).as_deref(),
        Some(browse_win_id.as_str())
    );
    assert!(
        layout
            .sidebar_pane_in_window(Some(&browse_win_id))
            .is_some()
    );
    assert!(
        layout
            .sidebar_pane_in_window(Some(&manual_win_id))
            .is_none()
    );
    let ev = browse_client
        .poll_event(Duration::from_millis(500))
        .unwrap();
    assert!(matches!(
        ev,
        Some(HubEvent::SwitchPaneTarget {
            thread_id: None,
            ..
        })
    ));

    server.shutdown();
    let _ = srv_handle.join();
}

#[test]
fn plain_launch_aborts_before_mutation_when_select_window_fails() {
    struct FailSelectTmux {
        calls: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl TmuxRunner for FailSelectTmux {
        fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            match args.first().copied() {
                Some("has-session") => Ok(TmuxOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    success: true,
                }),
                Some("list-windows") => Ok(TmuxOutput {
                    stdout: "@42\tbrowse\n".into(),
                    stderr: String::new(),
                    success: true,
                }),
                Some("select-window") => Ok(TmuxOutput {
                    stdout: String::new(),
                    stderr: "can't find window".into(),
                    success: false,
                }),
                _ => Ok(TmuxOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    success: true,
                }),
            }
        }
        fn run_interactive(&self, _args: &[&str]) -> Result<(), String> {
            Ok(())
        }
    }
    struct RecordingHub(Vec<HubRequest>);
    impl HubClient for RecordingHub {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            self.0.push(req);
            Ok(HubResponse::Sidebar(SidebarSnapshot::default()))
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let calls = Arc::new(Mutex::new(vec![]));
    let layout = TmuxLayout::new(
        FailSelectTmux {
            calls: Arc::clone(&calls),
        },
        "penguins",
    );
    let mut hub = RecordingHub(vec![]);
    let res = prepare_tmux_launch(
        Path::new("/tmp"),
        None,
        false,
        Some("s"),
        "penguins",
        Path::new("/tmp/h.sock"),
        &Config::default(),
        &WorkspaceState::in_memory(),
        "penguins",
        Some("sleep 60"),
        &mut hub,
        &layout,
    );
    assert!(res.is_err());
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.first().map(String::as_str) == Some("split-window")),
        "must NOT recover sidebar after select-window error"
    );
    assert!(
        !hub.0.iter().any(|r| matches!(
            r,
            HubRequest::BindClientWindow { .. } | HubRequest::SidebarAction(_)
        )),
        "must NOT bind or dispatch NewThread after select-window error"
    );
}

#[test]
fn cold_resume_scopes_by_socket_session_and_validates_stale_targets() {
    let mut state = WorkspaceState::in_memory();
    let other_scope = WorkspaceState::tmux_scope_key(Some("other"), "penguins");
    let this_scope = WorkspaceState::tmux_scope_key(Some("this"), "penguins");
    state.set_last_workspace_for_scope(
        &other_scope,
        Some(LastWorkspaceView {
            env_id: "local".into(),
            project_id: Some("proj".into()),
            thread_id: Some("t1".into()),
            side_open: false,
            selected_side_chat_id: None,
        }),
    );
    assert!(state.last_workspace_for_scope(&this_scope).is_none());
    assert!(
        state
            .last_workspace_for_scope(WorkspaceState::standalone_scope_key())
            .is_none()
    );

    let snapshot = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }],
        projects: vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            threads: vec![SidebarThreadNode {
                meta: meta("local", "proj", "live-1"),
                attention: ThreadAttention::default(),
                children: vec![],
            }],
        }],
        ..SidebarSnapshot::default()
    };
    let stale = LastWorkspaceView {
        env_id: "local".into(),
        project_id: Some("deleted-proj".into()),
        thread_id: Some("deleted-thread".into()),
        side_open: false,
        selected_side_chat_id: None,
    };
    let (env_id, proj_id, tid) = validate_cold_resume_view(Some(&stale), &snapshot);
    assert_eq!(env_id, "local");
    assert_eq!(proj_id, None);
    assert_eq!(tid, None);
    let valid = LastWorkspaceView {
        env_id: "local".into(),
        project_id: Some("proj".into()),
        thread_id: Some("live-1".into()),
        side_open: false,
        selected_side_chat_id: None,
    };
    let (_, proj_id, tid) = validate_cold_resume_view(Some(&valid), &snapshot);
    assert_eq!(proj_id.as_deref(), Some("proj"));
    assert_eq!(tid.as_deref(), Some("live-1"));
}
