use penguins::config::Config;
use penguins::protocol::{
    AttentionState, EnvironmentKind, EnvironmentSummary, HubClient, HubEvent, HubRequest,
    HubResponse, InteractionMode, RuntimeMode, SidebarProjectNode, SidebarSnapshot,
    SidebarThreadNode, SidebarToggleMode, ThreadAttention, ThreadMeta, WorkflowSummary,
};
use penguins::state::WorkspaceState;
use penguins::theme::Theme;
use penguins::tui::sidebar::{Sidebar, SidebarRow};
use penguins::tui::thread_pane::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::time::Duration;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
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

struct RecordingHubClient {
    requests: Vec<HubRequest>,
    initial_snapshot: SidebarSnapshot,
}

impl RecordingHubClient {
    fn new(initial_snapshot: SidebarSnapshot) -> Self {
        Self {
            requests: Vec::new(),
            initial_snapshot,
        }
    }
}

impl HubClient for RecordingHubClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req.clone());
        match req {
            HubRequest::SubscribeSidebar => Ok(HubResponse::Sidebar(self.initial_snapshot.clone())),
            _ => panic!("unexpected HubRequest during read-only workflow inspection: {req:?}"),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
}

fn thread_meta(env_id: &str, project_id: &str, thread_id: &str, title: &str) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        project_id: project_id.into(),
        title: title.into(),
        status: "idle".into(),
        active_run_id: None,
        parent_thread_id: None,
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

fn sample_workflow(
    env_id: &str,
    id: &str,
    title: &str,
    status: &str,
    attention: AttentionState,
) -> WorkflowSummary {
    WorkflowSummary {
        env_id: env_id.into(),
        id: id.into(),
        title: title.into(),
        status: status.into(),
        attention,
    }
}

fn base_snapshot() -> SidebarSnapshot {
    SidebarSnapshot {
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
                label: "Mac Mini".into(),
                kind: EnvironmentKind::Remote,
                connected: true,
                ssh_host: Some("mini.local".into()),
            },
        ],
        projects: vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "p1".into(),
            title: "Penguins".into(),
            workspace_root: "/dev/Penguins".into(),
            threads: vec![SidebarThreadNode {
                meta: thread_meta("local", "p1", "t-1", "Main Chat"),
                attention: ThreadAttention::default(),
                children: Vec::new(),
            }],
        }],
        workflows: vec![
            sample_workflow(
                "local",
                "wf-shared",
                "Local Pipeline",
                "waiting",
                AttentionState::Blocked,
            ),
            sample_workflow(
                "remote",
                "wf-shared",
                "Remote Pipeline",
                "running",
                AttentionState::Working,
            ),
        ],
        focused_thread_id: Some("t-1".into()),
        open_window_thread_ids: Vec::new(),
    }
}

fn select_workflow(sidebar: &mut Sidebar, env_id: &str, wf_id: &str) {
    let idx = sidebar
        .rows
        .iter()
        .position(|r| matches!(r, SidebarRow::Workflow(w) if w.env_id == env_id && w.id == wf_id))
        .expect("workflow row should exist");
    sidebar.selected = idx;
}

#[test]
fn enter_on_workflow_opens_readonly_inspector_with_zero_hub_requests_and_dismisses_cleanly() {
    let mut client = RecordingHubClient::new(base_snapshot());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut client).unwrap();
    let baseline_requests = client.requests.len();
    assert_eq!(baseline_requests, 1);

    select_workflow(&mut sidebar, "remote", "wf-shared");
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();

    let inspected = sidebar
        .inspected_workflow()
        .expect("Enter on Workflow row must open read-only inspector");
    assert_eq!(inspected.env_id(), "remote");
    assert_eq!(inspected.workflow_id(), "wf-shared");
    assert_eq!(inspected.summary().title, "Remote Pipeline");
    assert!(!inspected.is_stale());
    assert_eq!(client.requests.len(), baseline_requests);

    let mut term = Terminal::new(TestBackend::new(72, 22)).unwrap();
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let screen = buffer_text(&term);
    assert!(screen.contains("Workflow (read-only)"), "{screen}");
    assert!(screen.contains("Remote Pipeline"), "{screen}");
    assert!(screen.contains("wf-shared"), "{screen}");
    assert!(screen.contains("Mac Mini"), "{screen}");
    assert!(screen.contains("running"), "{screen}");
    assert!(screen.contains("Working"), "{screen}");
    assert!(screen.contains("penguins workflow"), "{screen}");

    // Every mutating or navigation key is swallowed while the inspector is open.
    for blocked_key in [
        key(KeyCode::Char(' ')),
        key(KeyCode::Char('r')),
        key(KeyCode::Char('x')),
        key(KeyCode::Char('v')),
        key(KeyCode::Char('s')),
        key(KeyCode::Char('w')),
        key(KeyCode::Char('t')),
        key(KeyCode::Char('n')),
        key(KeyCode::Char('b')),
        key(KeyCode::Char('j')),
        key(KeyCode::Char('k')),
        key(KeyCode::Char('/')),
        ctrl('s'),
    ] {
        sidebar.handle_key(blocked_key, &mut client).unwrap();
        assert!(sidebar.inspected_workflow().is_some());
        assert!(sidebar.modal.is_none());
        assert!(!sidebar.filter_active);
        assert!(!sidebar.should_quit);
        assert_eq!(client.requests.len(), baseline_requests);
    }

    // Dismiss via Esc, Enter, q, and Ctrl+C without quitting Sidebar or losing selection.
    for dismiss in [
        key(KeyCode::Esc),
        key(KeyCode::Enter),
        key(KeyCode::Char('q')),
        ctrl('c'),
    ] {
        sidebar.handle_key(dismiss, &mut client).unwrap();
        assert!(sidebar.inspected_workflow().is_none());
        assert!(!sidebar.should_quit);
        assert!(matches!(
            sidebar.selected_row(),
            Some(SidebarRow::Workflow(w)) if w.env_id == "remote" && w.id == "wf-shared"
        ));
        assert_eq!(client.requests.len(), baseline_requests);
        sidebar
            .handle_key(key(KeyCode::Enter), &mut client)
            .unwrap();
        assert!(sidebar.inspected_workflow().is_some());
    }

    // Clicking inside keeps it open; clicking outside dismisses it.
    let inside = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 36,
        row: 11,
        modifiers: KeyModifiers::NONE,
    };
    sidebar.handle_mouse(inside, &mut client).unwrap();
    assert!(sidebar.inspected_workflow().is_some());
    assert_eq!(client.requests.len(), baseline_requests);

    let outside = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    sidebar.handle_mouse(outside, &mut client).unwrap();
    assert!(sidebar.inspected_workflow().is_none());
    assert_eq!(client.requests.len(), baseline_requests);
}

#[test]
fn workflow_inspector_tracks_stable_identity_across_reorder_updates_and_duplicates() {
    let mut client = RecordingHubClient::new(base_snapshot());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut client).unwrap();

    select_workflow(&mut sidebar, "remote", "wf-shared");
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();

    // Reorder workflows, update remote's wf-shared, and include a duplicate entry.
    let mut updated = base_snapshot();
    updated.workflows = vec![
        sample_workflow(
            "remote",
            "wf-shared",
            "Remote Pipeline v2",
            "paused",
            AttentionState::Blocked,
        ),
        sample_workflow(
            "local",
            "wf-shared",
            "Local Pipeline",
            "waiting",
            AttentionState::Blocked,
        ),
        sample_workflow(
            "remote",
            "wf-shared",
            "Remote Pipeline v2",
            "paused",
            AttentionState::Blocked,
        ),
    ];
    sidebar.apply_snapshot(updated);

    let inspected = sidebar.inspected_workflow().expect("inspector stays open");
    assert_eq!(inspected.env_id(), "remote");
    assert_eq!(inspected.workflow_id(), "wf-shared");
    assert_eq!(inspected.summary().title, "Remote Pipeline v2");
    assert_eq!(inspected.summary().status, "paused");
    assert_eq!(inspected.summary().attention, AttentionState::Blocked);
    assert!(!inspected.is_removed());

    sidebar.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(matches!(
        sidebar.selected_row(),
        Some(SidebarRow::Workflow(w)) if w.env_id == "remote" && w.id == "wf-shared"
    ));
}

#[test]
fn workflow_inspector_marks_disconnected_and_removed_stale_without_activating_replacement() {
    let mut client = RecordingHubClient::new(base_snapshot());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut client).unwrap();

    select_workflow(&mut sidebar, "remote", "wf-shared");
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();

    // Disconnect remote environment -> stale warning visible.
    let mut disconnected = base_snapshot();
    disconnected.environments[1].connected = false;
    sidebar.apply_snapshot(disconnected);

    let inspected = sidebar.inspected_workflow().unwrap();
    assert!(inspected.is_disconnected());
    assert!(!inspected.is_removed());
    assert!(inspected.is_stale());

    let mut term = Terminal::new(TestBackend::new(72, 22)).unwrap();
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let screen = buffer_text(&term);
    assert!(screen.contains("disconnected"), "{screen}");
    assert!(screen.contains("stale"), "{screen}");

    // Remove remote workflow while local workflow remains -> inspector stays on last-seen data.
    let mut removed = base_snapshot();
    removed.environments[1].connected = false;
    removed
        .workflows
        .retain(|w| !(w.env_id == "remote" && w.id == "wf-shared"));
    sidebar.apply_snapshot(removed);

    let inspected = sidebar.inspected_workflow().unwrap();
    assert!(inspected.is_removed());
    assert!(inspected.is_stale());
    assert_eq!(inspected.summary().title, "Remote Pipeline");

    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let removed_screen = buffer_text(&term);
    assert!(
        removed_screen.contains("Workflow (stale)"),
        "{removed_screen}"
    );
    assert!(
        removed_screen.contains("Remote Pipeline"),
        "{removed_screen}"
    );
    assert!(
        removed_screen.contains("Removed from latest snapshot"),
        "{removed_screen}"
    );

    // Dismissing never selects the replacement workflow row.
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();
    assert!(sidebar.inspected_workflow().is_none());
    assert!(!matches!(
        sidebar.selected_row(),
        Some(SidebarRow::Workflow(w)) if w.env_id == "local" && w.id == "wf-shared"
    ));

    // Single-env case: removing the sole workflow clears selection instead of selecting a Thread.
    let single_env = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }],
        projects: vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "p1".into(),
            title: "Penguins".into(),
            workspace_root: "/dev/Penguins".into(),
            threads: vec![SidebarThreadNode {
                meta: thread_meta("local", "p1", "t-1", "Main Chat"),
                attention: ThreadAttention::default(),
                children: Vec::new(),
            }],
        }],
        workflows: vec![sample_workflow(
            "local",
            "wf-only",
            "Only Workflow",
            "waiting",
            AttentionState::Blocked,
        )],
        focused_thread_id: Some("t-1".into()),
        open_window_thread_ids: Vec::new(),
    };
    let mut single_client = RecordingHubClient::new(single_env.clone());
    let mut single = Sidebar::new(&Config::default());
    single.sync_initial(&mut single_client).unwrap();
    select_workflow(&mut single, "local", "wf-only");
    single
        .handle_key(key(KeyCode::Enter), &mut single_client)
        .unwrap();

    let mut gone = single_env;
    gone.workflows.clear();
    single.apply_snapshot(gone.clone());
    assert!(single.inspected_workflow().unwrap().is_removed());
    assert!(
        single.selected_row().is_none(),
        "vanished workflow must clear selection after first snapshot, got {:?}",
        single.selected_row()
    );

    // Consecutive snapshot without the workflow must keep selection cleared (no rebuild_rows clamp).
    single.apply_snapshot(gone.clone());
    assert!(
        single.selected_row().is_none(),
        "vanished workflow must keep selection cleared after second snapshot, got {:?}",
        single.selected_row()
    );

    // Subsequent snapshot adding a new thread row must not alias the cleared index onto it.
    let mut grown = gone;
    grown.projects[0].threads.push(SidebarThreadNode {
        meta: thread_meta("local", "p1", "t-2", "Second Chat"),
        attention: ThreadAttention::default(),
        children: Vec::new(),
    });
    single.apply_snapshot(grown);
    assert!(
        single.selected_row().is_none(),
        "growing rows must keep cleared selection empty, got {:?}",
        single.selected_row()
    );

    single
        .handle_key(key(KeyCode::Esc), &mut single_client)
        .unwrap();
    assert!(
        single.selected_row().is_none(),
        "dismissing after consecutive snapshots must keep selection cleared, got {:?}",
        single.selected_row()
    );
    // Pressing Enter again must not open the Thread row that sat above Workflows.
    single
        .handle_key(key(KeyCode::Enter), &mut single_client)
        .unwrap();
    assert_eq!(single_client.requests.len(), 1);

    // Explicit navigation cleanly restores selection from the cleared state.
    single
        .handle_key(key(KeyCode::Char('j')), &mut single_client)
        .unwrap();
    assert!(single.selected_row().is_some());
}

#[test]
fn workflow_inspector_sanitizes_narrow_no_color_and_incoming_events_never_steal_focus() {
    let mut snap = base_snapshot();
    snap.workflows = vec![sample_workflow(
        "orphan",
        "wf-esc\x1b[31m",
        "Deploy\x1b[31m\nNow",
        "waiting\t\x1b[2mreview",
        AttentionState::Blocked,
    )];
    snap.environments.clear();

    let mut client = RecordingHubClient::new(snap.clone());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.theme = Theme { color: false };
    sidebar.sync_initial(&mut client).unwrap();

    // Incoming Blocked workflow update while a Thread is selected must NOT open inspector or steal focus.
    sidebar.select_thread("t-1");
    let mut update = snap.clone();
    update.workflows.push(sample_workflow(
        "orphan",
        "wf-new",
        "Urgent Incoming",
        "blocked",
        AttentionState::Blocked,
    ));
    sidebar.apply_hub_event(HubEvent::SidebarUpdated(update));
    assert!(sidebar.inspected_workflow().is_none());
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("t-1")
    );

    // Filter commits first on Enter; second Enter opens inspector; Esc dismisses while keeping filter.
    sidebar
        .handle_key(key(KeyCode::Char('/')), &mut client)
        .unwrap();
    for ch in "deploy".chars() {
        sidebar
            .handle_key(key(KeyCode::Char(ch)), &mut client)
            .unwrap();
    }
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();
    assert!(!sidebar.filter_active);
    assert!(sidebar.inspected_workflow().is_none());
    assert_eq!(sidebar.filter_query, "deploy");

    select_workflow(&mut sidebar, "orphan", "wf-esc\x1b[31m");
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();
    assert!(sidebar.inspected_workflow().is_some());

    let mut term = Terminal::new(TestBackend::new(36, 12)).unwrap();
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let screen = buffer_text(&term);
    assert!(
        !screen.contains('\x1b'),
        "escape sequence leaked: {screen:?}"
    );
    assert!(screen.contains("Deploy"), "{screen}");
    assert!(screen.contains("snapshot"), "{screen}");
    assert!(screen.contains("close"), "{screen}");

    sidebar.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(sidebar.inspected_workflow().is_none());
    assert_eq!(sidebar.filter_query, "deploy");
    assert_eq!(client.requests.len(), 1);
}

struct OverlayHubClient {
    requests: Vec<HubRequest>,
    snapshot: SidebarSnapshot,
}

impl HubClient for OverlayHubClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req.clone());
        match req {
            HubRequest::SubscribeSidebar | HubRequest::GetSidebarSnapshot => {
                Ok(HubResponse::Sidebar(self.snapshot.clone()))
            }
            HubRequest::ListProjects { .. } => Ok(HubResponse::Projects(Vec::new())),
            _ => panic!("unexpected HubRequest while workflow inspector is open: {req:?}"),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
}

#[test]
fn narrow_thread_pane_overlay_prioritizes_workflow_inspector_before_shortcuts() {
    let state_path = std::env::temp_dir().join(format!(
        "penguins-wf-overlay-test-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut snap = base_snapshot();
    snap.workflows = vec![sample_workflow(
        "remote",
        "wf-shared",
        "Remote Pipeline",
        "running",
        AttentionState::Working,
    )];
    let mut client = OverlayHubClient {
        requests: Vec::new(),
        snapshot: snap.clone(),
    };
    let mut pane = ThreadPane::new_with_state(
        "main".into(),
        "local".into(),
        Some("t-1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&state_path),
    );
    pane.in_tmux = false;

    // Narrow viewport (< default narrow_sidebar_cols=100) uses temporary overlay.
    let mut term = Terminal::new(TestBackend::new(72, 24)).unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();

    pane.toggle_left_sidebar(SidebarToggleMode::Show, &mut client)
        .unwrap();
    let overlay = pane
        .left_sidebar_overlay
        .as_mut()
        .expect("narrow overlay should open");
    select_workflow(overlay, "remote", "wf-shared");
    let baseline_requests = client.requests.len();

    // Pressing Enter through ThreadPane opens the inspector inside the overlay.
    pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
    assert!(
        pane.left_sidebar_overlay
            .as_ref()
            .and_then(|s| s.inspected_workflow())
            .is_some(),
        "Enter on Workflow in narrow overlay should open inspector"
    );
    assert_eq!(client.requests.len(), baseline_requests);

    let alt = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);
    let alt_key = |code: KeyCode| KeyEvent::new(code, KeyModifiers::ALT);

    // Mutating, navigation, and global shortcut keys must all be swallowed by the inspector.
    for blocked in [
        key(KeyCode::Char('n')),
        key(KeyCode::Char('j')),
        key(KeyCode::Char('k')),
        key(KeyCode::Char('/')),
        ctrl('s'), // ToggleSidebar
        ctrl('g'), // ToggleSideChat
        alt('n'),  // NewSideChat
        ctrl('f'), // OpenThreads
        ctrl('t'), // OpenTree
        alt_key(KeyCode::Left),
        alt_key(KeyCode::Right),
    ] {
        pane.handle_key(blocked, &mut client).unwrap();
        let overlay = pane
            .left_sidebar_overlay
            .as_ref()
            .expect("inspector must keep narrow sidebar overlay open");
        assert!(
            overlay.inspected_workflow().is_some(),
            "key {blocked:?} must not bypass or dismiss workflow inspector"
        );
        assert!(pane.tree_modal.is_none());
        assert!(pane.modal.is_none());
        assert_eq!(pane.thread_id.as_deref(), Some("t-1"));
        assert_eq!(client.requests.len(), baseline_requests);
    }

    // Esc, q, and Ctrl+C dismiss ONLY the inspector and keep the narrow sidebar overlay open.
    for dismiss in [key(KeyCode::Esc), key(KeyCode::Char('q')), ctrl('c')] {
        pane.handle_key(dismiss, &mut client).unwrap();
        let overlay = pane
            .left_sidebar_overlay
            .as_ref()
            .expect("dismissing inspector must keep narrow sidebar overlay open");
        assert!(
            overlay.inspected_workflow().is_none(),
            "key {dismiss:?} should dismiss inspector"
        );
        assert!(matches!(
            overlay.selected_row(),
            Some(SidebarRow::Workflow(w)) if w.env_id == "remote" && w.id == "wf-shared"
        ));
        assert_eq!(client.requests.len(), baseline_requests);
        pane.handle_key(key(KeyCode::Enter), &mut client).unwrap();
        assert!(
            pane.left_sidebar_overlay
                .as_ref()
                .and_then(|s| s.inspected_workflow())
                .is_some()
        );
    }

    // Clicking outside the overlay popup while inspector is open dismisses ONLY the inspector.
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let outside_overlay = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 60,
        row: 10,
        modifiers: KeyModifiers::NONE,
    };
    pane.handle_mouse(outside_overlay, &mut client).unwrap();
    let overlay = pane
        .left_sidebar_overlay
        .as_ref()
        .expect("clicking outside while inspector is open should dismiss inspector first");
    assert!(overlay.inspected_workflow().is_none());
    assert_eq!(client.requests.len(), baseline_requests);

    // Pressing Esc again (with inspector closed) closes the narrow sidebar overlay itself.
    pane.handle_key(key(KeyCode::Esc), &mut client).unwrap();
    assert!(pane.left_sidebar_overlay.is_none());

    let _ = std::fs::remove_file(&state_path);
    let _ = std::fs::remove_file(state_path.with_extension("lock"));
}

#[test]
fn workflow_inspector_narrow_30_cols_keeps_status_attention_and_stale_visible() {
    let long_title =
        "Extremely Long Multi-Segment Workflow Pipeline Title That Would Wrap Across Many Lines";
    let long_id = "wf-0123456789abcdef-0123456789abcdef-0123456789abcdef";
    let mut snap = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "prod-remote".into(),
            label: "Production Mac Mini Cluster".into(),
            kind: EnvironmentKind::Remote,
            connected: false,
            ssh_host: Some("prod.local".into()),
        }],
        projects: Vec::new(),
        workflows: vec![sample_workflow(
            "prod-remote",
            long_id,
            long_title,
            "awaiting-review",
            AttentionState::Blocked,
        )],
        focused_thread_id: None,
        open_window_thread_ids: Vec::new(),
    };

    let mut client = RecordingHubClient::new(snap.clone());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut client).unwrap();
    select_workflow(&mut sidebar, "prod-remote", long_id);
    sidebar
        .handle_key(key(KeyCode::Enter), &mut client)
        .unwrap();

    // Disconnected at default 30-column sidebar width (30x22 and tight 30x12).
    for height in [22, 12] {
        let mut term = Terminal::new(TestBackend::new(30, height)).unwrap();
        term.draw(|f| sidebar.render(f, f.area())).unwrap();
        let screen = buffer_text(&term);
        assert!(
            screen.contains("awaiting-review"),
            "30x{height} disconnected hid status:\n{screen}"
        );
        assert!(
            screen.contains("Blocked"),
            "30x{height} disconnected hid attention:\n{screen}"
        );
        assert!(
            screen.contains("disconnected"),
            "30x{height} disconnected hid disconnected warning:\n{screen}"
        );
        assert!(
            screen.contains("stale"),
            "30x{height} disconnected hid stale warning:\n{screen}"
        );
    }

    // Both disconnected and removed at 30x22, 30x12, and ultra-short 30x10.
    snap.workflows.clear();
    sidebar.apply_snapshot(snap);
    for height in [22, 12, 10] {
        let mut term = Terminal::new(TestBackend::new(30, height)).unwrap();
        term.draw(|f| sidebar.render(f, f.area())).unwrap();
        let screen = buffer_text(&term);
        assert!(
            screen.contains("awaiting-review"),
            "30x{height} removed hid status:\n{screen}"
        );
        assert!(
            screen.contains("Blocked"),
            "30x{height} removed hid attention:\n{screen}"
        );
        assert!(
            screen.contains("Removed"),
            "30x{height} removed hid removed warning:\n{screen}"
        );
        assert!(
            screen.contains("stale"),
            "30x{height} removed hid stale warning:\n{screen}"
        );
    }

    // Verify Done (unread) attention label fits cleanly at 30 columns too.
    let done_snap = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }],
        projects: Vec::new(),
        workflows: vec![sample_workflow(
            "local",
            long_id,
            long_title,
            "completed",
            AttentionState::DoneUnread,
        )],
        focused_thread_id: None,
        open_window_thread_ids: Vec::new(),
    };
    let mut done_client = RecordingHubClient::new(done_snap);
    let mut done_sidebar = Sidebar::new(&Config::default());
    done_sidebar.sync_initial(&mut done_client).unwrap();
    select_workflow(&mut done_sidebar, "local", long_id);
    done_sidebar
        .handle_key(key(KeyCode::Enter), &mut done_client)
        .unwrap();
    let mut term = Terminal::new(TestBackend::new(30, 14)).unwrap();
    term.draw(|f| done_sidebar.render(f, f.area())).unwrap();
    let done_screen = buffer_text(&term);
    assert!(done_screen.contains("completed"), "{done_screen}");
    assert!(done_screen.contains("Done (unread)"), "{done_screen}");
}
