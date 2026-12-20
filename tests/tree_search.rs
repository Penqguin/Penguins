use penguins::protocol::{
    AttentionState, InteractionMode, RuntimeMode, SidebarProjectNode, SidebarThreadNode,
    ThreadAttention, ThreadLineage, ThreadMeta,
};
use penguins::theme::Theme;
use penguins::tui::tree::{TreeModal, TreeOutcome, TreeSelection};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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

fn node(
    project_id: &str,
    thread_id: &str,
    title: &str,
    settled: bool,
    active_run_id: Option<&str>,
    state: AttentionState,
    children: Vec<SidebarThreadNode>,
) -> SidebarThreadNode {
    SidebarThreadNode {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: thread_id.into(),
            project_id: project_id.into(),
            title: title.into(),
            status: if active_run_id.is_some() {
                "running".into()
            } else {
                "idle".into()
            },
            active_run_id: active_run_id.map(str::to_owned),
            parent_thread_id: None,
            lineage: ThreadLineage::default(),
            worktree_path: None,
            branch: None,
            model: None,
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
            settled,
            updated_at: None,
        },
        attention: ThreadAttention {
            state,
            ..Default::default()
        },
        children,
    }
}

#[test]
fn tree_modal_initial_selection_priority_and_shared_search_filters() {
    let make_proj = |threads: Vec<SidebarThreadNode>| {
        vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "alpha".into(),
            title: "Alpha".into(),
            workspace_root: "/tmp/alpha".into(),
            threads,
        }]
    };
    let idle = node(
        "alpha",
        "t-idle",
        "Idle Current",
        true,
        None,
        AttentionState::Idle,
        Vec::new(),
    );
    let working = node(
        "alpha",
        "t-run",
        "Running Job",
        false,
        Some("r1"),
        AttentionState::Working,
        Vec::new(),
    );
    let unread = node(
        "alpha",
        "t-unread",
        "Unread Done",
        false,
        None,
        AttentionState::DoneUnread,
        Vec::new(),
    );
    let failed = node(
        "alpha",
        "t-fail",
        "Failed Task",
        false,
        None,
        AttentionState::Failed,
        Vec::new(),
    );
    let blocked = node(
        "alpha",
        "t-blk",
        "Blocked Task",
        false,
        None,
        AttentionState::Blocked,
        Vec::new(),
    );
    let mut deferred = node(
        "alpha",
        "t-def",
        "Deferred Task",
        true,
        None,
        AttentionState::Idle,
        Vec::new(),
    );
    deferred.attention.has_deferred = true;

    // Priority: Blocked > Failed > Unread > Deferred > Running > Current (when all idle).
    let selected_id = |threads: Vec<SidebarThreadNode>, current: Option<&str>| {
        let mut t = TreeModal::new(make_proj(threads), current);
        match t.handle_key(key(KeyCode::Enter)) {
            TreeOutcome::Open(TreeSelection::Thread { thread_id, .. }) => thread_id,
            other => panic!("unexpected outcome: {other:?}"),
        }
    };
    assert_eq!(
        selected_id(
            vec![
                idle.clone(),
                working.clone(),
                unread.clone(),
                failed.clone(),
                blocked
            ],
            Some("t-idle")
        ),
        "t-blk"
    );
    assert_eq!(
        selected_id(
            vec![idle.clone(), working.clone(), unread.clone(), failed],
            Some("t-idle")
        ),
        "t-fail"
    );
    assert_eq!(
        selected_id(
            vec![
                idle.clone(),
                working.clone(),
                unread.clone(),
                deferred.clone()
            ],
            Some("t-idle")
        ),
        "t-unread"
    );
    assert_eq!(
        selected_id(
            vec![idle.clone(), working.clone(), deferred],
            Some("t-idle")
        ),
        "t-def"
    );
    assert_eq!(
        selected_id(vec![idle.clone(), working], Some("t-idle")),
        "t-run"
    );
    let other_idle = node(
        "alpha",
        "t-idle-2",
        "Idle Two",
        false,
        None,
        AttentionState::Idle,
        Vec::new(),
    );
    assert_eq!(
        selected_id(vec![idle, other_idle], Some("t-idle-2")),
        "t-idle-2"
    );

    // Collapse preservation on search clear.
    let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
    let mut tree_collapse = TreeModal::new(
        vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "beta".into(),
            title: "Beta".into(),
            workspace_root: "/tmp/beta".into(),
            threads: vec![node(
                "beta",
                "s-only",
                "Archived Thing",
                true,
                None,
                AttentionState::Idle,
                Vec::new(),
            )],
        }],
        None,
    );
    tree_collapse.handle_key(key(KeyCode::Char('h')));
    term.draw(|f| tree_collapse.render(f.area(), f, Theme::detect()))
        .unwrap();
    assert!(!buffer_text(&term).contains("Archived Thing"));
    tree_collapse.handle_key(key(KeyCode::Char('/')));
    for ch in "archived".chars() {
        tree_collapse.handle_key(key(KeyCode::Char(ch)));
    }
    term.draw(|f| tree_collapse.render(f.area(), f, Theme::detect()))
        .unwrap();
    assert!(buffer_text(&term).contains("Archived Thing"));
    tree_collapse.handle_key(key(KeyCode::Esc));
    term.draw(|f| tree_collapse.render(f.area(), f, Theme::detect()))
        .unwrap();
    assert!(!buffer_text(&term).contains("Archived Thing"));

    // Shared combined search filters & live update identity preservation.
    let mut child = node(
        "alpha",
        "r-desc-child",
        "Active Child Job",
        false,
        Some("run-child"),
        AttentionState::Working,
        Vec::new(),
    );
    child.meta.parent_thread_id = Some("r-desc".into());
    child.meta.lineage.parent_thread_id = Some("r-desc".into());
    let projects = vec![
        SidebarProjectNode {
            env_id: "local".into(),
            id: "alpha".into(),
            title: "Alpha".into(),
            workspace_root: "/tmp/alpha".into(),
            threads: vec![
                node(
                    "alpha",
                    "r-desc",
                    "Parent Idle Desc Run",
                    true,
                    None,
                    AttentionState::Idle,
                    vec![child],
                ),
                node(
                    "alpha",
                    "r-blocked",
                    "Blocked Active",
                    true,
                    Some("run-blk"),
                    AttentionState::Blocked,
                    Vec::new(),
                ),
            ],
        },
        SidebarProjectNode {
            env_id: "local".into(),
            id: "beta".into(),
            title: "Beta".into(),
            workspace_root: "/tmp/beta".into(),
            threads: vec![
                node(
                    "beta",
                    "u-failed",
                    "Failed CI",
                    true,
                    None,
                    AttentionState::Failed,
                    Vec::new(),
                ),
                node(
                    "beta",
                    "s-old",
                    "Old Settled",
                    true,
                    None,
                    AttentionState::Idle,
                    Vec::new(),
                ),
            ],
        },
    ];

    let mut tree_reorder = TreeModal::new(projects.clone(), None);
    let mut reordered = projects.clone();
    reordered.reverse();
    tree_reorder.update_projects(reordered);
    assert_eq!(
        tree_reorder.handle_key(key(KeyCode::Enter)),
        TreeOutcome::Open(TreeSelection::Thread {
            env_id: "local".into(),
            thread_id: "r-blocked".into(),
        })
    );

    let mut tree = TreeModal::new(projects, None);
    tree.handle_key(key(KeyCode::Char('/')));
    for ch in "alpha is:running".chars() {
        tree.handle_key(key(KeyCode::Char(ch)));
    }
    tree.handle_key(key(KeyCode::Enter));
    term.draw(|f| tree.render(f.area(), f, Theme::detect()))
        .unwrap();
    let screen = buffer_text(&term);
    assert!(screen.contains("Blocked Active"), "{screen}");
    assert!(screen.contains("Active Child Job"), "{screen}");
    assert!(!screen.contains("Old Settled"), "{screen}");

    tree.handle_key(key(KeyCode::Esc));
    tree.handle_key(key(KeyCode::Char('/')));
    for ch in "beta is:settled".chars() {
        tree.handle_key(key(KeyCode::Char(ch)));
    }
    tree.handle_key(key(KeyCode::Enter));
    term.draw(|f| tree.render(f.area(), f, Theme::detect()))
        .unwrap();
    let settled_screen = buffer_text(&term);
    assert!(settled_screen.contains("Old Settled"), "{settled_screen}");
    assert!(!settled_screen.contains("Failed CI"), "{settled_screen}");

    tree.handle_key(key(KeyCode::Esc));
    tree.handle_key(key(KeyCode::Char('/')));
    for ch in "zzzzmissing".chars() {
        tree.handle_key(key(KeyCode::Char(ch)));
    }
    term.draw(|f| tree.render(f.area(), f, Theme::detect()))
        .unwrap();
    let empty_screen = buffer_text(&term);
    assert!(
        empty_screen.contains("No matches for \"zzzzmissing\""),
        "{empty_screen}"
    );
}
