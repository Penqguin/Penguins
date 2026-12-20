use penguins::env::local::LocalEnvironment;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord, correlate_sent_message,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::{
    BranchInfo, CreateThreadSpec, EnvironmentKind, EnvironmentSummary, HubClient, HubRequest,
    HubResponse, InteractionMode, ModelCatalogEntry, RequestResponse, RuntimeMode,
    SendDispatchResult, ThreadAttention, ThreadCommand, ThreadLineage, ThreadMeta,
    ThreadSnapshotData, TranscriptMessage,
};
use penguins::requests::{RequestSnapshot, RequestState};
use penguins::skills::Skill;
use penguins::state::WorkspaceState;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket, accept};

fn accept_ws(listener: &TcpListener) -> WebSocket<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "timed out waiting for ws");
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("{err}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    accept(stream).unwrap()
}

fn read_frame(ws: &mut WebSocket<TcpStream>) -> Value {
    let msg = ws.read().unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}

fn send_json(ws: &mut WebSocket<TcpStream>, v: Value) {
    ws.send(Message::Text(v.to_string().into())).unwrap();
}

fn thread_snap_frame(thread_id: &str, messages: Vec<Value>) -> Value {
    json!({
        "kind": "snapshot",
        "projection": {
            "thread": {"id": thread_id, "projectId": "p1", "title": "Reliability"},
            "runs": [],
            "messages": messages,
            "runtimeRequests": [],
            "turnItems": []
        }
    })
}

#[test]
fn disconnect_before_write_after_accept_and_mid_stream_never_auto_retry() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mutations = Arc::new(AtomicUsize::new(0));
    let mutations_bg = mutations.clone();

    let server = thread::spawn(move || {
        // 1. Client subscribes to t1 (no snapshot cached yet), then calls send_message_with_id.
        //    thread_is_busy issues a pre-write subscribeThread probe which disconnects BEFORE
        //    message.dispatch is ever written!
        let mut ws1 = accept_ws(&listener);
        let init_sub = read_frame(&mut ws1);
        assert_eq!(init_sub["tag"], "orchestration.subscribeThread");
        let pre_probe = read_frame(&mut ws1);
        assert_eq!(pre_probe["tag"], "orchestration.subscribeThread");
        drop(ws1);

        // 2. Reconnect: replays watched subscription, then pre-write probe arrives.
        let mut ws2 = accept_ws(&listener);
        let replay = read_frame(&mut ws2);
        assert_eq!(replay["tag"], "orchestration.subscribeThread");
        let pre_probe2 = read_frame(&mut ws2);
        assert_eq!(pre_probe2["tag"], "orchestration.subscribeThread");
        send_json(
            &mut ws2,
            json!({"_tag": "Chunk", "requestId": pre_probe2["id"], "values": [thread_snap_frame("t1", vec![])]}),
        );
        let _ack = read_frame(&mut ws2);
        let _interrupt = read_frame(&mut ws2);
        let dispatch = read_frame(&mut ws2);
        assert_eq!(dispatch["tag"], "orchestration.dispatchCommand");
        assert_eq!(dispatch["payload"]["type"], "message.dispatch");
        let sent_mid = dispatch["payload"]["messageId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(sent_mid, "msg-id-1");
        mutations_bg.fetch_add(1, Ordering::SeqCst);
        // Simulate drop AFTER server accepted mutation, BEFORE acknowledgement!
        drop(ws2);

        // 3. Reconnect to reconcile: replay watched sub, then return snapshot with
        //    identical-text message with a DIFFERENT messageId first, then matching ID.
        let mut ws3 = accept_ws(&listener);
        let next_sub = |ws: &mut WebSocket<TcpStream>| loop {
            let f = read_frame(ws);
            if f["tag"] == "orchestration.subscribeThread" {
                return f;
            }
        };
        let _replay2 = next_sub(&mut ws3);
        let sub3 = next_sub(&mut ws3);
        send_json(
            &mut ws3,
            json!({"_tag": "Chunk", "requestId": sub3["id"], "values": [
                thread_snap_frame("t1", vec![
                    json!({"id": "msg-other", "role": "user", "text": "same prompt"})
                ])
            ]}),
        );
        let sub4 = next_sub(&mut ws3);
        send_json(
            &mut ws3,
            json!({"_tag": "Chunk", "requestId": sub4["id"], "values": [
                thread_snap_frame("t1", vec![
                    json!({"id": "msg-other", "role": "user", "text": "same prompt"}),
                    json!({"id": "msg-id-1", "role": "user", "text": "same prompt"})
                ])
            ]}),
        );
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", &origin, "token").unwrap();
    env.subscribe_thread("t1").unwrap();

    // Case 1: disconnect during pre-write probe -> Unavailable (never sent), zero mutations
    let err1 = env
        .send_message_with_id("t1", "same prompt", "msg-pre")
        .unwrap_err();
    assert!(
        matches!(err1, EnvironmentError::Unavailable(ref m) if m.contains("never sent")),
        "expected pre-write Unavailable, got {err1:?}"
    );
    assert_eq!(mutations.load(Ordering::SeqCst), 0);

    // Wait: drop thread cache by simulating reconnect trigger; re-run send after acceptance.
    let err2 = env
        .send_message_with_id("t1", "same prompt", "msg-id-1")
        .unwrap_err();
    assert!(
        matches!(err2, EnvironmentError::Unconfirmed(_)),
        "expected Unconfirmed after accept drop, got {err2:?}"
    );
    assert_eq!(mutations.load(Ordering::SeqCst), 1);

    // Case 3: equal text with different ID MUST NOT confirm receipt
    let snap_wrong_id = env.fetch_thread("t1").unwrap();
    assert!(!correlate_sent_message(&snap_wrong_id, "msg-id-1"));
    assert!(correlate_sent_message(&snap_wrong_id, "msg-other"));

    // Case 4: matching stable ID confirms receipt without duplicating mutations
    let snap_right_id = env.fetch_thread("t1").unwrap();
    assert!(correlate_sent_message(&snap_right_id, "msg-id-1"));
    assert_eq!(mutations.load(Ordering::SeqCst), 1);

    server.join().unwrap();
}

#[test]
fn incompatible_future_t3_response_is_reported_unconfirmed() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());

    let server = thread::spawn(move || {
        let mut ws = accept_ws(&listener);
        let dispatch = read_frame(&mut ws);
        assert_eq!(dispatch["tag"], "orchestration.dispatchCommand");
        // Unknown future Exit tag instead of Success/Failure
        send_json(
            &mut ws,
            json!({
                "_tag": "Exit",
                "requestId": dispatch["id"],
                "exit": {"_tag": "FutureProposedOutcome", "details": "v0.99"}
            }),
        );
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", &origin, "token").unwrap();
    let res = env.send_message_with_id("t1", "hello", "m-future");
    assert!(
        matches!(res, Err(EnvironmentError::Unconfirmed(_))),
        "unknown Exit tag must be Unconfirmed, got {res:?}"
    );
    server.join().unwrap();
}

struct RecordingHubEnv {
    sent: Arc<Mutex<Vec<(String, String, String)>>>,
    mode: Arc<Mutex<&'static str>>,
    messages: Arc<Mutex<Vec<TranscriptMessage>>>,
    pending_resolved: Arc<Mutex<bool>>,
}

impl Environment for RecordingHubEnv {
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
                id: "p1".into(),
                title: "P1".into(),
                workspace_root: "/tmp/p1".into(),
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
        Ok(ThreadSnapshotData {
            meta: self.meta(),
            project_root: "/tmp/p1".into(),
            messages: self.messages.lock().unwrap().clone(),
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
        let mut states = BTreeMap::new();
        let st = if *self.pending_resolved.lock().unwrap() {
            RequestState::Resolved
        } else {
            RequestState::Ready
        };
        states.insert("req-1".into(), st);
        Ok(RequestSnapshot {
            requests: Vec::new(),
            states,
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
        Err(EnvironmentError::Unsupported("stub".into()))
    }
    fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        Err(EnvironmentError::Unsupported("stub".into()))
    }
    fn send_message(
        &mut self,
        thread_id: &str,
        text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        self.send_message_with_id(thread_id, text, "default")
    }
    fn send_message_with_id(
        &mut self,
        thread_id: &str,
        text: &str,
        client_message_id: &str,
    ) -> Result<SendResult, EnvironmentError> {
        let mode = *self.mode.lock().unwrap();
        match mode {
            "prewrite" => Err(EnvironmentError::Unavailable("not connected".into())),
            "reject" => Err(EnvironmentError::Rejected("rate limited".into())),
            "unconfirmed" => {
                self.sent.lock().unwrap().push((
                    thread_id.to_owned(),
                    text.to_owned(),
                    client_message_id.to_owned(),
                ));
                Err(EnvironmentError::Unconfirmed("drop after accept".into()))
            }
            _ => Ok(SendResult {
                thread_id: thread_id.into(),
                run_id: Some("r1".into()),
                queued: false,
            }),
        }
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
        panic!("stale approval must never be dispatched after external resolution");
    }
    fn set_model(
        &mut self,
        _thread_id: &str,
        _model: &penguins::protocol::ModelSelection,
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
    fn rename_thread(&mut self, _thread_id: &str, _title: &str) -> Result<(), EnvironmentError> {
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

impl RecordingHubEnv {
    fn meta(&self) -> ThreadMeta {
        ThreadMeta {
            env_id: "local".into(),
            thread_id: "t1".into(),
            project_id: "p1".into(),
            title: "T1".into(),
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

#[test]
fn hub_distinguishes_prewrite_rejected_unconfirmed_reconciles_by_id_and_blocks_stale_approval() {
    let dir = std::env::temp_dir().join(format!(
        "penguins-adr0010-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("hub.sock");

    let sent = Arc::new(Mutex::new(Vec::new()));
    let mode = Arc::new(Mutex::new("prewrite"));
    let messages = Arc::new(Mutex::new(Vec::new()));
    let pending_resolved = Arc::new(Mutex::new(true));

    let env = RecordingHubEnv {
        sent: sent.clone(),
        mode: mode.clone(),
        messages: messages.clone(),
        pending_resolved: pending_resolved.clone(),
    };
    let server =
        Arc::new(HubServer::new(socket.clone(), vec![Box::new(env)]).with_state_path(None));
    let bg = server.clone();
    let handle = thread::spawn(move || bg.run());
    thread::sleep(Duration::from_millis(80));

    let mut client = UnixSocketHubClient::connect(&socket).unwrap();

    // Pre-write failure
    let r = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "local".into(),
            thread_id: "t1".into(),
            text: "hi".into(),
            client_message_id: Some("cid-1".into()),
        }))
        .unwrap();
    assert!(matches!(
        r,
        HubResponse::SendOutcome(SendDispatchResult::PreWriteFailed { .. })
    ));

    // Authoritative rejection
    *mode.lock().unwrap() = "reject";
    let r = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "local".into(),
            thread_id: "t1".into(),
            text: "hi".into(),
            client_message_id: Some("cid-2".into()),
        }))
        .unwrap();
    assert!(matches!(
        r,
        HubResponse::SendOutcome(SendDispatchResult::Rejected { reason }) if reason == "rate limited"
    ));

    // Unconfirmed send (accepted once, no retry)
    *mode.lock().unwrap() = "unconfirmed";
    let r = client
        .request(HubRequest::ThreadCommand(ThreadCommand::SendMessage {
            env_id: "local".into(),
            thread_id: "t1".into(),
            text: "same text".into(),
            client_message_id: Some("cid-3".into()),
        }))
        .unwrap();
    assert!(matches!(
        r,
        HubResponse::SendOutcome(SendDispatchResult::Unconfirmed { client_message_id, text, .. })
        if client_message_id == "cid-3" && text == "same text"
    ));
    assert_eq!(sent.lock().unwrap().len(), 1);

    // Same text with different ID MUST stay Unconfirmed
    messages.lock().unwrap().push(TranscriptMessage {
        id: "other-id".into(),
        role: "user".into(),
        text: "same text".into(),
        run_id: None,
        streaming: false,
    });
    let r = client
        .request(HubRequest::ReconcileSend {
            env_id: "local".into(),
            thread_id: "t1".into(),
            client_message_id: "cid-3".into(),
            text: "same text".into(),
        })
        .unwrap();
    assert!(matches!(
        r,
        HubResponse::SendOutcome(SendDispatchResult::Unconfirmed { .. })
    ));

    // Matching ID reconciles without issuing any new mutation
    messages.lock().unwrap().push(TranscriptMessage {
        id: "cid-3".into(),
        role: "user".into(),
        text: "same text".into(),
        run_id: None,
        streaming: false,
    });
    let r = client
        .request(HubRequest::ReconcileSend {
            env_id: "local".into(),
            thread_id: "t1".into(),
            client_message_id: "cid-3".into(),
            text: "same text".into(),
        })
        .unwrap();
    assert!(matches!(
        r,
        HubResponse::SendOutcome(SendDispatchResult::Reconciled { client_message_id, .. })
        if client_message_id == "cid-3"
    ));
    assert_eq!(sent.lock().unwrap().len(), 1);

    // Stale approval resolved by another client must NOT call respond_request
    let r = client
        .request(HubRequest::ThreadCommand(ThreadCommand::RespondRequest {
            env_id: "local".into(),
            thread_id: "t1".into(),
            request_id: "req-1".into(),
            response: RequestResponse::Decision {
                decision: "allow".into(),
            },
        }))
        .unwrap();
    assert!(matches!(
        r,
        HubResponse::RequestOutcome(penguins::protocol::RequestDispatchResult::AlreadyResolved)
    ));

    // Two panes updating different Drafts concurrently preserve both Drafts
    let state_path = dir.join("state.json");
    let mut pane_a = WorkspaceState::for_path(&state_path);
    let mut pane_b = WorkspaceState::for_path(&state_path);
    pane_a.set_draft(WorkspaceState::draft_thread_key("local", "t1"), "draft A");
    pane_b.set_draft(WorkspaceState::draft_thread_key("local", "t2"), "draft B");
    pane_a.save_default().unwrap();
    pane_b.save_default().unwrap();
    let loaded = WorkspaceState::load_from_path(&state_path).unwrap();
    assert_eq!(
        loaded.get_draft(&WorkspaceState::draft_thread_key("local", "t1")),
        "draft A"
    );
    assert_eq!(
        loaded.get_draft(&WorkspaceState::draft_thread_key("local", "t2")),
        "draft B"
    );

    let _ = client.request(HubRequest::Shutdown);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}
