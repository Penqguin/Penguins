use penguins::config::Config;
use penguins::env::Environment;
use penguins::env::EnvironmentError;
use penguins::env::local::LocalEnvironment;
use penguins::keybindings::{CompiledShortcuts, ShortcutAction};
use penguins::protocol::{CreateSideChatSpec, InteractionMode, ModelSelection, RuntimeMode};
use penguins::tmux::RealTmux;
use penguins::tmux::layout::TmuxLayout;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::thread;
use std::time::Duration;
use tungstenite::{Message, accept};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

#[test]
fn shortcuts_defaults_overrides_and_invalid_fallback() {
    let defaults = CompiledShortcuts::default();
    assert_eq!(
        defaults.match_action(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
        Some(ShortcutAction::ToggleSidebar)
    );
    assert_eq!(
        defaults.match_action(key(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        Some(ShortcutAction::ToggleSideChat)
    );
    assert_eq!(
        defaults.match_action(key(KeyCode::Char('n'), KeyModifiers::ALT)),
        Some(ShortcutAction::NewSideChat)
    );
    assert_eq!(
        defaults.match_action(key(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        Some(ShortcutAction::OpenThreads)
    );
    assert_eq!(
        defaults.match_action(key(KeyCode::Char('t'), KeyModifiers::CONTROL)),
        Some(ShortcutAction::OpenTree)
    );
    assert_eq!(
        defaults.match_action(key(KeyCode::Left, KeyModifiers::ALT)),
        Some(ShortcutAction::FocusLeft)
    );
    assert_eq!(
        defaults.match_action(key(KeyCode::Right, KeyModifiers::ALT)),
        Some(ShortcutAction::FocusRight)
    );

    let cfg: Config = toml::from_str(
        r#"
[shortcuts]
sidebar = "Alt+B"
tree = "not+a+valid+chord"
"#,
    )
    .unwrap();
    let compiled = cfg.compiled_shortcuts();
    assert_eq!(
        compiled.match_action(key(KeyCode::Char('b'), KeyModifiers::ALT)),
        Some(ShortcutAction::ToggleSidebar)
    );
    // Invalid override safely falls back to default Ctrl+T.
    assert_eq!(
        compiled.match_action(key(KeyCode::Char('t'), KeyModifiers::CONTROL)),
        Some(ShortcutAction::OpenTree)
    );
}

#[test]
fn native_t3_side_chat_protocol_uses_thread_fork_and_cleans_up_on_failure() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut socket = accept(stream).unwrap();
        let mut commands = Vec::new();
        for _ in 0..4 {
            let msg = socket.read().unwrap();
            let frame: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            let id = frame["id"].as_str().unwrap().to_owned();
            let cmd = frame["payload"].clone();
            commands.push(cmd);
            let exit = json!({
                "_tag": "Exit",
                "requestId": id,
                "exit": { "_tag": "Success", "value": {} }
            });
            socket.send(Message::Text(exit.to_string().into())).unwrap();
        }
        assert_eq!(commands[0]["type"], "thread.fork");
        assert_eq!(commands[0]["sideChat"], true);
        assert_eq!(commands[0]["createdBy"], "user");
        assert_eq!(commands[0]["creationSource"], "web");
        assert_eq!(commands[0]["sourceThreadId"], "parent-123");
        assert_eq!(commands[0]["sourcePoint"]["type"], "latest_stable");
        assert_eq!(commands[0]["title"], "Investigate bug");
        let target_id = commands[0]["targetThreadId"].as_str().unwrap().to_owned();
        assert!(!target_id.is_empty());

        assert_eq!(commands[1]["type"], "thread.runtime-mode.set");
        assert_eq!(commands[1]["threadId"], target_id);
        assert_eq!(commands[2]["type"], "thread.interaction-mode.set");
        assert_eq!(commands[2]["threadId"], target_id);
        assert_eq!(commands[3]["type"], "message.dispatch");
        assert_eq!(commands[3]["threadId"], target_id);
        assert!(
            commands[3].get("createdAt").is_none(),
            "side message.dispatch must omit unsupported createdAt"
        );
        assert_eq!(commands[3]["modelSelection"]["model"], "gpt-6-luna");
        assert_eq!(
            commands[3]["modelSelection"]["options"]["reasoningEffort"],
            "high"
        );

        // Second call: blank title falls back to prompt; fail message.dispatch -> NO thread.delete!
        let mut fail_cmds = Vec::new();
        for i in 0..4 {
            let msg = socket.read().unwrap();
            let frame: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            let id = frame["id"].as_str().unwrap().to_owned();
            fail_cmds.push(frame["payload"].clone());
            let exit = if i == 3 {
                json!({
                    "_tag": "Exit",
                    "requestId": id,
                    "exit": { "_tag": "Failure", "cause": [{ "error": { "message": "boom" } }] }
                })
            } else {
                json!({
                    "_tag": "Exit",
                    "requestId": id,
                    "exit": { "_tag": "Success", "value": {} }
                })
            };
            socket.send(Message::Text(exit.to_string().into())).unwrap();
        }
        assert_eq!(fail_cmds[0]["type"], "thread.fork");
        assert_eq!(fail_cmds[0]["title"], "Check why this happens");
        let retained_id = fail_cmds[0]["targetThreadId"].as_str().unwrap().to_owned();
        assert_eq!(fail_cmds[3]["type"], "message.dispatch");
        assert!(fail_cmds[3].get("createdAt").is_none());

        // Third call (retry with retained target_thread_id): NO duplicate thread.fork, NO thread.delete!
        let mut retry_cmds = Vec::new();
        for _ in 0..3 {
            let msg = socket.read().unwrap();
            let frame: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            let id = frame["id"].as_str().unwrap().to_owned();
            retry_cmds.push(frame["payload"].clone());
            let exit = json!({
                "_tag": "Exit",
                "requestId": id,
                "exit": { "_tag": "Success", "value": {} }
            });
            socket.send(Message::Text(exit.to_string().into())).unwrap();
        }
        assert_eq!(retry_cmds[0]["type"], "thread.runtime-mode.set");
        assert_eq!(retry_cmds[0]["threadId"], retained_id);
        assert_eq!(retry_cmds[1]["type"], "thread.interaction-mode.set");
        assert_eq!(retry_cmds[1]["threadId"], retained_id);
        assert_eq!(retry_cmds[2]["type"], "message.dispatch");
        assert_eq!(retry_cmds[2]["threadId"], retained_id);
        assert!(retry_cmds[2].get("createdAt").is_none());
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", origin, "tok").unwrap();
    let spec = CreateSideChatSpec {
        env_id: "local".into(),
        parent_thread_id: "parent-123".into(),
        project_id: "p1".into(),
        title: Some("  Investigate bug  ".into()),
        target_thread_id: None,
        model: Some(ModelSelection {
            instance_id: "codex".into(),
            model: "gpt-6-luna".into(),
            options: BTreeMap::from([("reasoningEffort".into(), "high".into())]),
        }),
        runtime_mode: RuntimeMode::ApprovalRequired,
        interaction_mode: InteractionMode::Plan,
        prompt: "Check why this happens".into(),
        command_id: None,
        client_message_id: None,
    };
    let created = env.create_side_chat(&spec).unwrap();
    assert!(!created.is_empty());

    let mut blank_title_spec = spec.clone();
    blank_title_spec.title = Some("   ".into());
    let err = env.create_side_chat(&blank_title_spec).unwrap_err();
    let retained_target = match err {
        EnvironmentError::SideChatPending {
            target_thread_id,
            reason,
        } => {
            assert!(reason.contains("boom"));
            target_thread_id
        }
        other => panic!("expected SideChatPending, got {other:?}"),
    };

    let mut retry_spec = blank_title_spec;
    retry_spec.target_thread_id = Some(retained_target.clone());
    let retried_id = env.create_side_chat(&retry_spec).unwrap();
    assert_eq!(retried_id, retained_target);
    server.join().unwrap();
}

#[test]
fn lineage_decoding_distinguishes_side_chats_from_subagents() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut socket = accept(stream).unwrap();
        let req = socket.read().unwrap();
        let req: Value = serde_json::from_str(req.to_text().unwrap()).unwrap();
        let chunk = json!({
            "_tag": "Chunk",
            "requestId": req["id"],
            "values": [{
                "kind": "snapshot",
                "snapshot": {
                    "projects": [{ "id": "p1", "title": "Penguins", "workspaceRoot": "/tmp/p1" }],
                    "threads": [
                        {
                            "id": "parent",
                            "projectId": "p1",
                            "title": "Parent",
                            "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": "parent" }
                        },
                        {
                            "id": "side-1",
                            "projectId": "p1",
                            "title": "Side question",
                            "creationSource": "web",
                            "lineage": { "parentThreadId": "parent", "relationshipToParent": "fork", "rootThreadId": "parent", "sideChat": true }
                        },
                        {
                            "id": "sub-1",
                            "projectId": "p1",
                            "title": "Subagent task",
                            "creationSource": "provider",
                            "lineage": { "parentThreadId": "parent", "relationshipToParent": "subagent", "rootThreadId": "parent" }
                        }
                    ]
                }
            }]
        });
        socket
            .send(Message::Text(chunk.to_string().into()))
            .unwrap();
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", origin, "tok").unwrap();
    let shell = env.fetch_shell().unwrap();
    let parent = shell
        .threads
        .iter()
        .find(|t| t.meta.thread_id == "parent")
        .unwrap();
    let side = shell
        .threads
        .iter()
        .find(|t| t.meta.thread_id == "side-1")
        .unwrap();
    let sub = shell
        .threads
        .iter()
        .find(|t| t.meta.thread_id == "sub-1")
        .unwrap();

    assert!(parent.meta.is_top_level());
    assert!(side.meta.is_side_chat());
    assert!(!side.meta.is_subagent());
    assert_eq!(side.meta.kind_label(), "Side chat");
    assert_eq!(side.meta.effective_parent_id(), Some("parent"));
    assert!(sub.meta.is_subagent());
    assert!(sub.meta.is_provider_subagent());
    assert!(!sub.meta.is_side_chat());
    assert_eq!(sub.meta.kind_label(), "Provider subagent");
    server.join().unwrap();
}

#[test]
fn isolated_tmux_sidebar_hide_recover_and_preserve_manual_panes() {
    let sock = format!("penguins-nav-test-{}", std::process::id());
    let runner = RealTmux::new(Some(sock.clone()));
    let layout = TmuxLayout::new(runner, "navtest");
    // Ensure clean isolated tmux server teardown even on panic.
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .output();
        }
    }
    let _guard = Guard(sock);

    let cwd = std::env::current_dir().unwrap();
    layout
        .ensure_browse_window(&cwd, "sleep 60", "sleep 60", 26)
        .unwrap();
    // Create a second window to verify independent per-window sidebar visibility.
    let out = std::process::Command::new("tmux")
        .args([
            "-L",
            _guard.0.as_str(),
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{window_id}",
            "-t",
            "=navtest:",
            "-n",
            "win2",
            "sleep 60",
        ])
        .output()
        .unwrap();
    let win2 = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let w1 = layout.window_id(Some("=navtest:=browse")).unwrap();

    // Split a manual pane on the right side of window 1.
    let manual_out = std::process::Command::new("tmux")
        .args([
            "-L",
            _guard.0.as_str(),
            "split-window",
            "-d",
            "-h",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &w1,
            "sleep 60",
        ])
        .output()
        .unwrap();
    let manual_pane_id = String::from_utf8_lossy(&manual_out.stdout)
        .trim()
        .to_owned();
    let panes_before = layout.list_window_panes(Some(&w1));
    assert!(
        panes_before
            .iter()
            .any(|p| p.tmux_pane_id == manual_pane_id)
    );
    assert!(layout.sidebar_pane_in_window(Some(&w1)).is_some());

    // Hide sidebar on window 1 only; verify manual pane survives and window 2 unaffected.
    layout.hide_sidebar_in_window(Some(&w1)).unwrap();
    assert_eq!(layout.window_sidebar_visible(Some(&w1)), Some(false));
    assert!(layout.sidebar_pane_in_window(Some(&w1)).is_none());
    assert!(
        layout
            .list_window_panes(Some(&w1))
            .iter()
            .any(|p| p.tmux_pane_id == manual_pane_id)
    );

    // Ensure sidebar on window 2 independently; window 1 remains hidden!
    layout
        .ensure_sidebar_in_window(Some(&win2), &cwd, "sleep 60", 24)
        .unwrap();
    assert_eq!(layout.window_sidebar_visible(Some(&win2)), Some(true));
    assert_eq!(layout.window_sidebar_visible(Some(&w1)), Some(false));

    // Recover sidebar on window 1; manual pane ID still intact!
    let recovered = layout
        .ensure_sidebar_in_window(Some(&w1), &cwd, "sleep 60", 26)
        .unwrap();
    assert!(!recovered.is_empty());
    assert_eq!(layout.window_sidebar_visible(Some(&w1)), Some(true));
    assert!(
        layout
            .list_window_panes(Some(&w1))
            .iter()
            .any(|p| p.tmux_pane_id == manual_pane_id)
    );

    // Promote a thread window and split a second thread pane: both get unique logical IDs & role tags!
    layout
        .promote_thread("t-p", "thread-1", &cwd, "sleep 60", "sleep 60", 16)
        .unwrap();
    let split_pane = layout
        .split_thread_pane(Some("thread-t-p"), true, "split-2", &cwd, "sleep 60")
        .unwrap();
    let promoted_panes = layout.list_window_panes(Some("=navtest:=thread-t-p"));
    assert!(
        promoted_panes
            .iter()
            .any(|p| p.role == "thread" && p.logical_id == "thread-1")
    );
    assert!(
        promoted_panes.iter().any(|p| p.tmux_pane_id == split_pane
            && p.role == "thread"
            && p.logical_id == "split-2")
    );
    // Narrower left sidebar width (16 < 20) is remembered!
    assert_eq!(
        layout.window_sidebar_width(Some("=navtest:=thread-t-p")),
        Some(16)
    );
}

#[test]
fn create_side_chat_preserves_caller_ids_and_classifies_unconfirmed_vs_rejected() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut socket = accept(stream).unwrap();

        // 1. thread.fork interrupted -> SideChatUnconfirmed with derived target_thread_id.
        let msg = socket.read().unwrap();
        let frame: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(frame["payload"]["type"], "thread.fork");
        assert_eq!(
            frame["payload"]["commandId"],
            "00000000-0000-4000-8000-000000000001"
        );
        let fork_target = frame["payload"]["targetThreadId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(fork_target, "00000000-0000-4000-8000-000000000001");
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": frame["id"],
                    "exit": { "_tag": "Failure", "cause": [{ "_tag": "Interrupt" }] }
                })
                .to_string()
                .into(),
            ))
            .unwrap();

        // 2. Retry with returned target_thread_id skips thread.fork; interrupt message.dispatch -> SideChatUnconfirmed.
        for i in 0..3 {
            let msg = socket.read().unwrap();
            let frame: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            if i == 2 {
                assert_eq!(frame["payload"]["type"], "message.dispatch");
                assert_eq!(frame["payload"]["threadId"], fork_target);
                let dispatch_cmd = frame["payload"]["commandId"].as_str().unwrap();
                assert!(!dispatch_cmd.is_empty());
                assert_ne!(dispatch_cmd, "00000000-0000-4000-8000-000000000001");
                assert_ne!(dispatch_cmd, fork_target);
                assert_eq!(
                    frame["payload"]["messageId"],
                    "00000000-0000-4000-8000-000000000002"
                );
                socket
                    .send(Message::Text(
                        json!({
                            "_tag": "Exit",
                            "requestId": frame["id"],
                            "exit": { "_tag": "Failure", "cause": [{ "_tag": "Interrupt" }] }
                        })
                        .to_string()
                        .into(),
                    ))
                    .unwrap();
            } else {
                socket
                    .send(Message::Text(
                        json!({
                            "_tag": "Exit",
                            "requestId": frame["id"],
                            "exit": { "_tag": "Success", "value": {} }
                        })
                        .to_string()
                        .into(),
                    ))
                    .unwrap();
            }
        }

        // 3. Fresh fork definitively rejected -> Rejected (NOT SideChatUnconfirmed).
        let msg = socket.read().unwrap();
        let frame: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(frame["payload"]["type"], "thread.fork");
        socket
            .send(Message::Text(
                json!({
                    "_tag": "Exit",
                    "requestId": frame["id"],
                    "exit": { "_tag": "Failure", "cause": [{ "error": { "message": "forbidden" } }] }
                })
                .to_string()
                .into(),
            ))
            .unwrap();
    });

    let mut env = LocalEnvironment::connect_to("local", "Local", origin, "tok").unwrap();
    let mut spec = CreateSideChatSpec {
        env_id: "local".into(),
        parent_thread_id: "parent-1".into(),
        project_id: "p1".into(),
        title: None,
        target_thread_id: None,
        model: None,
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        prompt: "Check".into(),
        command_id: Some("00000000-0000-4000-8000-000000000001".into()),
        client_message_id: Some("00000000-0000-4000-8000-000000000002".into()),
    };
    let target = match env.create_side_chat(&spec).unwrap_err() {
        EnvironmentError::SideChatUnconfirmed {
            target_thread_id, ..
        } => target_thread_id,
        other => panic!("expected SideChatUnconfirmed, got {other:?}"),
    };
    assert_eq!(target, "00000000-0000-4000-8000-000000000002");

    spec.target_thread_id = Some(target.clone());
    match env.create_side_chat(&spec).unwrap_err() {
        EnvironmentError::SideChatUnconfirmed {
            target_thread_id, ..
        } => assert_eq!(target_thread_id, target),
        other => panic!("expected SideChatUnconfirmed on dispatch interrupt, got {other:?}"),
    }

    spec.target_thread_id = None;
    spec.command_id = Some("00000000-0000-4000-8000-000000000009".into());
    match env.create_side_chat(&spec).unwrap_err() {
        EnvironmentError::Rejected(msg) => assert!(msg.contains("forbidden")),
        other => panic!("expected Rejected on definitive fork failure, got {other:?}"),
    }

    server.join().unwrap();
}
