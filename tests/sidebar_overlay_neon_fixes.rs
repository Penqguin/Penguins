//! Regression tests for Neon findings 4 & 5: narrow left overlay mouse parity/errors,
//! stale collapsed project ancestor selection, next-blocked clearing filter, and live updates.

mod review_support;

use penguins::config::Config;
use penguins::env::{ProjectRecord, ThreadShellRecord};
use penguins::protocol::*;
use penguins::state::WorkspaceState;
use penguins::tui::sidebar::{Sidebar, SidebarRow, SidebarSection};
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::ThreadPane;
use penguins::tui::tree::{TreeModal, TreeOutcome, TreeSelection};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use review_support::*;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct StateFileGuard(PathBuf);
impl Drop for StateFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("lock"));
    }
}

struct StubHub {
    next_blocked: Option<HubResponse>,
    snapshot: SidebarSnapshot,
}

impl StubHub {
    fn new(snapshot: SidebarSnapshot) -> Self {
        Self {
            next_blocked: None,
            snapshot,
        }
    }
}

impl HubClient for StubHub {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        match req {
            HubRequest::SubscribeSidebar | HubRequest::GetSidebarSnapshot => {
                Ok(HubResponse::Sidebar(self.snapshot.clone()))
            }
            HubRequest::SidebarAction(SidebarAction::NextBlocked { .. }) => Ok(self
                .next_blocked
                .take()
                .unwrap_or(HubResponse::NoBlockedThreads)),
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

/// Finding 4: Narrow left overlay double-click on existing same side chat (p1, s1) must
/// dismiss overlay and focus side chat like Enter even if switch short-circuits, AND
/// overlay mouse errors must propagate.
#[test]
fn narrow_overlay_double_click_side_chat_parity_and_error_propagation() {
    let path = temp_state_path("overlay-dblclick");
    let _guard = StateFileGuard(path.clone());
    let p1 = make_meta("local", "proj", "p1", "Parent One");
    let p2 = make_meta("local", "proj", "p2", "Parent Two");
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
    }));

    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    }));
    let mut pane = ThreadPane::new_with_state(
        "main".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.in_tmux = false;
    pane.sync_initial(&mut client).unwrap();
    pane.open_parent_with_side_chat("local".into(), "p1".into(), "s1".into(), &mut client)
        .unwrap();

    // Narrow viewport (72 cols): side chat is open as overlay; dismiss & unfocus it.
    let mut term = Terminal::new(TestBackend::new(72, 24)).unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();
    pane.side_chat.overlay_dismissed = true;
    pane.side_chat.focused = false;

    // Open narrow left overlay and expand p1 so s1 is visible.
    pane.toggle_left_sidebar(SidebarToggleMode::Show, &mut client)
        .unwrap();
    pane.left_sidebar_overlay
        .as_mut()
        .unwrap()
        .expanded_threads
        .insert("p1".into());
    pane.left_sidebar_overlay.as_mut().unwrap().rebuild_rows();
    term.draw(|f| pane.render(f, f.area())).unwrap();

    let s1_idx = pane
        .left_sidebar_overlay
        .as_ref()
        .unwrap()
        .rows
        .iter()
        .position(|r| r.thread_id() == Some("s1"))
        .unwrap();
    let s1_y = pane
        .left_sidebar_overlay
        .as_ref()
        .unwrap()
        .row_screen_y(s1_idx)
        .unwrap();
    let click = left_click(10, s1_y);
    pane.handle_mouse(click, &mut client).unwrap();
    pane.handle_mouse(click, &mut client).unwrap();

    assert!(
        pane.left_sidebar_overlay.is_none(),
        "double-click on same (p1, s1) must dismiss left overlay"
    );
    assert!(pane.side_chat.open);
    assert!(!pane.side_chat.overlay_dismissed);
    assert!(pane.side_chat.focused);
    assert_eq!(pane.side_chat.selected_id.as_deref(), Some("s1"));

    // Error propagation: double-clicking p2 when Hub SubscribeThread and SidebarAction::Open fail.
    pane.toggle_left_sidebar(SidebarToggleMode::Show, &mut client)
        .unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();
    let p2_idx = pane
        .left_sidebar_overlay
        .as_ref()
        .unwrap()
        .rows
        .iter()
        .position(|r| r.thread_id() == Some("p2"))
        .unwrap();
    let p2_y = pane
        .left_sidebar_overlay
        .as_ref()
        .unwrap()
        .row_screen_y(p2_idx)
        .unwrap();
    let mut failing = RecordingClient {
        requests: Vec::new(),
        responses: [Err("overlay boom 1".into()), Err("overlay boom 2".into())]
            .into_iter()
            .collect(),
        fallback: Box::new(client),
    };
    let p2_click = left_click(10, p2_y);
    failing.requests.clear();
    let first = pane.handle_mouse(p2_click, &mut failing);
    assert!(first.is_ok(), "single click must not fail: {first:?}");
    let second = pane.handle_mouse(p2_click, &mut failing);
    assert!(
        second.is_err(),
        "double-click Hub error must propagate from handle_mouse"
    );
}

/// Finding 5a: Stale collapsed project hiding selected chat on Unsettled -> Running selects
/// meaningful collapsed ancestor rather than an unrelated index, preserving user preferences.
#[test]
fn stale_collapsed_project_on_unsettled_to_running_selects_collapsed_ancestor() {
    let base_snap = SidebarSnapshot {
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
                threads: vec![node(
                    "alpha",
                    "a-1",
                    "Alpha Task",
                    false,
                    None,
                    AttentionState::Idle,
                    Vec::new(),
                )],
            },
            SidebarProjectNode {
                env_id: "local".into(),
                id: "beta".into(),
                title: "Beta".into(),
                workspace_root: "/tmp/beta".into(),
                threads: vec![
                    node(
                        "beta",
                        "b-1",
                        "Beta One",
                        false,
                        None,
                        AttentionState::Idle,
                        Vec::new(),
                    ),
                    node(
                        "beta",
                        "b-2",
                        "Beta Two",
                        false,
                        None,
                        AttentionState::Idle,
                        Vec::new(),
                    ),
                ],
            },
        ],
        ..SidebarSnapshot::default()
    };

    let mut hub = StubHub::new(base_snap.clone());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut hub).unwrap();

    // Stale collapse preference left over from when Alpha previously had a running job.
    sidebar
        .collapsed_projects
        .insert(("local".into(), "alpha".into()));
    sidebar.select_thread("a-1");
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("a-1")
    );

    // Live update: `a-1` starts running -> moves from Unsettled to Running under collapsed Alpha.
    let mut running_snap = base_snap;
    running_snap.projects[0].threads[0].meta.active_run_id = Some("run-a1".into());
    running_snap.projects[0].threads[0].attention.state = AttentionState::Working;
    sidebar.apply_snapshot(running_snap);

    assert!(
        sidebar
            .collapsed_projects
            .contains(&("local".into(), "alpha".into())),
        "user collapse preference must be preserved"
    );
    assert!(
        matches!(
            sidebar.selected_row(),
            Some(SidebarRow::Project {
                env_id,
                project_id,
                collapsed: true,
                ..
            }) if env_id == "local" && project_id == "alpha"
        ),
        "expected collapsed Alpha ancestor selected, got {:?}",
        sidebar.selected_row()
    );
}

/// Finding 5b: Pressing `b` (NextBlocked) clears active/accepted filter so the selected
/// blocked chat is shown and expanded. `NoBlockedThreads` preserves the filter.
#[test]
fn next_blocked_clears_active_filter_and_reveals_blocked_chat() {
    let mut hub = StubHub::new(sample_sidebar_snapshot());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut hub).unwrap();

    // Collapse Beta's Unsettled section and keep `u-parent` collapsed.
    sidebar.set_section_collapsed("local", SidebarSection::Unsettled, true);
    sidebar.rebuild_rows();
    // Apply an accepted filter that hides `u-child` completely.
    sidebar
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar, &mut hub, "plain unsettled");
    sidebar
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert!(
        !sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("u-child"))
    );

    // NoBlockedThreads keeps filter intact.
    hub.next_blocked = Some(HubResponse::NoBlockedThreads);
    sidebar
        .handle_key(key(KeyCode::Char('b'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_eq!(sidebar.filter_query, "plain unsettled");

    // NextBlockedResult clears filter, expands Unsettled + `u-parent`, and selects `u-child`.
    hub.next_blocked = Some(HubResponse::NextBlockedResult {
        env_id: "local".into(),
        thread_id: "u-child".into(),
        expand_ancestors: vec!["u-parent".into()],
    });
    sidebar
        .handle_key(key(KeyCode::Char('b'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert!(!sidebar.filter_active);
    assert!(sidebar.filter_query.is_empty());
    assert!(sidebar.expanded_threads.contains("u-parent"));
    assert!(!sidebar.is_section_collapsed("local", SidebarSection::Unsettled));
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("u-child")
    );
}

/// Additional live-update identity & ancestor checks:
/// - Unsettled -> Settled (collapsed default) selects collapsed Settled section.
/// - Deleted child in TreeModal selects its parent thread rather than an unrelated index.
#[test]
fn live_update_movement_and_deletion_select_meaningful_ancestors() {
    // 1. Sidebar: Unsettled -> Settled (collapsed by default) selects collapsed Settled section.
    let base = sample_sidebar_snapshot();
    let mut hub = StubHub::new(base.clone());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut hub).unwrap();
    sidebar.select_thread("u-plain");
    let mut settled_snap = base.clone();
    settled_snap.projects[1].threads[1].meta.settled = true;
    sidebar.apply_snapshot(settled_snap);
    assert!(sidebar.is_section_collapsed("local", SidebarSection::Settled));
    assert!(
        matches!(
            sidebar.selected_row(),
            Some(SidebarRow::Section {
                section: SidebarSection::Settled,
                collapsed: true,
                ..
            })
        ),
        "expected collapsed Settled ancestor selected, got {:?}",
        sidebar.selected_row()
    );

    // 2. Sidebar: Reorder projects while filtered + clear search preserves highlighted identity.
    let mut sidebar2 = Sidebar::new(&Config::default());
    sidebar2.apply_snapshot(base.clone());
    sidebar2.select_thread("u-plain");
    sidebar2
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut hub)
        .unwrap();
    type_str(&mut sidebar2, &mut hub, "parent");
    select_row_by(&mut sidebar2, |r| r.thread_id() == Some("u-parent"));
    let mut reordered = base.clone();
    reordered.projects.reverse();
    sidebar2.apply_snapshot(reordered);
    assert_eq!(
        sidebar2.selected_row().and_then(SidebarRow::thread_id),
        Some("u-parent")
    );
    sidebar2
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut hub)
        .unwrap();
    assert_eq!(
        sidebar2.selected_row().and_then(SidebarRow::thread_id),
        Some("u-parent")
    );

    // 3. TreeModal: Selected child deleted by live update selects its parent thread.
    let mut tree = TreeModal::new(base.projects.clone(), None);
    // Initial selection is `u-child` (Blocked).
    let mut without_child = base.projects;
    without_child[1].threads[0].children.clear();
    tree.update_projects(without_child);
    assert_eq!(
        tree.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        TreeOutcome::Open(TreeSelection::Thread {
            env_id: "local".into(),
            thread_id: "u-parent".into(),
        })
    );
}
