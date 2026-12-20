use penguins::env::local::LocalEnvironment;
use penguins::env::rpc::{RpcFrame, RpcTracker, RpcUpdate};
use penguins::env::{EnvEvent, Environment, EnvironmentError};
use penguins::protocol::{
    CreateThreadSpec, InteractionMode, ModelSelection, RuntimeMode, WorkspaceTarget,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::thread;
use std::time::Duration;
use tungstenite::{Message, accept};

fn read_text_json(socket: &mut tungstenite::WebSocket<std::net::TcpStream>) -> Value {
    loop {
        if let Message::Text(text) = socket.read().unwrap() {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

#[test]
fn frame_codec_and_tracker_multiplex_requests() {
    let mut tracker = RpcTracker::default();
    let (first, encoded) = tracker.begin("server.getConfig", json!({}));
    let (second, _) = tracker.begin("git.listBranches", json!({"projectId":"p"}));
    assert_ne!(first, second);
    assert_eq!(encoded["_tag"], "Request");
    let chunk = RpcFrame::Chunk {
        id: second.clone(),
        values: vec![json!("branch")],
    }
    .encode();
    assert_eq!(
        tracker.accept(&chunk),
        vec![(second.clone(), RpcUpdate::Chunk(vec![json!("branch")]))]
    );
    let exit = RpcFrame::Exit {
        id: second.clone(),
        exit: json!({"_tag":"Success"}),
    }
    .encode();
    assert_eq!(
        tracker.accept(&exit),
        vec![(second.clone(), RpcUpdate::Exit(json!({"_tag":"Success"})))]
    );
    assert!(tracker.is_pending(&first));
    assert!(!tracker.is_pending(&second));
}

#[test]
fn open_shell_stream_returns_on_v0114_snapshot_and_streams_live_deltas_with_zero_timeout_poll() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut socket = accept(tcp).unwrap();

        // 1. subscribeShell stays OPEN (no Exit frame!) and uses T3 v0.1.14 `snapshot` key.
        let req = read_text_json(&mut socket);
        assert_eq!(req["tag"], "orchestration.subscribeShell");
        let shell_id = req["id"].as_str().unwrap().to_owned();
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": shell_id,
                    "values": [{
                        "kind": "snapshot",
                        "snapshot": {
                            "projects": [{"id":"p1","title":"Demo","workspaceRoot":"/tmp/demo"}],
                            "threads": [{"id":"existing","projectId":"p1","settledOverride":"settled"}],
                            "workflows": []
                        }
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let ack = read_text_json(&mut socket);
        assert_eq!(ack["_tag"], "Ack");

        // 2. Push a live incremental `thread.updated` delta while keeping the stream open.
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": shell_id,
                    "values": [{
                        "kind": "snapshot",
                        "resolvedRepositoryIdentityRoots": ["/tmp/demo"],
                        "snapshot": {"projects":[],"threads":[]}
                    }, {
                        "kind": "thread.updated",
                        "sequence": 2,
                        "location": "active",
                        "thread": {
                            "id": "t1",
                            "projectId": "p1",
                            "title": "Live Thread",
                            "status": "running",
                            "activeRunId": "r1"
                        }
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let ack2 = read_text_json(&mut socket);
        assert_eq!(ack2["_tag"], "Ack");

        // 3. Validate pinned v0.1.14 `orchestration.launchThread`, `message.dispatch`,
        //    `thread.metadata.update`, `thread.delete`, and Effect Interrupt -> Unconfirmed.
        let launch = read_text_json(&mut socket);
        assert_eq!(launch["tag"], "orchestration.launchThread");
        assert_eq!(launch["payload"]["commandId"], "cmd-launch-1");
        assert_eq!(
            launch["payload"]["initialMessage"]["messageId"],
            "msg-launch-1"
        );
        assert_eq!(launch["payload"]["workspaceStrategy"]["type"], "worktree");
        assert_eq!(launch["payload"]["workspaceStrategy"]["baseRef"], "main");
        assert!(launch["payload"]["initialMessage"]["attachments"].is_array());
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": launch["id"],
                    "exit": {"_tag": "Success", "value": {"threadId": "t-new"}}
                })
                .to_string()
                .into(),
            ))
            .unwrap();

        let send = read_text_json(&mut socket);
        assert_eq!(send["tag"], "orchestration.dispatchCommand");
        assert_eq!(send["payload"]["type"], "message.dispatch");
        assert_eq!(send["payload"]["createdBy"], "user");
        assert_eq!(send["payload"]["creationSource"], "web");
        assert_eq!(send["payload"]["deliveryIntent"], "auto");
        assert!(send["payload"]["attachments"].is_array());
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": send["id"],
                    "exit": {"_tag": "Success", "value": {"sequence": 3}}
                })
                .to_string()
                .into(),
            ))
            .unwrap();

        let rename = read_text_json(&mut socket);
        assert_eq!(rename["payload"]["type"], "thread.metadata.update");
        assert_eq!(rename["payload"]["title"], "Renamed");
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": rename["id"],
                    "exit": {"_tag": "Success", "value": {"sequence": 4}}
                })
                .to_string()
                .into(),
            ))
            .unwrap();

        let delete = read_text_json(&mut socket);
        assert_eq!(delete["payload"]["type"], "thread.delete");
        assert!(delete["payload"].get("removeCleanWorktree").is_none());
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": delete["id"],
                    "exit": {"_tag": "Failure", "cause": [{"_tag": "Interrupt"}]}
                })
                .to_string()
                .into(),
            ))
            .unwrap();
    });

    let mut env = LocalEnvironment::connect_to(
        "local",
        "Mock",
        format!("http://{address}"),
        "fixture-token",
    )
    .unwrap();
    let snapshot = env.fetch_shell().unwrap();
    assert_eq!(snapshot.projects[0].id, "p1");

    // Repository identity patches must not publish a spurious empty sidebar.
    let mut saw_live_thread = false;
    for attempt in 0..20 {
        let timeout = if attempt == 0 {
            Duration::ZERO
        } else {
            Duration::from_millis(50)
        };
        for event in env.poll_events(timeout).unwrap() {
            if let EnvEvent::ShellUpdated(shell) = event {
                assert!(
                    shell
                        .threads
                        .iter()
                        .any(|t| t.meta.thread_id == "existing" && t.meta.settled)
                );
                saw_live_thread |= shell.threads.iter().any(|t| t.meta.thread_id == "t1");
            }
        }
        if saw_live_thread {
            break;
        }
    }
    assert!(saw_live_thread);

    let tid = env
        .create_thread(&CreateThreadSpec {
            env_id: "local".into(),
            project_id: "p1".into(),
            project_root: "/tmp/demo".into(),
            branch: None,
            workspace: WorkspaceTarget::NewWorktree {
                base_ref: "main".into(),
                branch_name: Some("feat/x".into()),
            },
            model: Some(ModelSelection {
                instance_id: "codex".into(),
                model: "gpt-6.2-sol".into(),
                options: BTreeMap::from([("reasoningEffort".into(), "high".into())]),
            }),
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            prompt: "Build it".into(),
            command_id: Some("cmd-launch-1".into()),
            client_message_id: Some("msg-launch-1".into()),
        })
        .unwrap();
    assert_eq!(tid, "t-new");

    env.send_message("t-new", "hello").unwrap();
    env.rename_thread("t-new", "Renamed").unwrap();

    // Interrupted Effect exit must classify as Unconfirmed (ADR-0003), never Rejected.
    let err = env.delete_thread("t-new", true).unwrap_err();
    assert!(matches!(err, EnvironmentError::Unconfirmed(_)));

    server.join().unwrap();
}

#[test]
fn remote_environment_rejects_plaintext_non_loopback_origin() {
    let err = LocalEnvironment::connect_remote(
        "vps",
        "Remote VPS",
        "http://10.0.0.5:3773",
        "secret-token",
        Some("vps".into()),
    )
    .err()
    .expect("plaintext non-loopback origin must be rejected");
    assert!(matches!(err, EnvironmentError::Auth(_)));
}

#[test]
fn v0114_shell_pending_request_thread_queue_project_root_default_model_and_queue_resume() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut socket = accept(tcp).unwrap();

        // 1. subscribeShell returns `pendingRuntimeRequest: { id }` on thread `t-blocked`.
        let req = read_text_json(&mut socket);
        assert_eq!(req["tag"], "orchestration.subscribeShell");
        let shell_id = req["id"].as_str().unwrap().to_owned();
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": shell_id,
                    "values": [{
                        "kind": "snapshot",
                        "snapshot": {
                            "projects": [{"id": "p1", "title": "Repo", "workspaceRoot": "/repo/root"}],
                            "threads": [{
                                "id": "t-blocked",
                                "projectId": "p1",
                                "title": "Blocked on startup",
                                "status": "waiting",
                                "activeRunId": "r-active",
                                "pendingRuntimeRequest": {
                                    "id": "req-99",
                                    "kind": "approval",
                                    "createdAt": "2026-01-01T00:00:00Z"
                                }
                            }],
                            "workflows": []
                        }
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let _ = read_text_json(&mut socket); // Ack

        // 2. fetch_thread returns v0.1.14 `runs` + `messages` (no `queuedMessages` or `project`).
        let sub_thread = read_text_json(&mut socket);
        assert_eq!(sub_thread["tag"], "orchestration.subscribeThread");
        let sub_id = sub_thread["id"].as_str().unwrap().to_owned();
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": sub_id,
                    "values": [{
                        "kind": "snapshot",
                        "projection": {
                            "thread": {
                                "id": "t-blocked",
                                "projectId": "p1",
                                "title": "Blocked on startup",
                                "runtimeMode": "full-access",
                                "interactionMode": "default"
                            },
                            "runs": [
                                {
                                    "id": "r-active",
                                    "threadId": "t-blocked",
                                    "ordinal": 1,
                                    "userMessageId": "m-1",
                                    "status": "running"
                                },
                                {
                                    "id": "r-queued",
                                    "threadId": "t-blocked",
                                    "ordinal": 2,
                                    "userMessageId": "m-2",
                                    "status": "queued",
                                    "queuePosition": 1,
                                    "queueHeld": true
                                }
                            ],
                            "messages": [
                                {"id": "m-1", "role": "user", "text": "first", "runId": "r-active"},
                                {"id": "m-2", "role": "user", "text": "follow up queued", "runId": "r-queued"}
                            ],
                            "runtimeRequests": [],
                            "turnItems": []
                        }
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let _ = read_text_json(&mut socket); // Ack
        let interrupt = read_text_json(&mut socket); // Temp stream cancelled with Interrupt
        assert_eq!(interrupt["_tag"], "Interrupt");

        // 3. resume_held_queue sends pinned v0.1.14 `queue.resume`.
        let resume = read_text_json(&mut socket);
        assert_eq!(resume["tag"], "orchestration.dispatchCommand");
        assert_eq!(resume["payload"]["type"], "queue.resume");
        assert_eq!(resume["payload"]["threadId"], "t-blocked");
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": resume["id"],
                    "exit": {"_tag": "Success", "value": {"sequence": 5}}
                })
                .to_string()
                .into(),
            ))
            .unwrap();

        // 4. create_thread with `model: None` fetches `server.getConfig` and populates `modelSelection`.
        let cfg = read_text_json(&mut socket);
        assert_eq!(cfg["tag"], "server.getConfig");
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": cfg["id"],
                    "exit": {
                        "_tag": "Success",
                        "value": {
                            "providers": [{
                                "instanceId": "codex",
                                "provider": "codex",
                                "label": "Codex",
                                "available": true,
                                "models": [{"slug": "gpt-6.2-sol", "name": "GPT-6.2 Sol"}]
                            }]
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .unwrap();

        let launch = read_text_json(&mut socket);
        assert_eq!(launch["tag"], "orchestration.launchThread");
        assert_eq!(launch["payload"]["modelSelection"]["instanceId"], "codex");
        assert_eq!(launch["payload"]["modelSelection"]["model"], "gpt-6.2-sol");
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": launch["id"],
                    "exit": {"_tag": "Success", "value": {"threadId": "t-default-model"}}
                })
                .to_string()
                .into(),
            ))
            .unwrap();
    });

    let mut env = LocalEnvironment::connect_to(
        "local",
        "Mock",
        format!("http://{address}"),
        "fixture-token",
    )
    .unwrap();
    let shell = env.fetch_shell().unwrap();
    assert_eq!(shell.threads[0].pending_request_ids, vec!["req-99"]);

    let snap = env.fetch_thread("t-blocked").unwrap();
    assert_eq!(snap.project_root, "/repo/root");
    assert_eq!(snap.meta.active_run_id.as_deref(), Some("r-active"));
    assert_eq!(snap.queued_messages.len(), 1);
    assert_eq!(snap.queued_messages[0].id, "r-queued");
    assert_eq!(snap.queued_messages[0].text, "follow up queued");
    assert!(snap.queued_messages[0].held);

    env.resume_held_queue("t-blocked").unwrap();

    let created = env
        .create_thread(&CreateThreadSpec {
            env_id: "local".into(),
            project_id: "p1".into(),
            project_root: "/repo/root".into(),
            branch: None,
            workspace: WorkspaceTarget::CurrentCheckout,
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            prompt: "Default composer launch".into(),
            command_id: None,
            client_message_id: None,
        })
        .unwrap();
    assert_eq!(created, "t-default-model");

    server.join().unwrap();
}

#[test]
fn live_queued_run_delta_preserves_active_run_id_and_populates_queue() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut socket = accept(tcp).unwrap();

        // Durable subscription opened via subscribe_thread + snapshot.
        let sub = read_text_json(&mut socket);
        assert_eq!(sub["tag"], "orchestration.subscribeThread");
        let sub_id = sub["id"].as_str().unwrap().to_owned();
        // fetch_thread re-subscribes durably (interrupts first stream, opens second).
        let first_or_int = read_text_json(&mut socket);
        let active_sub_id = if first_or_int["_tag"] == "Interrupt" {
            let sub2 = read_text_json(&mut socket);
            assert_eq!(sub2["tag"], "orchestration.subscribeThread");
            sub2["id"].as_str().unwrap().to_owned()
        } else {
            sub_id
        };

        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": active_sub_id,
                    "values": [{
                        "kind": "snapshot",
                        "projection": {
                            "thread": {
                                "id": "t1",
                                "projectId": "p1",
                                "title": "Active thread",
                                "runtimeMode": "full-access",
                                "interactionMode": "default"
                            },
                            "runs": [{
                                "id": "r-active",
                                "threadId": "t1",
                                "ordinal": 1,
                                "userMessageId": "m-1",
                                "status": "running"
                            }],
                            "messages": [
                                {"id": "m-1", "role": "user", "text": "initial", "runId": "r-active"}
                            ],
                            "runtimeRequests": [],
                            "turnItems": []
                        }
                    }]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let _ = read_text_json(&mut socket); // Ack

        // Push a live `message.updated` + `run.created` for a queued follow-up while r-active runs.
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Chunk",
                    "requestId": active_sub_id,
                    "values": [
                        {
                            "kind": "event",
                            "event": {
                                "type": "message.updated",
                                "payload": {
                                    "id": "m-2",
                                    "threadId": "t1",
                                    "role": "user",
                                    "text": "next queued prompt",
                                    "runId": "r-queued-2"
                                }
                            }
                        },
                        {
                            "kind": "event",
                            "event": {
                                "type": "run.created",
                                "payload": {
                                    "id": "r-queued-2",
                                    "threadId": "t1",
                                    "userMessageId": "m-2",
                                    "status": "queued",
                                    "queueHeld": false
                                }
                            }
                        }
                    ]
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        let _ = read_text_json(&mut socket); // Ack
    });

    let mut env = LocalEnvironment::connect_to(
        "local",
        "Mock",
        format!("http://{address}"),
        "fixture-token",
    )
    .unwrap();
    env.subscribe_thread("t1").unwrap();
    let initial = env.fetch_thread("t1").unwrap();
    assert_eq!(initial.meta.active_run_id.as_deref(), Some("r-active"));
    assert!(initial.queued_messages.is_empty());

    let mut latest = None;
    for _ in 0..20 {
        for ev in env.poll_events(Duration::from_millis(50)).unwrap() {
            if let EnvEvent::ThreadUpdated(snap) = ev
                && !snap.queued_messages.is_empty()
            {
                latest = Some(snap);
            }
        }
        if latest.is_some() {
            break;
        }
    }
    let updated = latest.expect("expected live queued run delta");
    assert_eq!(updated.meta.active_run_id.as_deref(), Some("r-active"));
    assert_eq!(updated.queued_messages.len(), 1);
    assert_eq!(updated.queued_messages[0].id, "r-queued-2");
    assert_eq!(updated.queued_messages[0].text, "next queued prompt");
    assert_eq!(updated.attention.queued_count, 1);

    server.join().unwrap();
}
