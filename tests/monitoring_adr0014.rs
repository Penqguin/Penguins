use penguins::config::Config;
use penguins::protocol::{
    AttentionState, HubClient, HubEvent, HubRequest, HubResponse, InteractionMode, RuntimeMode,
    SidebarProjectNode, SidebarThreadNode, ThreadAttention, ThreadCommand, ThreadLineage,
    ThreadMeta,
};
use penguins::theme::Theme;
use penguins::tui::thread_search::{MonitoringSummary, SearchQuery};
use penguins::tui::tree::{TreeModal, TreeOutcome, TreeSelection};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::{Duration, Instant};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[allow(clippy::too_many_arguments)]
fn meta(
    env: &str,
    id: &str,
    proj: &str,
    title: &str,
    branch: &str,
    active_run: Option<&str>,
    settled: bool,
    lineage: ThreadLineage,
) -> ThreadMeta {
    ThreadMeta {
        env_id: env.into(),
        thread_id: id.into(),
        project_id: proj.into(),
        title: title.into(),
        status: if active_run.is_some() {
            "running"
        } else {
            "idle"
        }
        .into(),
        active_run_id: active_run.map(str::to_owned),
        parent_thread_id: lineage.parent_thread_id.clone(),
        lineage,
        worktree_path: None,
        branch: Some(branch.into()),
        model: None,
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        settled,
        updated_at: Some("2026-12-20T00:00:00.000Z".into()),
    }
}

fn fixture_projects() -> Vec<SidebarProjectNode> {
    let blocked_side = SidebarThreadNode {
        meta: meta(
            "local",
            "side-1",
            "alpha",
            "Blocked Side",
            "feat/ui",
            None,
            false,
            ThreadLineage {
                parent_thread_id: Some("root-alpha".into()),
                root_thread_id: Some("root-alpha".into()),
                side_chat: true,
                ..ThreadLineage::default()
            },
        ),
        attention: ThreadAttention {
            state: AttentionState::Blocked,
            ..ThreadAttention::default()
        },
        children: Vec::new(),
    };
    let running_sub = SidebarThreadNode {
        meta: meta(
            "local",
            "sub-1",
            "alpha",
            "Running Subagent",
            "feat/api",
            Some("run-sub-1"),
            false,
            ThreadLineage {
                parent_thread_id: Some("root-alpha".into()),
                root_thread_id: Some("root-alpha".into()),
                relationship_to_parent: Some("subagent".into()),
                creation_source: Some("provider".into()),
                ..ThreadLineage::default()
            },
        ),
        attention: ThreadAttention {
            state: AttentionState::Working,
            ..ThreadAttention::default()
        },
        children: Vec::new(),
    };
    let root_alpha = SidebarThreadNode {
        meta: meta(
            "local",
            "root-alpha",
            "alpha",
            "Alpha Root",
            "main",
            None,
            false,
            ThreadLineage::default(),
        ),
        attention: ThreadAttention {
            state: AttentionState::Idle,
            bubbled_blocked: true, // highlighted by blocked_side; NOT an extra running/blocked job
            ..ThreadAttention::default()
        },
        children: vec![blocked_side, running_sub],
    };
    let settled_beta = SidebarThreadNode {
        meta: meta(
            "local",
            "root-beta",
            "beta",
            "Beta Settled",
            "release/1",
            None,
            true,
            ThreadLineage::default(),
        ),
        attention: ThreadAttention::default(),
        children: Vec::new(),
    };
    vec![
        SidebarProjectNode {
            env_id: "local".into(),
            id: "alpha".into(),
            title: "Alpha".into(),
            workspace_root: "/tmp/alpha".into(),
            threads: vec![root_alpha],
        },
        SidebarProjectNode {
            env_id: "local".into(),
            id: "beta".into(),
            title: "Beta".into(),
            workspace_root: "/tmp/beta".into(),
            threads: vec![settled_beta],
        },
    ]
}

#[test]
fn monitoring_derives_exact_counts_filters_by_project_branch_attention_and_survives_reorder() {
    let projects = fixture_projects();
    let full = MonitoringSummary::from_projects(&projects, &SearchQuery::parse(""));
    assert_eq!(
        full.running_jobs, 1,
        "only sub-1 is running (no double count)"
    );
    assert_eq!(
        full.blocked, 1,
        "bubbled_blocked parent must not double count"
    );
    assert_eq!(full.failed, 0);
    assert_eq!(full.unread, 0);
    assert_eq!(
        full.unsettled_roots, 0,
        "root-alpha has running descendant -> Running section"
    );
    assert_eq!(full.settled_roots, 1);
    assert_eq!(full.visible_threads, 4);

    // Filter by project, branch, side, subagent, settled
    let by_proj = MonitoringSummary::from_projects(&projects, &SearchQuery::parse("project:beta"));
    assert_eq!(by_proj.visible_threads, 1);
    assert_eq!(by_proj.settled_roots, 1);
    assert_eq!(by_proj.running_jobs, 0);

    let by_branch =
        MonitoringSummary::from_projects(&projects, &SearchQuery::parse("branch:feat/api"));
    assert_eq!(by_branch.visible_threads, 1);
    assert_eq!(by_branch.running_jobs, 1);

    let by_side = MonitoringSummary::from_projects(&projects, &SearchQuery::parse("is:side"));
    assert_eq!(by_side.visible_threads, 1);
    assert_eq!(by_side.blocked, 1);

    let by_sub = MonitoringSummary::from_projects(&projects, &SearchQuery::parse("is:subagent"));
    assert_eq!(by_sub.visible_threads, 1);
    assert_eq!(by_sub.running_jobs, 1);

    // Duplicate project entries must never double-count running jobs
    let mut dup = projects.clone();
    dup.extend(projects.clone());
    let dup_summary = MonitoringSummary::from_projects(&dup, &SearchQuery::parse(""));
    assert_eq!(dup_summary.running_jobs, 1);
    assert_eq!(dup_summary, full);

    // TreeModal displays derived summary, keeps selection by identity on reorder,
    // opens Side chat beside parent, and renders cleanly in narrow NO_COLOR overlay.
    let mut tree = TreeModal::new(projects.clone(), Some("root-alpha"));
    assert_eq!(tree.monitoring_summary(), full);

    let mut reordered = projects;
    reordered.reverse();
    tree.update_projects(reordered);
    assert_eq!(tree.monitoring_summary(), full);

    // Initial selection is blocked `side-1`, so Enter opens it alongside `root-alpha`.
    let outcome = tree.handle_key(key(KeyCode::Enter));
    assert_eq!(
        outcome,
        TreeOutcome::Open(TreeSelection::SideChat {
            env_id: "local".into(),
            parent_thread_id: "root-alpha".into(),
            side_chat_id: "side-1".into(),
        })
    );

    let mut subagent = TreeModal::new(fixture_projects(), None);
    subagent.handle_key(key(KeyCode::Down));
    assert_eq!(
        subagent.handle_key(key(KeyCode::Enter)),
        TreeOutcome::Open(TreeSelection::Thread {
            env_id: "local".into(),
            thread_id: "root-alpha".into()
        })
    );
    let mut term = Terminal::new(TestBackend::new(60, 16)).unwrap();
    term.draw(|frame| tree.render(frame.area(), frame, Theme { color: false }))
        .unwrap();
    let rendered: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(rendered.contains("1 run"));
    assert!(rendered.contains("1 blk"));
    assert!(rendered.contains("1 set"));

    // Verify inspection issues zero Turn mutations through a recording HubClient.
    tree.update_projects(vec![fixture_projects().pop().unwrap()]);
    assert_eq!(tree.handle_key(key(KeyCode::Enter)), TreeOutcome::Continue);

    struct RecordingClient {
        calls: usize,
        mutations: usize,
    }
    impl HubClient for RecordingClient {
        fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
            self.calls += 1;
            if matches!(
                req,
                HubRequest::ThreadCommand(
                    ThreadCommand::SendMessage { .. }
                        | ThreadCommand::InterruptTurn { .. }
                        | ThreadCommand::RespondRequest { .. }
                )
            ) {
                self.mutations += 1;
            }
            Ok(HubResponse::Ok)
        }
        fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
            Ok(None)
        }
    }
    let mut recorder = RecordingClient {
        mutations: 0,
        calls: 0,
    };
    let mut pane = penguins::tui::ThreadPane::new_with_state(
        "pane".into(),
        "local".into(),
        Some("root-alpha".into()),
        None,
        &Config::default(),
        penguins::state::WorkspaceState::in_memory(),
    );
    pane.handle_paste("keep my draft");
    pane.open_tree(&mut recorder).unwrap();
    for c in "/is:running".chars() {
        pane.handle_key(key(KeyCode::Char(c)), &mut recorder)
            .unwrap();
    }
    for _ in 0..2 {
        pane.handle_key(key(KeyCode::Esc), &mut recorder).unwrap();
    }
    assert!(recorder.calls > 0);
    assert_eq!(pane.composer.text(), "keep my draft");
    assert_eq!(recorder.mutations, 0);

    // Verify configurable shortcuts compile cleanly and detect custom overrides
    let mut cfg = Config::default();
    cfg.shortcuts.tree = "Alt+T".into();
    let compiled = cfg.compiled_shortcuts();
    assert_eq!(compiled.labels.tree, "Alt+T");
}

#[test]
fn large_fixture_tree_redraw_latency_is_measured() {
    let projects: Vec<SidebarProjectNode> = (0..10)
        .map(|p| SidebarProjectNode {
            env_id: "local".into(),
            id: format!("p{p}"),
            title: format!("Project {p}"),
            workspace_root: format!("/tmp/p{p}"),
            threads: (0..20)
                .map(|t| SidebarThreadNode {
                    meta: meta(
                        "local",
                        &format!("t-{p}-{t}"),
                        &format!("p{p}"),
                        &format!("Thread {p}/{t}"),
                        "main",
                        (t % 5 == 0).then_some("run-x"),
                        t % 4 == 0,
                        ThreadLineage::default(),
                    ),
                    attention: ThreadAttention {
                        state: if t % 7 == 0 {
                            AttentionState::Blocked
                        } else if t % 5 == 0 {
                            AttentionState::Working
                        } else {
                            AttentionState::Idle
                        },
                        ..ThreadAttention::default()
                    },
                    children: Vec::new(),
                })
                .collect(),
        })
        .collect();

    let mut tree = TreeModal::new(projects, None);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let start = Instant::now();
    for _ in 0..20 {
        term.draw(|frame| tree.render(frame.area(), frame, Theme { color: false }))
            .unwrap();
    }
    let avg_us = start.elapsed().as_micros() / 20;
    println!("PERF tree-200-threads avg_redraw_us={avg_us}");
    assert!(
        avg_us < 50_000,
        "redraw latency unexpectedly high: {avg_us}us"
    );
}
