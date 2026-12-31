use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::hub::{is_hub_running, socket_path};
use penguins::protocol::{HubClient, HubRequest, HubResponse, HubWireMessage};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn unix_client_roundtrips_newline_delimited_wire_messages() {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("penguins-hub-test-{id}.sock"));
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let request: HubWireMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(
            request,
            HubWireMessage::Request {
                request: HubRequest::Ping,
                ..
            }
        ));
        serde_json::to_writer(
            &mut stream,
            &HubWireMessage::Response {
                id: 1,
                response: HubResponse::Pong,
            },
        )
        .unwrap();
        stream.write_all(b"\n").unwrap();
    });
    let mut client = UnixSocketHubClient::connect(&path).unwrap();
    assert!(matches!(
        client.request(HubRequest::Ping).unwrap(),
        HubResponse::Pong
    ));
    server.join().unwrap();
    std::fs::remove_file(path).unwrap();
}

#[test]
fn socket_path_directory_is_user_private() {
    let path = socket_path(None, "penguins-test").unwrap();
    let metadata = std::fs::metadata(path.parent().unwrap()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    assert!(!is_hub_running(&path));
}

#[test]
fn hub_server_sets_private_socket_mode_and_shuts_down_over_ipc() {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("penguins-hub-server-{id}.sock"));
    let server = HubServer::new(&path, Vec::new());
    let worker = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if path.exists() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(path.exists());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut client = UnixSocketHubClient::connect(&path).unwrap();
    // Zero-duration idle poll must succeed cleanly (never EINVAL).
    assert_eq!(
        client
            .poll_event(std::time::Duration::ZERO)
            .expect("zero-duration poll should not fail"),
        None
    );
    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    worker.join().unwrap();
    assert!(!path.exists());
}

#[test]
fn hub_server_refuses_to_remove_non_socket_file() {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("penguins-hub-nonsock-{id}.sock"));
    std::fs::write(&path, b"not a socket").unwrap();
    let server = HubServer::new(&path, Vec::new());
    let err = server.run().unwrap_err();
    assert!(err.contains("non-socket"));
    assert!(path.exists());
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("lock"));
}

#[test]
fn session_lock_keeps_inode_and_blocks_concurrent_holder() {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sock = std::env::temp_dir().join(format!("penguins-lock-test-{id}.sock"));
    let lock_path = sock.with_extension("lock");
    let guard = penguins::hub::acquire_session_lock(&sock).unwrap();
    assert!(lock_path.exists());
    // A second contender must fail while the lock is held.
    assert!(penguins::hub::acquire_session_lock(&sock).is_err());
    drop(guard);
    // The lock file remains in place so contenders never split across unlinked inodes.
    assert!(lock_path.exists());
    // After releasing the descriptor, a new holder can acquire the same inode cleanly.
    let guard2 = penguins::hub::acquire_session_lock(&sock).unwrap();
    drop(guard2);
    let _ = std::fs::remove_file(&lock_path);
}

#[test]
fn unix_client_reconnects_after_hub_restart() {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("penguins-hub-reconnect-{id}.sock"));

    // Start Hub #1, connect, then shut it down.
    let server1 = HubServer::new(&path, Vec::new());
    let handle1 = thread::spawn(move || server1.run().unwrap());
    for _ in 0..100 {
        if path.exists() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut client = UnixSocketHubClient::connect(&path).unwrap();
    let mut sidebar = penguins::tui::Sidebar::new(&penguins::config::Config::default());
    sidebar.sync_initial(&mut client).unwrap();
    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    handle1.join().unwrap();

    // Drain any final notice emitted by Hub #1 before Hub #2 starts: orderly Hub restart must
    // deliver the reconnect Notice (never HubEvent::Shutdown) before closing the socket.
    let mut saw_reconnect_notice = false;
    while let Ok(Some(ev)) = client.poll_event(std::time::Duration::from_millis(100)) {
        if matches!(&ev, penguins::protocol::HubEvent::Notice(msg) if msg.contains("reconnecting"))
        {
            saw_reconnect_notice = true;
        }
        sidebar.apply_hub_event(ev);
    }
    assert!(
        saw_reconnect_notice,
        "expected subscriber to receive reconnect Notice before EOF"
    );
    assert!(!sidebar.should_quit);

    // Start Hub #2 on the same socket path.
    let server2 = HubServer::new(&path, Vec::new());
    let handle2 = thread::spawn(move || server2.run().unwrap());
    for _ in 0..100 {
        if path.exists() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }

    // Client detects closed socket and transparently reconnects on next poll/Ping.
    assert!(matches!(
        client.request(HubRequest::Ping).unwrap(),
        HubResponse::Pong
    ));
    assert!(!sidebar.should_quit);
    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    handle2.join().unwrap();
    let _ = std::fs::remove_file(path.with_extension("lock"));
}

#[test]
fn hub_rejects_archive_when_shell_jobs_change_after_inspection() {
    use penguins::tmux::{TmuxOutput, TmuxRunner};
    use std::sync::{Arc, Mutex};

    struct DynamicJobsTmux(Arc<Mutex<String>>);
    impl TmuxRunner for DynamicJobsTmux {
        fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
            let stdout = match args.first().copied() {
                Some("list-windows") => {
                    if args.iter().any(|a| a.contains("#{window_id}")) {
                        "@10\tt1\n".to_owned()
                    } else {
                        "t1\n".to_owned()
                    }
                }
                Some("list-panes") => self.0.lock().unwrap().clone(),
                _ => String::new(),
            };
            Ok(TmuxOutput {
                stdout,
                stderr: String::new(),
                success: true,
            })
        }
    }

    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("penguins-hub-jobs-race-{id}.sock"));
    let panes = Arc::new(Mutex::new("penguins\nzsh\n".to_owned()));
    let server = HubServer::new(&path, Vec::new())
        .with_tmux("penguins", Box::new(DynamicJobsTmux(panes.clone())));
    let handle = thread::spawn(move || server.run().unwrap());
    // The socket path can exist before the Hub starts listening.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut client = loop {
        match UnixSocketHubClient::connect(&path) {
            Ok(client) => break client,
            Err(err) if handle.is_finished() || std::time::Instant::now() >= deadline => {
                panic!("Hub failed to start: {err}");
            }
            Err(_) => thread::sleep(std::time::Duration::from_millis(5)),
        }
    };
    // 1. Modal opens: CheckShellJobs sees no active jobs.
    let jobs = client
        .request(HubRequest::CheckShellJobs {
            env_id: "local".into(),
            thread_id: "t1".into(),
        })
        .unwrap();
    assert_eq!(jobs, HubResponse::ShellJobs(Vec::new()));

    // 2. User starts `cargo` in Companion shell before confirming the modal.
    *panes.lock().unwrap() = "penguins\ncargo\n".to_owned();

    // Even if a second client inspects and sees `cargo`, Client 1's confirmation must still be
    // rejected because inspection state is scoped per client.
    let mut client2 = UnixSocketHubClient::connect(&path).unwrap();
    let jobs2 = client2
        .request(HubRequest::CheckShellJobs {
            env_id: "local".into(),
            thread_id: "t1".into(),
        })
        .unwrap();
    assert_eq!(jobs2, HubResponse::ShellJobs(vec!["cargo".into()]));

    // 3. Confirming archive from Client 1 must be rejected because active jobs changed for Client 1.
    let resp = client
        .request(HubRequest::ThreadCommand(
            penguins::protocol::ThreadCommand::ArchiveThread {
                env_id: "local".into(),
                thread_id: "t1".into(),
                remove_clean_worktree: false,
            },
        ))
        .unwrap();
    assert!(
        matches!(resp, HubResponse::Error(ref msg) if msg.contains("Active Companion shell jobs changed")),
        "expected job-change rejection, got: {resp:?}"
    );

    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    handle.join().unwrap();
    let _ = std::fs::remove_file(path.with_extension("lock"));
}

#[test]
fn hub_delivers_shutdown_event_when_tmux_session_terminates() {
    use penguins::tmux::{TmuxOutput, TmuxRunner};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct ToggleSessionTmux(Arc<AtomicBool>);
    impl TmuxRunner for ToggleSessionTmux {
        fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
            let success = if args.first() == Some(&"has-session") {
                self.0.load(Ordering::Relaxed)
            } else {
                true
            };
            Ok(TmuxOutput {
                stdout: String::new(),
                stderr: String::new(),
                success,
            })
        }
    }

    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("penguins-hub-sess-term-{id}.sock"));
    let alive = Arc::new(AtomicBool::new(true));
    let server = HubServer::new(&path, Vec::new())
        .with_tmux("penguins", Box::new(ToggleSessionTmux(alive.clone())));
    let handle = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if path.exists() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }

    let mut client = UnixSocketHubClient::connect(&path).unwrap();
    assert!(matches!(
        client.request(HubRequest::SubscribeSidebar).unwrap(),
        HubResponse::Sidebar(_)
    ));

    // Wait >1s so Hub observes session_seen_alive = true, then mark session dead.
    thread::sleep(std::time::Duration::from_millis(1150));
    alive.store(false, Ordering::Relaxed);

    // Wait up to 3s for the Hub's liveness check to fire and flush HubEvent::Shutdown before EOF.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut saw_shutdown = false;
    while std::time::Instant::now() < deadline {
        match client.poll_event(std::time::Duration::from_millis(200)) {
            Ok(Some(penguins::protocol::HubEvent::Shutdown)) => {
                saw_shutdown = true;
                break;
            }
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => break,
        }
    }
    handle.join().unwrap();
    assert!(
        saw_shutdown,
        "expected subscriber to receive HubEvent::Shutdown before EOF on session termination"
    );
    let _ = std::fs::remove_file(path.with_extension("lock"));
}

#[test]
fn archive_recheck_detects_job_restarted_during_rpc_and_skips_window_close_and_worktree_removal() {
    use penguins::env::{
        EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    };
    use penguins::protocol::{
        BranchInfo, CreateThreadSpec, EnvironmentKind, EnvironmentSummary, InteractionMode,
        ModelCatalogEntry, ModelSelection, RequestResponse, RuntimeMode, ThreadAttention,
        ThreadMeta, ThreadSnapshotData,
    };
    use penguins::requests::RequestSnapshot;
    use penguins::skills::Skill;
    use penguins::tmux::{TmuxOutput, TmuxRunner};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // Create a real clean git repo + clean git worktree so remove_clean_worktree would remove it
    // if the Hub failed to skip worktree removal when keeping the window open.
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("penguins-archive-recheck-{id}"));
    let repo = base.join("repo");
    let wt = base.join("wt");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |cwd: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/recheck",
            wt.to_str().unwrap(),
        ],
    );

    struct SequencedTmux {
        panes: Arc<Mutex<String>>,
        killed_window: Arc<Mutex<bool>>,
    }
    impl TmuxRunner for SequencedTmux {
        fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
            if args.first() == Some(&"kill-window") {
                *self.killed_window.lock().unwrap() = true;
            }
            let stdout = match args.first().copied() {
                Some("list-windows") => {
                    if args.iter().any(|a| a.contains("#{window_id}")) {
                        "@10\tt1\n".to_owned()
                    } else {
                        "t1\n".to_owned()
                    }
                }
                Some("list-panes") => self.panes.lock().unwrap().clone(),
                _ => String::new(),
            };
            Ok(TmuxOutput {
                stdout,
                stderr: String::new(),
                success: true,
            })
        }
    }

    struct ArchiveSpawnsJobEnv {
        repo: String,
        wt: String,
        panes: Arc<Mutex<String>>,
    }
    impl Environment for ArchiveSpawnsJobEnv {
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
            Ok(ShellSnapshot::default())
        }
        fn fetch_thread(
            &mut self,
            thread_id: &str,
        ) -> Result<ThreadSnapshotData, EnvironmentError> {
            Ok(ThreadSnapshotData {
                meta: ThreadMeta {
                    env_id: "local".into(),
                    thread_id: thread_id.into(),
                    project_id: "p1".into(),
                    title: "Test".into(),
                    status: "idle".into(),
                    active_run_id: None,
                    parent_thread_id: None,
                    lineage: Default::default(),
                    worktree_path: Some(self.wt.clone()),
                    branch: Some("feat/recheck".into()),
                    model: None,
                    runtime_mode: RuntimeMode::FullAccess,
                    interaction_mode: InteractionMode::Default,
                    settled: false,
                    updated_at: None,
                },
                project_root: self.repo.clone(),
                messages: Vec::new(),
                activity: Vec::new(),
                pending_requests: Vec::new(),
                queued_messages: Vec::new(),
                context_usage: None,
                attention: ThreadAttention::default(),
            })
        }
        fn pending_requests_snapshot(
            &mut self,
            _thread_id: &str,
        ) -> Result<RequestSnapshot, EnvironmentError> {
            Ok(RequestSnapshot::default())
        }
        fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn list_skills(
            &mut self,
            _project_root: &str,
            _provider: Option<&str>,
        ) -> Result<Vec<Skill>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn list_branches(
            &mut self,
            _project_id: &str,
        ) -> Result<Vec<BranchInfo>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn add_project(&mut self, _path: &str) -> Result<ProjectRecord, EnvironmentError> {
            Err(EnvironmentError::Unsupported("unused".into()))
        }
        fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
            Err(EnvironmentError::Unsupported("unused".into()))
        }
        fn send_message(
            &mut self,
            _thread_id: &str,
            _text: &str,
        ) -> Result<SendResult, EnvironmentError> {
            Err(EnvironmentError::Unsupported("unused".into()))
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
        fn set_model(
            &mut self,
            _thread_id: &str,
            _model: &ModelSelection,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn set_runtime_mode(
            &mut self,
            _thread_id: &str,
            _mode: RuntimeMode,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn set_interaction_mode(
            &mut self,
            _thread_id: &str,
            _mode: InteractionMode,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn rename_thread(
            &mut self,
            _thread_id: &str,
            _title: &str,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn archive_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
            // Simulate a NEW `cargo` job starting during the archive RPC after the old one exited.
            *self.panes.lock().unwrap() = "penguins\ncargo\n".to_owned();
            Ok(())
        }
        fn delete_thread(
            &mut self,
            _thread_id: &str,
            _remove_clean_worktree: bool,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn edit_queued_message(
            &mut self,
            _thread_id: &str,
            _message_id: &str,
            _text: &str,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn cancel_queued_message(
            &mut self,
            _thread_id: &str,
            _message_id: &str,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn resume_held_queue(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn subscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn unsubscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
            Ok(Vec::new())
        }
    }

    let sock = base.join("hub.sock");
    let panes = Arc::new(Mutex::new("penguins\ncargo\n".to_owned()));
    let killed_window = Arc::new(Mutex::new(false));
    let env = ArchiveSpawnsJobEnv {
        repo: repo.to_string_lossy().into_owned(),
        wt: wt.to_string_lossy().into_owned(),
        panes: panes.clone(),
    };
    let server = HubServer::new(&sock, vec![Box::new(env)]).with_tmux(
        "penguins",
        Box::new(SequencedTmux {
            panes: panes.clone(),
            killed_window: killed_window.clone(),
        }),
    );
    let handle = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let mut client = UnixSocketHubClient::connect(&sock).unwrap();
    // 1. Inspect sees initial `cargo` job.
    let inspected = client
        .request(HubRequest::CheckShellJobs {
            env_id: "local".into(),
            thread_id: "t1".into(),
        })
        .unwrap();
    assert_eq!(inspected, HubResponse::ShellJobs(vec!["cargo".into()]));

    // 2. Old `cargo` exits before the archive RPC runs (pre-RPC snapshot sees []).
    *panes.lock().unwrap() = "penguins\nzsh\n".to_owned();

    // 3. Archive RPC runs (which starts a NEW `cargo` job during the RPC) with remove_clean_worktree=true.
    let resp = client
        .request(HubRequest::ThreadCommand(
            penguins::protocol::ThreadCommand::ArchiveThread {
                env_id: "local".into(),
                thread_id: "t1".into(),
                remove_clean_worktree: true,
            },
        ))
        .unwrap();
    assert!(
        matches!(resp, HubResponse::Error(ref msg) if msg.contains("kept window open") && msg.contains("skipped worktree removal")),
        "expected window-kept + worktree-skipped error, got: {resp:?}"
    );
    assert!(
        !*killed_window.lock().unwrap(),
        "must not kill window when a new job started during archive RPC"
    );
    assert!(
        wt.exists(),
        "must not remove clean worktree while keeping window open"
    );

    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn archive_skips_worktree_removal_when_close_thread_window_fails() {
    use penguins::env::{
        EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    };
    use penguins::protocol::{
        BranchInfo, CreateThreadSpec, EnvironmentKind, EnvironmentSummary, InteractionMode,
        ModelCatalogEntry, ModelSelection, RequestResponse, RuntimeMode, ThreadAttention,
        ThreadMeta, ThreadSnapshotData,
    };
    use penguins::requests::RequestSnapshot;
    use penguins::skills::Skill;
    use penguins::tmux::{TmuxOutput, TmuxRunner};
    use std::process::Command;
    use std::time::Duration;

    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("penguins-archive-killfail-{id}"));
    let repo = base.join("repo");
    let wt = base.join("wt");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |cwd: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/killfail",
            wt.to_str().unwrap(),
        ],
    );

    struct KillFailTmux;
    impl TmuxRunner for KillFailTmux {
        fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
            match args.first().copied() {
                Some("kill-window") => Ok(TmuxOutput {
                    stdout: String::new(),
                    stderr: "can't kill window".into(),
                    success: false,
                }),
                Some("list-windows") => Ok(TmuxOutput {
                    stdout: if args.iter().any(|a| a.contains("#{window_id}")) {
                        "@10\tt1\n".into()
                    } else {
                        "t1\n".into()
                    },
                    stderr: String::new(),
                    success: true,
                }),
                Some("list-panes") => Ok(TmuxOutput {
                    stdout: "penguins\nzsh\n".into(),
                    stderr: String::new(),
                    success: true,
                }),
                _ => Ok(TmuxOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    success: true,
                }),
            }
        }
    }

    struct CleanWorktreeEnv {
        repo: String,
        wt: String,
    }
    impl Environment for CleanWorktreeEnv {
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
            Ok(ShellSnapshot::default())
        }
        fn fetch_thread(
            &mut self,
            thread_id: &str,
        ) -> Result<ThreadSnapshotData, EnvironmentError> {
            Ok(ThreadSnapshotData {
                meta: ThreadMeta {
                    env_id: "local".into(),
                    thread_id: thread_id.into(),
                    project_id: "p1".into(),
                    title: "Test".into(),
                    status: "idle".into(),
                    active_run_id: None,
                    parent_thread_id: None,
                    lineage: Default::default(),
                    worktree_path: Some(self.wt.clone()),
                    branch: Some("feat/killfail".into()),
                    model: None,
                    runtime_mode: RuntimeMode::FullAccess,
                    interaction_mode: InteractionMode::Default,
                    settled: false,
                    updated_at: None,
                },
                project_root: self.repo.clone(),
                messages: Vec::new(),
                activity: Vec::new(),
                pending_requests: Vec::new(),
                queued_messages: Vec::new(),
                context_usage: None,
                attention: ThreadAttention::default(),
            })
        }
        fn pending_requests_snapshot(
            &mut self,
            _thread_id: &str,
        ) -> Result<RequestSnapshot, EnvironmentError> {
            Ok(RequestSnapshot::default())
        }
        fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn list_skills(
            &mut self,
            _project_root: &str,
            _provider: Option<&str>,
        ) -> Result<Vec<Skill>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn list_branches(
            &mut self,
            _project_id: &str,
        ) -> Result<Vec<BranchInfo>, EnvironmentError> {
            Ok(Vec::new())
        }
        fn add_project(&mut self, _path: &str) -> Result<ProjectRecord, EnvironmentError> {
            Err(EnvironmentError::Unsupported("unused".into()))
        }
        fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
            Err(EnvironmentError::Unsupported("unused".into()))
        }
        fn send_message(
            &mut self,
            _thread_id: &str,
            _text: &str,
        ) -> Result<SendResult, EnvironmentError> {
            Err(EnvironmentError::Unsupported("unused".into()))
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
        fn set_model(
            &mut self,
            _thread_id: &str,
            _model: &ModelSelection,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn set_runtime_mode(
            &mut self,
            _thread_id: &str,
            _mode: RuntimeMode,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn set_interaction_mode(
            &mut self,
            _thread_id: &str,
            _mode: InteractionMode,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn rename_thread(
            &mut self,
            _thread_id: &str,
            _title: &str,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn archive_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn delete_thread(
            &mut self,
            _thread_id: &str,
            _remove_clean_worktree: bool,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn edit_queued_message(
            &mut self,
            _thread_id: &str,
            _message_id: &str,
            _text: &str,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn cancel_queued_message(
            &mut self,
            _thread_id: &str,
            _message_id: &str,
        ) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn resume_held_queue(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn subscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn unsubscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
            Ok(())
        }
        fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
            Ok(Vec::new())
        }
    }

    let sock = base.join("hub.sock");
    let env = CleanWorktreeEnv {
        repo: repo.to_string_lossy().into_owned(),
        wt: wt.to_string_lossy().into_owned(),
    };
    let server =
        HubServer::new(&sock, vec![Box::new(env)]).with_tmux("penguins", Box::new(KillFailTmux));
    let handle = thread::spawn(move || server.run().unwrap());
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let mut client = UnixSocketHubClient::connect(&sock).unwrap();
    assert_eq!(
        client
            .request(HubRequest::CheckShellJobs {
                env_id: "local".into(),
                thread_id: "t1".into(),
            })
            .unwrap(),
        HubResponse::ShellJobs(Vec::new())
    );
    let resp = client
        .request(HubRequest::ThreadCommand(
            penguins::protocol::ThreadCommand::ArchiveThread {
                env_id: "local".into(),
                thread_id: "t1".into(),
                remove_clean_worktree: true,
            },
        ))
        .unwrap();
    assert!(
        matches!(resp, HubResponse::Error(ref msg) if msg.contains("could not close thread window") && msg.contains("skipped worktree removal")),
        "expected close-window error, got: {resp:?}"
    );
    assert!(
        wt.exists(),
        "must not remove clean worktree when kill-window fails"
    );

    assert!(matches!(
        client.request(HubRequest::Shutdown).unwrap(),
        HubResponse::Ok
    ));
    handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&base);
}
