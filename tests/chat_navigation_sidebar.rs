use penguins::config::Config;
use penguins::protocol::{
    HubClient, HubEvent, HubRequest, HubResponse, InteractionMode, RuntimeMode, SidebarAction,
    SidebarProjectNode, SidebarSnapshot, SidebarThreadNode, ThreadAttention, ThreadLineage,
    ThreadMeta,
};
use penguins::state::{LastWorkspaceView, WorkspaceState};
use penguins::tmux::RealTmux;
use penguins::tmux::layout::TmuxLayout;
use penguins::tui::Sidebar;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::PathBuf;
use std::time::Duration;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn temp_state_path(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "penguins-reg-{label}-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn make_meta(
    env_id: &str,
    thread_id: &str,
    project_id: &str,
    title: &str,
    lineage: ThreadLineage,
) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        project_id: project_id.into(),
        title: title.into(),
        status: "idle".into(),
        active_run_id: None,
        parent_thread_id: lineage.parent_thread_id.clone(),
        lineage,
        worktree_path: None,
        branch: Some("main".into()),
        model: None,
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        settled: false,
        updated_at: Some("2026-12-19T00:00:00.000Z".into()),
    }
}

fn side_lineage(parent: &str) -> ThreadLineage {
    ThreadLineage {
        parent_thread_id: Some(parent.into()),
        root_thread_id: Some(parent.into()),
        relationship_to_parent: Some("fork".into()),
        side_chat: true,
        workflow_step: false,
        creation_source: Some("web".into()),
    }
}

#[test]
fn sidebar_routes_side_chat_open_alongside_parent_and_configured_shortcuts() {
    struct CaptureClient(Vec<HubRequest>);
    impl HubClient for CaptureClient {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            self.0.push(req);
            Ok(HubResponse::Ok)
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }
    let cfg: Config = toml::from_str(
        r#"
[shortcuts]
tree = "Alt+Y"
threads = "Alt+P"
"#,
    )
    .unwrap();
    let mut sidebar = Sidebar::new(&cfg);
    let side = make_meta("local", "s1", "proj", "Side", side_lineage("p1"));
    sidebar.apply_snapshot(SidebarSnapshot {
        projects: vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            threads: vec![SidebarThreadNode {
                meta: make_meta("local", "p1", "proj", "Parent", ThreadLineage::default()),
                attention: ThreadAttention::default(),
                children: vec![SidebarThreadNode {
                    meta: side,
                    attention: ThreadAttention::default(),
                    children: Vec::new(),
                }],
            }],
        }],
        ..SidebarSnapshot::default()
    });
    sidebar.expanded_threads.insert("p1".into());
    sidebar.rebuild_rows();
    sidebar.select_thread("s1");

    let mut client = CaptureClient(Vec::new());
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(matches!(
        client.0.last(),
        Some(HubRequest::SidebarAction(SidebarAction::OpenWithSideChat {
            parent_thread_id,
            side_chat_id,
            ..
        })) if parent_thread_id == "p1" && side_chat_id == "s1"
    ));

    sidebar
        .handle_key(key(KeyCode::Char('y'), KeyModifiers::ALT), &mut client)
        .unwrap();
    assert!(matches!(
        client.0.last(),
        Some(HubRequest::SidebarAction(SidebarAction::OpenTree))
    ));
    sidebar
        .handle_key(key(KeyCode::Char('p'), KeyModifiers::ALT), &mut client)
        .unwrap();
    assert!(matches!(
        client.0.last(),
        Some(HubRequest::SidebarAction(SidebarAction::OpenThreads))
    ));

    // Verify scoped window key + LastWorkspaceView roundtrip for `thread_id: None`.
    let path = temp_state_path("resume-none");
    let scope = WorkspaceState::tmux_scope_key(Some("sock-a"), "penguins");
    let mut st = WorkspaceState::for_path(&path);
    st.set_last_workspace_for_scope(
        &scope,
        Some(LastWorkspaceView {
            env_id: "local".into(),
            project_id: Some("proj".into()),
            thread_id: None,
            side_open: false,
            selected_side_chat_id: None,
        }),
    );
    st.save_default().unwrap();
    let loaded = WorkspaceState::load_from_path(&path).unwrap();
    assert_eq!(
        loaded.last_workspace_for_scope(&scope).unwrap().thread_id,
        None
    );
    assert!(
        loaded
            .last_workspace_for_scope(WorkspaceState::standalone_scope_key())
            .is_none()
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("lock"));

    // Verify isolated tmux `window_stable_key` ignores ephemeral @N differences across roles.
    let sock = format!("penguins-reg-tmux-{}", std::process::id());
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .output();
        }
    }
    let _guard = Guard(sock.clone());
    let layout = TmuxLayout::new(RealTmux::new(Some(sock)), "regtest");
    let cwd = std::env::current_dir().unwrap();
    layout
        .ensure_browse_window(&cwd, "sleep 60", "sleep 60", 24)
        .unwrap();
    assert_eq!(
        layout
            .window_stable_key(Some("=regtest:=browse"))
            .as_deref(),
        Some("browse")
    );
}
