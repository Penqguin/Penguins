use penguins::config::Config;
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, ShellSnapshot, ThreadShellRecord,
};
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::{
    AttentionState, BranchInfo, CreateThreadSpec, EnvironmentKind, EnvironmentSummary, HubClient,
    HubEvent, HubRequest, HubResponse, InteractionMode, ModelCatalogEntry, RequestResponse,
    RuntimeMode, SidebarAction, ThreadAttention, ThreadLineage, ThreadMeta, ThreadSnapshotData,
    TranscriptMessage,
};
use penguins::requests::{Request, RequestSnapshot};
use penguins::skills::Skill;
use penguins::state::WorkspaceState;
use penguins::theme::Theme;
use penguins::tmux::{TmuxOutput, TmuxRunner};
use penguins::tui::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn make_meta(env_id: &str, thread_id: &str, project_id: &str, title: &str) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        project_id: project_id.into(),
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
        updated_at: Some("2026-12-20T00:00:00.000Z".into()),
    }
}

struct StubEnv {
    threads: HashMap<String, ThreadSnapshotData>,
}

impl StubEnv {
    fn new(threads: Vec<ThreadSnapshotData>) -> Self {
        Self {
            threads: threads
                .into_iter()
                .map(|t| (t.meta.thread_id.clone(), t))
                .collect(),
        }
    }
}

impl Environment for StubEnv {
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
                title: "Penguins".into(),
                workspace_root: "/tmp/penguins".into(),
                archived: false,
            }],
            threads: self
                .threads
                .values()
                .map(|t| ThreadShellRecord {
                    meta: t.meta.clone(),
                    pending_request_ids: Vec::new(),
                    queued_count: 0,
                    last_run_failed: false,
                })
                .collect(),
            workflows: Vec::new(),
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        self.threads
            .get(thread_id)
            .cloned()
            .ok_or_else(|| EnvironmentError::Rejected(format!("missing thread {thread_id}")))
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
        Err(EnvironmentError::Unsupported("stub".into()))
    }
    fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        Err(EnvironmentError::Unsupported("stub".into()))
    }
    fn send_message(
        &mut self,
        _thread_id: &str,
        _text: &str,
    ) -> Result<penguins::env::SendResult, EnvironmentError> {
        Err(EnvironmentError::Unsupported("stub".into()))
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

#[derive(Clone, Default)]
struct LiveTmuxState {
    /// Live panes in `@1`: (pane_id, role, logical_id, active, last)
    panes: Vec<(String, String, String, bool, bool)>,
    last_chat_pane: String,
    select_calls: Vec<String>,
}

#[derive(Clone)]
struct DynamicTmux {
    state: Arc<Mutex<LiveTmuxState>>,
}

impl TmuxRunner for DynamicTmux {
    fn run(&self, args: &[&str]) -> Result<TmuxOutput, String> {
        let mut st = self.state.lock().unwrap();
        let stdout = match args {
            ["display-message", "-p", "-t", target, "#{window_id}"] => {
                if *target == "@1" || *target == "=test:" || st.panes.iter().any(|p| p.0 == *target)
                {
                    "@1\n".into()
                } else {
                    String::new()
                }
            }
            [
                "display-message",
                "-p",
                "-t",
                _,
                "#{@penguins_last_chat_pane_id}",
            ] => {
                format!("{}\n", st.last_chat_pane)
            }
            [
                "set-option",
                "-w",
                "-t",
                _,
                "@penguins_last_chat_pane_id",
                pane_id,
            ] => {
                st.last_chat_pane = (*pane_id).to_owned();
                String::new()
            }
            ["list-panes", "-t", _, "-F", _] => st
                .panes
                .iter()
                .map(|(id, role, logical, active, last)| {
                    format!(
                        "{id}\t{role}\t{logical}\t80\t{}\t{}\n",
                        u8::from(*active),
                        u8::from(*last)
                    )
                })
                .collect(),
            ["split-window", ..] => {
                st.panes.push((
                    "%5".into(),
                    "thread".into(),
                    "recovered".into(),
                    true,
                    false,
                ));
                "%5".into()
            }
            ["select-pane", "-t", pane_id] => {
                st.select_calls.push((*pane_id).to_owned());
                String::new()
            }
            _ => String::new(),
        };
        Ok(TmuxOutput {
            success: true,
            stdout,
            stderr: String::new(),
        })
    }

    fn run_interactive(&self, _args: &[&str]) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn vanished_remembered_pane_routes_to_surviving_chat_never_shell_or_sidebar() {
    let dir = std::env::temp_dir().join(format!(
        "penguins-adr0011-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("hub.sock");

    let t1 = ThreadSnapshotData {
        meta: make_meta("local", "t1", "p1", "Chat One"),
        project_root: "/tmp/penguins".into(),
        messages: Vec::new(),
        activity: Vec::new(),
        pending_requests: Vec::new(),
        queued_messages: Vec::new(),
        context_usage: None,
        attention: ThreadAttention::default(),
    };
    let t2 = ThreadSnapshotData {
        meta: make_meta("local", "t2", "p1", "Chat Two"),
        ..t1.clone()
    };
    let t3 = ThreadSnapshotData {
        meta: make_meta("local", "t3", "p1", "Target Chat"),
        ..t1.clone()
    };

    let tmux_state = Arc::new(Mutex::new(LiveTmuxState {
        panes: vec![
            ("%1".into(), "sidebar".into(), "sidebar".into(), true, false),
            ("%2".into(), "thread".into(), "chat-1".into(), false, true),
            ("%3".into(), "thread".into(), "chat-2".into(), false, false),
            ("%4".into(), "".into(), "".into(), false, false), // manual shell split
        ],
        last_chat_pane: "%2".into(),
        select_calls: Vec::new(),
    }));
    let runner = DynamicTmux {
        state: tmux_state.clone(),
    };

    let server = Arc::new(
        HubServer::new(
            socket.clone(),
            vec![Box::new(StubEnv::new(vec![t1, t2, t3]))],
        )
        .with_tmux("test", Box::new(runner))
        .with_state_path(None),
    );
    let server_bg = server.clone();
    let handle = thread::spawn(move || server_bg.run());
    thread::sleep(Duration::from_millis(80));

    let mut sidebar = UnixSocketHubClient::connect(&socket).unwrap();
    assert!(matches!(
        sidebar.request(HubRequest::SubscribeSidebar).unwrap(),
        HubResponse::Sidebar(_)
    ));
    sidebar
        .request(HubRequest::BindClientWindow {
            window_id: Some("@1".into()),
            tmux_pane_id: Some("%1".into()),
        })
        .unwrap();

    let mut chat1 = UnixSocketHubClient::connect(&socket).unwrap();
    chat1
        .request(HubRequest::SubscribeThread {
            pane_id: "chat-1".into(),
            env_id: "local".into(),
            thread_id: Some("t1".into()),
            project_id: Some("p1".into()),
        })
        .unwrap();

    let mut chat2 = UnixSocketHubClient::connect(&socket).unwrap();
    chat2
        .request(HubRequest::SubscribeThread {
            pane_id: "chat-2".into(),
            env_id: "local".into(),
            thread_id: Some("t2".into()),
            project_id: Some("p1".into()),
        })
        .unwrap();

    // Simulate `%2` (remembered chat-1) vanishing from tmux between selection and dispatch,
    // while chat-1's Hub socket has not yet closed (stale subscriber).
    {
        let mut st = tmux_state.lock().unwrap();
        st.panes.retain(|p| p.0 != "%2");
        // Keep last_chat_pane pointing at the vanished %2!
        st.last_chat_pane = "%2".into();
    }

    let _ = sidebar
        .request(HubRequest::SidebarAction(SidebarAction::Open {
            env_id: "local".into(),
            thread_id: "t3".into(),
        }))
        .unwrap();

    // Surviving chat-2 must receive the switch event; vanished chat-1 and shell `%4` must not.
    let ev2 = chat2.poll_event(Duration::from_millis(400)).unwrap();
    assert!(matches!(
        ev2,
        Some(HubEvent::SwitchPaneTarget {
            thread_id: Some(ref tid),
            ..
        }) if tid == "t3"
    ));
    let ev1 = chat1.poll_event(Duration::from_millis(80)).unwrap();
    assert!(
        !matches!(ev1, Some(HubEvent::SwitchPaneTarget { .. })),
        "vanished chat-1 must not receive navigation event, got {ev1:?}"
    );
    let selected = tmux_state.lock().unwrap().select_calls.clone();
    assert!(!selected.contains(&"%4".into()));
    assert!(!selected.contains(&"%1".into()));

    tmux_state.lock().unwrap().panes.retain(|p| p.1 != "thread");
    let response = sidebar
        .request(HubRequest::SidebarAction(SidebarAction::Open {
            env_id: "local".into(),
            thread_id: "t3".into(),
        }))
        .unwrap();
    assert!(matches!(response, HubResponse::Ok), "{response:?}");
    assert_eq!(
        tmux_state
            .lock()
            .unwrap()
            .panes
            .iter()
            .map(|p| p.0.clone())
            .collect::<Vec<_>>(),
        ["%1", "%4", "%5"]
    );
    let _ = sidebar.request(HubRequest::Shutdown);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pending_request_replaces_working_animation_and_no_color_renders_cleanly() {
    struct DummyClient;
    impl HubClient for DummyClient {
        fn request(&mut self, _req: HubRequest) -> Result<HubResponse, String> {
            Ok(HubResponse::Ok)
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }

    let mut meta = make_meta("local", "t1", "p1", "Working Thread");
    meta.active_run_id = Some("run-1".into());
    let snap = ThreadSnapshotData {
        meta,
        project_root: "/tmp/proj".into(),
        messages: vec![TranscriptMessage {
            id: "m1".into(),
            role: "user".into(),
            text: "hi".into(),
            run_id: Some("run-1".into()),
            streaming: false,
        }],
        activity: Vec::new(),
        pending_requests: vec![Request::ApprovalRequest {
            id: "req-1".into(),
            kind: "command".into(),
            prompt: Some("ls".into()),
            reason: None,
            options: None,
        }],
        queued_messages: Vec::new(),
        context_usage: None,
        // Intentionally stale Working attention state while a Pending request exists.
        attention: ThreadAttention {
            state: AttentionState::Working,
            ..ThreadAttention::default()
        },
    };

    let cfg = Config::default();
    let mut pane = ThreadPane::new(
        "p1".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &cfg,
    );
    pane.theme = Theme { color: false };
    pane.apply_snapshot(snap);

    for (w, h) in [(100u16, 28u16), (52u16, 20u16)] {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|frame| pane.render(frame, frame.area())).unwrap();
        let text = buffer_text(&term);
        assert!(
            text.contains("[BLOCKED]"),
            "Pending request must replace working indicator at {w}x{h}:\n{text}"
        );
        assert!(
            !text.contains("working]"),
            "working animation must not appear when pending request exists at {w}x{h}"
        );
    }

    // Resizing New chat across wide/narrow thresholds keeps snowboarder/compact layout and Draft intact.
    let mut new_pane = ThreadPane::new("p2".into(), "local".into(), None, Some("p1".into()), &cfg);
    new_pane.theme = Theme { color: false };
    new_pane
        .composer
        .composer
        .set_text("unsent draft survives resize");
    new_pane.state = WorkspaceState::in_memory();

    let mut term = Terminal::new(TestBackend::new(110, 30)).unwrap();
    term.draw(|frame| new_pane.render(frame, frame.area()))
        .unwrap();
    assert!(buffer_text(&term).contains("Welcome to Penguins"));

    term.backend_mut().resize(56, 22);
    term.draw(|frame| new_pane.render(frame, frame.area()))
        .unwrap();
    assert_eq!(new_pane.composer.text(), "unsent draft survives resize");

    term.backend_mut().resize(120, 32);
    term.draw(|frame| new_pane.render(frame, frame.area()))
        .unwrap();
    assert_eq!(new_pane.composer.text(), "unsent draft survives resize");
    assert!(buffer_text(&term).contains("Welcome to Penguins"));

    let _ = key(KeyCode::Char('a'), KeyModifiers::NONE);
    let _ = BTreeMap::<String, String>::new();
    let _ = PathBuf::new();
    let _ = DummyClient;
}

#[test]
fn rejected_switch_keeps_draft_and_binding() {
    struct Reject;
    impl HubClient for Reject {
        fn request(&mut self, _: HubRequest) -> Result<HubResponse, String> {
            Ok(HubResponse::Error("missing".into()))
        }
        fn poll_event(&mut self, _: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }
    let mut pane = ThreadPane::new(
        "chat".into(),
        "local".into(),
        Some("old".into()),
        None,
        &Config::default(),
    );
    pane.state = WorkspaceState::in_memory();
    pane.composer.composer.set_text("keep this");
    assert!(
        pane.switch_thread("local".into(), Some("missing".into()), None, &mut Reject)
            .is_err()
    );
    assert_eq!(pane.thread_id.as_deref(), Some("old"));
    assert_eq!(pane.composer.text(), "keep this");
}
