//! L6 / ADR-0016 remote fail-closed TLS opt-in, write-gate, and isolation verification.
//!
//! Uses only isolated in-memory and loopback fake WebSocket fixtures — zero live mutations.

use penguins::config::RemoteEnvironmentConfig;
use penguins::env::local::LocalEnvironment;
use penguins::env::remote::{
    REMOTE_TLS_COMPILED, REMOTE_TLS_DEFAULT_OPT_IN, REMOTE_WRITES_DEFAULT_OPT_IN,
    ReadOnlyRemoteEnvironment, SecretToken, check_remote_tls_gate, check_remote_writes_gate,
    load_remote_environments_with,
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
    RequestResponse, RuntimeMode, SendDispatchResult, ThreadAttention, ThreadCommand,
    ThreadLineage, ThreadMeta, ThreadSnapshotData, TranscriptMessage, WorkspaceTarget,
};
use penguins::requests::RequestSnapshot;
use penguins::skills::Skill;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = PathBuf::from(format!("/tmp/pg-l6-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn accept_with_deadline(listener: &TcpListener, deadline: Instant) -> Option<std::net::TcpStream> {
    let _ = listener.set_nonblocking(true);
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((tcp, _)) => {
                let _ = tcp.set_nonblocking(false);
                return Some(tcp);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
    None
}

fn spawn_ws_fixture(
    expected_token: &str,
    max_conns: usize,
) -> (u16, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let conn_count = Arc::new(AtomicUsize::new(0));
    let conn_count_srv = conn_count.clone();
    let expected = format!("Bearer {expected_token}");

    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..max_conns {
            let Some(tcp) = accept_with_deadline(&listener, deadline) else {
                break;
            };
            conn_count_srv.fetch_add(1, Ordering::SeqCst);
            let expected_hdr = expected.clone();
            let ws_res = tungstenite::accept_hdr(tcp, |req: &Request, resp: Response| {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth == expected_hdr {
                    Ok(resp)
                } else {
                    let err_resp: ErrorResponse = tungstenite::http::Response::builder()
                        .status(401)
                        .body(Some("Unauthorized".into()))
                        .unwrap();
                    Err(err_resp)
                }
            });
            let Ok(mut ws) = ws_res else {
                continue;
            };
            let _ = ws.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
            while let Ok(msg) = ws.read() {
                let Message::Text(text) = msg else {
                    continue;
                };
                let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if frame["tag"] == "orchestration.subscribeShell" {
                    let req_id = frame["id"].as_str().unwrap_or("1").to_owned();
                    let reply = json!({
                        "_tag": "Chunk",
                        "requestId": req_id,
                        "values": [{
                            "kind": "snapshot",
                            "snapshot": {
                                "projects": [{
                                    "id": "p1",
                                    "title": "Remote Loopback Project",
                                    "workspaceRoot": "/srv/remote-loopback"
                                }],
                                "threads": [{
                                    "id": "t1",
                                    "projectId": "p1",
                                    "title": "Remote Loopback Thread",
                                    "status": "idle",
                                    "branch": "main"
                                }]
                            }
                        }]
                    });
                    if ws.send(Message::Text(reply.to_string().into())).is_err() {
                        break;
                    }
                }
            }
        }
    });
    (port, conn_count, handle)
}

#[derive(Clone)]
struct StubEnv {
    id: String,
    kind: EnvironmentKind,
    title: String,
    writes: Arc<AtomicUsize>,
    shell_calls: Arc<AtomicUsize>,
    unsubscribed: Arc<Mutex<Vec<String>>>,
    revoked: Arc<AtomicUsize>,
}

impl StubEnv {
    fn new(id: &str, kind: EnvironmentKind, title: &str) -> Self {
        Self {
            id: id.into(),
            kind,
            title: title.into(),
            writes: Arc::new(AtomicUsize::new(0)),
            shell_calls: Arc::new(AtomicUsize::new(0)),
            unsubscribed: Arc::new(Mutex::new(Vec::new())),
            revoked: Arc::new(AtomicUsize::new(0)),
        }
    }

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

impl Environment for StubEnv {
    fn id(&self) -> &str {
        &self.id
    }

    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.id.clone(),
            label: self.title.clone(),
            kind: self.kind,
            connected: true,
            ssh_host: None,
        }
    }

    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        self.shell_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ShellSnapshot {
            projects: vec![ProjectRecord {
                id: "p1".into(),
                title: format!("Project {}", self.title),
                workspace_root: format!("/tmp/{}", self.id),
                archived: false,
            }],
            threads: vec![ThreadShellRecord {
                meta: self.meta(),
                pending_request_ids: vec!["r1".into()],
                queued_count: 0,
                last_run_failed: false,
            }],
            workflows: Vec::new(),
        })
    }

    fn fetch_thread(&mut self, _thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        Ok(ThreadSnapshotData {
            meta: self.meta(),
            project_root: format!("/tmp/{}", self.id),
            messages: vec![TranscriptMessage {
                id: "m1".into(),
                role: "assistant".into(),
                text: format!("Body from {}", self.title),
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
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(ProjectRecord {
            id: "p-new".into(),
            title: "new".into(),
            workspace_root: "/tmp/new".into(),
            archived: false,
        })
    }

    fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok("t-new".into())
    }

    fn create_side_chat(&mut self, _spec: &CreateSideChatSpec) -> Result<String, EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok("t-side".into())
    }

    fn send_message(
        &mut self,
        thread_id: &str,
        _text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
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
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn respond_request(
        &mut self,
        _thread_id: &str,
        _request_id: &str,
        _response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn set_model(
        &mut self,
        _thread_id: &str,
        _model: &ModelSelection,
    ) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn set_runtime_mode(
        &mut self,
        _thread_id: &str,
        _mode: RuntimeMode,
    ) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn set_interaction_mode(
        &mut self,
        _thread_id: &str,
        _mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn rename_thread(&mut self, _thread_id: &str, _title: &str) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn archive_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn delete_thread(
        &mut self,
        _thread_id: &str,
        _remove_clean_worktree: bool,
    ) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn edit_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn cancel_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
    ) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn resume_held_queue(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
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

    fn revoke_connection(&mut self) {
        self.revoked.fetch_add(1, Ordering::SeqCst);
    }
}

fn connect_hub(socket: &std::path::Path) -> UnixSocketHubClient {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match UnixSocketHubClient::connect(socket) {
            Ok(client) => return client,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(err) => panic!("failed to connect to Hub: {err}"),
        }
    }
}

#[test]
fn tls_and_write_gate_defaults_are_fail_closed_with_actionable_diagnostics() {
    const {
        assert!(!REMOTE_TLS_COMPILED);
        assert!(!REMOTE_TLS_DEFAULT_OPT_IN);
        assert!(!REMOTE_WRITES_DEFAULT_OPT_IN);
    }

    for scheme in ["https", "wss", "HTTPS", "WSS://"] {
        let off = check_remote_tls_gate(scheme, false).unwrap_err();
        assert!(matches!(off, EnvironmentError::Unsupported(_)), "{off:?}");
        let msg = off.to_string();
        assert!(msg.contains("allow_remote_tls"), "{msg}");
        assert!(msg.contains("false"), "{msg}");
        assert!(msg.contains("no TLS backend"), "{msg}");
        assert!(msg.contains("Phase 3"), "{msg}");
        assert!(msg.contains("plaintext downgrade"), "{msg}");
        assert!(msg.contains("certificate-verification bypass"), "{msg}");

        let on = check_remote_tls_gate(scheme, true).unwrap_err();
        assert!(matches!(on, EnvironmentError::Unsupported(_)), "{on:?}");
        let msg_on = on.to_string();
        assert!(msg_on.contains("allow_remote_tls = true"), "{msg_on}");
        assert!(msg_on.contains("no TLS backend"), "{msg_on}");
        assert!(msg_on.contains("rustls-tls-native-roots"), "{msg_on}");
    }

    for bad in ["ftp", "file", "javascript", ""] {
        let err = check_remote_tls_gate(bad, false).unwrap_err();
        assert!(matches!(err, EnvironmentError::Unsupported(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("Unsupported origin scheme"), "{msg}");
    }

    for opt_in in [false, true] {
        let err = check_remote_writes_gate("vps", "send_message", opt_in).unwrap_err();
        assert!(matches!(err, EnvironmentError::Unsupported(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("read-only"), "{msg}");
        assert!(msg.contains("allow_writes"), "{msg}");
        assert!(msg.contains("wss://"), "{msg}");
        assert!(msg.contains("Phase 3"), "{msg}");
        assert!(msg.contains("no local fallback"), "{msg}");
    }
}

#[test]
fn transport_destination_validation_fails_closed_for_plaintext_tls_and_unknown_schemes() {
    let secret = "never-leak-l6-secret-42";

    // Plaintext non-loopback (including uppercase schemes and 0.0.0.0) fails with Auth.
    for origin in [
        "http://10.0.0.5:3773",
        "ws://10.0.0.5:3773",
        "HTTP://10.0.0.5:3773",
        "WS://vps.example.com:3773",
        "http://0.0.0.0:3773",
    ] {
        let err = LocalEnvironment::connect_remote("vps", "VPS", origin, secret, None)
            .err()
            .expect("plaintext non-loopback must fail closed");
        assert!(
            matches!(err, EnvironmentError::Auth(_)),
            "{origin} -> {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("plaintext http/ws"), "{origin} -> {msg}");
        assert!(msg.contains("TLS is unavailable"), "{origin} -> {msg}");
        assert!(!msg.contains(secret), "{origin} leaked bearer secret");
    }

    // Unknown non-TLS schemes return Unsupported (not misleading TLS copy).
    for origin in ["ftp://127.0.0.1:21", "file:///tmp/t3-sock"] {
        let err = LocalEnvironment::connect_remote("vps", "VPS", origin, secret, None)
            .err()
            .expect("unknown scheme must fail closed");
        assert!(
            matches!(err, EnvironmentError::Unsupported(_)),
            "{origin} -> {err:?}"
        );
        assert!(
            err.to_string().contains("Unsupported origin scheme"),
            "{origin} -> {err}"
        );
        assert!(!err.to_string().contains(secret));
    }

    // Spin up a loopback plaintext WS server and prove TLS origins (even loopback!) never downgrade to it.
    let (port, conns, srv) = spawn_ws_fixture(secret, 1);
    for tls_origin in [
        "https://vps.example.com".to_owned(),
        "wss://vps.example.com".to_owned(),
        "HTTPS://vps.example.com".to_owned(),
        "WSS://vps.example.com".to_owned(),
        format!("https://127.0.0.1:{port}"),
        format!("wss://localhost:{port}"),
    ] {
        let err = LocalEnvironment::connect_remote("vps", "VPS", &tls_origin, secret, None)
            .err()
            .expect("TLS origin must fail closed without backend");
        assert!(
            matches!(err, EnvironmentError::Unsupported(_)),
            "{tls_origin} -> {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("no TLS backend"), "{tls_origin} -> {msg}");
        assert!(msg.contains("allow_remote_tls"), "{tls_origin} -> {msg}");
        assert!(msg.contains("Phase 3"), "{tls_origin} -> {msg}");
        assert!(!msg.contains(secret), "{tls_origin} leaked bearer secret");
    }
    assert_eq!(
        conns.load(Ordering::SeqCst),
        0,
        "TLS refusal must never downgrade and connect to plaintext loopback listener"
    );

    // Loopback http/ws (case-insensitive host) still connects and preserves supported behavior.
    let mut env = LocalEnvironment::connect_remote(
        "vps-tunnel",
        "SSH Tunnel",
        format!("ws://LOCALHOST:{port}"),
        secret,
        Some("dev@vps".into()),
    )
    .expect("loopback SSH-tunnel fixture must remain supported");
    let shell = env.fetch_shell().unwrap();
    assert_eq!(shell.projects[0].id, "p1");
    assert_eq!(shell.threads[0].meta.title, "Remote Loopback Thread");
    drop(env);
    let _ = srv.join();
}

#[test]
fn load_remote_environments_isolates_tls_and_scheme_failures_without_secret_leakage() {
    let ok_secret = "l6-ok-secret";
    let bad_secret = "l6-bad-secret";
    let (port, _conns, srv) = spawn_ws_fixture(ok_secret, 1);

    let configs = vec![
        RemoteEnvironmentConfig {
            id: "vps-https".into(),
            label: "HTTPS".into(),
            origin: "https://vps.example.com".into(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-wss".into(),
            label: "WSS".into(),
            origin: "wss://vps.example.com".into(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-plain-upper".into(),
            label: "Plain Upper".into(),
            origin: "HTTP://10.0.0.9:3773".into(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-ftp".into(),
            label: "FTP".into(),
            origin: "ftp://10.0.0.9:21".into(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-ok".into(),
            label: "OK Loopback".into(),
            origin: format!("http://127.0.0.1:{port}"),
            ssh_host: None,
        },
    ];

    let (mut envs, warnings) = load_remote_environments_with(&configs, |id| {
        if id == "vps-ok" {
            SecretToken::new(ok_secret)
        } else {
            SecretToken::new(bad_secret)
        }
    });

    assert_eq!(envs.len(), 1, "warnings: {warnings:?}");
    assert_eq!(envs[0].id(), "vps-ok");
    assert_eq!(envs[0].fetch_shell().unwrap().projects[0].id, "p1");
    assert_eq!(warnings.len(), 4);
    for w in &warnings {
        assert!(!w.contains(ok_secret));
        assert!(!w.contains(bad_secret));
    }
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("vps-https") && w.contains("no TLS backend"))
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("vps-wss") && w.contains("no TLS backend"))
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("vps-plain-upper") && w.contains("plaintext http/ws"))
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("vps-ftp") && w.contains("Unsupported origin scheme"))
    );

    drop(envs);
    let _ = srv.join();
}

#[test]
fn read_only_remote_denies_all_mutations_with_zero_local_fallback_for_identical_ids() {
    let remote_stub = StubEnv::new("remote", EnvironmentKind::Remote, "REMOTE_BOX");
    let remote_writes = remote_stub.writes.clone();
    let mut remote = ReadOnlyRemoteEnvironment::new(
        "remote",
        "Remote Box",
        None,
        SecretToken::new("remote-secret").unwrap(),
        remote_stub,
    );

    let model = ModelSelection {
        instance_id: "codex".into(),
        model: "gpt-5".into(),
        options: BTreeMap::new(),
    };
    let mut results = vec![
        remote.add_project("/tmp/x").map(|_| ()),
        remote
            .create_thread(&CreateThreadSpec {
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
            })
            .map(|_| ()),
        remote
            .create_side_chat(&CreateSideChatSpec {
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
            })
            .map(|_| ()),
        remote.send_message("t1", "hi").map(|_| ()),
        remote.send_message_with_id("t1", "hi", "cid-1").map(|_| ()),
        remote.interrupt_turn("t1", "run-1", false),
        remote.respond_request(
            "t1",
            "r1",
            RequestResponse::Decision {
                decision: "accept".into(),
            },
        ),
        remote.set_model("t1", &model),
        remote.set_runtime_mode("t1", RuntimeMode::ApprovalRequired),
        remote.set_interaction_mode("t1", InteractionMode::Plan),
        remote.rename_thread("t1", "renamed"),
        remote.archive_thread("t1"),
        remote.delete_thread("t1", true),
        remote.edit_queued_message("t1", "q1", "edit"),
        remote.cancel_queued_message("t1", "q1"),
        remote.resume_held_queue("t1"),
    ];
    for res in results.drain(..) {
        let err = res.expect_err("remote mutation must be denied");
        assert!(matches!(err, EnvironmentError::Unsupported(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("read-only"), "{msg}");
        assert!(msg.contains("allow_writes"), "{msg}");
        assert!(msg.contains("wss://"), "{msg}");
        assert!(msg.contains("no local fallback"), "{msg}");
    }
    assert_eq!(remote_writes.load(Ordering::SeqCst), 0);

    // Identical IDs (`p1`, `t1`, `r1`) across local and remote through HubServer.
    let dir = temp_dir("identical-ids");
    let socket = dir.join("hub.sock");
    let local_stub = StubEnv::new("local", EnvironmentKind::Local, "LOCAL_BOX");
    let local_writes = local_stub.writes.clone();

    let server = Arc::new(
        HubServer::new(socket.clone(), vec![Box::new(local_stub), Box::new(remote)])
            .with_state_path(None),
    );
    let bg = server.clone();
    let handle = thread::spawn(move || bg.run());
    let mut client = connect_hub(&socket);

    // Both return their own distinct thread for identical ID `t1`.
    let HubResponse::Thread(Some(rem_thread)) = client
        .request(HubRequest::SubscribeThread {
            pane_id: "pane-r".into(),
            env_id: "remote".into(),
            thread_id: Some("t1".into()),
            project_id: Some("p1".into()),
        })
        .unwrap()
    else {
        panic!("expected remote thread");
    };
    let HubResponse::Thread(Some(loc_thread)) = client
        .request(HubRequest::SubscribeThread {
            pane_id: "pane-l".into(),
            env_id: "local".into(),
            thread_id: Some("t1".into()),
            project_id: Some("p1".into()),
        })
        .unwrap()
    else {
        panic!("expected local thread");
    };
    assert_eq!(rem_thread.meta.title, "REMOTE_BOX");
    assert_eq!(loc_thread.meta.title, "LOCAL_BOX");

    // Mutating remote `t1` never falls back to local `t1`.
    let send_rem = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "remote".into(),
            thread_id: "t1".into(),
            text: "do not leak to local".into(),
            client_message_id: Some("cid-r".into()),
        }))
        .unwrap();
    assert!(matches!(
        send_rem,
        HubResponse::SendOutcome(SendDispatchResult::Rejected { reason })
            if reason.contains("read-only")
    ));
    assert_eq!(remote_writes.load(Ordering::SeqCst), 0);
    assert_eq!(local_writes.load(Ordering::SeqCst), 0);

    // Local `t1` remains fully operational.
    let send_loc = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "local".into(),
            thread_id: "t1".into(),
            text: "ok local".into(),
            client_message_id: Some("cid-l".into()),
        }))
        .unwrap();
    assert!(matches!(
        send_loc,
        HubResponse::SendOutcome(SendDispatchResult::Accepted { .. })
    ));
    assert_eq!(local_writes.load(Ordering::SeqCst), 1);

    let _ = client.request(HubRequest::Shutdown);
    let _ = handle.join();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn revoke_connection_via_dyn_environment_clears_credentials_and_subscriptions() {
    let stub = StubEnv::new("remote", EnvironmentKind::Remote, "REMOTE_BOX");
    let shell_calls = stub.shell_calls.clone();
    let unsubscribed = stub.unsubscribed.clone();
    let revoked = stub.revoked.clone();

    let mut env: Box<dyn Environment> = Box::new(ReadOnlyRemoteEnvironment::new(
        "remote",
        "Remote Box",
        None,
        SecretToken::new("dyn-revoke-secret").unwrap(),
        stub,
    ));
    env.subscribe_thread("t1").unwrap();
    assert!(env.summary().connected);

    env.revoke_connection();
    assert!(!env.summary().connected);
    assert_eq!(revoked.load(Ordering::SeqCst), 1);
    assert_eq!(unsubscribed.lock().unwrap().as_slice(), &["t1".to_owned()]);

    let calls_before = shell_calls.load(Ordering::SeqCst);
    assert!(matches!(
        env.fetch_shell().unwrap_err(),
        EnvironmentError::Auth(_)
    ));
    assert_eq!(
        shell_calls.load(Ordering::SeqCst),
        calls_before,
        "revoked remote must fail locally without hitting inner transport"
    );
    assert!(env.poll_events(Duration::ZERO).unwrap().is_empty());
}
