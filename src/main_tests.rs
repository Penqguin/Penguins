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

#[path = "main_tests/live_launch.rs"]
mod live_launch;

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
        "must NOT bind or dispatch startup welcome after select-window error"
    );
}

#[test]
fn new_thread_startup_welcome_wire_compat_with_legacy_daemon_and_client() {
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(tag = "action", rename_all = "snake_case")]
    enum LegacySidebarAction {
        NewThread { env_id: String, project_id: String },
    }
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    enum LegacyHubRequest {
        SidebarAction(LegacySidebarAction),
    }
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum LegacyHubWireMessage {
        Request { id: u64, request: LegacyHubRequest },
    }

    // Ordinary NewThread omits `show_startup_art`, staying byte-for-byte compatible with legacy.
    let ordinary = HubWireMessage::Request {
        id: 1,
        request: HubRequest::SidebarAction(SidebarAction::NewThread {
            env_id: "local".into(),
            project_id: "proj".into(),
            show_startup_art: false,
        }),
    };
    let ordinary_json = serde_json::to_value(&ordinary).unwrap();
    assert_eq!(
        ordinary_json,
        serde_json::json!({
            "kind": "request",
            "id": 1,
            "request": {
                "type": "sidebar_action",
                "data": {
                    "action": "new_thread",
                    "env_id": "local",
                    "project_id": "proj",
                }
            }
        })
    );

    // Legacy client JSON without `show_startup_art` defaults to ordinary NewThread (`false`).
    let decoded: HubWireMessage = serde_json::from_value(ordinary_json).unwrap();
    assert_eq!(decoded, ordinary);

    // Startup welcome reuses `new_thread` with `show_startup_art: true`; legacy daemons ignore
    // the unknown field and accept the request as ordinary `NewThread`.
    let welcome = HubWireMessage::Request {
        id: 2,
        request: HubRequest::SidebarAction(SidebarAction::NewThread {
            env_id: "local".into(),
            project_id: "proj".into(),
            show_startup_art: true,
        }),
    };
    let welcome_json = serde_json::to_string(&welcome).unwrap();
    assert!(welcome_json.contains("\"show_startup_art\":true"));
    let legacy_decoded: LegacyHubWireMessage = serde_json::from_str(&welcome_json).unwrap();
    assert_eq!(
        legacy_decoded,
        LegacyHubWireMessage::Request {
            id: 2,
            request: LegacyHubRequest::SidebarAction(LegacySidebarAction::NewThread {
                env_id: "local".into(),
                project_id: "proj".into(),
            }),
        }
    );
}

#[test]
fn plain_reattach_succeeds_against_legacy_daemon_socket() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(tag = "action", rename_all = "snake_case")]
    enum LegacySidebarAction {
        NewThread { env_id: String, project_id: String },
    }
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    enum LegacyHubRequest {
        GetSidebarSnapshot,
        BindClientWindow {
            window_id: Option<String>,
            tmux_pane_id: Option<String>,
        },
        SidebarAction(LegacySidebarAction),
    }
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum LegacyHubWireMessage {
        Request { id: u64, request: LegacyHubRequest },
    }

    struct ExistingBrowseTmux;
    impl TmuxRunner for ExistingBrowseTmux {
        fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
            let stdout = match args.first().copied() {
                Some("list-windows") => "@42\tbrowse\n".into(),
                Some("list-panes") => "%1\tthread\t1\t0\t100\n".into(),
                Some("show-options") => "0\n".into(),
                _ => String::new(),
            };
            Ok(TmuxOutput {
                stdout,
                stderr: String::new(),
                success: true,
            })
        }
        fn run_interactive(&self, _args: &[&str]) -> Result<(), String> {
            Ok(())
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sock_path = std::env::temp_dir().join(format!(
        "penguins-legacy-daemon-{}-{nanos}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).unwrap();
    let received_new_thread = Arc::new(Mutex::new(None));
    let received_clone = Arc::clone(&received_new_thread);

    let srv = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let line = line.unwrap();
            let LegacyHubWireMessage::Request { id, request } =
                serde_json::from_str(&line).expect("legacy daemon must accept reattach request");
            let response = match request {
                LegacyHubRequest::GetSidebarSnapshot => HubResponse::Sidebar(SidebarSnapshot {
                    projects: vec![SidebarProjectNode {
                        env_id: "local".into(),
                        id: "proj".into(),
                        title: "Proj".into(),
                        workspace_root: "/tmp/proj".into(),
                        threads: vec![],
                    }],
                    ..SidebarSnapshot::default()
                }),
                LegacyHubRequest::BindClientWindow { .. } => HubResponse::Ok,
                LegacyHubRequest::SidebarAction(LegacySidebarAction::NewThread {
                    env_id,
                    project_id,
                }) => {
                    *received_clone.lock().unwrap() = Some((env_id, project_id));
                    HubResponse::Ok
                }
            };
            serde_json::to_writer(&mut writer, &HubWireMessage::Response { id, response }).unwrap();
            writer.write_all(b"\n").unwrap();
            writer.flush().unwrap();
        }
    });

    let mut client = UnixSocketHubClient::connect(&sock_path).unwrap();
    let layout = TmuxLayout::new(ExistingBrowseTmux, "penguins");
    let res = prepare_tmux_launch(
        Path::new("/tmp"),
        None,
        false,
        Some("s"),
        "penguins",
        &sock_path,
        &Config::default(),
        &WorkspaceState::in_memory(),
        "penguins",
        Some("sleep 60"),
        &mut client,
        &layout,
    );
    drop(client);
    srv.join().unwrap();
    let _ = std::fs::remove_file(&sock_path);

    assert!(
        res.is_ok(),
        "plain reattach failed on legacy daemon: {res:?}"
    );
    assert_eq!(
        *received_new_thread.lock().unwrap(),
        Some(("local".to_owned(), "proj".to_owned()))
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

#[test]
fn t3_passthrough_preserves_tui_flags_and_internal_routes() {
    let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();

    // No-arg TUI, Penguins flags, and internal routes never route to `t3`.
    assert!(t3_cli::extract_passthrough_args(&os(&[])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["-h"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["--help"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["-V"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["--version"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["-p", "status"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["--project", "thread"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["--resume"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["--no-tmux"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["-L", "sock"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["--session", "s"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["__hub", "--socket", "/tmp/x"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["__sidebar", "--socket", "/tmp/x"])).is_none());
    assert!(t3_cli::extract_passthrough_args(&os(&["__thread", "--socket", "/tmp/x"])).is_none());

    // Explicit `t3` escape strips only the leading `t3`.
    assert_eq!(
        t3_cli::extract_passthrough_args(&os(&["t3"])),
        Some(os(&[]))
    );
    assert_eq!(
        t3_cli::extract_passthrough_args(&os(&["t3", "--help"])),
        Some(os(&["--help"]))
    );
    assert_eq!(
        t3_cli::extract_passthrough_args(&os(&["t3", "t3", "--version"])),
        Some(os(&["t3", "--version"]))
    );
    assert_eq!(
        t3_cli::extract_passthrough_args(&os(&["t3", "__hub"])),
        Some(os(&["__hub"]))
    );

    // Every native `t3` subcommand forwards verbatim including trailing flags.
    for sub in t3_cli::NATIVE_SUBCOMMANDS {
        assert_eq!(
            t3_cli::extract_passthrough_args(&os(&[sub, "--help", "-p", "x"])),
            Some(os(&[sub, "--help", "-p", "x"]))
        );
    }

    // Existing `parse_args` continues to accept Penguins flags whose values match t3 names.
    assert_eq!(
        parse_args(&["-p".into(), "status".into()]),
        Ok(CliAction::Launch {
            project: Some("status".into()),
            resume: false,
            no_tmux: false,
            tmux_socket: None,
            session: DEFAULT_SESSION.into(),
        })
    );
}

#[test]
fn t3_recursion_guard_and_help_copy() {
    assert_eq!(t3_cli::next_forward_depth(None), Ok(1));
    assert_eq!(
        t3_cli::next_forward_depth(Some(std::ffi::OsStr::new(""))),
        Ok(1)
    );
    assert_eq!(
        t3_cli::next_forward_depth(Some(std::ffi::OsStr::new("0"))),
        Ok(1)
    );
    assert!(t3_cli::next_forward_depth(Some(std::ffi::OsStr::new("1"))).is_err());
    assert!(t3_cli::next_forward_depth(Some(std::ffi::OsStr::new("bad"))).is_err());

    let help = format_help();
    assert!(help.contains("penguins t3 [ARGS...]"));
    assert!(help.contains("uninstall"));
    assert!(help.contains("docs/t3-cli.md"));
}

#[test]
fn parse_args_unknown_error_points_to_t3_escape() {
    let err = parse_args(&["bogus".into()]).unwrap_err();
    assert!(err.contains("penguins t3"), "got: {err}");
}

#[test]
fn decode_penguins_args_rejects_non_utf8_with_escape_hint() {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bad = OsString::from(std::ffi::OsStr::from_bytes(b"bad-\xff"));
        let err = decode_penguins_args(&[bad]).unwrap_err();
        assert!(err.contains("penguins t3"), "got: {err}");
    }
}

#[test]
fn parse_review_args_accepts_scope_and_fallback_turn() {
    let args: Vec<String> = [
        "__review",
        "--socket",
        "/tmp/hub.sock",
        "--pane-id",
        "review-1",
        "--env",
        "local",
        "--thread",
        "ta",
        "--scope",
        "auto",
        "--fallback-turn",
        "run-42",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(
        parse_args(&args),
        Ok(CliAction::Review {
            socket: PathBuf::from("/tmp/hub.sock"),
            pane_id: "review-1".into(),
            env_id: "local".into(),
            thread_id: Some("ta".into()),
            scope: Some("auto".into()),
            fallback_turn_id: Some("run-42".into()),
        })
    );
}
