use penguins::config::Config;
use penguins::protocol::{
    CreateSideChatSpec, CreateThreadSpec, HubClient, HubEvent, HubRequest, HubResponse,
    InteractionMode, ModelCatalogEntry, RuntimeMode, SidebarProjectNode, SidebarSnapshot,
    ThreadAttention, ThreadCommand, ThreadLineage, ThreadMeta, ThreadSnapshotData,
};
use penguins::state::WorkspaceState;
use penguins::tui::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::VecDeque;
use std::time::Duration;

fn render_text(pane: &mut ThreadPane) -> String {
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| pane.render(f, f.area())).unwrap();
    term.backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect()
}

fn snap() -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: "t1".into(),
            project_id: "p1".into(),
            title: "Parent".into(),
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
            updated_at: None,
        },
        project_root: "/tmp/p1".into(),
        messages: Vec::new(),
        activity: Vec::new(),
        pending_requests: Vec::new(),
        queued_messages: Vec::new(),
        context_usage: None,
        attention: ThreadAttention::default(),
    }
}

struct StubHub {
    threads: Vec<CreateThreadSpec>,
    sides: Vec<CreateSideChatSpec>,
    replies: VecDeque<Result<HubResponse, String>>,
}

impl HubClient for StubHub {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        match req {
            HubRequest::GetSidebarSnapshot => Ok(HubResponse::Sidebar(SidebarSnapshot {
                projects: vec![SidebarProjectNode {
                    env_id: "local".into(),
                    id: "p1".into(),
                    title: "Alpha".into(),
                    workspace_root: "/tmp/p1".into(),
                    threads: Vec::new(),
                }],
                ..SidebarSnapshot::default()
            })),
            HubRequest::ListModels { .. } => Ok(HubResponse::Models(vec![ModelCatalogEntry {
                instance_id: "codex".into(),
                provider_name: "Codex".into(),
                slug: "gpt-6.2-sol".into(),
                display_name: "Sol".into(),
                options: Vec::new(),
            }])),
            HubRequest::SubscribeThread { thread_id, .. }
            | HubRequest::SubscribeSideChat { thread_id, .. } => {
                Ok(HubResponse::Thread(thread_id.map(|_| snap())))
            }
            HubRequest::ThreadCommand(ThreadCommand::CreateThread(spec)) => {
                self.threads.push(spec);
                self.replies.pop_front().unwrap_or(Ok(HubResponse::Ok))
            }
            HubRequest::ThreadCommand(ThreadCommand::CreateSideChat(spec)) => {
                self.sides.push(spec);
                self.replies.pop_front().unwrap_or(Ok(HubResponse::Ok))
            }
            _ => Ok(HubResponse::Ok),
        }
    }

    fn poll_event(&mut self, _timeout: Duration) -> Result<Option<HubEvent>, String> {
        Ok(None)
    }
}

fn type_str(pane: &mut ThreadPane, hub: &mut StubHub, text: &str) {
    for ch in text.chars() {
        pane.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), hub)
            .unwrap();
    }
}

fn enter(pane: &mut ThreadPane, hub: &mut StubHub) {
    pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), hub)
        .unwrap();
}

fn ctrl_c(pane: &mut ThreadPane, hub: &mut StubHub) {
    pane.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        hub,
    )
    .unwrap();
}

fn alt_r(pane: &mut ThreadPane, hub: &mut StubHub) {
    pane.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT), hub)
        .unwrap();
}

fn temp_state_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "penguins-baseline-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("workspace.json")
}

#[test]
fn new_chat_pre_debounce_edit_preserved_on_rejection() {
    let path = temp_state_path("new-chat-debounce");
    let mut hub = StubHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([
            Ok(HubResponse::Error("rejected first".into())),
            Ok(HubResponse::Error("rejected second".into())),
        ]),
    };
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.sync_initial(&mut hub).unwrap();

    // Save v1 to disk, then edit before debounce fires and submit immediately.
    type_str(&mut pane, &mut hub, "v1");
    pane.flush_workspace_state().unwrap();
    type_str(&mut pane, &mut hub, " + latest");
    enter(&mut pane, &mut hub);

    let draft_key = WorkspaceState::draft_new_key("local", Some("p1"));
    assert!(render_text(&mut pane).contains("v1 + latest"));
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&draft_key),
        "v1 + latest",
        "pre-debounce edit must survive definitive rejection on disk"
    );

    // Atomic restore must also advance the baseline so a second pre-debounce edit survives too.
    type_str(&mut pane, &mut hub, " + v2");
    enter(&mut pane, &mut hub);
    assert!(render_text(&mut pane).contains("v1 + latest + v2"));
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&draft_key),
        "v1 + latest + v2"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn new_side_chat_pre_debounce_edit_preserved_on_rejection() {
    let path = temp_state_path("side-chat-debounce");
    let mut hub = StubHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([
            Ok(HubResponse::Error("rejected first".into())),
            Ok(HubResponse::SideChatDeliveryFailed {
                env_id: "local".into(),
                target_thread_id: "side-1".into(),
                reason: "rejected second".into(),
            }),
        ]),
    };
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.apply_snapshot(snap());
    pane.open_new_side_chat(&mut hub).unwrap();

    // Save v1 to disk, then edit before debounce fires and submit immediately.
    type_str(&mut pane, &mut hub, "v1");
    pane.flush_workspace_state().unwrap();
    type_str(&mut pane, &mut hub, " + latest");
    enter(&mut pane, &mut hub);

    let draft_key = WorkspaceState::draft_new_side_key("local", "t1");
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&draft_key),
        "v1 + latest",
        "pre-debounce side edit must survive Error rejection on disk"
    );

    // Edit again before debounce and trigger SideChatDeliveryFailed.
    type_str(&mut pane, &mut hub, " + v2");
    enter(&mut pane, &mut hub);
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&draft_key),
        "v1 + latest + v2",
        "pre-debounce side edit after atomic restore must survive SideChatDeliveryFailed"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn new_chat_stale_ctrl_c_clear_preserves_peer_draft_before_alt_r() {
    let path = temp_state_path("new-chat-ctrl-c");
    let mut hub = StubHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([Ok(HubResponse::CreateUnconfirmed {
            env_id: "local".into(),
            target_thread_id: None,
            reason: "lost reply".into(),
        })]),
    };
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.sync_initial(&mut hub).unwrap();

    type_str(&mut pane, &mut hub, "uncertain launch");
    enter(&mut pane, &mut hub);
    type_str(&mut pane, &mut hub, "scratch A");
    pane.flush_workspace_state().unwrap();

    // Peer pane B replaces the draft on disk at the same key.
    let draft_key = WorkspaceState::draft_new_key("local", Some("p1"));
    let mut peer = WorkspaceState::load_from_path(&path).unwrap();
    peer.set_draft(draft_key.clone(), "peer B");
    peer.save_default().unwrap();

    // Stale pane A clears its editor to empty via Ctrl+C, then presses Alt+R.
    ctrl_c(&mut pane, &mut hub);
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&draft_key),
        "peer B",
        "stale Ctrl+C clear must not delete a newer peer draft on disk"
    );

    alt_r(&mut pane, &mut hub);
    let disk = WorkspaceState::load_from_path(&path).unwrap();
    assert_eq!(disk.get_draft(&draft_key), "peer B");
    assert!(render_text(&mut pane).contains("peer B"));
    let delivery_raw = disk.get_draft("delivery-new:5:local:p1");
    assert!(
        delivery_raw.contains("\"awaiting_review\":true"),
        "uncertain launch must remain awaiting_review when peer draft blocks Alt+R: {delivery_raw}"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn new_side_chat_stale_ctrl_c_clear_preserves_peer_draft_before_alt_r() {
    let path = temp_state_path("side-chat-ctrl-c");
    let mut hub = StubHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([Ok(HubResponse::CreateUnconfirmed {
            env_id: "local".into(),
            target_thread_id: Some("side-1".into()),
            reason: "lost reply".into(),
        })]),
    };
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path),
    );
    pane.apply_snapshot(snap());
    pane.open_new_side_chat(&mut hub).unwrap();

    type_str(&mut pane, &mut hub, "uncertain side launch");
    enter(&mut pane, &mut hub);
    type_str(&mut pane, &mut hub, "scratch A");
    pane.flush_workspace_state().unwrap();

    // Peer pane B replaces the side draft on disk at the same key.
    let draft_key = WorkspaceState::draft_new_side_key("local", "t1");
    let mut peer = WorkspaceState::load_from_path(&path).unwrap();
    peer.set_draft(draft_key.clone(), "peer B");
    peer.save_default().unwrap();

    // Stale pane A clears its side editor via Ctrl+C, then presses Alt+R.
    ctrl_c(&mut pane, &mut hub);
    assert_eq!(
        WorkspaceState::load_from_path(&path)
            .unwrap()
            .get_draft(&draft_key),
        "peer B",
        "stale side Ctrl+C clear must not delete a newer peer draft on disk"
    );

    alt_r(&mut pane, &mut hub);
    let disk = WorkspaceState::load_from_path(&path).unwrap();
    assert_eq!(disk.get_draft(&draft_key), "peer B");
    assert!(render_text(&mut pane).contains("peer B"));
    let delivery_raw = disk.get_draft("delivery-side-new:5:local:t1");
    assert!(
        delivery_raw.contains("\"awaiting_review\":true"),
        "uncertain side launch must remain awaiting_review when peer draft blocks Alt+R: {delivery_raw}"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn project_defaults_and_other_composer_cas_advance_draft_baselines() {
    // Part A: Alt+I saves project defaults (flushing staged New chat draft "A"), then appending "B"
    // before the next debounce and getting rejected must preserve "AB" (not revert to "A").
    let path_a = temp_state_path("defaults-save-baseline");
    let mut hub = StubHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([Ok(HubResponse::Error("rejected".into()))]),
    };
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path_a),
    );
    pane.sync_initial(&mut hub).unwrap();

    type_str(&mut pane, &mut hub, "A");
    pane.handle_key(
        KeyEvent::new(KeyCode::Char('i'), KeyModifiers::ALT),
        &mut hub,
    )
    .unwrap();
    type_str(&mut pane, &mut hub, "B");
    enter(&mut pane, &mut hub);

    let draft_key = WorkspaceState::draft_new_key("local", Some("p1"));
    assert_eq!(
        WorkspaceState::load_from_path(&path_a)
            .unwrap()
            .get_draft(&draft_key),
        "AB",
        "saving project defaults must advance the flushed draft baseline so AB survives rejection"
    );
    assert!(render_text(&mut pane).contains("AB"));

    // Part B: Parent guarded Ctrl+C clear flushes a staged New Side chat draft "A" via CAS delta;
    // appending "B" in New Side chat before debounce and rejecting must preserve "AB".
    let path_b = temp_state_path("other-composer-cas-baseline");
    let mut side_hub = StubHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([Ok(HubResponse::Error("side rejected".into()))]),
    };
    let mut side_pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path_b),
    );
    side_pane.apply_snapshot(snap());
    type_str(&mut side_pane, &mut side_hub, "parent draft");
    side_pane.flush_workspace_state().unwrap();

    side_pane.open_new_side_chat(&mut side_hub).unwrap();
    type_str(&mut side_pane, &mut side_hub, "A");
    // Switch focus back to parent composer (Alt+Left) and clear it with Ctrl+C (runs CAS delta).
    side_pane
        .handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
            &mut side_hub,
        )
        .unwrap();
    ctrl_c(&mut side_pane, &mut side_hub);
    // Return focus to New Side chat (Alt+Right), append "B", and submit before debounce.
    side_pane
        .handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
            &mut side_hub,
        )
        .unwrap();
    type_str(&mut side_pane, &mut side_hub, "B");
    enter(&mut side_pane, &mut side_hub);

    let side_draft_key = WorkspaceState::draft_new_side_key("local", "t1");
    assert_eq!(
        WorkspaceState::load_from_path(&path_b)
            .unwrap()
            .get_draft(&side_draft_key),
        "AB",
        "parent CAS delta flush must advance side composer baseline so AB survives rejection"
    );
    let _ = std::fs::remove_dir_all(path_a.parent().unwrap());
    let _ = std::fs::remove_dir_all(path_b.parent().unwrap());
}

#[test]
fn stale_pane_cannot_resend_shared_draft_after_peer_launch_succeeds() {
    // Part A: Two New chat panes load the same persisted draft; Pane A succeeds and clears the
    // delivery record + draft; stale Pane B pressing Enter must NOT dispatch a duplicate.
    let path_a = temp_state_path("shared-draft-new");
    let draft_key = WorkspaceState::draft_new_key("local", Some("p1"));
    let mut seed = WorkspaceState::for_path(&path_a);
    seed.set_draft(draft_key.clone(), "shared launch");
    seed.save_default().unwrap();

    let mut hub = StubHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([
            Ok(HubResponse::CreatedThread {
                env_id: "local".into(),
                thread_id: "t-new-1".into(),
            }),
            Ok(HubResponse::CreatedThread {
                env_id: "local".into(),
                thread_id: "t-new-2".into(),
            }),
        ]),
    };
    let mut pane_a = ThreadPane::new_with_state(
        "a".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path_a),
    );
    pane_a.sync_initial(&mut hub).unwrap();
    let mut pane_b = ThreadPane::new_with_state(
        "b".into(),
        "local".into(),
        None,
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path_a),
    );
    pane_b.sync_initial(&mut hub).unwrap();

    enter(&mut pane_a, &mut hub);
    assert_eq!(hub.threads.len(), 1);
    assert_eq!(
        WorkspaceState::load_from_path(&path_a)
            .unwrap()
            .get_draft(&draft_key),
        ""
    );

    // Stale Pane B's blind Enter (and a second Enter + workspace flush) must stay blocked and
    // must NOT write the already-consumed draft back to disk.
    enter(&mut pane_b, &mut hub);
    assert_eq!(
        hub.threads.len(),
        1,
        "stale pane must not resend an already-consumed shared New chat draft"
    );
    enter(&mut pane_b, &mut hub);
    assert_eq!(hub.threads.len(), 1);
    pane_b.flush_workspace_state().unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path_a)
            .unwrap()
            .get_draft(&draft_key),
        "",
        "second blocked Enter + flush must not resurrect consumed New chat draft on disk"
    );

    // Explicitly dismissing the stale guard (Alt+D) allows an intentional new send.
    pane_b
        .handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT),
            &mut hub,
        )
        .unwrap();
    enter(&mut pane_b, &mut hub);
    assert_eq!(hub.threads.len(), 2);

    // Part B: Same scenario for New Side chat (including flush check and Alt+D override).
    let path_b = temp_state_path("shared-draft-side");
    let side_key = WorkspaceState::draft_new_side_key("local", "t1");
    let mut side_seed = WorkspaceState::for_path(&path_b);
    side_seed.set_draft(side_key.clone(), "shared side");
    side_seed.save_default().unwrap();

    let mut side_hub = StubHub {
        threads: Vec::new(),
        sides: Vec::new(),
        replies: VecDeque::from([
            Ok(HubResponse::CreatedThread {
                env_id: "local".into(),
                thread_id: "side-1".into(),
            }),
            Ok(HubResponse::CreatedThread {
                env_id: "local".into(),
                thread_id: "side-2".into(),
            }),
        ]),
    };
    let mut side_a = ThreadPane::new_with_state(
        "sa".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path_b),
    );
    side_a.apply_snapshot(snap());
    side_a.open_new_side_chat(&mut side_hub).unwrap();
    let mut side_b = ThreadPane::new_with_state(
        "sb".into(),
        "local".into(),
        Some("t1".into()),
        Some("p1".into()),
        &Config::default(),
        WorkspaceState::for_path(&path_b),
    );
    side_b.apply_snapshot(snap());
    side_b.open_new_side_chat(&mut side_hub).unwrap();

    enter(&mut side_a, &mut side_hub);
    assert_eq!(side_hub.sides.len(), 1);
    enter(&mut side_b, &mut side_hub);
    assert_eq!(
        side_hub.sides.len(),
        1,
        "stale pane must not resend an already-consumed shared New Side chat draft"
    );
    enter(&mut side_b, &mut side_hub);
    assert_eq!(side_hub.sides.len(), 1);
    side_b.flush_workspace_state().unwrap();
    assert_eq!(
        WorkspaceState::load_from_path(&path_b)
            .unwrap()
            .get_draft(&side_key),
        "",
        "second blocked Enter + flush must not resurrect consumed New Side chat draft on disk"
    );
    side_b
        .handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT),
            &mut side_hub,
        )
        .unwrap();
    enter(&mut side_b, &mut side_hub);
    assert_eq!(side_hub.sides.len(), 2);

    let _ = std::fs::remove_dir_all(path_a.parent().unwrap());
    let _ = std::fs::remove_dir_all(path_b.parent().unwrap());
}
