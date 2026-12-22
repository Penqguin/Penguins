//! Pre-fix regression tests for confirmed Neon findings in chat navigation.

mod review_support;

use penguins::config::Config;
use penguins::env::{ProjectRecord, ThreadShellRecord};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::*;
use penguins::state::{ThreadViewPrefs, WorkspaceState};
use penguins::tmux::layout::TmuxLayout;
use penguins::tmux::{RealTmux, TmuxRunner};
use penguins::tui::modals::{ArchiveDeleteModal, Modal};
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use review_support::*;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct StateFileGuard(PathBuf);
impl Drop for StateFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("lock"));
    }
}

struct TmuxServerGuard {
    socket: String,
    hub_sock: PathBuf,
    state_path: PathBuf,
}
impl Drop for TmuxServerGuard {
    fn drop(&mut self) {
        let _ = std::process::Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
        let _ = std::fs::remove_file(&self.hub_sock);
        let _ = std::fs::remove_file(self.hub_sock.with_extension("lock"));
        let _ = std::fs::remove_file(&self.state_path);
        let _ = std::fs::remove_file(self.state_path.with_extension("lock"));
    }
}

fn tmux_available() -> bool {
    std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn unique_sock(label: &str) -> (String, PathBuf) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        % 10_000;
    let name = format!("pg-{label}-{}-{nanos}", std::process::id());
    let path = std::env::temp_dir().join(format!("{name}.sock"));
    (name, path)
}

fn wait_for_hub(hub_sock: &Path) {
    for _ in 0..40 {
        if let Ok(mut c) = UnixSocketHubClient::connect(hub_sock)
            && matches!(c.request(HubRequest::Ping), Ok(HubResponse::Pong))
        {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("Hub server did not start on {}", hub_sock.display());
}

fn make_fixture(cwd: &str) -> Arc<Mutex<FixtureState>> {
    let p1 = make_meta("local", "proj", "p1", "Parent One");
    let p2 = make_meta("local", "proj", "p2", "Parent Two");
    let s1 = make_side_meta("local", "proj", "p1", "s1");
    Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: cwd.into(),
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
            ThreadShellRecord {
                meta: s1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: BTreeMap::from([
            ("p1".into(), make_snap(p1, "one", AttentionState::Idle)),
            ("p2".into(), make_snap(p2, "two", AttentionState::Idle)),
            ("s1".into(), make_snap(s1, "side", AttentionState::Idle)),
        ]),
        ..FixtureState::default()
    }))
}

/// Finding 1: bind_client_window must survive before subscription (startup & one-shot CLI)
/// and target the bound INACTIVE window instead of falling back to the active manual window.
#[test]
fn hub_bind_client_window_before_subscribe_and_for_oneshot_cli_targets_inactive_window() {
    if !tmux_available() {
        return;
    }
    let (sock_name, hub_sock) = unique_sock("bind");
    let state_path = temp_state_path("neon-bind");
    let _guard = TmuxServerGuard {
        socket: sock_name.clone(),
        hub_sock: hub_sock.clone(),
        state_path: state_path.clone(),
    };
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
    let env_state = make_fixture(&cwd.to_string_lossy());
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
        .with_sidebar_width(28)
        .with_sidebar_command("sleep 60"),
    );
    let srv_handle = {
        let s = Arc::clone(&server);
        thread::spawn(move || {
            let _ = s.run();
        })
    };
    wait_for_hub(&hub_sock);

    layout
        .ensure_browse_window(&cwd, "sleep 60", "sleep 60", 28)
        .unwrap();
    let browse_win_id = layout.window_id(Some("=penguins:=browse")).unwrap();
    // Create a second active manual shell window (NO sidebar!) so browse is INACTIVE.
    let manual_win_id = runner
        .run(&[
            "new-window",
            "-P",
            "-F",
            "#{window_id}",
            "-t",
            "=penguins:",
            "-n",
            "manual",
            "sleep 60",
        ])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    let _ = runner.run(&["select-window", "-t", &manual_win_id]);
    assert_eq!(
        layout.window_id(None).as_deref(),
        Some(manual_win_id.as_str())
    );

    // Subscribe a ThreadPane in the INACTIVE browse window, calling BindClientWindow BEFORE SubscribeThread.
    let browse_pane = layout
        .list_window_panes(Some(&browse_win_id))
        .into_iter()
        .find(|p| p.role == "thread")
        .unwrap();
    let mut browse_client = UnixSocketHubClient::connect(&hub_sock).unwrap();
    browse_client
        .request(HubRequest::BindClientWindow {
            window_id: None,
            tmux_pane_id: Some(browse_pane.tmux_pane_id.clone()),
        })
        .unwrap();
    browse_client
        .request(HubRequest::SubscribeThread {
            pane_id: "browse".into(),
            env_id: "local".into(),
            thread_id: Some("p1".into()),
            project_id: Some("proj".into()),
        })
        .unwrap();

    // One-shot CLI client NEVER subscribes, binds to inactive browse window, and queries state / sends NewThread.
    let mut cli_client = UnixSocketHubClient::connect(&hub_sock).unwrap();
    cli_client
        .request(HubRequest::BindClientWindow {
            window_id: Some(browse_win_id.clone()),
            tmux_pane_id: None,
        })
        .unwrap();

    let state_resp = cli_client
        .request(HubRequest::WindowSidebarState { window_id: None })
        .unwrap();
    assert!(
        matches!(
            state_resp,
            HubResponse::WindowSidebarState {
                has_sidebar: true,
                ..
            }
        ),
        "one-shot CLI bound to inactive browse window must see browse's sidebar, got {state_resp:?}"
    );

    cli_client
        .request(HubRequest::SidebarAction(SidebarAction::NewThread {
            env_id: "local".into(),
            project_id: "proj".into(),
            show_startup_art: false,
        }))
        .unwrap();
    let ev = browse_client
        .poll_event(Duration::from_millis(500))
        .unwrap();
    assert!(
        matches!(
            ev,
            Some(HubEvent::SwitchPaneTarget {
                thread_id: None,
                project_id: Some(ref p),
                ..
            }) if p == "proj"
        ),
        "expected NewThread routed to inactive browse window, got {ev:?}"
    );

    server.shutdown();
    let _ = srv_handle.join();
}

/// Finding 3: Slash commands must clear eagerly staged ghost drafts for parent and side,
/// both before and after debounce, while preserving genuine drafts on other targets.
#[test]
fn slash_commands_clear_ghost_drafts_parent_and_side_before_and_after_debounce() {
    let path = temp_state_path("neon-ghost-drafts");
    let _guard = StateFileGuard(path.clone());
    let env_state = make_fixture("/tmp/proj");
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

    // 1. Parent /status AFTER debounce.
    for ch in "/status".chars() {
        pane.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client)
            .unwrap();
    }
    thread::sleep(Duration::from_millis(280));
    // Trigger debounced flush via a harmless render or tick / direct state save.
    pane.flush_workspace_state().unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "p1")),
        "/status"
    );
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "p1")),
        "",
        "parent /status must clear ghost draft on disk after debounce"
    );

    // 2. Parent /new BEFORE debounce (immediate Enter).
    for ch in "/new".chars() {
        pane.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "p1")),
        "",
        "parent /new must clear ghost draft before debounce"
    );

    // Return to p1 and open side chat s1 with a genuine draft, then run /status in side after debounce.
    pane.switch_thread(
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &mut client,
    )
    .unwrap();
    pane.toggle_side_chat(&mut client).unwrap();
    pane.select_side_chat(Some("s1".into()), &mut client)
        .unwrap();
    pane.handle_paste("genuine side");
    pane.flush_workspace_state().unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "s1")),
        "genuine side"
    );

    // Clear genuine side draft and run /status AFTER debounce.
    pane.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    for ch in "/status".chars() {
        pane.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client)
            .unwrap();
    }
    pane.flush_workspace_state().unwrap();
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "s1")),
        "",
        "side /status must clear ghost draft on disk after debounce"
    );

    // Side /new BEFORE debounce.
    for ch in "/new".chars() {
        pane.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client)
            .unwrap();
    }
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "s1")),
        "",
        "side /new must clear ghost draft before debounce"
    );

    // Verify genuine draft on p2 survives slash commands on p1 and restart.
    pane.switch_thread(
        "local".into(),
        Some("p2".into()),
        Some("proj".into()),
        &mut client,
    )
    .unwrap();
    pane.handle_paste("keep genuine draft");
    pane.flush_workspace_state().unwrap();
    let restarted = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    assert_eq!(restarted.composer.text(), "");
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_thread_key("local", "p2")),
        "keep genuine draft"
    );
}

/// Finding 4a: Switching from open Side chat to a parent with closed/new Side unsubscribes
/// the previous upstream side chat and sends SubscribeSideChat(None).
#[test]
fn switching_parent_with_closed_side_unsubscribes_upstream_side() {
    let path = temp_state_path("neon-side-unsub");
    let _guard = StateFileGuard(path.clone());
    let env_state = make_fixture("/tmp/proj");
    let mut state = WorkspaceState::for_path(&path);
    state.thread_prefs.insert(
        WorkspaceState::thread_key("local", "p1"),
        ThreadViewPrefs {
            side_open: true,
            side_width: 48,
            selected_side_chat_id: Some("s1".into()),
            side_new_mode: false,
            scroll_from_bottom: 0,
            side_scroll_by_id: BTreeMap::new(),
        },
    );
    state.thread_prefs.insert(
        WorkspaceState::thread_key("local", "p2"),
        ThreadViewPrefs {
            side_open: false,
            side_width: 48,
            selected_side_chat_id: None,
            side_new_mode: false,
            scroll_from_bottom: 0,
            side_scroll_by_id: BTreeMap::new(),
        },
    );
    WorkspaceState::update_file(&path, |s| s.thread_prefs = state.thread_prefs.clone()).unwrap();

    let mut rec = RecordingClient {
        requests: vec![],
        responses: Default::default(),
        fallback: Box::new(StandaloneHubClient::new(Box::new(FixtureEnv {
            id: "local".into(),
            state: Arc::clone(&env_state),
        }))),
    };
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.sync_initial(&mut rec).unwrap();
    assert!(pane.side_chat.open);
    assert_eq!(pane.side_chat.selected_id.as_deref(), Some("s1"));

    // Refresh same parent: active side s1 must be preserved (NOT unsubscribed).
    env_state.lock().unwrap().unsubscribed.clear();
    pane.refresh(&mut rec).unwrap();
    assert!(
        !env_state
            .lock()
            .unwrap()
            .unsubscribed
            .contains(&"s1".to_owned()),
        "refresh on same parent must preserve active side subscription"
    );

    // Switch to p2 (closed side): must send SubscribeSideChat(None) and unsubscribe s1 upstream.
    rec.requests.clear();
    env_state.lock().unwrap().unsubscribed.clear();
    pane.switch_thread(
        "local".into(),
        Some("p2".into()),
        Some("proj".into()),
        &mut rec,
    )
    .unwrap();
    assert!(
        rec.requests.iter().any(|r| matches!(
            r,
            HubRequest::SubscribeSideChat {
                thread_id: None,
                ..
            }
        )),
        "expected SubscribeSideChat(None) when switching to parent with closed side"
    );
    assert!(
        env_state
            .lock()
            .unwrap()
            .unsubscribed
            .contains(&"s1".to_owned()),
        "expected upstream unsubscribe for previous side s1, got {:?}",
        env_state.lock().unwrap().unsubscribed
    );
}

/// Finding 4b: StandaloneHubClient directly releases previous side chat when SubscribeThread changes parent.
#[test]
fn standalone_subscribe_thread_change_releases_previous_side_upstream() {
    let env_state = make_fixture("/tmp/proj");
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    }));
    client
        .request(HubRequest::SubscribeThread {
            pane_id: "p".into(),
            env_id: "local".into(),
            thread_id: Some("p1".into()),
            project_id: Some("proj".into()),
        })
        .unwrap();
    client
        .request(HubRequest::SubscribeSideChat {
            pane_id: "p".into(),
            env_id: "local".into(),
            thread_id: Some("s1".into()),
        })
        .unwrap();
    env_state.lock().unwrap().unsubscribed.clear();

    client
        .request(HubRequest::SubscribeThread {
            pane_id: "p".into(),
            env_id: "local".into(),
            thread_id: Some("p2".into()),
            project_id: Some("proj".into()),
        })
        .unwrap();
    let unsub = env_state.lock().unwrap().unsubscribed.clone();
    assert!(
        unsub.contains(&"s1".to_owned()) && unsub.contains(&"p1".to_owned()),
        "expected both previous side s1 and parent p1 unsubscribed, got {unsub:?}"
    );
}

/// Finding 4c: UnixSocketHubClient clears last_side_subscription when parent changes,
/// preserves it on same-parent refresh, and propagates side replay errors on reconnect.
#[test]
fn hub_client_clears_side_on_parent_change_and_propagates_side_replay_error() {
    let (_name, sock) = unique_sock("reconn-side");
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _guard = Guard(sock.clone());
    let listener = UnixListener::bind(&sock).unwrap();
    let replayed: Arc<Mutex<Vec<HubRequest>>> = Arc::new(Mutex::new(vec![]));
    let replayed_srv = Arc::clone(&replayed);

    // Case 1: changed parent must NOT replay old side s1.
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
                        replayed_srv.lock().unwrap().push(request.clone());
                    }
                    let response = match request {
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
                if conn_idx == 0 && count >= 3 {
                    break;
                }
                if conn_idx == 1 && count >= 2 {
                    break;
                }
            }
        }
    });

    let mut client = UnixSocketHubClient::connect(&sock).unwrap();
    client
        .request(HubRequest::SubscribeThread {
            pane_id: "p".into(),
            env_id: "local".into(),
            thread_id: Some("p1".into()),
            project_id: None,
        })
        .unwrap();
    client
        .request(HubRequest::SubscribeSideChat {
            pane_id: "p".into(),
            env_id: "local".into(),
            thread_id: Some("s1".into()),
        })
        .unwrap();
    // Switch parent to p2 (without calling SubscribeSideChat(None) explicitly).
    client
        .request(HubRequest::SubscribeThread {
            pane_id: "p".into(),
            env_id: "local".into(),
            thread_id: Some("p2".into()),
            project_id: None,
        })
        .unwrap();
    assert!(client.poll_event(Duration::from_millis(500)).is_err());
    assert!(matches!(
        client.request(HubRequest::Ping),
        Ok(HubResponse::Pong)
    ));
    let _ = srv.join();
    let seen = replayed.lock().unwrap().clone();
    assert!(
        !seen.iter().any(|r| matches!(
            r,
            HubRequest::SubscribeSideChat {
                thread_id: Some(_),
                ..
            }
        )),
        "stale side subscription must NOT replay after parent change, got {seen:?}"
    );

    // Case 2: reconnect replay error on side chat MUST propagate as Err.
    let listener2 = UnixListener::bind(&sock).ok();
    let _ = std::fs::remove_file(&sock);
    drop(listener2);
    let listener2 = UnixListener::bind(&sock).unwrap();
    let srv2 = thread::spawn(move || {
        for conn_idx in 0..2 {
            let (stream, _) = listener2.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut line = String::new();
            let mut count = 0usize;
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(HubWireMessage::Request { id, request }) = serde_json::from_str(&line) {
                    count += 1;
                    let response = match (&request, conn_idx) {
                        (HubRequest::SubscribeSideChat { .. }, 1) => {
                            HubResponse::Error("side chat deleted".into())
                        }
                        (HubRequest::SubscribeThread { .. }, _)
                        | (HubRequest::SubscribeSideChat { .. }, _) => HubResponse::Thread(None),
                        (HubRequest::Ping, _) => HubResponse::Pong,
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
                if conn_idx == 0 && count >= 2 {
                    break;
                }
                if conn_idx == 1 && count >= 2 {
                    break;
                }
            }
        }
    });
    let mut client2 = UnixSocketHubClient::connect(&sock).unwrap();
    client2
        .request(HubRequest::SubscribeThread {
            pane_id: "p".into(),
            env_id: "local".into(),
            thread_id: Some("p1".into()),
            project_id: None,
        })
        .unwrap();
    client2
        .request(HubRequest::SubscribeSideChat {
            pane_id: "p".into(),
            env_id: "local".into(),
            thread_id: Some("s1".into()),
        })
        .unwrap();
    assert!(client2.poll_event(Duration::from_millis(500)).is_err());
    let err = client2.request(HubRequest::Ping);
    let _ = srv2.join();
    assert!(
        matches!(err, Err(ref msg) if msg.contains("side chat")),
        "expected side chat replay error to propagate on reconnect, got {err:?}"
    );
}

/// Finding 5: Archiving/deleting a pending failed-fork target (even while +New is selected)
/// clears the pending target without losing the draft; transient snapshot gaps do not clear it.
#[test]
fn archive_unselected_pending_side_fork_clears_target_and_keeps_draft() {
    let path = temp_state_path("neon-pending-archive");
    let _guard = StateFileGuard(path.clone());
    let env_state = make_fixture("/tmp/proj");
    env_state.lock().unwrap().fail_next_side_fork_with = Some("fork-1".into());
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
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_pending_side_chat_target("local", "p1"),
        Some("fork-1")
    );
    assert!(pane.side_chat.new_mode);
    assert!(pane.side_chat.selected_id.is_none());

    // Confirm archive via ArchiveDelete modal while +New is still selected (NOT fork-1).
    pane.modal = Some(Modal::ArchiveDelete(ArchiveDeleteModal::new(
        "local".into(),
        "fork-1".into(),
        "Fork 1".into(),
        vec![],
    )));
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();

    assert_eq!(
        pane.side_chat
            .pending_target_by_parent
            .get(&("local".into(), "p1".into())),
        None,
        "in-memory pending target must clear when fork-1 is archived even while +New is selected"
    );
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_pending_side_chat_target("local", "p1"),
        None,
        "persisted pending target must clear when fork-1 is archived"
    );
    assert_eq!(pane.side_chat.composer.text(), "retry draft");
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&WorkspaceState::draft_new_side_key("local", "p1")),
        "retry draft"
    );
}

/// Finding 5b: Authoritative missing-target retry error clears pending target without losing
/// draft so next Enter forks fresh, while transient snapshot gaps and Unconfirmed errors do NOT.
#[test]
fn authoritative_missing_side_target_clears_wedge_but_transient_errors_keep_target() {
    use penguins::env::{EnvironmentError, is_missing_thread_error};
    assert!(is_missing_thread_error(&EnvironmentError::Rejected(
        "Thread fork-1 not found".into()
    )));
    assert!(is_missing_thread_error(&EnvironmentError::Rejected(
        "Cannot dispatch to archived thread".into()
    )));
    assert!(!is_missing_thread_error(&EnvironmentError::Rejected(
        "Model not found".into()
    )));
    assert!(!is_missing_thread_error(&EnvironmentError::Unconfirmed(
        "thread not found?".into()
    )));
    assert!(!is_missing_thread_error(&EnvironmentError::Transport(
        "thread deleted connection reset".into()
    )));

    let path = temp_state_path("neon-missing-target");
    let _guard = StateFileGuard(path.clone());
    let env_state = make_fixture("/tmp/proj");
    env_state.lock().unwrap().fail_next_side_fork_with = Some("fork-1".into());
    let mut rec = RecordingClient {
        requests: vec![],
        responses: Default::default(),
        fallback: Box::new(StandaloneHubClient::new(Box::new(FixtureEnv {
            id: "local".into(),
            state: Arc::clone(&env_state),
        }))),
    };
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.sync_initial(&mut rec).unwrap();
    pane.open_new_side_chat(&mut rec).unwrap();
    pane.handle_paste("keep me");
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut rec)
        .unwrap();
    assert_eq!(
        pane.side_chat
            .pending_target_by_parent
            .get(&("local".into(), "p1".into()))
            .map(String::as_str),
        Some("fork-1")
    );

    // Transient snapshot gap omitting fork-1 must NOT clear the pending target!
    let mut gap_snap = pane.sidebar_snapshot.clone();
    for p in &mut gap_snap.projects {
        for t in &mut p.threads {
            t.children.clear();
        }
    }
    pane.apply_hub_event(HubEvent::SidebarUpdated(gap_snap), &mut rec)
        .unwrap();
    assert_eq!(
        pane.side_chat
            .pending_target_by_parent
            .get(&("local".into(), "p1".into()))
            .map(String::as_str),
        Some("fork-1"),
        "transient snapshot gap must NOT clear pending target"
    );

    // Authoritative missing-target response on retry clears pending target & retains draft.
    rec.responses
        .push_back(Ok(HubResponse::SideChatTargetMissing {
            env_id: "local".into(),
            target_thread_id: "fork-1".into(),
            reason: "Thread fork-1 not found".into(),
        }));
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut rec)
        .unwrap();
    assert_eq!(
        pane.side_chat
            .pending_target_by_parent
            .get(&("local".into(), "p1".into())),
        None
    );
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_pending_side_chat_target("local", "p1"),
        None
    );
    assert_eq!(pane.side_chat.composer.text(), "keep me");

    // Next Enter forks fresh with target_thread_id: None!
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut rec)
        .unwrap();
    let calls = env_state.lock().unwrap().fork_calls.clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].target_thread_id, None);
}

/// Finding 6: Mouse checkout pill clears stale new-worktree branch like keyboard,
/// and /project picker uses GetSidebarSnapshot to preserve multi-env cache.
#[test]
fn mouse_checkout_pill_clears_stale_branch_and_project_picker_preserves_multi_env() {
    let path = temp_state_path("neon-ui");
    let _guard = StateFileGuard(path.clone());
    let env_state = make_fixture("/tmp/proj");
    let mut rec = RecordingClient {
        requests: vec![],
        responses: Default::default(),
        fallback: Box::new(StandaloneHubClient::new(Box::new(FixtureEnv {
            id: "local".into(),
            state: Arc::clone(&env_state),
        }))),
    };
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        None,
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.sync_initial(&mut rec).unwrap();
    pane.composer.new_options.workspace = WorkspaceTarget::NewWorktree {
        base_ref: "feat/stale".into(),
        branch_name: Some("wt-stale".into()),
    };
    pane.composer.new_options.branch = Some("feat/stale".into());

    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let buf = term.backend().buffer().clone();
    let mut click_pos = None;
    for y in 0..buf.area.height {
        let row_str: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        if let Some(col) = row_str.find("checkout") {
            let x = row_str[..col].chars().count() as u16;
            click_pos = Some((x, y));
            break;
        }
    }
    let (click_x, click_y) = click_pos.expect("checkout pill must be rendered");
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: click_x,
            row: click_y,
            modifiers: KeyModifiers::NONE,
        },
        &mut rec,
    )
    .unwrap();
    assert_eq!(
        pane.composer.new_options.workspace,
        WorkspaceTarget::CurrentCheckout
    );
    assert_eq!(
        pane.composer.new_options.branch, None,
        "mouse checkout pill must clear stale new-worktree branch like keyboard"
    );

    // /project picker must use GetSidebarSnapshot rather than single-env ListProjects.
    let remote_proj = SidebarProjectNode {
        env_id: "remote".into(),
        id: "rproj".into(),
        title: "Remote".into(),
        workspace_root: "/srv/remote".into(),
        threads: vec![],
    };
    let local_proj = SidebarProjectNode {
        env_id: "local".into(),
        id: "proj".into(),
        title: "Proj".into(),
        workspace_root: "/tmp/proj".into(),
        threads: vec![],
    };
    pane.projects = vec![local_proj.clone(), remote_proj.clone()];
    pane.sidebar_snapshot.projects = vec![local_proj.clone(), remote_proj.clone()];
    rec.requests.clear();
    rec.responses
        .push_back(Ok(HubResponse::Sidebar(SidebarSnapshot {
            projects: vec![local_proj, remote_proj],
            ..SidebarSnapshot::default()
        })));
    pane.handle_paste("/project");
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut rec)
        .unwrap();
    assert!(
        !rec.requests
            .iter()
            .any(|r| matches!(r, HubRequest::ListProjects { .. })),
        "/project picker must NOT wipe multi-env cache with single-env ListProjects, got {:?}",
        rec.requests
    );
    assert!(
        rec.requests
            .iter()
            .any(|r| matches!(r, HubRequest::GetSidebarSnapshot)),
        "/project picker must call GetSidebarSnapshot"
    );
    assert!(
        pane.projects.iter().any(|p| p.env_id == "remote"),
        "multi-env remote project must be preserved"
    );
}
