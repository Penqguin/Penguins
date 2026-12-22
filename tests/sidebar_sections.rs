use penguins::config::Config;
use penguins::protocol::{
    AttentionState, EnvironmentKind, EnvironmentSummary, HubClient, HubEvent, HubRequest,
    HubResponse, InteractionMode, RuntimeMode, SidebarAction, SidebarProjectNode, SidebarSnapshot,
    SidebarThreadNode, ThreadAttention, ThreadLineage, ThreadMeta,
};
use penguins::tui::sidebar::{Sidebar, SidebarRow, SidebarSection};
use penguins::tui::thread_pane::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::collections::BTreeSet;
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

fn make_meta(
    env_id: &str,
    project_id: &str,
    thread_id: &str,
    title: &str,
    settled: bool,
    active_run_id: Option<&str>,
    updated_at: Option<&str>,
) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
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
        updated_at: updated_at.map(str::to_owned),
    }
}

fn child_node(
    meta: ThreadMeta,
    parent: &str,
    side_chat: bool,
    state: AttentionState,
) -> SidebarThreadNode {
    let mut meta = meta;
    meta.parent_thread_id = Some(parent.into());
    meta.lineage = ThreadLineage {
        parent_thread_id: Some(parent.into()),
        root_thread_id: Some(parent.into()),
        relationship_to_parent: Some(if side_chat { "fork" } else { "subagent" }.into()),
        side_chat,
        workflow_step: false,
        creation_source: Some(if side_chat { "web" } else { "provider" }.into()),
    };
    SidebarThreadNode {
        meta,
        attention: ThreadAttention {
            state,
            ..Default::default()
        },
        children: Vec::new(),
    }
}

fn classification_snapshot() -> SidebarSnapshot {
    // Project alpha: has active jobs (running-descendant + blocked-active)
    let mut running_desc_root = make_meta(
        "local",
        "alpha",
        "r-desc",
        "Parent Idle Desc Run",
        true,
        None,
        Some("2026-12-19T00:01:00Z"),
    );
    running_desc_root.branch = Some("feat/desc".into());
    let running_desc_child = child_node(
        make_meta(
            "local",
            "alpha",
            "r-desc-child",
            "Active Child Job",
            false,
            Some("run-child"),
            Some("2026-12-19T00:05:00Z"),
        ),
        "r-desc",
        false,
        AttentionState::Working,
    );
    let r_desc = SidebarThreadNode {
        meta: running_desc_root,
        attention: ThreadAttention::default(),
        children: vec![running_desc_child],
    };

    let r_blocked_active = SidebarThreadNode {
        meta: make_meta(
            "local",
            "alpha",
            "r-blocked",
            "Blocked Active",
            true,
            Some("run-blk"),
            Some("2026-12-19T00:02:00Z"),
        ),
        attention: ThreadAttention {
            state: AttentionState::Blocked,
            ..Default::default()
        },
        children: Vec::new(),
    };

    // Project beta: NO active jobs (only unsettled + settled)
    let u_blocked = SidebarThreadNode {
        meta: make_meta(
            "local",
            "beta",
            "u-blocked",
            "Needs Approval",
            false,
            None,
            Some("2026-12-19T00:01:00Z"),
        ),
        attention: ThreadAttention {
            state: AttentionState::Blocked,
            ..Default::default()
        },
        children: Vec::new(),
    };
    let u_failed = SidebarThreadNode {
        meta: make_meta(
            "local",
            "beta",
            "u-failed",
            "Failed CI",
            true,
            None,
            Some("2026-12-19T00:03:00Z"),
        ),
        attention: ThreadAttention {
            state: AttentionState::Failed,
            ..Default::default()
        },
        children: Vec::new(),
    };
    let u_unread_child_meta = {
        let mut m = make_meta(
            "local",
            "beta",
            "u-side-unread",
            "Unread Side Note",
            true,
            None,
            Some("2026-12-19T00:04:00Z"),
        );
        m.branch = Some("fix/auth".into());
        m
    };
    let u_unread_parent = SidebarThreadNode {
        meta: make_meta(
            "local",
            "beta",
            "u-parent-unread",
            "Settled Parent Unread Child",
            true,
            None,
            Some("2026-12-19T00:00:00Z"),
        ),
        attention: ThreadAttention::default(),
        children: vec![child_node(
            u_unread_child_meta,
            "u-parent-unread",
            true,
            AttentionState::DoneUnread,
        )],
    };
    let u_deferred = SidebarThreadNode {
        meta: make_meta(
            "local",
            "beta",
            "u-deferred",
            "Deferred Prompt",
            true,
            None,
            Some("2026-12-19T00:06:00Z"),
        ),
        attention: ThreadAttention {
            state: AttentionState::Idle,
            has_deferred: true,
            deferred_request_ids: vec!["req-1".into()],
            ..Default::default()
        },
        children: Vec::new(),
    };
    let u_queued = SidebarThreadNode {
        meta: make_meta(
            "local",
            "beta",
            "u-queued",
            "Queued Followup",
            true,
            None,
            Some("2026-12-19T00:07:00Z"),
        ),
        attention: ThreadAttention {
            state: AttentionState::Idle,
            queued_count: 1,
            ..Default::default()
        },
        children: Vec::new(),
    };
    let u_idle_unsettled = SidebarThreadNode {
        meta: make_meta(
            "local",
            "beta",
            "u-idle",
            "Idle Unsettled",
            false,
            None,
            Some("2026-12-19T00:09:00Z"),
        ),
        attention: ThreadAttention::default(),
        children: Vec::new(),
    };
    let s_old = SidebarThreadNode {
        meta: make_meta(
            "local",
            "beta",
            "s-old",
            "Old Settled",
            true,
            None,
            Some("2026-12-18T00:00:00Z"),
        ),
        attention: ThreadAttention::default(),
        children: Vec::new(),
    };
    let s_new = SidebarThreadNode {
        meta: make_meta(
            "local",
            "beta",
            "s-new",
            "Recent Settled",
            true,
            None,
            Some("2026-12-19T00:08:00Z"),
        ),
        attention: ThreadAttention::default(),
        children: Vec::new(),
    };

    // Project gamma: remote environment with one running root and one settled root
    let remote_run = SidebarThreadNode {
        meta: make_meta(
            "remote",
            "gamma",
            "rem-run",
            "Remote Worker",
            false,
            Some("run-rem"),
            Some("2026-12-19T00:02:00Z"),
        ),
        attention: ThreadAttention {
            state: AttentionState::Working,
            ..Default::default()
        },
        children: Vec::new(),
    };
    let remote_settled = SidebarThreadNode {
        meta: make_meta(
            "remote",
            "gamma",
            "rem-set",
            "Remote Archive",
            true,
            None,
            Some("2026-12-18T12:00:00Z"),
        ),
        attention: ThreadAttention::default(),
        children: Vec::new(),
    };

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
                label: "Mini".into(),
                kind: EnvironmentKind::Remote,
                connected: true,
                ssh_host: Some("mini.local".into()),
            },
        ],
        projects: vec![
            SidebarProjectNode {
                env_id: "local".into(),
                id: "alpha".into(),
                title: "Alpha".into(),
                workspace_root: "/tmp/alpha".into(),
                threads: vec![r_desc, r_blocked_active],
            },
            SidebarProjectNode {
                env_id: "local".into(),
                id: "beta".into(),
                title: "Beta".into(),
                workspace_root: "/tmp/beta".into(),
                threads: vec![
                    u_idle_unsettled,
                    u_queued,
                    u_deferred,
                    u_unread_parent,
                    u_failed,
                    u_blocked,
                    s_old,
                    s_new,
                ],
            },
            SidebarProjectNode {
                env_id: "remote".into(),
                id: "gamma".into(),
                title: "Gamma".into(),
                workspace_root: "/tmp/gamma".into(),
                threads: vec![remote_run, remote_settled],
            },
        ],
        ..Default::default()
    }
}

#[test]
fn three_sections_per_env_exact_once_classification_and_priority_order() {
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.apply_snapshot(classification_snapshot());

    // Local has Running(2) with ONLY project Alpha, Unsettled(6) flat, Settled(2) collapsed.
    // Remote has Running(1) with project Gamma, Unsettled(0), Settled(1) collapsed.
    let section_rows: Vec<(&str, SidebarSection, usize, bool)> = sidebar
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::Section {
                env_id,
                section,
                count,
                collapsed,
                ..
            } => Some((env_id.as_str(), *section, *count, *collapsed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        section_rows,
        vec![
            ("local", SidebarSection::Running, 2, false),
            ("local", SidebarSection::Unsettled, 6, false),
            ("local", SidebarSection::Settled, 2, true),
            ("remote", SidebarSection::Running, 1, false),
            ("remote", SidebarSection::Unsettled, 0, false),
            ("remote", SidebarSection::Settled, 1, true),
        ]
    );

    // Running dropdowns ONLY include projects with active jobs (Alpha and Gamma, NEVER Beta).
    let running_projects: Vec<(&str, &str, usize)> = sidebar
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::Project {
                env_id,
                project_id,
                count,
                ..
            } => Some((env_id.as_str(), project_id.as_str(), *count)),
            _ => None,
        })
        .collect();
    assert_eq!(
        running_projects,
        vec![("local", "alpha", 2), ("remote", "gamma", 1)]
    );

    // Verify local Running order: Blocked Active before Working descendant root.
    let local_running_ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::Thread {
                env_id,
                section: SidebarSection::Running,
                depth: 0,
                meta,
                ..
            } if env_id == "local" => Some(meta.thread_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(local_running_ids, vec!["r-blocked", "r-desc"]);

    // Verify local Unsettled order: Blocked > Failed > Unread (subtree) > Deferred/Queued (latest) > Idle unsettled.
    let local_unsettled_ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::Thread {
                env_id,
                section: SidebarSection::Unsettled,
                depth: 0,
                meta,
                ..
            } if env_id == "local" => Some(meta.thread_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        local_unsettled_ids,
        vec![
            "u-blocked",
            "u-failed",
            "u-parent-unread",
            "u-queued",
            "u-deferred",
            "u-idle",
        ]
    );

    // Settled starts collapsed, so settled threads are hidden until expanded.
    assert!(!sidebar.rows.iter().any(|r| matches!(
        r,
        SidebarRow::Thread {
            section: SidebarSection::Settled,
            ..
        }
    )));

    // Render and confirm compact project context on flat Unsettled rows.
    let mut term = Terminal::new(TestBackend::new(48, 30)).unwrap();
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let screen = buffer_text(&term);
    assert!(screen.contains("Running (2)"), "{screen}");
    assert!(screen.contains("Alpha (2)"), "{screen}");
    assert!(screen.contains("Unsettled (6)"), "{screen}");
    assert!(screen.contains("Settled (2)"), "{screen}");
    assert!(screen.contains("· Beta"), "{screen}");
    // Collapsed parent row in Unsettled shows descendant unread badge ● and queued/deferred.
    assert!(screen.contains("Settled Parent Unread"), "{screen}");
    assert!(screen.contains("(def)"), "{screen}");
    assert!(screen.contains("+1"), "{screen}");

    // Expand local and remote Settled and verify order (newest first) and exact-once classification.
    sidebar.set_section_collapsed("local", SidebarSection::Settled, false);
    sidebar.set_section_collapsed("remote", SidebarSection::Settled, false);
    sidebar.rebuild_rows();
    let local_settled_ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::Thread {
                env_id,
                section: SidebarSection::Settled,
                depth: 0,
                meta,
                ..
            } if env_id == "local" => Some(meta.thread_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(local_settled_ids, vec!["s-new", "s-old"]);

    // Verify no root appears in more than one section.
    let mut seen = BTreeSet::new();
    for row in &sidebar.rows {
        if let SidebarRow::Thread {
            env_id,
            depth: 0,
            meta,
            ..
        } = row
        {
            assert!(
                seen.insert((env_id.clone(), meta.thread_id.clone())),
                "duplicate root {}",
                meta.thread_id
            );
        }
    }
    assert_eq!(seen.len(), 12);
}

#[test]
fn search_filters_all_sections_preserves_collapse_and_shows_empty_message() {
    let mut snap = classification_snapshot();
    // Single env so we focus purely on section behavior.
    snap.environments.truncate(1);
    snap.projects.retain(|p| p.env_id == "local");
    let mut hub = StubHub::new(snap);
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut hub).unwrap();

    // Manually collapse Running project Alpha before searching.
    sidebar
        .collapsed_projects
        .insert(("local".into(), "alpha".into()));
    sidebar.rebuild_rows();
    assert!(!sidebar.rows.iter().any(|r| r.thread_id() == Some("r-desc")));
    assert!(sidebar.is_section_collapsed("local", SidebarSection::Settled));

    // Search a settled thread title -> Settled expands temporarily and shows it!
    sidebar
        .handle_key(key(KeyCode::Char('/')), &mut hub)
        .unwrap();
    for ch in "recent settled".chars() {
        sidebar
            .handle_key(key(KeyCode::Char(ch)), &mut hub)
            .unwrap();
    }
    assert!(sidebar.rows.iter().any(|r| r.thread_id() == Some("s-new")));
    sidebar.handle_key(key(KeyCode::Esc), &mut hub).unwrap();
    // Collapse state preserved on clear!
    assert!(sidebar.is_section_collapsed("local", SidebarSection::Settled));
    assert!(
        sidebar
            .collapsed_projects
            .contains(&("local".into(), "alpha".into()))
    );
    assert!(!sidebar.rows.iter().any(|r| r.thread_id() == Some("s-new")));
    assert!(!sidebar.rows.iter().any(|r| r.thread_id() == Some("r-desc")));

    // Combined project + status filter: `beta is:failed`
    sidebar.filter_query = "beta is:failed".into();
    sidebar.rebuild_rows();
    let ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(SidebarRow::thread_id)
        .collect();
    assert_eq!(ids, vec!["u-failed"]);

    // `is:running` includes blocked active (`r-blocked`) and active descendant (`r-desc-child`)
    // even though project Alpha was collapsed; parent `r-desc` shown as ancestry!
    sidebar.filter_query = "is:running".into();
    sidebar.rebuild_rows();
    let ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(SidebarRow::thread_id)
        .collect();
    assert_eq!(ids, vec!["r-blocked", "r-desc", "r-desc-child"]);

    // `is:settled` excludes threads with `settled: true` that have unresolved attention.
    sidebar.filter_query = "is:settled".into();
    sidebar.rebuild_rows();
    let ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(SidebarRow::thread_id)
        .collect();
    assert_eq!(ids, vec!["s-new", "s-old"]);

    // `is:unsettled` includes idle unsettled AND settled-with-attention, excludes running & settled.
    sidebar.filter_query = "is:unsettled".into();
    sidebar.rebuild_rows();
    let ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(SidebarRow::thread_id)
        .collect();
    assert_eq!(
        ids,
        vec![
            "u-blocked",
            "u-failed",
            "u-parent-unread",
            "u-queued",
            "u-deferred",
            "u-idle",
        ]
    );

    // Branch + status filter matches nested child side chat and shows its parent ancestry.
    sidebar.filter_query = "fix/auth is:unread is:side".into();
    sidebar.rebuild_rows();
    let ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(SidebarRow::thread_id)
        .collect();
    assert_eq!(ids, vec!["u-parent-unread", "u-side-unread"]);

    // `is:blocked` matches both blocked-active and blocked-unsettled.
    sidebar.filter_query = "is:blocked".into();
    sidebar.rebuild_rows();
    let ids: Vec<&str> = sidebar
        .rows
        .iter()
        .filter_map(SidebarRow::thread_id)
        .collect();
    assert_eq!(ids, vec!["r-blocked", "u-blocked"]);

    // Empty search results render clear message.
    sidebar.filter_query = "doesnotexist".into();
    sidebar.rebuild_rows();
    assert!(sidebar.rows.is_empty());
    let mut term = Terminal::new(TestBackend::new(40, 12)).unwrap();
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let screen = buffer_text(&term);
    assert!(
        screen.contains("No matches for \"doesnotexist\""),
        "{screen}"
    );

    // Clearing restores exact prior collapse choices.
    sidebar.handle_key(key(KeyCode::Esc), &mut hub).unwrap();
    assert!(sidebar.is_section_collapsed("local", SidebarSection::Settled));
    assert!(
        sidebar
            .collapsed_projects
            .contains(&("local".into(), "alpha".into()))
    );
}

#[test]
fn selection_persists_by_identity_across_section_move_and_n_works_without_active_jobs() {
    let mut snap = classification_snapshot();
    snap.environments.truncate(1);
    snap.projects.retain(|p| p.env_id == "local");
    let mut hub = StubHub::new(snap.clone());
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut hub).unwrap();

    // Select `r-blocked` in Running.
    sidebar.select_thread("r-blocked");
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("r-blocked")
    );

    // Live update stops its run -> moves from Running to Unsettled; selection follows by identity!
    let mut updated = snap.clone();
    updated.projects[0].threads[1].meta.active_run_id = None;
    updated.projects[0].threads[1].meta.settled = false;
    sidebar.apply_snapshot(updated);
    assert!(matches!(
        sidebar.selected_row(),
        Some(SidebarRow::Thread {
            section: SidebarSection::Unsettled,
            meta,
            ..
        }) if meta.thread_id == "r-blocked"
    ));

    // With zero active jobs (only settled threads), Running (0) has no project dropdowns
    // and pressing `n` from Running (0) still dispatches NewThread!
    let no_active = SidebarSnapshot {
        environments: vec![EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }],
        projects: vec![SidebarProjectNode {
            env_id: "local".into(),
            id: "solo".into(),
            title: "Solo".into(),
            workspace_root: "/tmp/solo".into(),
            threads: vec![SidebarThreadNode {
                meta: make_meta("local", "solo", "s1", "Done", true, None, None),
                attention: ThreadAttention::default(),
                children: Vec::new(),
            }],
        }],
        ..Default::default()
    };
    let mut hub2 = StubHub::new(no_active.clone());
    let mut sidebar2 = Sidebar::new(&Config::default());
    sidebar2.sync_initial(&mut hub2).unwrap();
    assert!(
        !sidebar2
            .rows
            .iter()
            .any(|r| matches!(r, SidebarRow::Project { .. }))
    );
    assert!(matches!(
        sidebar2.selected_row(),
        Some(SidebarRow::Section {
            section: SidebarSection::Running,
            count: 0,
            ..
        })
    ));
    sidebar2
        .handle_key(key(KeyCode::Char('n')), &mut hub2)
        .unwrap();
    assert!(hub2.requests.iter().any(|r| matches!(
        r,
        HubRequest::SidebarAction(SidebarAction::NewThread {
            env_id,
            project_id,
            show_startup_art: false,
        })
        if env_id == "local" && project_id == "solo"
    )));

    // Narrow sidebar overlay parity: Settled stays collapsed even when current thread is settled,
    // and `n` still opens New chat from Running (0).
    let mut pane = ThreadPane::new(
        "main".into(),
        "local".into(),
        Some("s1".into()),
        Some("solo".into()),
        &Config::default(),
    );
    let mut narrow = Terminal::new(TestBackend::new(72, 24)).unwrap();
    narrow.draw(|f| pane.render(f, f.area())).unwrap();
    pane.in_tmux = false;
    pane.toggle_left_sidebar(penguins::protocol::SidebarToggleMode::Show, &mut hub2)
        .unwrap();
    let overlay = pane.left_sidebar_overlay.as_ref().unwrap();
    assert!(overlay.is_section_collapsed("local", SidebarSection::Settled));
    pane.handle_key(key(KeyCode::Char('n')), &mut hub2).unwrap();
    assert!(pane.left_sidebar_overlay.is_none());
    assert_eq!(pane.thread_id, None);
    assert_eq!(pane.project_id.as_deref(), Some("solo"));
}

#[test]
fn mouse_and_keyboard_toggle_sections_projects_and_thread_chevrons() {
    let mut snap = classification_snapshot();
    snap.environments.truncate(1);
    snap.projects.retain(|p| p.env_id == "local");
    let mut hub = StubHub::new(snap);
    let mut sidebar = Sidebar::new(&Config::default());
    sidebar.sync_initial(&mut hub).unwrap();

    let mut term = Terminal::new(TestBackend::new(48, 24)).unwrap();
    term.draw(|f| sidebar.render(f, f.area())).unwrap();

    // Left-click Settled section header expands it and hides collapsed badges; click again collapses.
    let settled_idx = sidebar
        .rows
        .iter()
        .position(|r| {
            matches!(
                r,
                SidebarRow::Section {
                    section: SidebarSection::Settled,
                    ..
                }
            )
        })
        .unwrap();
    let y = sidebar.row_screen_y(settled_idx).unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 3,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    sidebar.handle_mouse(click, &mut hub).unwrap();
    assert!(!sidebar.is_section_collapsed("local", SidebarSection::Settled));
    sidebar.handle_mouse(click, &mut hub).unwrap();
    assert!(sidebar.is_section_collapsed("local", SidebarSection::Settled));

    // Left-click chevron of `r-desc` in Running expands its child `r-desc-child`.
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let desc_idx = sidebar
        .rows
        .iter()
        .position(|r| r.thread_id() == Some("r-desc"))
        .unwrap();
    let desc_y = sidebar.row_screen_y(desc_idx).unwrap();
    let chevron_click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 4, // Running depth 0 indent is 4 spaces, chevron starts at col 4
        row: desc_y,
        modifiers: KeyModifiers::NONE,
    };
    sidebar.handle_mouse(chevron_click, &mut hub).unwrap();
    assert!(
        sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("r-desc-child"))
    );

    // Keyboard `h` on child collapses parent; `l` re-expands.
    sidebar.select_thread("r-desc-child");
    sidebar
        .handle_key(key(KeyCode::Char('h')), &mut hub)
        .unwrap();
    assert!(
        !sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("r-desc-child"))
    );
    assert_eq!(
        sidebar.selected_row().and_then(SidebarRow::thread_id),
        Some("r-desc")
    );
    sidebar
        .handle_key(key(KeyCode::Char('l')), &mut hub)
        .unwrap();
    assert!(
        sidebar
            .rows
            .iter()
            .any(|r| r.thread_id() == Some("r-desc-child"))
    );

    // Collapse Running project Alpha via `h` on collapsed parent -> shows compact badges (! and spinner).
    sidebar.select_thread("r-desc");
    sidebar
        .handle_key(key(KeyCode::Char('h')), &mut hub)
        .unwrap(); // collapse r-desc
    sidebar
        .handle_key(key(KeyCode::Char('h')), &mut hub)
        .unwrap(); // collapse Alpha
    assert!(
        sidebar
            .collapsed_projects
            .contains(&("local".into(), "alpha".into()))
    );
    term.draw(|f| sidebar.render(f, f.area())).unwrap();
    let screen = buffer_text(&term);
    let alpha_line = screen.lines().find(|l| l.contains("Alpha (2)")).unwrap();
    assert!(alpha_line.contains('!'), "{alpha_line}");
}
