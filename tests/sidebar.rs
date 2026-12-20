use penguins::config::Config;
use penguins::protocol::{
    AttentionState, EnvironmentKind, EnvironmentSummary, HubClient, HubEvent, HubRequest,
    HubResponse, InteractionMode, RuntimeMode, SidebarAction, SidebarProjectNode, SidebarSnapshot,
    SidebarThreadNode, ThreadAttention, ThreadMeta, WorkflowSummary,
};
use penguins::tui::sidebar::{Sidebar, SidebarRow};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::collections::VecDeque;
use std::time::Duration;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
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

struct FakeHubClient {
    requests: Vec<HubRequest>,
    responses: VecDeque<HubResponse>,
    initial_snapshot: SidebarSnapshot,
}

impl FakeHubClient {
    fn new(initial_snapshot: SidebarSnapshot) -> Self {
        Self {
            requests: Vec::new(),
            responses: VecDeque::new(),
            initial_snapshot,
        }
    }
}

impl HubClient for FakeHubClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req.clone());
        if let Some(resp) = self.responses.pop_front() {
            return Ok(resp);
        }
        match req {
            HubRequest::SubscribeSidebar => Ok(HubResponse::Sidebar(self.initial_snapshot.clone())),
            HubRequest::CheckShellJobs { .. } => Ok(HubResponse::ShellJobs(Vec::new())),
            _ => Ok(HubResponse::Ok),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
}

fn make_meta(
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    title: &str,
    parent: Option<&str>,
) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        project_id: project_id.into(),
        title: title.into(),
        status: "idle".into(),
        active_run_id: None,
        parent_thread_id: parent.map(str::to_owned),
        lineage: Default::default(),
        worktree_path: None,
        branch: None,
        model: None,
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        settled: false,
        updated_at: None,
    }
}

fn sample_snapshot(multi_env: bool, with_workflows: bool) -> SidebarSnapshot {
    let mut environments = vec![EnvironmentSummary {
        id: "local".into(),
        label: "Local".into(),
        kind: EnvironmentKind::Local,
        connected: true,
        ssh_host: None,
    }];
    if multi_env {
        environments.push(EnvironmentSummary {
            id: "remote".into(),
            label: "Mac Mini".into(),
            kind: EnvironmentKind::Remote,
            connected: true,
            ssh_host: Some("mini.local".into()),
        });
    }

    let child = SidebarThreadNode {
        meta: make_meta("local", "p1", "t-child", "Subagent Fix", Some("t-parent")),
        attention: ThreadAttention {
            state: AttentionState::Blocked,
            ..Default::default()
        },
        children: Vec::new(),
    };
    let parent = SidebarThreadNode {
        meta: make_meta("local", "p1", "t-parent", "Root Task", None),
        attention: ThreadAttention {
            state: AttentionState::Working,
            queued_count: 2,
            bubbled_blocked: true,
            ..Default::default()
        },
        children: vec![child],
    };
    let deferred_thread = SidebarThreadNode {
        meta: make_meta("local", "p1", "t-def", "Deferred Auth", None),
        attention: ThreadAttention {
            state: AttentionState::DoneUnread,
            has_deferred: true,
            deferred_request_ids: vec!["r1".into()],
            ..Default::default()
        },
        children: Vec::new(),
    };
    let failed_thread = SidebarThreadNode {
        meta: make_meta("local", "p1", "t-fail", "Broken Build", None),
        attention: ThreadAttention {
            state: AttentionState::Failed,
            ..Default::default()
        },
        children: Vec::new(),
    };

    let workflows = if with_workflows {
        vec![WorkflowSummary {
            env_id: "local".into(),
            id: "wf-1".into(),
            title: "Release Pipeline".into(),
            status: "waiting".into(),
            attention: AttentionState::Blocked,
        }]
    } else {
        Vec::new()
    };

    SidebarSnapshot {
        environments,
        projects: vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "p1".into(),
            title: "Penguins".into(),
            workspace_root: "/dev/Penguins".into(),
            threads: vec![parent, deferred_thread, failed_thread],
        }],
        workflows,
        focused_thread_id: Some("t-parent".into()),
        open_window_thread_ids: vec!["t-parent".into()],
    }
}

#[test]
fn sidebar_hides_single_env_and_empty_workflows_and_shows_them_when_present() {
    let mut client = FakeHubClient::new(sample_snapshot(false, false));
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut client).unwrap();

    let mut terminal = Terminal::new(TestBackend::new(36, 18)).unwrap();
    terminal.draw(|f| sidebar.render(f, f.area())).unwrap();
    let screen = buffer_text(&terminal);
    assert!(!screen.contains("Local"), "{screen}");
    assert!(!screen.contains("Workflows"), "{screen}");
    assert!(screen.contains("Root Task"), "{screen}");
    // Collapsed parent shows bubbled blocked badge ▲ and +2 queue badge and window marker ⧉.
    assert!(screen.contains("▲"), "{screen}");
    assert!(screen.contains("+2"), "{screen}");
    assert!(screen.contains("⧉"), "{screen}");
    assert!(screen.contains("(def)"), "{screen}");

    // Multi-env and workflows appear when present.
    sidebar.apply_snapshot(sample_snapshot(true, true));
    terminal.draw(|f| sidebar.render(f, f.area())).unwrap();
    let multi_screen = buffer_text(&terminal);
    assert!(multi_screen.contains("● Local"), "{multi_screen}");
    assert!(multi_screen.contains("Mac Mini [ssh]"), "{multi_screen}");
    assert!(multi_screen.contains("Workflows"), "{multi_screen}");
    assert!(multi_screen.contains("Release Pipeline"), "{multi_screen}");
}

#[test]
fn sidebar_keys_dispatch_actions_and_next_blocked_expands_ancestors() {
    let mut client = FakeHubClient::new(sample_snapshot(false, false));
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut client).unwrap();

    // Navigate with j past Running section header and Penguins project header without dispatching Open/Peek.
    sidebar
        .handle_key(key(KeyCode::Char('j')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('j')), &mut client)
        .unwrap();
    assert_eq!(
        sidebar.selected_row().unwrap().thread_id(),
        Some("t-parent")
    );
    assert_eq!(client.requests.len(), 1); // only SubscribeSidebar

    // Space -> Peek; Enter -> Open; v/s -> Split; w -> OpenWindow; n -> NewThread; t -> OpenShell.
    sidebar
        .handle_key(key(KeyCode::Char(' ')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('v')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('s')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('w')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('n')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('t')), &mut client)
        .unwrap();

    let actions: Vec<&SidebarAction> = client
        .requests
        .iter()
        .filter_map(|r| match r {
            HubRequest::SidebarAction(a) => Some(a),
            _ => None,
        })
        .collect();
    assert!(matches!(actions[0], SidebarAction::Peek { thread_id, .. } if thread_id == "t-parent"));
    assert!(matches!(actions[1], SidebarAction::Open { thread_id, .. } if thread_id == "t-parent"));
    assert!(matches!(
        actions[2],
        SidebarAction::Split { vertical: true, .. }
    ));
    assert!(matches!(
        actions[3],
        SidebarAction::Split {
            vertical: false,
            ..
        }
    ));
    assert!(matches!(actions[4], SidebarAction::OpenWindow { .. }));
    assert!(
        matches!(actions[5], SidebarAction::NewThread { project_id, .. } if project_id == "p1")
    );
    assert!(matches!(actions[6], SidebarAction::OpenShell { .. }));

    // `b` jumps to next blocked and auto-expands expand_ancestors!
    assert!(
        !sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("t-child"))
    );
    client.responses.push_back(HubResponse::NextBlockedResult {
        env_id: "local".into(),
        thread_id: "t-child".into(),
        expand_ancestors: vec!["t-parent".into()],
    });
    sidebar
        .handle_key(key(KeyCode::Char('b')), &mut client)
        .unwrap();
    assert!(
        sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("t-child"))
    );
    assert_eq!(sidebar.selected_row().unwrap().thread_id(), Some("t-child"));

    // `h` collapses parent back.
    sidebar
        .handle_key(key(KeyCode::Char('h')), &mut client)
        .unwrap();
    assert!(
        !sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("t-child"))
    );
    assert_eq!(
        sidebar.selected_row().unwrap().thread_id(),
        Some("t-parent")
    );
}

#[test]
fn sidebar_filter_rename_archive_and_mouse_interactions() {
    let mut client = FakeHubClient::new(sample_snapshot(false, false));
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut client).unwrap();

    // Live fuzzy filter `/` matches nested child even when parent collapsed.
    sidebar
        .handle_key(key(KeyCode::Char('/')), &mut client)
        .unwrap();
    for ch in "subfix".chars() {
        sidebar
            .handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    assert!(
        sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("t-child"))
    );
    sidebar.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(
        !sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("t-child"))
    );

    // Select t-parent and rename via `r`.
    sidebar.select_thread("t-parent");
    sidebar
        .handle_key(key(KeyCode::Char('r')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('!')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::SidebarAction(SidebarAction::RenameThread { thread_id, title, .. })
        if thread_id == "t-parent" && title == "Root Task!"
    )));

    // Archive/delete via `x`: checks shell jobs first and keeps clean worktree unchecked by default.
    client
        .responses
        .push_back(HubResponse::ShellJobs(vec!["npm run dev".into()]));
    sidebar
        .handle_key(key(KeyCode::Char('x')), &mut client)
        .unwrap();
    let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
    terminal.draw(|f| sidebar.render(f, f.area())).unwrap();
    let modal_screen = buffer_text(&terminal);
    assert!(modal_screen.contains("npm run dev"), "{modal_screen}");
    assert!(
        modal_screen.contains("[ ] Remove clean git worktree"),
        "{modal_screen}"
    );
    // Toggle to Delete (`d`), keep worktree unchecked, confirm (`Enter`).
    sidebar
        .handle_key(key(KeyCode::Char('d')), &mut client)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::SidebarAction(SidebarAction::DeleteThread {
            thread_id,
            remove_clean_worktree: false,
            ..
        }) if thread_id == "t-parent"
    )));

    // Double-click on thread row dispatches Open.
    terminal.draw(|f| sidebar.render(f, f.area())).unwrap();
    let target_row = sidebar
        .rows
        .iter()
        .position(|r| matches!(r, SidebarRow::Thread { meta, .. } if meta.thread_id == "t-def"))
        .unwrap();
    let target_y = sidebar.row_screen_y(target_row).unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 8,
        row: target_y,
        modifiers: KeyModifiers::NONE,
    };
    sidebar.handle_mouse(click, &mut client).unwrap();
    sidebar.handle_mouse(click, &mut client).unwrap();
    assert!(client.requests.iter().any(|r| matches!(
        r,
        HubRequest::SidebarAction(SidebarAction::Open { thread_id, .. })
        if thread_id == "t-def"
    )));
}

#[test]
fn sidebar_archive_blocks_when_shell_job_check_errors() {
    let mut client = FakeHubClient::new(sample_snapshot(false, false));
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut client).unwrap();

    // Select a thread row (`t-parent`) and inject a Hub error for CheckShellJobs.
    while sidebar.selected_row().and_then(|r| r.thread_id()) != Some("t-parent") {
        sidebar
            .handle_key(key(KeyCode::Char('j')), &mut client)
            .unwrap();
    }
    client
        .responses
        .push_back(HubResponse::Error("tmux inspection failed".into()));
    sidebar
        .handle_key(key(KeyCode::Char('x')), &mut client)
        .unwrap();

    assert!(sidebar.modal.is_none());
    let toast = sidebar.toast().unwrap_or_default();
    assert!(
        toast.contains("tmux inspection failed"),
        "expected error toast, got: {toast}"
    );
}

#[test]
fn double_click_requires_the_same_chat_after_a_live_reorder() {
    for overlay in [false, true] {
        let mut snapshot = sample_snapshot(false, false);
        let mut client = FakeHubClient::new(snapshot.clone());
        let mut sidebar = Sidebar::new(&Config::default());
        sidebar.apply_snapshot(snapshot.clone());
        let mut terminal = Terminal::new(TestBackend::new(40, 18)).unwrap();
        terminal.draw(|f| sidebar.render(f, f.area())).unwrap();
        let index = sidebar
            .rows
            .iter()
            .position(|r| r.thread_id() == Some("t-fail"))
            .unwrap();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: sidebar.row_screen_y(index).unwrap(),
            modifiers: KeyModifiers::NONE,
        };
        let mut opens = |sidebar: &mut Sidebar| {
            if overlay {
                sidebar
                    .handle_overlay_mouse(click, &mut client)
                    .unwrap()
                    .is_some()
            } else {
                let before = client.requests.len();
                sidebar.handle_mouse(click, &mut client).unwrap();
                client.requests.len() > before
            }
        };
        assert!(!opens(&mut sidebar));
        snapshot.projects[0].threads[1].attention.state = AttentionState::Blocked;
        sidebar.apply_snapshot(snapshot);
        assert_eq!(sidebar.rows[index].thread_id(), Some("t-def"));
        assert!(
            !opens(&mut sidebar),
            "a different chat moved under the cursor"
        );
        assert!(
            opens(&mut sidebar),
            "two clicks on the same chat should open it"
        );
    }
}
