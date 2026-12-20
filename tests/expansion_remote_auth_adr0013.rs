use penguins::config::RemoteEnvironmentConfig;
use penguins::env::remote::{
    SecretToken, connect_authenticated_remote, default_credential_path, is_auth_rejection,
    load_credential_file, load_remote_environments_with, resolve_remote_credential_lazy,
    resolve_remote_credential_with, validate_remote_env_id,
};
use penguins::env::{Environment, EnvironmentError};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::{EnvironmentKind, HubClient, HubRequest, HubResponse};
use serde_json::{Value, json};
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};

fn temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::path::PathBuf::from(format!(
        "/tmp/pg13-auth-{label}-{}-{nanos}",
        std::process::id()
    ));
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

fn spawn_auth_ws_fixture(
    expected_token: &str,
    reject_shell_rpc_with: Option<&str>,
    max_conns: usize,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let expected = format!("Bearer {expected_token}");
    let rpc_err = reject_shell_rpc_with.map(str::to_owned);

    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..max_conns {
            let Some(tcp) = accept_with_deadline(&listener, deadline) else {
                break;
            };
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
                    let body = format!("Unauthorized: rejected header {auth}");
                    let err_resp: ErrorResponse = tungstenite::http::Response::builder()
                        .status(401)
                        .body(Some(body))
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
                    let reply = if let Some(ref reason) = rpc_err {
                        json!({
                            "_tag": "Exit",
                            "requestId": req_id,
                            "exit": {
                                "_tag": "Failure",
                                "cause": [{
                                    "_tag": "Fail",
                                    "error": { "message": reason }
                                }]
                            }
                        })
                    } else {
                        json!({
                            "_tag": "Chunk",
                            "requestId": req_id,
                            "values": [{
                                "kind": "snapshot",
                                "snapshot": {
                                    "projects": [{
                                        "id": "p-rem",
                                        "title": "Remote Fixture Project",
                                        "workspaceRoot": "/srv/remote-fixture"
                                    }],
                                    "threads": [{
                                        "id": "t-rem",
                                        "projectId": "p-rem",
                                        "title": "Remote Fixture Thread",
                                        "status": "idle",
                                        "branch": "main"
                                    }]
                                }
                            }]
                        })
                    };
                    if ws.send(Message::Text(reply.to_string().into())).is_err() {
                        break;
                    }
                    if rpc_err.is_some() {
                        break;
                    }
                }
            }
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[test]
fn credential_lookup_validates_ids_prefers_keychain_and_rejects_symlinks() {
    let dir = temp_dir("cred-lookup");
    let cred = dir.join("vps.token");
    fs::write(&cred, "file-secret-tok\n").unwrap();
    fs::set_permissions(&cred, fs::Permissions::from_mode(0o600)).unwrap();

    // Keychain wins when present AND does not require a fallback config directory.
    let tok = resolve_remote_credential_lazy(
        "vps",
        |_| Ok(Some(SecretToken::new("keychain-secret-tok").unwrap())),
        |_| Err(EnvironmentError::Auth("HOME unset".into())),
    )
    .unwrap();
    assert_eq!(tok.expose(), "keychain-secret-tok");

    // Missing Keychain item falls back to private 0600 file.
    let tok = resolve_remote_credential_with("vps", |_| Ok(None), &cred).unwrap();
    assert_eq!(tok.expose(), "file-secret-tok");

    // Modes other than exact 0600 (including 0400, 0700, and special bits like 01600) are rejected.
    for bad_mode in [0o400u32, 0o700, 0o640, 0o644, 0o1600] {
        let bad_file = dir.join(format!("mode-{bad_mode:o}.token"));
        fs::write(&bad_file, "secret-value\n").unwrap();
        fs::set_permissions(&bad_file, fs::Permissions::from_mode(bad_mode)).unwrap();
        let err = load_credential_file(&bad_file).unwrap_err();
        assert!(
            matches!(err, EnvironmentError::Auth(_)),
            "expected mode {bad_mode:04o} to be rejected"
        );
        assert!(err.to_string().contains("exact chmod 600"));
        assert!(!err.to_string().contains("secret-value"));
    }

    // Symlink pointing to a 0600 file is rejected.
    let link = dir.join("vps-link.token");
    std::os::unix::fs::symlink(&cred, &link).unwrap();
    let err = load_credential_file(&link).unwrap_err();
    assert!(matches!(err, EnvironmentError::Auth(_)));
    assert!(err.to_string().contains("symlink"));
    assert!(!err.to_string().contains("file-secret-tok"));

    // Directory is rejected as non-regular file.
    let subdir = dir.join("subdir");
    fs::create_dir_all(&subdir).unwrap();
    assert!(matches!(
        load_credential_file(&subdir).unwrap_err(),
        EnvironmentError::Auth(_)
    ));

    // Invalid / reserved IDs rejected.
    for bad in [
        "",
        "local",
        "LOCAL",
        "../escape",
        "-flag",
        ".hidden",
        "a/b",
        "a b",
    ] {
        assert!(
            validate_remote_env_id(bad).is_err(),
            "expected `{bad}` to be rejected"
        );
        assert!(default_credential_path(bad).is_err());
    }
    assert!(validate_remote_env_id("prod-vps_1.tail").is_ok());

    // Auth rejection detection avoids numeric false positives.
    assert!(is_auth_rejection("HTTP error: 401 Unauthorized"));
    assert!(is_auth_rejection("HTTP error: 403 Forbidden"));
    assert!(is_auth_rejection("Unauthorized"));
    assert!(!is_auth_rejection("thread 4012 not found"));
    assert!(!is_auth_rejection("port 1403 closed"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn load_remote_environments_authenticates_valid_and_rejects_bad_configs_without_leakage() {
    let ok_secret = "valid-remote-bearer-999";
    let bad_secret = "rejected-remote-bearer-111";
    let rpc_secret = "rpc-rejected-bearer-222";
    let tls_secret = "tls-gap-bearer-333";

    let (ok_origin, ok_handle) = spawn_auth_ws_fixture(ok_secret, None, 1);
    let (unauth_origin, unauth_handle) = spawn_auth_ws_fixture(ok_secret, None, 1);
    let (rpc_unauth_origin, rpc_unauth_handle) = spawn_auth_ws_fixture(
        rpc_secret,
        Some(&format!("Unauthorized: expired {rpc_secret}")),
        1,
    );

    let configs = vec![
        RemoteEnvironmentConfig {
            id: "local".into(),
            label: "Shadow Local".into(),
            origin: ok_origin.clone(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "LOCAL".into(),
            label: "Shadow Local Upper".into(),
            origin: ok_origin.clone(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "../escape".into(),
            label: "Traversal".into(),
            origin: ok_origin.clone(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-plain".into(),
            label: "Plaintext".into(),
            origin: format!("http://10.0.0.9:3773/?tok={bad_secret}"),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-tls".into(),
            label: "TLS Pending".into(),
            origin: "wss://vps.example.com".into(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-unauth".into(),
            label: "Bad Handshake".into(),
            origin: unauth_origin,
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-rpc-unauth".into(),
            label: "Bad RPC Auth".into(),
            origin: rpc_unauth_origin,
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-ok".into(),
            label: "Authenticated VPS".into(),
            origin: ok_origin.clone(),
            ssh_host: Some("dev@vps.example".into()),
        },
        RemoteEnvironmentConfig {
            id: "VPS-OK".into(),
            label: "Case Dup".into(),
            origin: ok_origin.clone(),
            ssh_host: None,
        },
        RemoteEnvironmentConfig {
            id: "vps-ok".into(),
            label: "Exact Dup".into(),
            origin: ok_origin,
            ssh_host: None,
        },
    ];

    let (mut envs, warnings) = load_remote_environments_with(&configs, |id| match id {
        "vps-ok" => SecretToken::new(ok_secret),
        "vps-unauth" | "vps-plain" => SecretToken::new(bad_secret),
        "vps-rpc-unauth" => SecretToken::new(rpc_secret),
        "vps-tls" => SecretToken::new(tls_secret),
        other => Err(EnvironmentError::Auth(format!("no token for {other}"))),
    });

    assert_eq!(envs.len(), 1, "warnings: {warnings:?}");
    assert_eq!(envs[0].id(), "vps-ok");
    assert_eq!(envs[0].summary().kind, EnvironmentKind::Remote);
    assert_eq!(
        envs[0].summary().ssh_host.as_deref(),
        Some("dev@vps.example")
    );
    let shell = envs[0].fetch_shell().unwrap();
    assert_eq!(shell.projects.len(), 1);
    assert_eq!(shell.projects[0].id, "p-rem");
    assert_eq!(shell.threads[0].meta.thread_id, "t-rem");

    // Wrapper rejects writes directly.
    assert!(matches!(
        envs[0].send_message("t-rem", "nope").unwrap_err(),
        EnvironmentError::Unsupported(_)
    ));

    // All 9 invalid/rejected/duplicate entries emitted sanitized warnings with zero secret leakage.
    assert_eq!(warnings.len(), 9);
    for warning in &warnings {
        for secret in [ok_secret, bad_secret, rpc_secret, tls_secret] {
            assert!(
                !warning.contains(secret),
                "remote warning leaked credential material"
            );
        }
    }
    assert!(warnings.iter().any(|w| w.contains("reserved ID `local`")));
    assert!(warnings.iter().any(|w| w.contains("duplicate")));
    assert!(warnings.iter().any(|w| w.contains("vps-plain")));
    assert!(warnings.iter().any(|w| w.contains("vps-tls")));
    assert!(warnings.iter().any(|w| w.contains("vps-unauth")));
    assert!(warnings.iter().any(|w| w.contains("vps-rpc-unauth")));

    drop(envs);
    let _ = ok_handle.join();
    let _ = unauth_handle.join();
    let _ = rpc_unauth_handle.join();
}

#[test]
fn live_subscription_auth_exit_revokes_socket_and_rejects_snapshot_plus_exit_batch() {
    let secret = "live-expiry-bearer-777";
    let expected = format!("Bearer {secret}");

    // Part A: Live subscription auth Exit during poll_events revokes token, closes WS, and never redials.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let conn_count = Arc::new(AtomicUsize::new(0));
    let observed_close = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let conn_count_srv = conn_count.clone();
    let observed_close_srv = observed_close.clone();
    let done_srv = done.clone();
    let expected_srv = expected.clone();
    let secret_owned = secret.to_owned();

    let srv = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let Some(tcp) = accept_with_deadline(&listener, deadline) else {
            return;
        };
        conn_count_srv.fetch_add(1, Ordering::SeqCst);
        let Ok(mut ws) = tungstenite::accept_hdr(tcp, |req: &Request, resp: Response| {
            let auth = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if auth == expected_srv {
                Ok(resp)
            } else {
                Err(tungstenite::http::Response::builder()
                    .status(401)
                    .body(Some("Unauthorized".into()))
                    .unwrap())
            }
        }) else {
            return;
        };
        let _ = ws.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        while let Ok(msg) = ws.read() {
            let Message::Text(text) = msg else {
                if matches!(msg, Message::Close(_)) {
                    observed_close_srv.store(true, Ordering::SeqCst);
                    break;
                }
                continue;
            };
            let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if frame["tag"] == "orchestration.subscribeShell" {
                let req_id = frame["id"].as_str().unwrap_or("1").to_owned();
                let snap = json!({
                    "_tag": "Chunk",
                    "requestId": req_id,
                    "values": [{
                        "kind": "snapshot",
                        "snapshot": { "projects": [], "threads": [] }
                    }]
                });
                let _ = ws.send(Message::Text(snap.to_string().into()));
                // Wait briefly for Ack, then push a live auth Exit on the durable shell stream.
                let _ = ws.read();
                let exit = json!({
                    "_tag": "Exit",
                    "requestId": req_id,
                    "exit": {
                        "_tag": "Failure",
                        "cause": [{
                            "_tag": "Fail",
                            "error": { "message": format!("Unauthorized: session expired {secret_owned}") }
                        }]
                    }
                });
                let _ = ws.send(Message::Text(exit.to_string().into()));
                // Require an actual WebSocket Close frame or verified EOF/reset (NOT a read timeout).
                loop {
                    match ws.read() {
                        Ok(Message::Close(_))
                        | Err(tungstenite::Error::ConnectionClosed)
                        | Err(tungstenite::Error::AlreadyClosed) => {
                            observed_close_srv.store(true, Ordering::SeqCst);
                            break;
                        }
                        Err(tungstenite::Error::Io(ref err))
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::UnexpectedEof
                                    | std::io::ErrorKind::ConnectionReset
                                    | std::io::ErrorKind::BrokenPipe
                            ) =>
                        {
                            observed_close_srv.store(true, Ordering::SeqCst);
                            break;
                        }
                        Err(tungstenite::Error::Io(ref err))
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            // Timeout means client failed to close; leave observed_close false.
                            break;
                        }
                        Ok(_) => continue,
                        Err(_) => break,
                    }
                }
                break;
            }
        }
        // Keep accepting until the client finishes post-expiry calls to prove zero redials.
        let _ = listener.set_nonblocking(true);
        while !done_srv.load(Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok(_) => {
                    conn_count_srv.fetch_add(1, Ordering::SeqCst);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        // Drain any connection already queued on the listening socket before exiting.
        while listener.accept().is_ok() {
            conn_count_srv.fetch_add(1, Ordering::SeqCst);
        }
    });

    let cfg = RemoteEnvironmentConfig {
        id: "vps-live".into(),
        label: "Live VPS".into(),
        origin: format!("http://127.0.0.1:{}", addr.port()),
        ssh_host: None,
    };
    let mut remote = connect_authenticated_remote(&cfg, SecretToken::new(secret).unwrap()).unwrap();
    assert!(remote.summary().connected);

    let poll_err = remote
        .poll_events(Duration::from_secs(2))
        .expect_err("live subscription auth Exit must fail poll_events with Auth");
    assert!(matches!(poll_err, EnvironmentError::Auth(_)));
    assert!(
        !poll_err.to_string().contains(secret),
        "live auth error leaked credential material"
    );
    assert!(!remote.summary().connected);

    // Post-expiry reads must fail locally WITHOUT redialing the live listener.
    assert!(matches!(
        remote.fetch_shell().unwrap_err(),
        EnvironmentError::Auth(_)
    ));
    assert!(remote.poll_events(Duration::ZERO).unwrap().is_empty());

    done.store(true, Ordering::SeqCst);
    let _ = srv.join();
    assert!(
        observed_close.load(Ordering::SeqCst),
        "expiry must close the live WebSocket immediately (Close frame or EOF)"
    );
    assert_eq!(
        conn_count.load(Ordering::SeqCst),
        1,
        "post-expiry reads must not open a second connection"
    );

    // Part B: Initial shell snapshot + auth Exit in the SAME batch fails registration.
    let batch_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let batch_addr = batch_listener.local_addr().unwrap();
    let batch_srv = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let Some(tcp) = accept_with_deadline(&batch_listener, deadline) else {
            return;
        };
        let Ok(mut ws) = tungstenite::accept(tcp) else {
            return;
        };
        let _ = ws.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        if let Ok(Message::Text(text)) = ws.read()
            && let Ok(frame) = serde_json::from_str::<Value>(&text)
        {
            let req_id = frame["id"].as_str().unwrap_or("1").to_owned();
            let combined = json!([
                {
                    "_tag": "Chunk",
                    "requestId": req_id,
                    "values": [{
                        "kind": "snapshot",
                        "snapshot": { "projects": [], "threads": [] }
                    }]
                },
                {
                    "_tag": "Exit",
                    "requestId": req_id,
                    "exit": {
                        "_tag": "Failure",
                        "cause": [{
                            "_tag": "Fail",
                            "error": { "message": "401 Unauthorized" }
                        }]
                    }
                }
            ]);
            let _ = ws.send(Message::Text(combined.to_string().into()));
        }
    });
    let batch_cfg = RemoteEnvironmentConfig {
        id: "vps-batch".into(),
        label: "Batch VPS".into(),
        origin: format!("http://127.0.0.1:{}", batch_addr.port()),
        ssh_host: None,
    };
    let batch_err =
        connect_authenticated_remote(&batch_cfg, SecretToken::new(secret).unwrap()).err();
    assert!(
        matches!(batch_err, Some(EnvironmentError::Auth(_))),
        "snapshot + auth Exit in same batch must fail with Auth"
    );
    let _ = batch_srv.join();

    // Part C: HubServer::new omits an expired/unauthenticated remote instead of publishing connected=true.
    let dir = temp_dir("hub-init-auth");
    let socket = dir.join("hub.sock");
    let server =
        Arc::new(HubServer::new(socket.clone(), vec![Box::new(remote)]).with_state_path(None));
    let bg = server.clone();
    let hub_handle = thread::spawn(move || bg.run());
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut client = loop {
        match UnixSocketHubClient::connect(&socket) {
            Ok(c) => break c,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(err) => panic!("failed to connect to Hub: {err}"),
        }
    };
    let HubResponse::Sidebar(snap) = client.request(HubRequest::GetSidebarSnapshot).unwrap() else {
        panic!("expected sidebar snapshot");
    };
    assert!(
        snap.environments.iter().all(|e| e.id != "vps-live"),
        "Hub init must not register a remote whose fetch_shell fails with Auth"
    );
    let _ = client.request(HubRequest::Shutdown);
    let _ = hub_handle.join();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sidebar_open_window_indicator_is_scoped_by_environment() {
    use penguins::config::Config;
    use penguins::protocol::{
        EnvironmentSummary, InteractionMode, RuntimeMode, SidebarProjectNode, SidebarSnapshot,
        SidebarThreadNode, ThreadAttention, ThreadLineage, ThreadMeta,
    };
    use penguins::tui::Sidebar;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let make_thread = |env_id: &str, title: &str| SidebarThreadNode {
        meta: ThreadMeta {
            env_id: env_id.into(),
            thread_id: "t1".into(),
            project_id: "p1".into(),
            title: title.into(),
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
        },
        attention: ThreadAttention::default(),
        children: Vec::new(),
    };

    let render_lines = |open_ids: Vec<String>| -> Vec<String> {
        let mut app = Sidebar::new(&Config::default());
        app.apply_snapshot(SidebarSnapshot {
            environments: vec![
                EnvironmentSummary {
                    id: "local".into(),
                    label: "Local".into(),
                    kind: EnvironmentKind::Local,
                    connected: true,
                    ssh_host: None,
                },
                EnvironmentSummary {
                    id: "remote".into(),
                    label: "Remote".into(),
                    kind: EnvironmentKind::Remote,
                    connected: true,
                    ssh_host: None,
                },
            ],
            projects: vec![
                SidebarProjectNode {
                    env_id: "local".into(),
                    id: "p1".into(),
                    title: "LocalProj".into(),
                    workspace_root: "/tmp/l".into(),
                    threads: vec![make_thread("local", "LOCAL_ROW")],
                },
                SidebarProjectNode {
                    env_id: "remote".into(),
                    id: "p1".into(),
                    title: "RemoteProj".into(),
                    workspace_root: "/srv/r".into(),
                    threads: vec![make_thread("remote", "REMOTE_ROW")],
                },
            ],
            open_window_thread_ids: open_ids,
            ..SidebarSnapshot::default()
        });
        let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
        term.draw(|f| app.render(f, f.area())).unwrap();
        let buf = term.backend().buffer();
        (0..20)
            .map(|y| (0..60).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect()
    };

    let local_open = render_lines(vec!["t1".into()]);
    assert!(
        local_open
            .iter()
            .any(|l| l.contains("LOCAL_ROW") && l.contains('⧉'))
    );
    assert!(
        local_open
            .iter()
            .any(|l| l.contains("REMOTE_ROW") && !l.contains('⧉'))
    );

    let remote_open = render_lines(vec!["remote:t1".into()]);
    assert!(
        remote_open
            .iter()
            .any(|l| l.contains("LOCAL_ROW") && !l.contains('⧉'))
    );
    assert!(
        remote_open
            .iter()
            .any(|l| l.contains("REMOTE_ROW") && l.contains('⧉'))
    );
}
