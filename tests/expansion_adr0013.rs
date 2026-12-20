use penguins::config::RemoteEnvironmentConfig;
use penguins::env::remote::{
    ReadOnlyRemoteEnvironment, SecretToken, load_credential_file, load_remote_environments_with,
    sanitize_diagnostic,
};
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::{
    BranchInfo, CreateSideChatSpec, CreateThreadSpec, EnvironmentKind, EnvironmentSummary,
    HubClient, HubRequest, HubResponse, InteractionMode, ModelCatalogEntry, ModelSelection,
    RequestDispatchResult, RequestResponse, RuntimeMode, SendDispatchResult, SidebarAction,
    ThreadAttention, ThreadCommand, ThreadLineage, ThreadMeta, ThreadSnapshotData,
    TranscriptMessage, WorkspaceTarget,
};
use penguins::requests::RequestSnapshot;
use penguins::skills::Skill;
use penguins::state::WorkspaceState;
use penguins::tmux::{TmuxOutput, TmuxRunner};
use penguins::triage::TriageEngine;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::path::PathBuf::from(format!("/tmp/pg13-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn connect_hub_with_retry(socket: &std::path::Path) -> UnixSocketHubClient {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match UnixSocketHubClient::connect(socket) {
            Ok(client) => return client,
            Err(_) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("failed to connect to Hub socket: {err}"),
        }
    }
}

struct FixtureEnv {
    id: String,
    kind: EnvironmentKind,
    title: String,
    ssh_host: Option<String>,
    secret_to_leak: Option<String>,
    fail_auth: Arc<Mutex<bool>>,
    writes: Arc<Mutex<usize>>,
    unsubscribed: Arc<Mutex<Vec<String>>>,
}

impl FixtureEnv {
    fn meta(&self) -> ThreadMeta {
        ThreadMeta {
            env_id: self.id.clone(),
            thread_id: "t1".into(),
            project_id: "p1".into(),
            title: self.title.clone(),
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
}

impl Environment for FixtureEnv {
    fn id(&self) -> &str {
        &self.id
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.id.clone(),
            label: self.id.clone(),
            kind: self.kind,
            connected: !*self.fail_auth.lock().unwrap(),
            ssh_host: self.ssh_host.clone(),
        }
    }
    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        if *self.fail_auth.lock().unwrap() {
            let tok = self.secret_to_leak.as_deref().unwrap_or("");
            return Err(EnvironmentError::Auth(format!("token expired: {tok}")));
        }
        Ok(ShellSnapshot {
            projects: vec![ProjectRecord {
                id: "p1".into(),
                title: format!("Project {}", self.title),
                workspace_root: format!("/tmp/{}", self.id),
                archived: false,
            }],
            threads: vec![ThreadShellRecord {
                meta: self.meta(),
                pending_request_ids: Vec::new(),
                queued_count: 0,
                last_run_failed: false,
            }],
            workflows: Vec::new(),
        })
    }
    fn fetch_thread(&mut self, _thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        if *self.fail_auth.lock().unwrap() {
            let tok = self.secret_to_leak.as_deref().unwrap_or("");
            return Err(EnvironmentError::Auth(format!("unauthorized {tok}")));
        }
        Ok(ThreadSnapshotData {
            meta: self.meta(),
            project_root: format!("/tmp/{}", self.id),
            messages: vec![TranscriptMessage {
                id: "m1".into(),
                role: "assistant".into(),
                text: format!("Reply from {}", self.title),
                run_id: None,
                streaming: false,
            }],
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
        Ok(RequestSnapshot {
            requests: Vec::new(),
            states: BTreeMap::new(),
        })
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
    fn list_branches(&mut self, _project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(Vec::new())
    }
    fn add_project(&mut self, _path: &str) -> Result<ProjectRecord, EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Err(EnvironmentError::Unsupported("stub".into()))
    }
    fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok("new".into())
    }
    fn send_message(
        &mut self,
        thread_id: &str,
        _text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(SendResult {
            thread_id: thread_id.into(),
            run_id: Some("r1".into()),
            queued: false,
        })
    }
    fn interrupt_turn(
        &mut self,
        _thread_id: &str,
        _run_id: &str,
        _hold_queue: bool,
    ) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn respond_request(
        &mut self,
        _thread_id: &str,
        _request_id: &str,
        _response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn set_model(
        &mut self,
        _thread_id: &str,
        _model: &penguins::protocol::ModelSelection,
    ) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn set_runtime_mode(
        &mut self,
        _thread_id: &str,
        _mode: RuntimeMode,
    ) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn set_interaction_mode(
        &mut self,
        _thread_id: &str,
        _mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn rename_thread(&mut self, _thread_id: &str, _title: &str) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn archive_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn delete_thread(
        &mut self,
        _thread_id: &str,
        _remove_clean_worktree: bool,
    ) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn edit_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn cancel_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
    ) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn resume_held_queue(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn subscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn unsubscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.unsubscribed.lock().unwrap().push(thread_id.to_owned());
        Ok(())
    }
    fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(Vec::new())
    }
}

#[test]
fn credential_file_enforces_0600_and_redacts_secrets_in_diagnostics() {
    let dir = temp_dir("creds");
    let cred = dir.join("remote.token");
    fs::write(&cred, "super-secret-bearer-token\n").unwrap();
    fs::set_permissions(&cred, fs::Permissions::from_mode(0o644)).unwrap();

    let err = load_credential_file(&cred).unwrap_err();
    assert!(matches!(err, EnvironmentError::Auth(_)));
    assert!(!err.to_string().contains("super-secret-bearer-token"));

    fs::set_permissions(&cred, fs::Permissions::from_mode(0o600)).unwrap();
    let token = load_credential_file(&cred).unwrap();
    assert!(!format!("{token:?}").contains("super-secret-bearer-token"));
    assert_eq!(
        sanitize_diagnostic("err with super-secret-bearer-token", Some(token.expose())),
        "err with [REDACTED]"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dual_environments_isolate_identical_ids_block_remote_writes_and_survive_expiry() {
    let dir = temp_dir("isolation");
    let socket = dir.join("hub.sock");

    let local_writes = Arc::new(Mutex::new(0));
    let remote_writes = Arc::new(Mutex::new(0));
    let remote_unsubs = Arc::new(Mutex::new(Vec::new()));
    let remote_fail_auth = Arc::new(Mutex::new(false));
    let secret = "top-secret-remote-tok";

    let local_env = FixtureEnv {
        id: "local".into(),
        kind: EnvironmentKind::Local,
        title: "LOCAL_THREAD".into(),
        ssh_host: None,
        secret_to_leak: None,
        fail_auth: Arc::new(Mutex::new(false)),
        writes: local_writes.clone(),
        unsubscribed: Arc::new(Mutex::new(Vec::new())),
    };
    let remote_inner = FixtureEnv {
        id: "remote".into(),
        kind: EnvironmentKind::Remote,
        title: "REMOTE_THREAD".into(),
        ssh_host: None,
        secret_to_leak: Some(secret.into()),
        fail_auth: remote_fail_auth.clone(),
        writes: remote_writes.clone(),
        unsubscribed: remote_unsubs.clone(),
    };
    let remote_env = ReadOnlyRemoteEnvironment::new(
        "remote",
        "Remote Box",
        None,
        SecretToken::new(secret).unwrap(),
        remote_inner,
    );

    // Verify Draft isolation with identical Thread ID `t1`
    let mut state = WorkspaceState::in_memory();
    state.set_draft(
        WorkspaceState::draft_thread_key("local", "t1"),
        "local draft",
    );
    state.set_draft(
        WorkspaceState::draft_thread_key("remote", "t1"),
        "remote draft",
    );
    assert_eq!(
        state.get_draft(&WorkspaceState::draft_thread_key("local", "t1")),
        "local draft"
    );
    assert_eq!(
        state.get_draft(&WorkspaceState::draft_thread_key("remote", "t1")),
        "remote draft"
    );

    // Verify Triage isolation and removing remote preserves local data
    let mut triage = TriageEngine::default();
    let mut l_check = FixtureEnv {
        id: "local".into(),
        kind: EnvironmentKind::Local,
        title: "LOCAL_THREAD".into(),
        ssh_host: None,
        secret_to_leak: None,
        fail_auth: Arc::new(Mutex::new(false)),
        writes: Arc::new(Mutex::new(0)),
        unsubscribed: Arc::new(Mutex::new(Vec::new())),
    };
    let mut r_check = FixtureEnv {
        id: "remote".into(),
        kind: EnvironmentKind::Remote,
        title: "REMOTE_THREAD".into(),
        ssh_host: None,
        secret_to_leak: None,
        fail_auth: Arc::new(Mutex::new(false)),
        writes: Arc::new(Mutex::new(0)),
        unsubscribed: Arc::new(Mutex::new(Vec::new())),
    };
    triage.set_environment(l_check.summary());
    triage.update_shell("local", l_check.fetch_shell().unwrap());
    triage.set_environment(r_check.summary());
    triage.update_shell("remote", r_check.fetch_shell().unwrap());
    assert_eq!(triage.sidebar_snapshot().projects.len(), 2);
    triage.remove_environment("remote");
    let snap = triage.sidebar_snapshot();
    assert_eq!(snap.projects.len(), 1);
    assert_eq!(snap.projects[0].env_id, "local");
    assert_eq!(snap.projects[0].threads[0].meta.title, "LOCAL_THREAD");

    // Hub dispatch enforces read-only remote allowlist with zero local fallback
    let server = Arc::new(
        HubServer::new(
            socket.clone(),
            vec![Box::new(local_env), Box::new(remote_env)],
        )
        .with_state_path(None),
    );
    let bg = server.clone();
    let handle = thread::spawn(move || bg.run());

    let mut client = connect_hub_with_retry(&socket);

    // Remote read succeeds
    let remote_read = client
        .request(HubRequest::SubscribeThread {
            pane_id: "pane-remote".into(),
            env_id: "remote".into(),
            thread_id: Some("t1".into()),
            project_id: Some("p1".into()),
        })
        .unwrap();
    assert!(matches!(
        remote_read,
        HubResponse::Thread(Some(ref t)) if t.meta.title == "REMOTE_THREAD"
    ));

    // Remote write rejected with zero remote or local mutations
    let remote_send = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            text: "should fail".into(),
            client_message_id: Some("cid-r".into()),
        }))
        .unwrap();
    assert!(matches!(
        remote_send,
        HubResponse::SendOutcome(SendDispatchResult::Rejected { reason }) if reason.contains("read-only")
    ));
    assert_eq!(*remote_writes.lock().unwrap(), 0);
    assert_eq!(*local_writes.lock().unwrap(), 0);

    // Expire remote credentials -> sanitized Auth error, subscription closed, local still works
    *remote_fail_auth.lock().unwrap() = true;
    let expired_read = client
        .request(HubRequest::ListProjects {
            env_id: "remote".into(),
        })
        .unwrap();
    match expired_read {
        HubResponse::Error(msg) => {
            assert!(
                !msg.contains(secret),
                "remote auth error leaked credential material"
            );
            assert!(msg.contains("[REDACTED]"));
        }
        other => panic!("expected sanitized auth error, got {other:?}"),
    }
    assert!(remote_unsubs.lock().unwrap().contains(&"t1".into()));

    // Sidebar snapshot reflects remote disconnected while local stays connected.
    let HubResponse::Sidebar(snap_after_expiry) =
        client.request(HubRequest::GetSidebarSnapshot).unwrap()
    else {
        panic!("expected sidebar snapshot");
    };
    let remote_sum = snap_after_expiry
        .environments
        .iter()
        .find(|e| e.id == "remote")
        .expect("remote summary present");
    let local_sum = snap_after_expiry
        .environments
        .iter()
        .find(|e| e.id == "local")
        .expect("local summary present");
    assert!(!remote_sum.connected);
    assert!(local_sum.connected);

    // Local Environment remains completely uninterrupted
    let local_send = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "local".into(),
            thread_id: "t1".into(),
            text: "hello local".into(),
            client_message_id: Some("cid-l".into()),
        }))
        .unwrap();
    assert!(matches!(
        local_send,
        HubResponse::SendOutcome(SendDispatchResult::Accepted { .. })
    ));
    assert_eq!(*local_writes.lock().unwrap(), 1);

    let _ = client.request(HubRequest::Shutdown);
    let _ = handle.join();
    let _ = fs::remove_dir_all(&dir);
}

#[derive(Clone, Default)]
struct RecordingTmux {
    commands: Arc<Mutex<Vec<Vec<String>>>>,
}

impl TmuxRunner for RecordingTmux {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        self.commands
            .lock()
            .unwrap()
            .push(args.iter().map(|s| (*s).to_owned()).collect());
        Ok(TmuxOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

#[test]
fn hub_dispatch_blocks_all_remote_mutations_and_companion_shell_even_unwrapped() {
    // Also exercise raw HTTP 401 line format directly against a simple TCP rejector.
    let raw_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let _ = raw_listener.set_nonblocking(true);
    let raw_addr = raw_listener.local_addr().unwrap();
    let raw_handle = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match raw_listener.accept() {
                Ok((s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    break s;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if line == "\r\n" || line == "\n" {
                break;
            }
            line.clear();
        }
        let _ = stream.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized",
        );
        let _ = stream.flush();
    });
    let raw_cfg = RemoteEnvironmentConfig {
        id: "raw-401".into(),
        label: "Raw 401".into(),
        origin: format!("http://127.0.0.1:{}", raw_addr.port()),
        ssh_host: None,
    };
    let (raw_envs, raw_warnings) =
        load_remote_environments_with(&[raw_cfg], |_| SecretToken::new("raw-tok-xyz"));
    assert!(raw_envs.is_empty());
    assert_eq!(raw_warnings.len(), 1);
    assert!(!raw_warnings[0].contains("raw-tok-xyz"));
    let _ = raw_handle.join();

    let dir = temp_dir("hub-guard");
    let socket = dir.join("hub.sock");
    let local_writes = Arc::new(Mutex::new(0));
    let remote_writes = Arc::new(Mutex::new(0));
    let tmux = RecordingTmux::default();

    let local_env = FixtureEnv {
        id: "local".into(),
        kind: EnvironmentKind::Local,
        title: "LOCAL".into(),
        ssh_host: None,
        secret_to_leak: None,
        fail_auth: Arc::new(Mutex::new(false)),
        writes: local_writes.clone(),
        unsubscribed: Arc::new(Mutex::new(Vec::new())),
    };
    // Intentionally UNWRAPPED remote Environment with ssh_host configured to verify Hub's own guard.
    let remote_fail_auth = Arc::new(Mutex::new(false));
    let remote_env = FixtureEnv {
        id: "remote".into(),
        kind: EnvironmentKind::Remote,
        title: "REMOTE".into(),
        ssh_host: Some("dev@vps.example".into()),
        secret_to_leak: None,
        fail_auth: remote_fail_auth.clone(),
        writes: remote_writes.clone(),
        unsubscribed: Arc::new(Mutex::new(Vec::new())),
    };

    let server = Arc::new(
        HubServer::new(
            socket.clone(),
            vec![Box::new(local_env), Box::new(remote_env)],
        )
        .with_tmux("penguins", Box::new(tmux.clone()))
        .with_state_path(None),
    );
    let bg = server.clone();
    let handle = thread::spawn(move || bg.run());

    let mut client = connect_hub_with_retry(&socket);

    // Companion shell rejected via both SidebarAction and ThreadCommand even when ssh_host is set.
    let open_shell_sidebar = client
        .request(HubRequest::SidebarAction(SidebarAction::OpenShell {
            env_id: "remote".into(),
            thread_id: "t1".into(),
        }))
        .unwrap();
    assert!(matches!(open_shell_sidebar, HubResponse::Error(msg) if msg.contains("read-only")));

    let open_shell_cmd = client
        .request(HubRequest::ThreadCommand(
            ThreadCommand::OpenCompanionShell {
                env_id: "remote".into(),
                thread_id: "t1".into(),
            },
        ))
        .unwrap();
    assert!(matches!(open_shell_cmd, HubResponse::Error(msg) if msg.contains("read-only")));

    // Send & ReconcileSend rejected.
    let send_resp = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            text: "hi".into(),
            client_message_id: Some("cid-1".into()),
        }))
        .unwrap();
    assert!(matches!(
        send_resp,
        HubResponse::SendOutcome(SendDispatchResult::Rejected { reason }) if reason.contains("read-only")
    ));
    let reconcile_resp = client
        .request(HubRequest::ReconcileSend {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            client_message_id: "cid-1".into(),
            text: "hi".into(),
        })
        .unwrap();
    assert!(matches!(
        reconcile_resp,
        HubResponse::SendOutcome(SendDispatchResult::Rejected { reason }) if reason.contains("read-only")
    ));

    // RespondRequest rejected without falling back or mutating.
    let respond_resp = client
        .request(HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            request_id: "r1".into(),
            response: RequestResponse::Decision {
                decision: "accept".into(),
            },
        }))
        .unwrap();
    assert!(matches!(
        respond_resp,
        HubResponse::RequestOutcome(RequestDispatchResult::Rejected { reason }) if reason.contains("read-only")
    ));

    // Every other remote mutation via ThreadCommand and SidebarAction is rejected at Hub dispatch.
    let error_requests = vec![
        HubRequest::ThreadCommand(ThreadCommand::CreateThread(CreateThreadSpec {
            env_id: "remote".into(),
            project_id: "p1".into(),
            project_root: "/tmp/remote".into(),
            branch: None,
            workspace: WorkspaceTarget::CurrentCheckout,
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            prompt: "hi".into(),
            command_id: None,
            client_message_id: None,
        })),
        HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(CreateSideChatSpec {
            env_id: "remote".into(),
            parent_thread_id: "t1".into(),
            project_id: "p1".into(),
            title: None,
            target_thread_id: None,
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            prompt: "side".into(),
            command_id: None,
            client_message_id: None,
        })),
        HubRequest::ThreadCommand(ThreadCommand::InterruptTurn {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            run_id: "run-1".into(),
            hold_queue: false,
        }),
        HubRequest::ThreadCommand(ThreadCommand::SetModel {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            model: ModelSelection {
                instance_id: "codex".into(),
                model: "gpt-5".into(),
                options: BTreeMap::new(),
            },
        }),
        HubRequest::ThreadCommand(ThreadCommand::SetRuntimeMode {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            mode: RuntimeMode::ApprovalRequired,
        }),
        HubRequest::ThreadCommand(ThreadCommand::SetInteractionMode {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            mode: InteractionMode::Plan,
        }),
        HubRequest::ThreadCommand(ThreadCommand::EditQueued {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            message_id: "q1".into(),
            text: "edit".into(),
        }),
        HubRequest::ThreadCommand(ThreadCommand::CancelQueued {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            message_id: "q1".into(),
        }),
        HubRequest::ThreadCommand(ThreadCommand::ResumeQueue {
            env_id: "remote".into(),
            thread_id: "t1".into(),
        }),
        HubRequest::ThreadCommand(ThreadCommand::RenameThread {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            title: "new title".into(),
        }),
        HubRequest::ThreadCommand(ThreadCommand::ArchiveThread {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            remove_clean_worktree: true,
        }),
        HubRequest::ThreadCommand(ThreadCommand::DeleteThread {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            remove_clean_worktree: true,
        }),
        HubRequest::ThreadCommand(ThreadCommand::AddProject {
            env_id: "remote".into(),
            path: "/tmp/new-proj".into(),
        }),
        HubRequest::SidebarAction(SidebarAction::RenameThread {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            title: "renamed".into(),
        }),
        HubRequest::SidebarAction(SidebarAction::ArchiveThread {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            remove_clean_worktree: true,
        }),
        HubRequest::CheckShellJobs {
            env_id: "remote".into(),
            thread_id: "t1".into(),
        },
        HubRequest::SidebarAction(SidebarAction::DeleteThread {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            remove_clean_worktree: true,
        }),
    ];
    for req in error_requests {
        let resp = client.request(req).unwrap();
        assert!(
            matches!(resp, HubResponse::Error(ref msg) if msg.contains("read-only")),
            "expected read-only rejection, got {resp:?}"
        );
    }

    // CheckShellJobs for an unknown/omitted remote must NOT fall through to local tmux.
    let unknown_jobs = client
        .request(HubRequest::CheckShellJobs {
            env_id: "omitted-remote".into(),
            thread_id: "t1".into(),
        })
        .unwrap();
    assert!(
        matches!(unknown_jobs, HubResponse::Error(ref msg) if msg.contains("Unknown environment")),
        "expected unknown-environment rejection, got {unknown_jobs:?}"
    );

    assert_eq!(*remote_writes.lock().unwrap(), 0);
    assert_eq!(*local_writes.lock().unwrap(), 0);
    assert!(
        tmux.commands.lock().unwrap().is_empty(),
        "remote mutations/shell/job checks must not touch tmux: {:?}",
        *tmux.commands.lock().unwrap()
    );

    // OpenWindow for a remote thread uses an environment-scoped tmux window tag (`remote:t1`),
    // never colliding with or selecting a local thread window for `t1`.
    let _ = client
        .request(HubRequest::SidebarAction(SidebarAction::OpenWindow {
            env_id: "remote".into(),
            thread_id: "t1".into(),
        }))
        .unwrap();
    let tmux_log = tmux.commands.lock().unwrap().clone();
    assert!(
        tmux_log
            .iter()
            .any(|args| args.iter().any(|a| a.contains("remote:t1"))),
        "remote OpenWindow must scope window lookup/creation to `remote:t1`: {tmux_log:?}"
    );

    // Auth failure during tmux navigation (OpenWindow) syncs connected=false to the Sidebar.
    *remote_fail_auth.lock().unwrap() = true;
    let nav_err = client
        .request(HubRequest::SidebarAction(SidebarAction::OpenWindow {
            env_id: "remote".into(),
            thread_id: "t1".into(),
        }))
        .unwrap();
    assert!(matches!(nav_err, HubResponse::Error(_)));
    let HubResponse::Sidebar(snap) = client.request(HubRequest::GetSidebarSnapshot).unwrap() else {
        panic!("expected sidebar snapshot");
    };
    let remote_sum = snap
        .environments
        .iter()
        .find(|e| e.id == "remote")
        .expect("remote summary present");
    assert!(
        !remote_sum.connected,
        "auth failure during OpenWindow must immediately mark remote disconnected in Sidebar"
    );

    // Local work remains completely unaffected.
    let local_send = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "local".into(),
            thread_id: "t1".into(),
            text: "hello local".into(),
            client_message_id: Some("cid-l".into()),
        }))
        .unwrap();
    assert!(matches!(
        local_send,
        HubResponse::SendOutcome(SendDispatchResult::Accepted { .. })
    ));
    assert_eq!(*local_writes.lock().unwrap(), 1);

    let _ = client.request(HubRequest::Shutdown);
    let _ = handle.join();
    let _ = fs::remove_dir_all(&dir);
}
