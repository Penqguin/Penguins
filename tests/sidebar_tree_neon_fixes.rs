//! Regression tests for Neon findings 1-3 in Sidebar, `/tree`, and narrow left overlay.

mod review_support;

use penguins::config::Config;
use penguins::protocol::*;
use penguins::theme::Theme;
use penguins::tui::sidebar::{Sidebar, SidebarRow, SidebarSection};
use penguins::tui::thread_pane::ThreadPane;
use penguins::tui::tree::{TreeModal, TreeOutcome, TreeSelection};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use review_support::*;
use std::time::Duration;

struct StubHub {
    requests: Vec<HubRequest>,
    snapshot: SidebarSnapshot,
}

impl StubHub {
    fn new(snapshot: SidebarSnapshot) -> Self {
        Self {
            requests: Vec::new(),
            snapshot,
        }
    }
}

impl HubClient for StubHub {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req.clone());
        match req {
            HubRequest::SubscribeSidebar | HubRequest::GetSidebarSnapshot => {
                Ok(HubResponse::Sidebar(self.snapshot.clone()))
            }
            HubRequest::CheckShellJobs { .. } => Ok(HubResponse::ShellJobs(Vec::new())),
            HubRequest::WindowSidebarState { .. } => Ok(HubResponse::WindowSidebarState {
                has_sidebar: false,
                window_width: 72,
            }),
            _ => Ok(HubResponse::Ok),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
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
    let mut meta = make_meta("local", project_id, thread_id, title);
    meta.settled = settled;
    meta.active_run_id = active_run_id.map(str::to_owned);
    meta.status = if active_run_id.is_some() {
        "running".into()
    } else {
        "idle".into()
    };
    SidebarThreadNode {
        meta,
        attention: ThreadAttention {
            state,
            ..ThreadAttention::default()
        },
        children,
    }
}

fn child_node(
    project_id: &str,
    parent_id: &str,
    thread_id: &str,
    title: &str,
    settled: bool,
    active_run_id: Option<&str>,
    state: AttentionState,
) -> SidebarThreadNode {
    let mut meta = make_meta("local", project_id, thread_id, title);
    meta.settled = settled;
    meta.active_run_id = active_run_id.map(str::to_owned);
    meta.parent_thread_id = Some(parent_id.into());
    meta.lineage = ThreadLineage {
        parent_thread_id: Some(parent_id.into()),
        root_thread_id: Some(parent_id.into()),
        relationship_to_parent: Some("subagent".into()),
        side_chat: false,
        workflow_step: false,
        creation_source: Some("provider".into()),
    };
    SidebarThreadNode {
        meta,
        attention: ThreadAttention {
            state,
            ..ThreadAttention::default()
        },
        children: Vec::new(),
    }
}

fn sample_sidebar_snapshot() -> SidebarSnapshot {
    let r_child = child_node(
        "alpha",
        "r-parent",
        "r-child",
        "Running Child Worker",
        false,
        Some("run-child"),
        AttentionState::Working,
    );
    let r_parent = node(
        "alpha",
        "r-parent",
        "Running Parent",
        true,
        None,
        AttentionState::Idle,
        vec![r_child],
    );
    let u_child = child_node(
        "beta",
        "u-parent",
        "u-child",
        "Unsettled Child Note",
        false,
        None,
        AttentionState::Blocked,
    );
    let u_parent = node(
        "beta",
        "u-parent",
        "Unsettled Parent",
        false,
        None,
        AttentionState::Idle,
        vec![u_child],
    );
    let u_plain = node(
        "beta",
        "u-plain",
        "Plain Unsettled Chat",
        false,
        None,
        AttentionState::Idle,
        Vec::new(),
    );
    let s_child = child_node(
        "gamma",
        "s-parent",
        "s-child",
        "Settled Child",
        true,
        None,
        AttentionState::Idle,
    );
    let s_parent = node(
        "gamma",
        "s-parent",
        "Settled Parent",
        true,
        None,
        AttentionState::Idle,
        vec![s_child],
    );

    SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }],
        projects: vec![
            SidebarProjectNode {
                env_id: "local".into(),
                id: "alpha".into(),
                title: "Alpha".into(),
                workspace_root: "/tmp/alpha".into(),
                threads: vec![r_parent],
            },
            SidebarProjectNode {
                env_id: "local".into(),
                id: "beta".into(),
                title: "Beta".into(),
                workspace_root: "/tmp/beta".into(),
                threads: vec![u_parent, u_plain],
            },
            SidebarProjectNode {
                env_id: "local".into(),
                id: "gamma".into(),
                title: "Gamma".into(),
                workspace_root: "/tmp/gamma".into(),
                threads: vec![s_parent],
            },
        ],
        ..SidebarSnapshot::default()
    }
}

fn left_click(col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn select_row_by<F: Fn(&SidebarRow) -> bool>(sidebar: &mut Sidebar, pred: F) -> usize {
    let idx = sidebar
        .rows
        .iter()
        .position(pred)
        .expect("row must exist in sidebar");
    sidebar.selected = idx;
    idx
}

fn type_str(sidebar: &mut Sidebar, hub: &mut StubHub, s: &str) {
    for ch in s.chars() {
        sidebar
            .handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), hub)
            .unwrap();
    }
}

fn tree_type_str(tree: &mut TreeModal, s: &str) {
    for ch in s.chars() {
        tree.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
}

fn render_tree(tree: &mut TreeModal) {
    let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
    term.draw(|f| tree.render(f.area(), f, Theme::detect()))
        .unwrap();
}

/// Finding 1a: Sidebar interactions while filtering (active OR accepted) must NOT mutate
/// stored collapse state: Enter, clicks on section/project/chevron, h/Left, l/Right on
/// section/project/thread/child, and indirect/direct select_thread.
#[test]
fn sidebar_filtered_actions_do_not_mutate_collapse_state() {
    let mut hub = StubHub::new(sample_sidebar_snapshot());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut hub).unwrap();
    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();

    // Establish non-trivial stored collapse state:
    // - Running project Alpha: collapsed
    // - Running section: open
    // - Unsettled section: open
    // - Settled section: collapsed (default)
    // - `r-parent`, `u-parent`, `s-parent`: collapsed (not in expanded_threads)
    sidebar
        .collapsed_projects
        .insert(("local".into(), "alpha".into()));
    sidebar.rebuild_rows();
    let orig_collapsed_projects = sidebar.collapsed_projects.clone();
    let orig_expanded_threads = sidebar.expanded_threads.clone();

    let assert_state_unchanged = |s: &Sidebar| {
        assert_eq!(s.collapsed_projects, orig_collapsed_projects);
        assert_eq!(s.expanded_threads, orig_expanded_threads);
        assert!(!s.is_section_collapsed("local", SidebarSection::Running));
        assert!(!s.is_section_collapsed("local", SidebarSection::Unsettled));
        assert!(s.is_section_collapsed("local", SidebarSection::Settled));
    };

    // Start and accept a filter revealing Settled + collapsed Alpha + collapsed r-parent/r-child + s-parent/s-child.
    sidebar
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar, &mut hub, "child");
    // Accept search so Enter/h/l/clicks are dispatched normally against filtered view.
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert!(!sidebar.filter_active);
    assert!(
        sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("r-child"))
    );
    assert!(
        sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("s-child"))
    );

    // 1. Enter and clicks on Running section, Settled section, and Alpha project.
    select_row_by(&mut sidebar, |r| {
        matches!(
            r,
            SidebarRow::Section {
                section: SidebarSection::Running,
                ..
            }
        )
    });
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Left, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_state_unchanged(&sidebar);

    select_row_by(&mut sidebar, |r| {
        matches!(
            r,
            SidebarRow::Section {
                section: SidebarSection::Settled,
                ..
            }
        )
    });
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('l'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Right, KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_state_unchanged(&sidebar);

    select_row_by(
        &mut sidebar,
        |r| matches!(r, SidebarRow::Project { project_id, .. } if project_id == "alpha"),
    );
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Left, KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Char('l'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    sidebar
        .handle_key(key(KeyCode::Right, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_state_unchanged(&sidebar);

    // 2. Mouse clicks on section header, project header, and thread chevron while filtered.
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let settled_idx = select_row_by(&mut sidebar, |r| {
        matches!(
            r,
            SidebarRow::Section {
                section: SidebarSection::Settled,
                ..
            }
        )
    });
    sidebar
        .handle_mouse(
            left_click(2, sidebar.row_screen_y(settled_idx).unwrap()),
            &mut hub,
        )
        .unwrap();
    let alpha_idx = select_row_by(
        &mut sidebar,
        |r| matches!(r, SidebarRow::Project { project_id, .. } if project_id == "alpha"),
    );
    sidebar
        .handle_mouse(
            left_click(4, sidebar.row_screen_y(alpha_idx).unwrap()),
            &mut hub,
        )
        .unwrap();
    let r_parent_idx = select_row_by(&mut sidebar, |r| r.thread_id() == Some("r-parent"));
    sidebar
        .handle_mouse(
            left_click(4, sidebar.row_screen_y(r_parent_idx).unwrap()),
            &mut hub,
        )
        .unwrap();
    assert_state_unchanged(&sidebar);

    // 3. h/Left and l/Right on parent and child threads (including indirect select_thread from child!).
    for tid in [
        "r-parent", "r-child", "u-parent", "u-child", "s-parent", "s-child",
    ] {
        select_row_by(&mut sidebar, |r| r.thread_id() == Some(tid));
        sidebar
            .handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE), &mut hub)
            .unwrap();
        sidebar
            .handle_key(key(KeyCode::Left, KeyModifiers::NONE), &mut hub)
            .unwrap();
        assert_state_unchanged(&sidebar);
        select_row_by(&mut sidebar, |r| r.thread_id() == Some(tid));
        sidebar
            .handle_key(key(KeyCode::Char('l'), KeyModifiers::NONE), &mut hub)
            .unwrap();
        sidebar
            .handle_key(key(KeyCode::Right, KeyModifiers::NONE), &mut hub)
            .unwrap();
        assert_state_unchanged(&sidebar);
    }

    // 4. Direct select_thread while filtered must also NOT uncollapse Settled or Alpha.
    sidebar.select_thread("s-child");
    sidebar.select_thread("r-child");
    assert_state_unchanged(&sidebar);

    // 5. Clear filter -> original collapsed state is completely intact.
    sidebar
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_state_unchanged(&sidebar);
    assert!(
        !sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("r-parent"))
    );
    assert!(
        !sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("s-parent"))
    );
    assert!(
        !sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("u-child"))
    );

    // 6. Also verify an ALREADY expanded parent thread stays expanded after filtered h/chevron click.
    sidebar.expanded_threads.insert("u-parent".into());
    sidebar.rebuild_rows();
    sidebar
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar, &mut hub, "unsettled");
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    select_row_by(&mut sidebar, |r| r.thread_id() == Some("u-parent"));
    sidebar
        .handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert!(sidebar.expanded_threads.contains("u-parent"));
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let u_parent_idx = select_row_by(&mut sidebar, |r| r.thread_id() == Some("u-parent"));
    sidebar
        .handle_mouse(
            left_click(2, sidebar.row_screen_y(u_parent_idx).unwrap()),
            &mut hub,
        )
        .unwrap();
    assert!(sidebar.expanded_threads.contains("u-parent"));
    sidebar
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert!(
        sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("u-child"))
    );
}

/// Finding 1b: TreeModal Enter/h/Left/l/Right while filtering (active OR accepted) must NOT
/// mutate stored collapse state for projects or threads.
#[test]
fn tree_filtered_actions_do_not_mutate_collapse_state() {
    let snap = sample_sidebar_snapshot();
    let mut tree = TreeModal::new(snap.projects, None);
    // Collapse Alpha project (`h` on Alpha row) and collapse `r-parent`? First move to Alpha.
    // Initially `u-child` (Blocked) is auto-selected! Collapse `u-parent` via moving up then `h`.
    tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE)); // u-parent
    tree.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE)); // collapse u-parent
    // Move to Alpha project (index 0) and collapse it.
    tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE)); // Beta
    tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE)); // r-child
    tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE)); // r-parent
    tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE)); // Alpha
    tree.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE)); // collapse Alpha
    render_tree(&mut tree);

    // Search "child" (temporarily forces Alpha and u-parent open), accept search.
    tree.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    tree_type_str(&mut tree, "child");
    tree.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

    // Try Enter, l, Right, h, Left on Alpha project (first row).
    for _ in 0..10 {
        tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    }
    assert_eq!(
        tree.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        TreeOutcome::Continue
    );
    tree.handle_key(key(KeyCode::Char('l'), KeyModifiers::NONE));
    tree.handle_key(key(KeyCode::Right, KeyModifiers::NONE));
    tree.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE));
    tree.handle_key(key(KeyCode::Left, KeyModifiers::NONE));

    // Move to Beta -> u-parent -> u-child and try h/Left/l/Right on parent and child.
    for _ in 0..5 {
        tree.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        tree.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE));
        tree.handle_key(key(KeyCode::Char('l'), KeyModifiers::NONE));
        tree.handle_key(key(KeyCode::Left, KeyModifiers::NONE));
        tree.handle_key(key(KeyCode::Right, KeyModifiers::NONE));
    }

    // Clear search -> Alpha and u-parent must STILL be collapsed!
    tree.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
    term.draw(|f| tree.render(f.area(), f, Theme::detect()))
        .unwrap();
    let buf = term.backend().buffer();
    let mut text = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            text.push_str(buf[(x, y)].symbol());
        }
        text.push('\n');
    }
    assert!(
        !text.contains("Running Parent"),
        "Alpha must remain collapsed after filtered toggles:\n{text}"
    );
    assert!(
        !text.contains("Unsettled Child Note"),
        "u-parent must remain collapsed after filtered toggles:\n{text}"
    );

    // Also test an ALREADY-EXPANDED project (Gamma) and parent thread (s-parent):
    // filtered Enter/h/Left must NOT collapse them!
    let mut tree2 = TreeModal::new(sample_sidebar_snapshot().projects, None);
    tree2.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    tree_type_str(&mut tree2, "settled");
    tree2.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    // Rows: [Gamma, s-parent, s-child] (plus maybe Unsettled rows matching "settled"!)
    // Navigate to Gamma and press Enter, h, Left.
    for _ in 0..20 {
        tree2.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    }
    // Filter specifically to "gamma" so rows are strictly [Gamma, s-parent, s-child].
    tree2.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    tree2.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    tree_type_str(&mut tree2, "gamma");
    tree2.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    for _ in 0..10 {
        tree2.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    }
    tree2.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)); // Gamma project!
    tree2.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE));
    tree2.handle_key(key(KeyCode::Left, KeyModifiers::NONE));
    tree2.handle_key(key(KeyCode::Down, KeyModifiers::NONE)); // s-parent
    tree2.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE));
    tree2.handle_key(key(KeyCode::Left, KeyModifiers::NONE));
    tree2.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    term.draw(|f| tree2.render(f.area(), f, Theme::detect()))
        .unwrap();
    let buf2 = term.backend().buffer();
    let mut text2 = String::new();
    for y in 0..buf2.area.height {
        for x in 0..buf2.area.width {
            text2.push_str(buf2[(x, y)].symbol());
        }
        text2.push('\n');
    }
    assert!(
        text2.contains("Settled Parent"),
        "expanded Gamma must remain expanded after filtered Enter/h/Left:\n{text2}"
    );
    assert!(
        text2.contains("Settled Child"),
        "expanded s-parent must remain expanded after filtered h/Left:\n{text2}"
    );
}

/// Finding 2a: Sidebar Esc clearing active or accepted search keeps highlighted conversation
/// by identity where visible, otherwise restores prior visible selection (or nearest visible
/// ancestor if prior vanished).
#[test]
fn sidebar_escape_search_preserves_identity_or_restores_prior_selection() {
    let mut hub = StubHub::new(sample_sidebar_snapshot());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut hub).unwrap();

    // Case 1: Active search highlighting a visible thread (`u-plain`) keeps `u-plain` on Esc.
    sidebar.select_thread("r-parent");
    sidebar
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar, &mut hub, "plain unsettled");
    select_row_by(&mut sidebar, |r| r.thread_id() == Some("u-plain"));
    sidebar
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("u-plain")
    );

    // Case 2: Accepted search highlighting a visible thread (`r-parent`) keeps `r-parent` on Esc.
    sidebar.select_thread("u-plain");
    sidebar
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar, &mut hub, "running parent");
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    select_row_by(&mut sidebar, |r| r.thread_id() == Some("r-parent"));
    sidebar
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("r-parent")
    );

    // Case 3: Active search highlighting hidden `s-child` (inside collapsed Settled) restores prior `u-plain`.
    sidebar.select_thread("u-plain");
    sidebar
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar, &mut hub, "settled child");
    select_row_by(&mut sidebar, |r| r.thread_id() == Some("s-child"));
    sidebar
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("u-plain")
    );

    // Case 4: Accepted search highlighting hidden `s-child`, and prior `u-plain` disappears via
    // live update while filtering -> Esc selects nearest visible ancestor (`s-parent`? No, Settled is collapsed!).
    sidebar.select_thread("u-plain");
    sidebar
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar, &mut hub, "settled child");
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    select_row_by(&mut sidebar, |r| r.thread_id() == Some("s-child"));
    let mut updated = sample_sidebar_snapshot();
    updated.projects[1]
        .threads
        .retain(|t| t.meta.thread_id != "u-plain");
    sidebar.apply_snapshot(updated);
    sidebar
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert!(matches!(
        sidebar.selected_row(),
        Some(SidebarRow::Section {
            section: SidebarSection::Settled,
            collapsed: true,
            ..
        })
    ));

    // Case 5: Empty search restores prior visible selection (`u-parent`).
    sidebar.select_thread("u-parent");
    sidebar
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar, &mut hub, "no_such_thread_xyz");
    assert!(sidebar.rows.is_empty());
    sidebar
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("u-parent")
    );
}

/// Finding 2b: TreeModal Esc (and q on accepted search) keeps highlighted conversation by
/// identity where visible, otherwise restores prior visible selection (or nearest visible ancestor).
#[test]
fn tree_escape_search_preserves_identity_or_restores_prior_selection() {
    let snap = sample_sidebar_snapshot();
    let mut tree = TreeModal::new(snap.projects.clone(), None);
    // Collapse Alpha so `r-parent` is hidden when unfiltered.
    for _ in 0..10 {
        tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    }
    tree.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE)); // collapse Alpha

    // Rows with Alpha collapsed: [0: Alpha, 1: Beta, 2: u-parent, 3: u-child, 4: u-plain, 5: Gamma, 6: s-parent, 7: s-child].
    // Move to `u-plain` (index 4).
    for _ in 0..4 {
        tree.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    }
    // Helper to peek selected thread without closing.
    let current_thread =
        |t: &mut TreeModal| match t.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)) {
            TreeOutcome::Open(TreeSelection::Thread { thread_id, .. }) => Some(thread_id),
            _ => None,
        };
    assert_eq!(current_thread(&mut tree).as_deref(), Some("u-plain"));

    // Case 1: Active search highlighting visible `s-parent` (in Gamma), Esc keeps `s-parent`.
    tree.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    tree_type_str(&mut tree, "gamma");
    for _ in 0..5 {
        tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    }
    tree.handle_key(key(KeyCode::Down, KeyModifiers::NONE)); // s-parent (index 1 under Gamma)
    tree.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(current_thread(&mut tree).as_deref(), Some("s-parent"));

    // Case 2: Accepted search highlighting visible `u-plain`, q clears and keeps `u-plain`.
    tree.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    tree_type_str(&mut tree, "plain");
    tree.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    for _ in 0..5 {
        tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    }
    tree.handle_key(key(KeyCode::Down, KeyModifiers::NONE)); // u-plain (index 1 under Beta)
    tree.handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE));
    assert_eq!(current_thread(&mut tree).as_deref(), Some("u-plain"));

    // Case 3: Active search highlighting hidden `r-parent` (Alpha collapsed) restores prior `u-plain`.
    tree.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    tree_type_str(&mut tree, "alpha");
    for _ in 0..5 {
        tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    }
    tree.handle_key(key(KeyCode::Down, KeyModifiers::NONE)); // r-parent (index 1 under Alpha)
    tree.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(current_thread(&mut tree).as_deref(), Some("u-plain"));

    // Case 4: Accepted search highlighting hidden `r-parent`, prior `u-plain` deleted -> selects Alpha project (nearest visible ancestor).
    tree.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    tree_type_str(&mut tree, "alpha");
    tree.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    for _ in 0..5 {
        tree.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    }
    tree.handle_key(key(KeyCode::Down, KeyModifiers::NONE)); // r-parent (index 1 under Alpha)
    let mut updated = snap.projects;
    updated[1].threads.retain(|t| t.meta.thread_id != "u-plain");
    tree.update_projects(updated);
    tree.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    // Alpha is collapsed, so Enter toggles it open and returns Continue (not Open on an unrelated thread!).
    assert_eq!(
        tree.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        TreeOutcome::Continue
    );
    // Moving down once now lands on `r-parent` inside newly expanded Alpha.
    tree.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(current_thread(&mut tree).as_deref(), Some("r-parent"));
}

/// Finding 3: Modified keys (e.g. Ctrl+T after tree override, Ctrl+N/X/R/B/V/S/W/Q, Alt+N/Q)
/// must NOT fall through to plain letter sidebar actions, while Ctrl+C/D still quit.
#[test]
fn sidebar_and_overlay_guard_plain_letters_against_modified_keys() {
    let cfg: Config = toml::from_str(
        r#"
[shortcuts]
tree = "Alt+Y"
sidebar = "Alt+S"
review = "Alt+R"
new_side_chat = "Alt+M"
"#,
    )
    .unwrap();
    let mut hub = StubHub::new(sample_sidebar_snapshot());
    let mut sidebar = Sidebar::new(&cfg);
    sidebar.sync_initial(&mut hub).unwrap();
    sidebar.select_thread("u-plain");
    hub.requests.clear();

    for (code, mods) in [
        (KeyCode::Char('t'), KeyModifiers::CONTROL),
        (KeyCode::Char('n'), KeyModifiers::CONTROL),
        (KeyCode::Char('n'), KeyModifiers::ALT),
        (KeyCode::Char('x'), KeyModifiers::CONTROL),
        (KeyCode::Char('r'), KeyModifiers::CONTROL),
        (KeyCode::Char('b'), KeyModifiers::CONTROL),
        (KeyCode::Char('v'), KeyModifiers::CONTROL),
        (KeyCode::Char('s'), KeyModifiers::CONTROL),
        (KeyCode::Char('w'), KeyModifiers::CONTROL),
        (KeyCode::Char('q'), KeyModifiers::CONTROL),
        (KeyCode::Char('q'), KeyModifiers::ALT),
        (KeyCode::Char('j'), KeyModifiers::CONTROL),
        (KeyCode::Char('k'), KeyModifiers::CONTROL),
        (KeyCode::Char('h'), KeyModifiers::CONTROL),
        (KeyCode::Char('l'), KeyModifiers::CONTROL),
        (KeyCode::Char(' '), KeyModifiers::CONTROL),
        (KeyCode::Char('/'), KeyModifiers::CONTROL),
        (KeyCode::Enter, KeyModifiers::CONTROL),
    ] {
        sidebar.handle_key(key(code, mods), &mut hub).unwrap();
    }
    assert!(
        hub.requests.is_empty(),
        "modified keys must not dispatch sidebar actions: {:?}",
        hub.requests
    );
    assert!(sidebar.modal.is_none());
    assert!(!sidebar.filter_active);
    assert!(!sidebar.should_quit);
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("u-plain")
    );

    // Ctrl+C and Ctrl+D must still quit.
    sidebar
        .handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut hub)
        .unwrap();
    assert!(sidebar.should_quit);
    sidebar.should_quit = false;
    sidebar
        .handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &mut hub)
        .unwrap();
    assert!(sidebar.should_quit);

    // Narrow left overlay also guards Ctrl+N / Alt+N / Ctrl+Q / Ctrl+T.
    let mut pane = ThreadPane::new(
        "main".into(),
        "local".into(),
        Some("u-plain".into()),
        Some("beta".into()),
        &cfg,
    );
    pane.in_tmux = false;
    let mut term = Terminal::new(TestBackend::new(72, 24)).unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();
    pane.toggle_left_sidebar(SidebarToggleMode::Show, &mut hub)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_some());
    hub.requests.clear();
    for (code, mods) in [
        (KeyCode::Char('n'), KeyModifiers::CONTROL),
        (KeyCode::Char('n'), KeyModifiers::ALT),
        (KeyCode::Char('q'), KeyModifiers::CONTROL),
        (KeyCode::Char('t'), KeyModifiers::CONTROL),
    ] {
        pane.handle_key(key(code, mods), &mut hub).unwrap();
    }
    assert!(
        pane.left_sidebar_overlay.is_some(),
        "modified q/n must not dismiss overlay"
    );
    assert!(
        hub.requests.is_empty(),
        "modified keys in overlay must not dispatch actions: {:?}",
        hub.requests
    );
}
