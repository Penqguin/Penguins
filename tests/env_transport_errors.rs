use penguins::env::local::LocalEnvironment;
use penguins::env::{EnvEvent, Environment, EnvironmentError};
use serde_json::{Value, json};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket, accept};

fn connection(listener: &TcpListener) -> WebSocket<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "expected an Environment connection"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    accept(stream).unwrap()
}

fn read_frame(socket: &mut WebSocket<TcpStream>) -> Value {
    let message = socket.read().unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

#[test]
fn disconnect_during_rpc_reconnects_and_replays_the_live_subscription() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut first = connection(&listener);
        let subscribe = read_frame(&mut first);
        assert_eq!(subscribe["tag"], "orchestration.subscribeThread");
        assert_eq!(subscribe["payload"]["threadId"], "watched");
        assert_eq!(read_frame(&mut first)["tag"], "server.getConfig");
        drop(first);

        let mut replacement = connection(&listener);
        let replay = read_frame(&mut replacement);
        assert_eq!(replay["tag"], "orchestration.subscribeThread");
        assert_eq!(replay["payload"]["threadId"], "watched");
        let request = read_frame(&mut replacement);
        assert_eq!(request["tag"], "server.getConfig");
        let response = json!({
            "_tag": "Exit",
            "requestId": request["id"],
            "exit": {"_tag": "Success", "value": {"providers": []}}
        });
        replacement
            .send(Message::Text(response.to_string().into()))
            .unwrap();
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", &origin, "test-token").unwrap();
    env.subscribe_thread("watched").unwrap();
    assert!(matches!(
        env.list_models(),
        Err(EnvironmentError::Unconfirmed(_))
    ));
    assert!(env.list_models().unwrap().is_empty());
    server.join().unwrap();
}

#[test]
fn losing_the_initial_shell_snapshot_keeps_the_shell_subscription_intent() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut first = connection(&listener);
        assert_eq!(
            read_frame(&mut first)["tag"],
            "orchestration.subscribeShell"
        );
        drop(first);

        let mut replacement = connection(&listener);
        let request = read_frame(&mut replacement);
        assert_eq!(request["tag"], "orchestration.subscribeShell");
        let response = json!({
            "_tag": "Chunk",
            "requestId": request["id"],
            "values": [{"kind": "snapshot", "snapshot": {
                "projects": [{"id": "p1", "title": "Live Project", "workspaceRoot": "/work"}],
                "threads": [], "workflows": []
            }}]
        });
        replacement
            .send(Message::Text(response.to_string().into()))
            .unwrap();
        assert_eq!(read_frame(&mut replacement)["_tag"], "Ack");
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", &origin, "test-token").unwrap();
    assert!(matches!(
        env.fetch_shell(),
        Err(EnvironmentError::Unconfirmed(_))
    ));
    assert!(matches!(
        &env.poll_events(Duration::from_secs(2)).unwrap()[..],
        [EnvEvent::ConnectionChanged {
            connected: true,
            ..
        }]
    ));
    assert!(
        matches!(&env.poll_events(Duration::from_secs(2)).unwrap()[..], [EnvEvent::ShellUpdated(shell)] if shell.projects[0].id == "p1")
    );
    server.join().unwrap();
}

fn fixture_listener() -> (TcpListener, String) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (listener, origin)
}

fn write_json(socket: &mut WebSocket<TcpStream>, value: Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .unwrap();
}

fn chunk(request: &Value, items: Vec<Value>) -> Value {
    json!({"_tag": "Chunk", "requestId": request["id"], "values": items})
}

fn success(request: &Value, value: Value) -> Value {
    json!({
        "_tag": "Exit", "requestId": request["id"],
        "exit": {"_tag": "Success", "value": value}
    })
}

fn ack(socket: &mut WebSocket<TcpStream>, request: &Value) {
    assert_eq!(
        read_frame(socket),
        json!({"_tag": "Ack", "requestId": request["id"]})
    );
}

fn snapshot(thread_id: &str, title: &str, busy: bool) -> Value {
    let runs = if busy {
        json!([{"id": "active", "status": "running"}])
    } else {
        json!([])
    };
    json!({"kind": "snapshot", "projection": {
        "thread": {"id": thread_id, "projectId": "p", "title": title},
        "runs": runs,
        "messages": [], "runtimeRequests": [], "turnItems": []
    }})
}

fn title_update(title: &str) -> Value {
    json!({"kind": "event", "event": {"type": "thread.metadata.updated", "payload": {
        "title": title
    }}})
}

fn poll(env: &mut LocalEnvironment) -> Vec<EnvEvent> {
    env.poll_events(Duration::from_secs(2)).unwrap()
}

fn titles(events: &[EnvEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            EnvEvent::ThreadUpdated(snapshot) => Some(snapshot.meta.title.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn durable_stream_exit_preserves_wire_order_resumes_and_respects_retry_budget() {
    let (listener, origin) = fixture_listener();
    let server = thread::spawn(move || {
        let mut socket = connection(&listener);
        let initial = read_frame(&mut socket);
        assert_eq!(initial["payload"]["threadId"], "watched");
        write_json(
            &mut socket,
            json!([
                chunk(&initial, vec![snapshot("watched", "initial", false)]),
                chunk(&initial, vec![title_update("last before exit")]),
                success(&initial, Value::Null),
                chunk(&initial, vec![snapshot("watched", "retired", false)])
            ]),
        );
        ack(&mut socket, &initial);
        ack(&mut socket, &initial);

        let replacement = read_frame(&mut socket);
        assert_eq!(replacement["tag"], "orchestration.subscribeThread");
        assert_eq!(replacement["payload"], initial["payload"]);
        assert_ne!(replacement["id"], initial["id"]);
        write_json(
            &mut socket,
            chunk(
                &replacement,
                vec![
                    snapshot("watched", "replacement", false),
                    title_update("resumed update"),
                ],
            ),
        );
        ack(&mut socket, &replacement);
        write_json(
            &mut socket,
            json!([
                success(&replacement, Value::Null),
                success(&replacement, Value::Null)
            ]),
        );

        let config = read_frame(&mut socket);
        assert_eq!(config["tag"], "server.getConfig");
        write_json(&mut socket, success(&config, json!({"providers": []})));
        let explicit = read_frame(&mut socket);
        assert_eq!(explicit["payload"], initial["payload"]);
        write_json(
            &mut socket,
            chunk(&explicit, vec![snapshot("watched", "explicit", false)]),
        );
        ack(&mut socket, &explicit);
        write_json(&mut socket, success(&explicit, Value::Null));
        let new_replacement = read_frame(&mut socket);
        assert_eq!(new_replacement["payload"], initial["payload"]);
        write_json(&mut socket, success(&new_replacement, Value::Null));
        let config = read_frame(&mut socket);
        assert_eq!(config["tag"], "server.getConfig");
        write_json(&mut socket, success(&config, json!({"providers": []})));
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", &origin, "test-token").unwrap();
    env.subscribe_thread("watched").unwrap();
    assert_eq!(titles(&poll(&mut env)), ["initial", "last before exit"]);
    assert_eq!(titles(&poll(&mut env)), ["replacement", "resumed update"]);
    assert!(matches!(&poll(&mut env)[..], [EnvEvent::ConnectionChanged {
        connected: true, message: Some(message)
    }] if message.contains("thread:watched")));
    assert!(env.list_models().unwrap().is_empty());
    env.subscribe_thread("watched").unwrap();
    assert_eq!(titles(&poll(&mut env)), ["explicit"]);
    assert!(poll(&mut env).is_empty());
    assert!(matches!(&poll(&mut env)[..], [EnvEvent::ConnectionChanged {
        connected: true, message: Some(message)
    }] if message.contains("thread:watched")));
    assert!(env.list_models().unwrap().is_empty());
    server.join().unwrap();
}

#[test]
fn unary_and_snapshot_waits_drain_stream_updates_after_their_own_outcome() {
    let (listener, origin) = fixture_listener();
    let server = thread::spawn(move || {
        let mut socket = connection(&listener);
        let watched = read_frame(&mut socket);
        assert_eq!(watched["payload"]["threadId"], "watched");
        let rename = read_frame(&mut socket);
        assert_eq!(rename["payload"]["type"], "thread.metadata.update");
        write_json(
            &mut socket,
            json!([
                chunk(&watched, vec![snapshot("watched", "initial", false)]),
                {"_tag": "Exit", "requestId": rename["id"], "exit": {
                    "_tag": "Failure", "cause": [{"_tag": "Fail", "error": {"message": "name rejected"}}]
                }},
                chunk(&watched, vec![title_update("after rejection")]),
                success(&watched, Value::Null)
            ]),
        );
        ack(&mut socket, &watched);
        ack(&mut socket, &watched);
        let recovered = read_frame(&mut socket);
        assert_eq!(recovered["payload"], watched["payload"]);

        let temporary = read_frame(&mut socket);
        assert_eq!(temporary["payload"]["threadId"], "unwatched");
        write_json(
            &mut socket,
            json!([
                chunk(&temporary, vec![snapshot("unwatched", "temporary", false)]),
                chunk(
                    &recovered,
                    vec![snapshot("watched", "during snapshot wait", false)]
                ),
                success(&temporary, Value::Null),
                success(&recovered, Value::Null)
            ]),
        );
        ack(&mut socket, &temporary);
        ack(&mut socket, &recovered);
        let config = read_frame(&mut socket);
        assert_eq!(config["tag"], "server.getConfig");
        write_json(&mut socket, success(&config, json!({"providers": []})));
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", &origin, "test-token").unwrap();
    env.subscribe_thread("watched").unwrap();
    assert!(matches!(
        env.rename_thread("watched", "renamed"),
        Err(EnvironmentError::Rejected(_))
    ));
    assert_eq!(titles(&poll(&mut env)), ["initial", "after rejection"]);
    assert_eq!(
        env.fetch_thread("unwatched").unwrap().meta.title,
        "temporary"
    );
    let events = poll(&mut env);
    assert_eq!(titles(&events), ["during snapshot wait"]);
    assert!(matches!(
        events.last(),
        Some(EnvEvent::ConnectionChanged {
            message: Some(_),
            ..
        })
    ));
    assert!(env.list_models().unwrap().is_empty());
    server.join().unwrap();
}

#[test]
fn unwatched_reads_keep_activity_for_dispatch_without_retaining_live_transcripts() {
    let (listener, origin) = fixture_listener();
    let server = thread::spawn(move || {
        let mut socket = connection(&listener);
        let temporary = read_frame(&mut socket);
        assert_eq!(temporary["payload"]["threadId"], "active-thread");
        write_json(
            &mut socket,
            chunk(&temporary, vec![snapshot("active-thread", "one-off", true)]),
        );
        ack(&mut socket, &temporary);
        assert_eq!(
            read_frame(&mut socket),
            json!({"_tag": "Interrupt", "requestId": temporary["id"]})
        );

        let dispatch = read_frame(&mut socket);
        assert_eq!(dispatch["tag"], "orchestration.dispatchCommand");
        assert_eq!(dispatch["payload"]["type"], "message.dispatch");
        assert_eq!(
            dispatch["payload"]["dispatchMode"]["type"],
            "queue_after_active"
        );
        write_json(
            &mut socket,
            json!([
                success(&dispatch, json!({"runId": "queued"})),
                success(&temporary, Value::Null),
                chunk(&temporary, vec![snapshot("active-thread", "late", false)]),
                {"event": {"type": "thread.metadata.updated", "payload": {
                    "threadId": "active-thread", "title": "unattributed"
                }}}
            ]),
        );

        let watched = read_frame(&mut socket);
        assert_eq!(watched["payload"]["threadId"], "active-thread");
        write_json(
            &mut socket,
            chunk(&watched, vec![snapshot("active-thread", "watched", false)]),
        );
        ack(&mut socket, &watched);
        assert_eq!(
            read_frame(&mut socket),
            json!({"_tag": "Interrupt", "requestId": watched["id"]})
        );
        write_json(
            &mut socket,
            json!([
                success(&watched, Value::Null),
                chunk(&watched, vec![snapshot("active-thread", "late after unwatch", true)]),
                {"event": {"type": "thread.metadata.updated", "payload": {
                    "threadId": "active-thread", "title": "unattributed after unwatch"
                }}}
            ]),
        );
        let dispatch = read_frame(&mut socket);
        assert_eq!(
            dispatch["payload"]["dispatchMode"]["type"],
            "start_immediately"
        );
        write_json(&mut socket, success(&dispatch, json!({"runId": "running"})));
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", &origin, "test-token").unwrap();
    assert!(
        env.fetch_thread("active-thread")
            .unwrap()
            .meta
            .active_run_id
            .is_some()
    );
    assert!(
        env.send_message("active-thread", "follow up")
            .unwrap()
            .queued
    );
    env.subscribe_thread("active-thread").unwrap();
    assert_eq!(titles(&poll(&mut env)), ["watched"]);
    env.unsubscribe_thread("active-thread").unwrap();
    assert!(poll(&mut env).is_empty());
    assert!(
        !env.send_message("active-thread", "new turn")
            .unwrap()
            .queued
    );
    server.join().unwrap();
}

#[test]
fn send_rechecks_previously_observed_thread_when_new_shell_snapshot_leaves_activity_unknown() {
    let (listener, origin) = fixture_listener();
    let server = thread::spawn(move || {
        let mut socket = connection(&listener);
        let temporary = read_frame(&mut socket);
        write_json(
            &mut socket,
            json!([
                chunk(
                    &temporary,
                    vec![snapshot("thread", "earlier observation", false)]
                ),
                success(&temporary, Value::Null)
            ]),
        );
        ack(&mut socket, &temporary);

        let shell = read_frame(&mut socket);
        assert_eq!(shell["tag"], "orchestration.subscribeShell");
        write_json(
            &mut socket,
            chunk(
                &shell,
                vec![json!({"kind": "snapshot", "snapshot": {"projects": [], "threads": []}})],
            ),
        );
        ack(&mut socket, &shell);

        let probe = read_frame(&mut socket);
        assert_eq!(probe["tag"], "orchestration.subscribeThread");
        assert_eq!(
            probe["payload"],
            json!({"threadId": "thread", "acceptBoundedSnapshot": true})
        );
        write_json(
            &mut socket,
            json!([
                chunk(&probe, vec![snapshot("thread", "idle at snapshot", false)]),
                chunk(
                    &shell,
                    vec![json!({"kind": "thread.updated", "location": "active",
                        "thread": {"id": "thread", "projectId": "p", "activeRunId": "new-run",
                            "status": "running"}
                    })]
                )
            ]),
        );
        ack(&mut socket, &probe);
        ack(&mut socket, &shell);
        assert_eq!(
            read_frame(&mut socket),
            json!({"_tag": "Interrupt", "requestId": probe["id"]})
        );

        let dispatch = read_frame(&mut socket);
        assert_eq!(dispatch["payload"]["type"], "message.dispatch");
        assert_eq!(
            dispatch["payload"]["dispatchMode"]["type"],
            "queue_after_active"
        );
        write_json(
            &mut socket,
            json!([
                success(&dispatch, json!({"runId": "queued"})),
                chunk(
                    &shell,
                    vec![json!({"kind": "snapshot", "snapshot": {"projects": [], "threads": []}})]
                )
            ]),
        );
        ack(&mut socket, &shell);

        let probe = read_frame(&mut socket);
        assert_eq!(probe["tag"], "orchestration.subscribeThread");
        write_json(
            &mut socket,
            json!([
                chunk(
                    &probe,
                    vec![snapshot("thread", "about to be removed", false)]
                ),
                chunk(
                    &shell,
                    vec![json!({"kind": "thread.removed", "threadId": "thread"})]
                )
            ]),
        );
        ack(&mut socket, &probe);
        ack(&mut socket, &shell);
        assert_eq!(
            read_frame(&mut socket),
            json!({"_tag": "Interrupt", "requestId": probe["id"]})
        );

        let config = read_frame(&mut socket);
        assert_eq!(config["tag"], "server.getConfig");
        write_json(&mut socket, success(&config, json!({"providers": []})));
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", &origin, "test-token").unwrap();
    assert!(
        env.fetch_thread("thread")
            .unwrap()
            .meta
            .active_run_id
            .is_none()
    );
    assert!(env.fetch_shell().unwrap().threads.is_empty());
    assert!(env.send_message("thread", "follow up").unwrap().queued);
    assert!(matches!(
        env.send_message("thread", "can't send"),
        Err(EnvironmentError::Unavailable(message)) if message.contains("The message was never sent.")
    ));
    assert!(env.list_models().unwrap().is_empty());
    server.join().unwrap();
}
