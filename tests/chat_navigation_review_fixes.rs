//! Regression tests covering review findings and production-wiring objections.

mod review_support;

use penguins::config::Config;
use penguins::env::{ProjectRecord, ThreadShellRecord};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::*;
use penguins::state::{LastWorkspaceView, ThreadViewPrefs, WorkspaceState};
use penguins::tmux::layout::TmuxLayout;
use penguins::tmux::{RealTmux, TmuxRunner};
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use review_support::*;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[test]
fn real_isolated_tmux_120_col_ctrl_s_alt_left_pane_last_and_resume() {
    if !std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sock_name = format!("penguins-rtest-{}-{nanos}", std::process::id());
    let hub_sock = std::env::temp_dir().join(format!("{sock_name}.sock"));
    let state_path = temp_state_path("tmux120");
    let runner = RealTmux {
        socket: Some(sock_name.clone()),
    };
    let layout = TmuxLayout::new(
        RealTmux {
            socket: Some(sock_name.clone()),
        },
        "penguins",
    );
    let cwd = std::env::current_dir().unwrap();

    // Ensure clean server teardown on drop.
    struct Guard(String, PathBuf, PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .output();
            let _ = std::fs::remove_file(&self.1);
            let _ = std::fs::remove_file(self.1.with_extension("lock"));
            let _ = std::fs::remove_file(&self.2);
            let _ = std::fs::remove_file(self.2.with_extension("lock"));
        }
    }
    let _guard = Guard(sock_name.clone(), hub_sock.clone(), state_path.clone());

    // Build mock environment + real HubServer on Unix socket.
    let p1 = make_meta("local", "proj", "t1", "Thread One");
    let p2 = make_meta("local", "proj", "t2", "Thread Two");
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: cwd.to_string_lossy().into_owned(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: p1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: p2.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: BTreeMap::from([
            ("t1".into(), make_snap(p1, "one", AttentionState::Idle)),
            ("t2".into(), make_snap(p2, "two", AttentionState::Idle)),
        ]),
        ..FixtureState::default()
    }));
    let server = Arc::new(
        HubServer::new(
            &hub_sock,
            vec![Box::new(FixtureEnv {
                id: "local".into(),
                state: Arc::clone(&env_state),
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
        .with_sidebar_width(30)
        .with_sidebar_command("sleep 60"),
    );
    let srv_handle = {
        let s = Arc::clone(&server);
        thread::spawn(move || {
            let _ = s.run();
        })
    };
    let mut ready = false;
    for _ in 0..40 {
        if let Ok(mut c) = UnixSocketHubClient::connect(&hub_sock)
            && matches!(c.request(HubRequest::Ping), Ok(HubResponse::Pong))
        {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(ready, "mock Hub failed to start");

    // 1. Cold start honors persisted sidebar visibility=false and width=24.
    let browse_key = WorkspaceState::scoped_window_key(Some(&sock_name), "penguins", "browse");
    let mut init_state = WorkspaceState::for_path(&state_path);
    init_state.set_window_sidebar_visible(&browse_key, false);
    init_state.set_window_sidebar_width(&browse_key, 24);
    init_state.save_default().unwrap();
    layout
        .ensure_browse_window_with_sidebar(&cwd, "sleep 60", "sleep 60", 24, false)
        .unwrap();
    assert!(layout.sidebar_pane_in_window(None).is_none());
    assert_eq!(layout.window_sidebar_width(None), Some(24));

    // Set window explicitly to 120x36 (standard 120-col terminal) and force focus-events OFF
    // on this isolated test server (ignoring any user ~/.tmux.conf default).
    let _ = runner.run(&["set-option", "-g", "focus-events", "off"]);
    let _ = runner.run(&[
        "resize-window",
        "-t",
        "=penguins:=browse",
        "-x",
        "120",
        "-y",
        "36",
    ]);
    let focus_events = runner
        .run(&["show-options", "-gv", "focus-events"])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    assert_eq!(focus_events, "off", "tests must verify focus-events off");

    // Restore docked Sidebar at 30 cols -> ThreadPane is ~89 cols (< narrow_sidebar_cols 100).
    let sidebar_id = layout
        .ensure_sidebar_in_window(None, &cwd, "sleep 60", 30)
        .unwrap();
    let _ = runner.run(&["resize-pane", "-t", &sidebar_id, "-x", "30"]);
    let panes = layout.list_window_panes(None);
    let thread_pane_info = panes.iter().find(|p| p.role == "thread").unwrap().clone();
    assert!(
        thread_pane_info.width < 100,
        "expected thread pane < 100 cols in 120-col window, got {}",
        thread_pane_info.width
    );

    // Connect a real ThreadPane over UnixSocketHubClient.
    let mut pane_client = UnixSocketHubClient::connect(&hub_sock).unwrap();
    let mut pane = ThreadPane::new_with_state(
        "browse".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&state_path),
    );
    pane.in_tmux = true;
    pane.tmux_pane_id = Some(thread_pane_info.tmux_pane_id.clone());
    pane.sync_initial(&mut pane_client).unwrap();
    let mut term = Terminal::new(TestBackend::new(thread_pane_info.width, 36)).unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();

    // Ctrl+S hides the REAL docked tmux Sidebar (never opens a duplicate overlay!).
    pane.handle_key(
        key(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut pane_client,
    )
    .unwrap();
    assert!(pane.left_sidebar_overlay.is_none());
    assert!(layout.sidebar_pane_in_window(None).is_none());

    // Ctrl+S restores the REAL docked tmux Sidebar.
    pane.handle_key(
        key(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut pane_client,
    )
    .unwrap();
    assert!(pane.left_sidebar_overlay.is_none());
    let restored_sidebar = layout.sidebar_pane_in_window(None).unwrap();
    let _ = runner.run(&[
        "resize-pane",
        "-t",
        &restored_sidebar.tmux_pane_id,
        "-x",
        "30",
    ]);

    // Focus the thread pane and verify Alt+Left focuses the REAL tmux Sidebar (no overlay!).
    let _ = runner.run(&["select-pane", "-t", &thread_pane_info.tmux_pane_id]);
    pane.handle_key(key(KeyCode::Left, KeyModifiers::ALT), &mut pane_client)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_none());
    let active_after_left = layout
        .list_window_panes(None)
        .into_iter()
        .find(|p| p.active)
        .unwrap();
    assert_eq!(
        active_after_left.tmux_pane_id,
        restored_sidebar.tmux_pane_id
    );

    // Split a second chat pane and verify tmux-native #{pane_last} with focus-events OFF.
    let split_id = layout
        .split_thread_pane(Some("browse"), true, "split-2", &cwd, "sleep 60")
        .unwrap();
    let _ = runner.run(&["select-pane", "-t", &split_id]);
    let _ = runner.run(&["select-pane", "-t", &restored_sidebar.tmux_pane_id]);
    assert_eq!(
        layout.last_chat_pane(None).map(|p| p.tmux_pane_id),
        Some(split_id.clone())
    );

    // Switch back to thread_pane_info, then to sidebar: pane_last resolves thread_pane_info.
    let _ = runner.run(&["select-pane", "-t", &thread_pane_info.tmux_pane_id]);
    let _ = runner.run(&["select-pane", "-t", &restored_sidebar.tmux_pane_id]);
    assert_eq!(
        layout.last_chat_pane(None).map(|p| p.tmux_pane_id),
        Some(thread_pane_info.tmux_pane_id.clone())
    );

    // An inactive pane calling NotifyPaneFocus must NOT overwrite @penguins_last_chat_pane_id.
    layout.set_last_chat_pane("=penguins:=browse", &thread_pane_info.tmux_pane_id);
    let _ = runner.run(&["select-pane", "-t", &split_id]);
    let mut bg_client = UnixSocketHubClient::connect(&hub_sock).unwrap();
    bg_client
        .request(HubRequest::NotifyPaneFocus {
            pane_id: "browse".into(),
            window_id: Some(thread_pane_info.tmux_pane_id.clone()),
        })
        .unwrap();
    let recorded = runner
        .run(&[
            "display-message",
            "-p",
            "-t",
            "=penguins:=browse",
            "#{@penguins_last_chat_pane_id}",
        ])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    assert_eq!(recorded, thread_pane_info.tmux_pane_id);

    // promote_thread_with_sidebar on existing window returns Ok(false) (no phantom pane_id).
    assert!(
        layout
            .promote_thread_with_sidebar("t2", "thread-1", &cwd, "sleep 60", "sleep 60", 24, true)
            .unwrap()
    );
    assert!(
        !layout
            .promote_thread_with_sidebar("t2", "thread-2", &cwd, "sleep 60", "sleep 60", 24, true)
            .unwrap()
    );

    server.shutdown();
    let _ = srv_handle.join();
}

#[test]
fn two_same_thread_panes_on_disk_never_resurrect_stale_or_drop_clears() {
    let path = temp_state_path("twopanes");
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("lock"));
        }
    }
    let _guard = Guard(path.clone());

    let t1 = make_meta("local", "proj", "t1", "T1");
    let t2 = make_meta("local", "proj", "t2", "T2");
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: t1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: t2.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: BTreeMap::from([
            ("t1".into(), make_snap(t1, "hello", AttentionState::Idle)),
            ("t2".into(), make_snap(t2, "world", AttentionState::Idle)),
        ]),
        ..FixtureState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    }));

    let mut pane_a = ThreadPane::new_with_state(
        "pane-a".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    let mut pane_b = ThreadPane::new_with_state(
        "pane-b".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane_a.sync_initial(&mut client).unwrap();
    pane_b.sync_initial(&mut client).unwrap();

    // Pane A edits t1's draft and switches away (flushing to disk).
    pane_a
        .handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE), &mut client)
        .unwrap();
    pane_a
        .switch_thread(
            "local".into(),
            Some("t2".into()),
            Some("proj".into()),
            &mut client,
        )
        .unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "t1")),
        "a"
    );

    // Pane B switches away without editing t1: must NOT overwrite Pane A's "a".
    pane_b
        .switch_thread(
            "local".into(),
            Some("t2".into()),
            Some("proj".into()),
            &mut client,
        )
        .unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "t1")),
        "a"
    );

    // Pane B switches back to t1: reloads fresh "a" from disk.
    pane_b
        .switch_thread(
            "local".into(),
            Some("t1".into()),
            Some("proj".into()),
            &mut client,
        )
        .unwrap();
    assert_eq!(pane_b.composer.text(), "a");

    // Pane A sends/clears t1's draft via a stale state instance lacking t1 in memory!
    let mut stale = WorkspaceState::for_path(&path);
    stale.drafts.clear();
    stale.clear_draft(WorkspaceState::draft_thread_key("local", "t1"));
    stale.save_default().unwrap();

    // Pane B switches away (without editing) and back: sees "" (cleared), never resurrects "a".
    pane_b
        .switch_thread(
            "local".into(),
            Some("t2".into()),
            Some("proj".into()),
            &mut client,
        )
        .unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "t1")),
        ""
    );
    pane_b
        .switch_thread(
            "local".into(),
            Some("t1".into()),
            Some("proj".into()),
            &mut client,
        )
        .unwrap();
    assert_eq!(pane_b.composer.text(), "");
}

#[test]
fn failed_save_surfaces_error_and_retains_recoverable_draft() {
    let dir = std::env::temp_dir().join(format!("penguins-unwritable-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _guard = Guard(dir.clone());

    // Pointing state path directly at an existing directory forces atomic rename failure.
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("t1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&dir),
    );
    let env_state = Arc::new(Mutex::new(FixtureState::default()));
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: env_state,
    }));
    pane.handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE), &mut client)
        .unwrap();
    let res = pane.flush_workspace_state();
    assert!(res.is_err());
    assert_eq!(pane.composer.text(), "x");
}

#[test]
fn cold_start_restores_explicit_new_side_tab_even_with_siblings() {
    let path = temp_state_path("newside");
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("lock"));
        }
    }
    let _guard = Guard(path.clone());

    let p1 = make_meta("local", "proj", "p1", "Parent");
    let s1 = make_side_meta("local", "proj", "p1", "s1");
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: p1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: s1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: BTreeMap::from([
            ("p1".into(), make_snap(p1, "parent", AttentionState::Idle)),
            ("s1".into(), make_snap(s1, "side", AttentionState::Idle)),
        ]),
        ..FixtureState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    }));

    let mut state = WorkspaceState::for_path(&path);
    state.thread_prefs.insert(
        WorkspaceState::thread_key("local", "p1"),
        ThreadViewPrefs {
            side_open: true,
            side_width: 50,
            selected_side_chat_id: None,
            side_new_mode: true,
            scroll_from_bottom: 0,
            side_scroll_by_id: BTreeMap::new(),
        },
    );
    let scope = WorkspaceState::tmux_scope_key(Some("test"), "penguins");
    state.set_last_workspace_for_scope(
        &scope,
        Some(LastWorkspaceView {
            env_id: "local".into(),
            project_id: Some("proj".into()),
            thread_id: Some("p1".into()),
            side_open: true,
            selected_side_chat_id: None,
        }),
    );
    WorkspaceState::update_file(&path, |s| {
        s.thread_prefs = state.thread_prefs.clone();
        s.last_workspace_by_scope = state.last_workspace_by_scope.clone();
    })
    .unwrap();

    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.workspace_scope = Some(scope);
    pane.sync_initial(&mut client).unwrap();
    assert!(pane.side_chat.open);
    assert!(pane.side_chat.new_mode);
    assert!(pane.side_chat.selected_id.is_none());
}

#[test]
fn pending_side_fork_persists_across_restart_and_never_hijacks_next_new() {
    let path = temp_state_path("forkretry");
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("lock"));
        }
    }
    let _guard = Guard(path.clone());

    let p1 = make_meta("local", "proj", "p1", "Parent");
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![ThreadShellRecord {
            meta: p1.clone(),
            pending_request_ids: vec![],
            queued_count: 0,
            last_run_failed: false,
        }],
        snapshots: BTreeMap::from([("p1".into(), make_snap(p1, "parent", AttentionState::Idle))]),
        fail_next_side_fork_with: Some("fork-1".into()),
        ..FixtureState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    }));

    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.sync_initial(&mut client).unwrap();
    pane.open_new_side_chat(&mut client).unwrap();
    pane.handle_paste("retry draft");
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();

    // Pending fork identity and draft persisted to disk.
    let saved = WorkspaceState::load_from_path(&path).unwrap();
    assert_eq!(
        saved.get_pending_side_chat_target("local", "p1"),
        Some("fork-1")
    );
    assert_eq!(
        saved.get_draft(&WorkspaceState::draft_new_side_key("local", "p1")),
        "retry draft"
    );

    // Cold restart restores New Side tab with retained draft even though fork-1 is now a sibling!
    let mut restarted = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    restarted.sync_initial(&mut client).unwrap();
    assert!(restarted.side_chat.new_mode);
    assert_eq!(restarted.side_chat.composer.text(), "retry draft");

    // Clicking the forked sibling tab clears pending target so subsequent + New never hijacks it.
    restarted
        .select_side_chat(Some("fork-1".into()), &mut client)
        .unwrap();
    assert!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_pending_side_chat_target("local", "p1")
            .is_none()
    );
    restarted.open_new_side_chat(&mut client).unwrap();
    restarted.handle_paste("brand new");
    restarted
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();

    let calls = env_state.lock().unwrap().fork_calls.clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].target_thread_id, None);
}

#[test]
fn hub_client_reconnect_replays_bind_window_and_side_chat_subscription() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sock = std::env::temp_dir().join(format!(
        "penguins-reconn-{}-{nanos}.sock",
        std::process::id()
    ));
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _guard = Guard(sock.clone());
    let listener = UnixListener::bind(&sock).unwrap();
    let seen: Arc<Mutex<Vec<HubRequest>>> = Arc::new(Mutex::new(vec![]));
    let seen_srv = Arc::clone(&seen);

    let srv = thread::spawn(move || {
        for conn_idx in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut line = String::new();
            let mut count = 0usize;
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(HubWireMessage::Request { id, request }) = serde_json::from_str(&line) {
                    count += 1;
                    if conn_idx == 1 {
                        seen_srv.lock().unwrap().push(request.clone());
                    }
                    let response = match request {
                        HubRequest::SubscribeSideChat {
                            thread_id: Some(ref id),
                            ..
                        } if id == "missing" => HubResponse::Error("missing side chat".into()),
                        HubRequest::SubscribeThread { .. }
                        | HubRequest::SubscribeSideChat { .. } => HubResponse::Thread(None),
                        HubRequest::Ping => HubResponse::Pong,
                        _ => HubResponse::Ok,
                    };
                    let _ = serde_json::to_writer(
                        &mut writer,
                        &HubWireMessage::Response { id, response },
                    );
                    let _ = writer.write_all(b"\n");
                    let _ = writer.flush();
                }
                line.clear();
                // Drop conn 0 after rejecting the replacement subscription to simulate a Hub restart.
                if conn_idx == 0 && count >= 4 {
                    break;
                }
                if conn_idx == 1 && count >= 4 {
                    break;
                }
            }
        }
    });

    let mut client = UnixSocketHubClient::connect(&sock).unwrap();
    client
        .request(HubRequest::BindClientWindow {
            window_id: Some("@1".into()),
            tmux_pane_id: Some("%2".into()),
        })
        .unwrap();
    client
        .request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("p1".into()),
            project_id: None,
        })
        .unwrap();
    client
        .request(HubRequest::SubscribeSideChat {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("s1".into()),
        })
        .unwrap();
    assert!(matches!(
        client.request(HubRequest::SubscribeSideChat {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("missing".into()),
        }),
        Ok(HubResponse::Error(_))
    ));
    // Server has closed conn 0; poll_event detects disconnect, then next request reconnects & replays!
    assert!(client.poll_event(Duration::from_millis(500)).is_err());
    assert!(matches!(
        client.request(HubRequest::Ping),
        Ok(HubResponse::Pong)
    ));
    let _ = srv.join();
    let replayed = seen.lock().unwrap().clone();
    assert!(replayed.iter().any(|r| matches!(
        r,
        HubRequest::BindClientWindow { tmux_pane_id: Some(p), .. } if p == "%2"
    )));
    assert!(replayed.iter().any(|r| matches!(
        r,
        HubRequest::SubscribeThread { thread_id: Some(t), .. } if t == "p1"
    )));
    assert!(replayed.iter().any(|r| matches!(
        r,
        HubRequest::SubscribeSideChat { thread_id: Some(t), .. } if t == "s1"
    )));
}
